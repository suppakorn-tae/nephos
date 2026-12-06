//! A small in-memory limiter for failed sign-ins (AUTH-01, EP-05).
//!
//! Failed password attempts are counted per username and per (username,
//! client address) in a sliding-ish window: the window starts at the first
//! failure and the counter is dropped once it passes. When a limit is hit,
//! sign-in answers `429 Too Many Attempts` with `Retry-After` until the window
//! ends, even if the next password would be right.
//!
//! # Why in memory
//!
//! The panel runs as one API process (AD-01), so a limiter shared through
//! PostgreSQL would add a write per sign-in attempt for no gain; a restart
//! clearing the counters is acceptable. Two limits are kept on purpose:
//!
//! - **per username and address** (the tight one): protects one account from
//!   one source without letting a stranger lock a colleague out;
//! - **per username** (the loose one): an attacker who rotates the client
//!   address still cannot try unlimited passwords against one account.
//!
//! The address comes from `X-Forwarded-For` (the panel is served by Caddy),
//! which a client could forge; the per-username limit is what still holds if
//! it does.
//!
//! # Bounded memory
//!
//! Expired entries are dropped on every write, and the map is capped so a
//! flood of distinct usernames cannot grow it without limit.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How many failures one address may make against one username.
pub const FAILURES_PER_ADDRESS: u32 = 5;

/// How many failures one username may collect across addresses.
pub const FAILURES_PER_USER: u32 = 10;

/// The window the failures are counted in.
pub const WINDOW: Duration = Duration::from_secs(15 * 60);

/// The most entries kept; beyond this the oldest is dropped.
const MAX_ENTRIES: usize = 10_000;

/// One counter: failures since `first_failure`.
#[derive(Clone, Copy, Debug)]
struct Attempts {
    failures: u32,
    first_failure: Instant,
}

/// What is being counted.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum Key {
    /// Every address for one username.
    User(String),
    /// One address for one username.
    UserAddress(String, Option<IpAddr>),
}

/// A failure counter shared by every request of one process.
#[derive(Clone, Debug)]
pub struct LoginLimiter {
    limits: Arc<Mutex<HashMap<Key, Attempts>>>,
    window: Duration,
    per_address: u32,
    per_user: u32,
    max_entries: usize,
}

impl Default for LoginLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl LoginLimiter {
    /// A limiter with the documented limits.
    pub fn new() -> Self {
        Self::with_policy(WINDOW, FAILURES_PER_ADDRESS, FAILURES_PER_USER)
    }

    /// A limiter with explicit limits (tests use a short window).
    pub fn with_policy(window: Duration, per_address: u32, per_user: u32) -> Self {
        Self::bounded(window, per_address, per_user, MAX_ENTRIES)
    }

    /// A limiter with an explicit map size as well.
    fn bounded(window: Duration, per_address: u32, per_user: u32, max_entries: usize) -> Self {
        Self {
            limits: Arc::new(Mutex::new(HashMap::new())),
            window,
            per_address,
            per_user,
            max_entries,
        }
    }

    /// If this sign-in attempt is over a limit, how long the caller must wait.
    ///
    /// `None` means the attempt may go ahead.
    pub fn retry_after(&self, username: &str, address: Option<IpAddr>) -> Option<u64> {
        let map = self.lock();
        let now = Instant::now();
        Self::wait(
            &map,
            &Key::User(username.to_owned()),
            self.window,
            self.per_user,
            now,
        )
        .or_else(|| {
            Self::wait(
                &map,
                &Key::UserAddress(username.to_owned(), address),
                self.window,
                self.per_address,
                now,
            )
        })
    }

    /// Counts one failed attempt.
    pub fn record_failure(&self, username: &str, address: Option<IpAddr>) {
        let mut map = self.lock();
        let now = Instant::now();
        for key in [
            Key::User(username.to_owned()),
            Key::UserAddress(username.to_owned(), address),
        ] {
            let entry = map.entry(key).or_insert(Attempts {
                failures: 0,
                first_failure: now,
            });
            if now.duration_since(entry.first_failure) >= self.window {
                *entry = Attempts {
                    failures: 0,
                    first_failure: now,
                };
            }
            entry.failures = entry.failures.saturating_add(1);
        }
        self.evict(&mut map, now);
    }

