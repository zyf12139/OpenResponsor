use std::collections::HashMap;
use std::sync::{Mutex, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use openresponsor_core::{Credential, ErrorClass, RoutingStrategy};
use rand::Rng;

mod limits;
pub use limits::{RateLimiter, TpmReservation};

const AUTH_COOLDOWN_SECS: u64 = 60;
const DEFAULT_RATE_LIMIT_COOLDOWN_SECS: u64 = 30;
const MAX_RATE_LIMIT_COOLDOWN_SECS: u64 = 300;
const UPSTREAM_COOLDOWN_SECS: u64 = 15;

/// In-memory credential health tracker used to route around failing credentials.
#[derive(Debug, Default)]
pub struct HealthTracker {
    cooldown_until: RwLock<HashMap<String, DateTime<Utc>>>,
}

impl HealthTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return usable credentials ordered by priority, with cooling credentials at the end.
    ///
    /// Disabled and expired credentials are omitted. If every remaining credential is cooling,
    /// they are still returned so the proxy can make a last attempt instead of failing blindly.
    pub fn order_credentials(
        &self,
        credentials: &[Credential],
        now: DateTime<Utc>,
    ) -> Vec<Credential> {
        let mut usable: Vec<Credential> = credentials
            .iter()
            .filter(|credential| {
                credential.enabled
                    && credential
                        .expires_at
                        .map(|expires_at| expires_at > now)
                        .unwrap_or(true)
            })
            .cloned()
            .collect();

        let cooldowns = self
            .cooldown_until
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        usable.sort_by(|a, b| {
            let a_cooling = is_cooling(&cooldowns, &a.id, now);
            let b_cooling = is_cooling(&cooldowns, &b.id, now);
            a_cooling
                .cmp(&b_cooling)
                .then_with(|| a.priority.cmp(&b.priority))
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        usable
    }

    pub fn record_success(&self, credential_id: &str) {
        let mut cooldowns = self
            .cooldown_until
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cooldowns.remove(credential_id);
    }

    pub fn record_failure(
        &self,
        credential_id: &str,
        class: ErrorClass,
        retry_after: Option<Duration>,
        now: DateTime<Utc>,
    ) {
        let cooldown = match class {
            ErrorClass::Auth => Some(Duration::from_secs(AUTH_COOLDOWN_SECS)),
            ErrorClass::RateLimit => Some(
                retry_after
                    .unwrap_or(Duration::from_secs(DEFAULT_RATE_LIMIT_COOLDOWN_SECS))
                    .min(Duration::from_secs(MAX_RATE_LIMIT_COOLDOWN_SECS)),
            ),
            ErrorClass::Upstream | ErrorClass::Timeout => {
                Some(Duration::from_secs(UPSTREAM_COOLDOWN_SECS))
            }
            _ => None,
        };
        let Some(cooldown) = cooldown else {
            return;
        };
        if let Ok(duration) = chrono::Duration::from_std(cooldown) {
            let mut cooldowns = self
                .cooldown_until
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cooldowns.insert(credential_id.to_string(), now + duration);
        }
    }

    pub fn cooldown_remaining(&self, credential_id: &str, now: DateTime<Utc>) -> Option<Duration> {
        let cooldowns = self
            .cooldown_until
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let until = *cooldowns.get(credential_id)?;
        if until > now {
            (until - now).to_std().ok()
        } else {
            None
        }
    }
}

fn is_cooling(
    cooldowns: &HashMap<String, DateTime<Utc>>,
    credential_id: &str,
    now: DateTime<Utc>,
) -> bool {
    cooldowns
        .get(credential_id)
        .map(|until| *until > now)
        .unwrap_or(false)
}

/// Minimal route candidate metadata used by [`RoutingState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteCandidate {
    pub id: String,
    pub priority: i32,
    pub weight: u32,
}

#[derive(Debug, Clone, Default)]
struct Breaker {
    consecutive_failures: u32,
    open_until: Option<DateTime<Utc>>,
}

/// Route ordering (failover / weighted / round-robin) plus per-target circuit breaking.
pub struct RoutingState {
    failure_threshold: u32,
    cooldown: chrono::Duration,
    round_robin: Mutex<HashMap<String, u64>>,
    breakers: Mutex<HashMap<String, Breaker>>,
}

impl std::fmt::Debug for RoutingState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutingState")
            .field("failure_threshold", &self.failure_threshold)
            .field("cooldown_secs", &self.cooldown.num_seconds())
            .finish()
    }
}

impl Default for RoutingState {
    fn default() -> Self {
        Self::new(3, Duration::from_secs(30))
    }
}

impl RoutingState {
    pub fn new(failure_threshold: u32, cooldown: Duration) -> Self {
        Self {
            failure_threshold: failure_threshold.max(1),
            cooldown: chrono::Duration::from_std(cooldown)
                .unwrap_or_else(|_| chrono::Duration::seconds(30)),
            round_robin: Mutex::new(HashMap::new()),
            breakers: Mutex::new(HashMap::new()),
        }
    }

