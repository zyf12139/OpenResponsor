use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const WINDOW: Duration = Duration::from_secs(60);

type TpmEntry = (Instant, u64, u64);

/// In-memory rate limiting for client API keys: requests/minute, tokens/minute and concurrency.
#[derive(Debug, Default)]
pub struct RateLimiter {
    rpm: Mutex<HashMap<String, VecDeque<Instant>>>,
    tpm: Mutex<HashMap<String, VecDeque<TpmEntry>>>,
    concurrency: Mutex<HashMap<String, (u32, Arc<Semaphore>)>>,
    next_tpm_id: AtomicU64,
}

/// Reservation of tokens-per-minute quota. Settle with the actual token count when known;
/// dropping without settling releases the reservation (counts as zero usage).
pub struct TpmReservation {
    limiter: Arc<RateLimiter>,
    key_id: String,
    id: u64,
    reserved: u64,
    settled: bool,
}

impl std::fmt::Debug for TpmReservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TpmReservation")
            .field("key_id", &self.key_id)
            .field("reserved", &self.reserved)
            .field("settled", &self.settled)
            .finish()
    }
}

impl TpmReservation {
    pub fn reserved(&self) -> u64 {
        self.reserved
    }

    /// Replace the reserved estimate with the actual token usage.
    pub fn settle(mut self, actual: u64) {
        self.limiter
            .settle_tpm(&self.key_id, self.id, self.reserved, actual);
        self.settled = true;
    }
}

impl Drop for TpmReservation {
    fn drop(&mut self) {
        if !self.settled {
            self.limiter
                .settle_tpm(&self.key_id, self.id, self.reserved, 0);
        }
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Check and consume one request against the per-minute request limit.
    pub fn check_rpm(&self, key_id: &str, limit: u32) -> Result<(), Duration> {
        if limit == 0 {
            return Err(WINDOW);
        }
        let now = Instant::now();
        let mut map = self
            .rpm
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entries = map.entry(key_id.to_string()).or_default();
        while let Some(front) = entries.front() {
            if now.duration_since(*front) >= WINDOW {
                entries.pop_front();
            } else {
                break;
            }
        }
        if entries.len() >= limit as usize {
            let retry_after = entries
                .front()
                .map(|front| WINDOW.saturating_sub(now.duration_since(*front)))
                .unwrap_or(WINDOW)
                .max(Duration::from_millis(100));
            return Err(retry_after);
        }
        entries.push_back(now);
        Ok(())
    }

    /// Reserve `estimate` tokens against the per-minute token limit.
    pub fn reserve_tpm(
        self: &Arc<Self>,
        key_id: &str,
        limit: u64,
        estimate: u64,
    ) -> Result<TpmReservation, Duration> {
        if limit == 0 {
            return Err(WINDOW);
        }
        let now = Instant::now();
        let mut map = self
            .tpm
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entries = map.entry(key_id.to_string()).or_default();
        prune_tpm(entries, now);
        let used: u64 = entries.iter().map(|(_, tokens, _)| *tokens).sum();
        if used.saturating_add(estimate) > limit {
            let retry_after = entries
                .front()
                .map(|(at, _, _)| WINDOW.saturating_sub(now.duration_since(*at)))
                .unwrap_or(WINDOW)
                .max(Duration::from_millis(100));
            return Err(retry_after);
        }
        let id = self.next_tpm_id.fetch_add(1, Ordering::Relaxed) + 1;
        if estimate > 0 {
            entries.push_back((now, estimate, id));
        }
        Ok(TpmReservation {
            limiter: Arc::clone(self),
            key_id: key_id.to_string(),
            id,
            reserved: estimate,
            settled: false,
        })
    }

    fn settle_tpm(&self, key_id: &str, id: u64, reserved: u64, actual: u64) {
        let now = Instant::now();
        let mut map = self
            .tpm
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entries) = map.get_mut(key_id) {
            if reserved > 0 {
                if let Some(position) = entries.iter().position(|(_, _, entry_id)| *entry_id == id)
                {
                    entries.remove(position);
                }
            }
            if actual > 0 {
                entries.push_back((now, actual, 0));
            }
            prune_tpm(entries, now);
            if entries.is_empty() {
                map.remove(key_id);
            }
        } else if actual > 0 {
            let mut entries = VecDeque::new();
            entries.push_back((now, actual, 0));
            map.insert(key_id.to_string(), entries);
        }
    }

