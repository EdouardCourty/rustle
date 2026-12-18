//! Per-source-IP bad-credential counter: after `max_failures` wrong keys
//! inside `failure_window` the IP is banned for `ban_duration` (enforced
//! at accept by [`super::BanRule`]). Only *wrong* credentials count: a
//! request without credentials is the normal 407 challenge of browsers.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

struct Failures {
    count: u32,
    window_start: Instant,
    banned_until: Option<Instant>,
}

impl Failures {
    /// Still counting (window open) or still banned.
    fn live(&self, now: Instant, window: Duration) -> bool {
        self.banned_until.is_some_and(|t| t > now) || now - self.window_start < window
    }
}

struct Entries {
    map: HashMap<IpAddr, Failures>,
    /// Next sweep of expired entries from the accept path: without it an
    /// IP that failed once stayed tracked forever and every accept paid
    /// the global lock.
    next_sweep: Instant,
}

/// Minimum spacing of the accept-path sweeps.
const SWEEP_EVERY: Duration = Duration::from_secs(1);

/// Per-IP bad-credential limiter (shared by every shard and listener).
pub struct AuthLimiter {
    max_failures: u32,
    window: Duration,
    ban: Duration,
    entries: Mutex<Entries>,
    /// IPs currently tracked: the accept-time check skips the lock
    /// entirely while nobody failed (the normal state).
    tracked: AtomicUsize,
}

/// Bound on tracked IPs (a scan from many sources must not grow the map
/// without limit; expired entries are swept when it is reached).
const MAX_TRACKED: usize = 65_536;

impl AuthLimiter {
    pub fn new(max_failures: u32, window: Duration, ban: Duration) -> Self {
        Self {
            max_failures,
            window,
            ban,
            entries: Mutex::new(Entries {
                map: HashMap::new(),
                next_sweep: Instant::now(),
            }),
            tracked: AtomicUsize::new(0),
        }
    }

    /// True when `ip` is currently banned.
    #[inline]
    pub fn banned(&self, ip: IpAddr) -> bool {
        if self.tracked.load(Relaxed) == 0 {
            return false;
        }
        let now = Instant::now();
        let mut e = self.entries.lock().unwrap();
        if now >= e.next_sweep {
            e.map.retain(|_, f| f.live(now, self.window));
            e.next_sweep = now + SWEEP_EVERY;
            self.tracked.store(e.map.len(), Relaxed);
        }
        matches!(e.map.get(&ip), Some(f) if f.banned_until.is_some_and(|t| t > now))
    }

    /// Records a wrong key from `ip`; returns true when it triggers a ban.
    pub fn fail(&self, ip: IpAddr) -> bool {
        if self.max_failures == 0 {
            return false;
        }
        let now = Instant::now();
        let mut e = self.entries.lock().unwrap();
        let map = &mut e.map;
        if map.len() >= MAX_TRACKED && !map.contains_key(&ip) {
            map.retain(|_, f| f.live(now, self.window));
            if map.len() >= MAX_TRACKED {
                return false; // still full of live entries: do not grow
            }
        }
        let f = map.entry(ip).or_insert(Failures {
            count: 0,
            window_start: now,
            banned_until: None,
        });
        if now - f.window_start >= self.window || f.banned_until.is_some_and(|t| t <= now) {
            f.count = 0;
            f.window_start = now;
            f.banned_until = None;
        }
        f.count += 1;
        let banned = f.count >= self.max_failures && f.banned_until.is_none();
        if banned {
            f.banned_until = Some(now + self.ban);
            tracing::warn!(%ip, failures = f.count, ban = ?self.ban, "auth failures: client banned");
        }
        self.tracked.store(map.len(), Relaxed);
        banned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn limiter_bans_then_expires() {
        let l = AuthLimiter::new(3, Duration::from_secs(60), Duration::from_millis(50));
        let a = ip("198.51.100.1");
        assert!(!l.banned(a));
        assert!(!l.fail(a));
        assert!(!l.fail(a));
        assert!(l.fail(a));
        assert!(l.banned(a));
        assert!(!l.banned(ip("198.51.100.2")));
        std::thread::sleep(Duration::from_millis(60));
        assert!(!l.banned(a));
        // A fresh window after the ban: counting restarts.
        assert!(!l.fail(a));
        assert!(!l.banned(a));
    }

    #[test]
    fn limiter_forgets_expired_entries() {
        let l = AuthLimiter::new(3, Duration::from_millis(20), Duration::from_millis(20));
        l.fail(ip("198.51.100.1"));
        assert_eq!(l.tracked.load(Relaxed), 1);
        std::thread::sleep(Duration::from_millis(30));
        // The first check sweeps: back to the lock-free accept path.
        l.entries.lock().unwrap().next_sweep = Instant::now();
        assert!(!l.banned(ip("198.51.100.9")));
        assert_eq!(l.tracked.load(Relaxed), 0);
    }

    #[test]
    fn limiter_disabled() {
        let l = AuthLimiter::new(0, Duration::from_secs(60), Duration::from_secs(60));
        for _ in 0..10 {
            l.fail(ip("198.51.100.1"));
        }
        assert!(!l.banned(ip("198.51.100.1")));
    }
}
