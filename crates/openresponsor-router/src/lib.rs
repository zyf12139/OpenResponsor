use std::collections::HashMap;
use std::sync::RwLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use openresponsor_core::{Credential, ErrorClass};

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
}