    /// Try to acquire a concurrency slot for the key without waiting.
    pub fn acquire_concurrency(&self, key_id: &str, limit: u32) -> Option<OwnedSemaphorePermit> {
        if limit == 0 {
            return None;
        }
        let semaphore = {
            let mut map = self
                .concurrency
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = map
                .entry(key_id.to_string())
                .or_insert_with(|| (limit, Arc::new(Semaphore::new(limit as usize))));
            if entry.0 != limit {
                entry.0 = limit;
                entry.1 = Arc::new(Semaphore::new(limit as usize));
            }
            Arc::clone(&entry.1)
        };
        semaphore.try_acquire_owned().ok()
    }
}

fn prune_tpm(entries: &mut VecDeque<TpmEntry>, now: Instant) {
    while let Some((at, _, _)) = entries.front() {
        if now.duration_since(*at) >= WINDOW {
            entries.pop_front();
        } else {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpm_limits_requests_within_window() {
        let limiter = RateLimiter::new();
        assert!(limiter.check_rpm("key", 2).is_ok());
        assert!(limiter.check_rpm("key", 2).is_ok());
        let retry = limiter
            .check_rpm("key", 2)
            .expect_err("third request blocked");
        assert!(retry <= WINDOW);
        assert!(limiter.check_rpm("other-key", 1).is_ok());
    }

    #[test]
    fn tpm_reservation_counts_toward_limit_and_settles() {
        let limiter = Arc::new(RateLimiter::new());
        let reservation = limiter
            .reserve_tpm("key", 10, 8)
            .expect("first reservation");
        assert_eq!(reservation.reserved(), 8);
        // 8 reserved + 8 new > 10
        assert!(limiter.reserve_tpm("key", 10, 8).is_err());
        // Settle lower than reserved frees quota.
        reservation.settle(3);
        let second = limiter.reserve_tpm("key", 10, 7).expect("3 + 7 <= 10");
        second.settle(2);
        let usage = limiter.reserve_tpm("key", 10, 4).expect("3 + 2 + 4 <= 10");
        usage.settle(1);
        assert!(limiter.reserve_tpm("key", 10, 6).is_err());
    }

    #[test]
    fn dropped_reservation_releases_quota() {
        let limiter = Arc::new(RateLimiter::new());
        {
            let _reservation = limiter.reserve_tpm("key", 10, 9).expect("reserve");
            assert!(limiter.reserve_tpm("key", 10, 2).is_err());
        }
        let _after = limiter.reserve_tpm("key", 10, 9).expect("released on drop");
    }

    #[test]
    fn zero_estimate_settlement_does_not_remove_real_usage() {
        let limiter = Arc::new(RateLimiter::new());
        limiter
            .reserve_tpm("key", 10, 0)
            .expect("zero estimate")
            .settle(5);
        limiter
            .reserve_tpm("key", 10, 5)
            .expect("second reservation")
            .settle(2);
        assert!(limiter.reserve_tpm("key", 10, 4).is_err());
        assert!(limiter.reserve_tpm("key", 10, 3).is_ok());
    }

    #[test]
    fn concurrency_limit_blocks_until_permit_dropped() {
        let limiter = RateLimiter::new();
        let permit = limiter.acquire_concurrency("key", 1).expect("first slot");
        assert!(limiter.acquire_concurrency("key", 1).is_none());
        assert!(limiter.acquire_concurrency("other", 1).is_some());
        drop(permit);
        assert!(limiter.acquire_concurrency("key", 1).is_some());
    }

    #[test]
    fn zero_limits_block_everything() {
        let limiter = Arc::new(RateLimiter::new());
        assert!(limiter.check_rpm("key", 0).is_err());
        assert!(limiter.reserve_tpm("key", 0, 0).is_err());
        assert!(limiter.acquire_concurrency("key", 0).is_none());
    }
}
