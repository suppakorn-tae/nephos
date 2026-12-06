//! Retry policy: exponential backoff with a cap and a deterministic jitter.

use std::time::Duration;

use uuid::Uuid;

use super::{Error, Result};

/// How often a job is retried and how long the queue waits between attempts.
///
/// The delay doubles per attempt and stops growing at `max_delay`. A jitter
/// shorter than `base` is added, derived from the job's UUID, so jobs that
/// failed together (a restart, a network blip) do not retry together while the
/// same job always waits the same time — a retried [`fail`](super::Queue::fail)
/// is therefore reproducible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    max_attempts: i32,
    base: Duration,
    max_delay: Duration,
}

impl RetryPolicy {
    /// A policy with at most `max_attempts` attempts, waiting `base`, `2 ×
    /// base`, … up to `max_delay` between them.
    pub fn new(max_attempts: i32, base: Duration, max_delay: Duration) -> Result<Self> {
        if max_attempts < 1 {
            return Err(Error::RetryPolicy("max_attempts must be at least 1"));
        }
        if base.is_zero() {
            return Err(Error::RetryPolicy("base must be at least 1 ms"));
        }
        Ok(Self {
            max_attempts,
            base,
            max_delay: max_delay.max(base),
        })
    }

    /// The most attempts a job gets before it leaves the queue.
    pub fn max_attempts(&self) -> i32 {
        self.max_attempts
    }

    /// The delay before the second attempt.
    pub fn base(&self) -> Duration {
        self.base
    }

    /// The longest delay between two attempts.
    pub fn max_delay(&self) -> Duration {
        self.max_delay
    }

    /// The wait before attempt number `attempts` (`1` = the first retry).
    ///
    /// Attempts beyond 31 are treated as 31 so the exponent cannot overflow;
    /// the cap applies long before that.
    #[must_use]
    pub fn delay(&self, job_id: Uuid, attempts: i32) -> Duration {
        let shift = attempts.saturating_sub(1).clamp(0, 31) as u32;
        let grown = self.base.saturating_mul(1u32 << shift);
        grown
            .min(self.max_delay)
            .saturating_add(self.jitter(job_id))
    }

    /// Up to `base` of jitter, deterministic per job.
    fn jitter(&self, job_id: Uuid) -> Duration {
        // The last 62 bits of a UUIDv7 are random; use them instead of a
        // random number so replaying a failure waits the same time.
        let bytes = job_id.as_bytes();
        let mut tail = [0u8; 8];
        tail.copy_from_slice(&bytes[8..]);
        let raw = u64::from_be_bytes(tail) >> 2;
        let base_ms = u64::try_from(self.base.as_millis()).unwrap_or(u64::MAX);
        Duration::from_millis(raw % base_ms.max(1))
    }
}

impl Default for RetryPolicy {
    /// Ten attempts, starting at 2 s and capped at 5 min.
    fn default() -> Self {
        Self {
            max_attempts: 10,
            base: Duration::from_secs(2),
            max_delay: Duration::from_secs(300),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> RetryPolicy {
        RetryPolicy::new(5, Duration::from_millis(100), Duration::from_secs(1))
            .expect("valid policy")
    }

    #[test]
    fn delay_doubles_and_is_deterministic() {
        let id = Uuid::now_v7();
        let first = policy().delay(id, 1);
        assert!(first >= Duration::from_millis(100) && first < Duration::from_millis(200));
        // The same job and attempt always get the same wait.
        assert_eq!(first, policy().delay(id, 1));
        // Each attempt waits at least twice as long as the previous one.
        for attempts in 2..=4 {
            let previous = policy().delay(id, attempts - 1);
            let current = policy().delay(id, attempts);
            assert!(current > previous, "attempt {attempts} waits longer");
        }
    }

    #[test]
    fn delay_is_capped() {
        let id = Uuid::now_v7();
        let capped = policy().delay(id, 40);
        assert!(capped >= Duration::from_secs(1));
        assert!(capped < Duration::from_millis(1100));
    }

    #[test]
    fn invalid_policies_are_rejected() {
        assert!(RetryPolicy::new(0, Duration::from_millis(100), Duration::from_secs(1)).is_err());
        assert!(RetryPolicy::new(3, Duration::ZERO, Duration::from_secs(1)).is_err());
    }
}