    /// Order enabled route targets according to the routing strategy.
    ///
    /// Targets whose circuit is open are pushed to the end (stable) so healthy targets are
    /// preferred; if every target is open they are still returned for a last attempt.
    pub fn order_candidates(
        &self,
        route_key: &str,
        strategy: RoutingStrategy,
        mut candidates: Vec<RouteCandidate>,
        now: DateTime<Utc>,
    ) -> Vec<RouteCandidate> {
        if candidates.len() > 1 {
            match strategy {
                RoutingStrategy::Failover => {
                    candidates.sort_by_key(|candidate| candidate.priority);
                    let mut grouped: Vec<RouteCandidate> = Vec::with_capacity(candidates.len());
                    let mut index = 0;
                    while index < candidates.len() {
                        let priority = candidates[index].priority;
                        let mut end = index + 1;
                        while end < candidates.len() && candidates[end].priority == priority {
                            end += 1;
                        }
                        let group = weighted_shuffle(candidates[index..end].to_vec());
                        grouped.extend(group);
                        index = end;
                    }
                    candidates = grouped;
                }
                RoutingStrategy::Weighted => {
                    candidates = weighted_shuffle(candidates);
                }
                RoutingStrategy::RoundRobin => {
                    let offset = {
                        let mut counters = self
                            .round_robin
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let counter = counters.entry(route_key.to_string()).or_insert(0);
                        let offset = (*counter as usize) % candidates.len();
                        *counter = counter.wrapping_add(1);
                        offset
                    };
                    candidates.rotate_left(offset);
                }
            }
        }
        candidates.sort_by_key(|candidate| {
            if self.is_open(&candidate.id, now) {
                1
            } else {
                0
            }
        });
        candidates
    }

    pub fn record_success(&self, target_id: &str) {
        let mut breakers = self
            .breakers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        breakers.remove(target_id);
    }

    pub fn record_failure(&self, target_id: &str, now: DateTime<Utc>) {
        let mut breakers = self
            .breakers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let breaker = breakers.entry(target_id.to_string()).or_default();
        breaker.consecutive_failures = breaker.consecutive_failures.saturating_add(1);
        if breaker.consecutive_failures >= self.failure_threshold {
            breaker.open_until = Some(now + self.cooldown);
        }
    }

    pub fn is_open(&self, target_id: &str, now: DateTime<Utc>) -> bool {
        let breakers = self
            .breakers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        breakers
            .get(target_id)
            .and_then(|breaker| breaker.open_until)
            .map(|until| until > now)
            .unwrap_or(false)
    }

    /// Number of targets whose circuit breaker is currently open.
    pub fn open_count(&self, now: DateTime<Utc>) -> usize {
        let breakers = self
            .breakers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        breakers
            .values()
            .filter(|breaker| breaker.open_until.map(|until| until > now).unwrap_or(false))
            .count()
    }
}