    /// Forgets the failures of a username once it signs in successfully.
    pub fn record_success(&self, username: &str, address: Option<IpAddr>) {
        let mut map = self.lock();
        map.remove(&Key::User(username.to_owned()));
        map.remove(&Key::UserAddress(username.to_owned(), address));
    }

    /// The wait for one counter, if it is over its limit.
    fn wait(
        map: &HashMap<Key, Attempts>,
        key: &Key,
        window: Duration,
        limit: u32,
        now: Instant,
    ) -> Option<u64> {
        let entry = map.get(key)?;
        let elapsed = now.duration_since(entry.first_failure);
        if elapsed >= window || entry.failures < limit {
            return None;
        }
        let left = window.saturating_sub(elapsed);
        Some(left.as_secs().max(1))
    }

    /// Drops expired entries, then the oldest if the map is still full.
    fn evict(&self, map: &mut HashMap<Key, Attempts>, now: Instant) {
        map.retain(|_, attempts| now.duration_since(attempts.first_failure) < self.window);
        while map.len() >= self.max_entries {
            let oldest = map
                .iter()
                .min_by_key(|(_, attempts)| attempts.first_failure)
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else {
                break;
            };
            map.remove(&oldest);
        }
    }

    /// Locks the map; a panic elsewhere while holding the lock does not make
    /// the limiter unusable.
    fn lock(&self) -> MutexGuard<'_, HashMap<Key, Attempts>> {
        self.limits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn address(last: u8) -> Option<IpAddr> {
        Some(IpAddr::V4(Ipv4Addr::new(10, 10, 40, last)))
    }

    #[test]
    fn a_password_may_be_wrong_a_few_times_from_one_address() {
        let limiter = LoginLimiter::new();
        let ip = address(5);
        for _ in 0..FAILURES_PER_ADDRESS {
            assert!(limiter.retry_after("tae", ip).is_none());
            limiter.record_failure("tae", ip);
        }
        let wait = limiter.retry_after("tae", ip).expect("limited");
        assert!(wait > 0 && wait <= WINDOW.as_secs(), "{wait}");
    }

    #[test]
    fn another_address_or_another_user_is_not_limited() {
        let limiter = LoginLimiter::new();
        for _ in 0..FAILURES_PER_ADDRESS {
            limiter.record_failure("tae", address(5));
        }
        assert!(limiter.retry_after("tae", address(5)).is_some());
        // A different address still gets its own attempts (below the loose
        // per-username limit).
        assert!(limiter.retry_after("tae", address(6)).is_none());
        assert!(limiter.retry_after("someone", address(5)).is_none());
    }

    #[test]
    fn rotating_the_address_hits_the_per_username_limit() {
        let limiter = LoginLimiter::new();
        for last in 0..u8::try_from(FAILURES_PER_USER).expect("fits") {
            limiter.record_failure("tae", address(last));
        }
        assert!(
            limiter.retry_after("tae", address(200)).is_some(),
            "a new address does not reset the username's failures"
        );
    }

    #[test]
    fn signing_in_clears_the_counter() {
        let limiter = LoginLimiter::new();
        let ip = address(5);
        for _ in 0..FAILURES_PER_ADDRESS {
            limiter.record_failure("tae", ip);
        }
        assert!(limiter.retry_after("tae", ip).is_some());
        limiter.record_success("tae", ip);
        assert!(limiter.retry_after("tae", ip).is_none());
    }

    #[test]
    fn the_window_ends_the_lockout() {
        let limiter = LoginLimiter::with_policy(Duration::from_millis(20), 1, 1);
        limiter.record_failure("tae", address(5));
        assert!(limiter.retry_after("tae", address(5)).is_some());
        std::thread::sleep(Duration::from_millis(30));
        assert!(limiter.retry_after("tae", address(5)).is_none());
        // A failure after the window starts a fresh window.
        limiter.record_failure("tae", address(5));
        assert!(limiter.retry_after("tae", address(5)).is_some());
    }

    #[test]
    fn the_map_stays_bounded() {
        let limiter = LoginLimiter::bounded(Duration::from_secs(600), 5, 10, 8);
        for i in 0..50 {
            limiter.record_failure(&format!("user{i}"), None);
        }
        assert!(limiter.lock().len() < 8, "{}", limiter.lock().len());
    }
}