/// Random weighted permutation without replacement.
fn weighted_shuffle(mut candidates: Vec<RouteCandidate>) -> Vec<RouteCandidate> {
    let mut rng = rand::thread_rng();
    let mut shuffled = Vec::with_capacity(candidates.len());
    while !candidates.is_empty() {
        let total: u64 = candidates
            .iter()
            .map(|candidate| candidate.weight.max(1) as u64)
            .sum();
        let mut ticket = rng.gen_range(0..total);
        let mut picked = 0;
        for (index, candidate) in candidates.iter().enumerate() {
            let weight = candidate.weight.max(1) as u64;
            if ticket < weight {
                picked = index;
                break;
            }
            ticket -= weight;
        }
        shuffled.push(candidates.remove(picked));
    }
    shuffled
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use openresponsor_core::now;

    fn credential(id: &str, priority: i32) -> Credential {
        let created = now();
        Credential {
            id: id.to_string(),
            provider_id: "provider".to_string(),
            label: id.to_string(),
            secret_encrypted: vec![1, 2, 3],
            metadata: serde_json::Value::Null,
            priority,
            enabled: true,
            expires_at: None,
            last_used_at: None,
            last_error: None,
            created_at: created,
            updated_at: created,
        }
    }

    #[test]
    fn orders_by_priority_and_skips_disabled_or_expired() {
        let tracker = HealthTracker::new();
        let t = now();
        let mut disabled = credential("disabled", 1);
        disabled.enabled = false;
        let mut expired = credential("expired", 2);
        expired.expires_at = Some(t - ChronoDuration::seconds(5));
        let creds = vec![
            credential("low", 20),
            credential("high", 1),
            credential("mid", 10),
            disabled,
            expired,
        ];
        let ordered = tracker.order_credentials(&creds, t);
        let ids: Vec<_> = ordered.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["high", "mid", "low"]);
    }

    #[test]
    fn cooling_credentials_move_to_the_end() {
        let tracker = HealthTracker::new();
        let t = now();
        let creds = vec![credential("primary", 1), credential("backup", 2)];
        tracker.record_failure(
            "primary",
            ErrorClass::RateLimit,
            Some(Duration::from_secs(10)),
            t,
        );
        let ordered = tracker.order_credentials(&creds, t);
        assert_eq!(ordered[0].id, "backup");
        assert_eq!(ordered[1].id, "primary");
        assert!(tracker.cooldown_remaining("primary", t).is_some());
        // After cooldown elapses the primary is first again.
        let ordered = tracker.order_credentials(&creds, t + ChronoDuration::seconds(11));
        assert_eq!(ordered[0].id, "primary");
    }

    #[test]
    fn success_clears_cooldown() {
        let tracker = HealthTracker::new();
        let t = now();
        tracker.record_failure("c", ErrorClass::Auth, None, t);
        assert!(tracker.cooldown_remaining("c", t).is_some());
        tracker.record_success("c");
        assert!(tracker.cooldown_remaining("c", t).is_none());
    }

    #[test]
    fn non_retryable_classes_do_not_cool_down() {
        let tracker = HealthTracker::new();
        let t = now();
        tracker.record_failure("c", ErrorClass::BadRequest, None, t);
        assert!(tracker.cooldown_remaining("c", t).is_none());
        let creds = vec![credential("c", 1)];
        let ordered = tracker.order_credentials(&creds, t);
        assert_eq!(ordered[0].id, "c");
    }

    fn candidate(id: &str, priority: i32, weight: u32) -> RouteCandidate {
        RouteCandidate {
            id: id.to_string(),
            priority,
            weight,
        }
    }

    #[test]
    fn failover_orders_by_priority_and_keeps_groups() {
        let state = RoutingState::default();
        let t = now();
        let candidates = vec![
            candidate("low", 20, 1),
            candidate("high", 1, 1),
            candidate("mid-b", 10, 1),
            candidate("mid-a", 10, 1),
        ];
        let ordered = state.order_candidates("coding", RoutingStrategy::Failover, candidates, t);
        let ids: Vec<&str> = ordered.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids[0], "high");
        assert_eq!(ids[3], "low");
        assert!(ids[1..3].contains(&"mid-a"));
        assert!(ids[1..3].contains(&"mid-b"));
    }

    #[test]
    fn round_robin_rotates_targets() {
        let state = RoutingState::default();
        let t = now();
        let candidates = vec![
            candidate("a", 1, 1),
            candidate("b", 1, 1),
            candidate("c", 1, 1),
        ];
        let first =
            state.order_candidates("rr", RoutingStrategy::RoundRobin, candidates.clone(), t);
        let second =
            state.order_candidates("rr", RoutingStrategy::RoundRobin, candidates.clone(), t);
        let third =
            state.order_candidates("rr", RoutingStrategy::RoundRobin, candidates.clone(), t);
        let fourth = state.order_candidates("rr", RoutingStrategy::RoundRobin, candidates, t);
        assert_eq!(first[0].id, "a");
        assert_eq!(second[0].id, "b");
        assert_eq!(third[0].id, "c");
        assert_eq!(fourth[0].id, "a");
    }

    #[test]
    fn weighted_strategy_favours_heavier_target() {
        let state = RoutingState::default();
        let t = now();
        let mut heavy_first = 0;
        for _ in 0..400 {
            let ordered = state.order_candidates(
                "weighted",
                RoutingStrategy::Weighted,
                vec![candidate("heavy", 1, 9), candidate("light", 1, 1)],
                t,
            );
            if ordered[0].id == "heavy" {
                heavy_first += 1;
            }
        }
        assert!(
            heavy_first > 280,
            "heavy target was first {heavy_first}/400 times"
        );
    }

    #[test]
    fn circuit_breaker_opens_and_recovers() {
        let state = RoutingState::new(2, Duration::from_secs(30));
        let t = now();
        let candidates = vec![candidate("primary", 1, 1), candidate("backup", 2, 1)];

        assert!(!state.is_open("primary", t));
        state.record_failure("primary", t);
        assert!(!state.is_open("primary", t));
        let ordered = state.order_candidates("v", RoutingStrategy::Failover, candidates.clone(), t);
        assert_eq!(ordered[0].id, "primary");

        state.record_failure("primary", t);
        assert!(state.is_open("primary", t));
        let ordered = state.order_candidates("v", RoutingStrategy::Failover, candidates.clone(), t);
        assert_eq!(ordered[0].id, "backup");
        assert_eq!(ordered[1].id, "primary");

        // After cooldown the primary is preferred again; a success closes the breaker.
        let later = t + ChronoDuration::seconds(31);
        assert!(!state.is_open("primary", later));
        let ordered = state.order_candidates("v", RoutingStrategy::Failover, candidates, later);
        assert_eq!(ordered[0].id, "primary");
        state.record_success("primary");
        state.record_failure("primary", later);
        assert!(!state.is_open("primary", later));
    }
}
