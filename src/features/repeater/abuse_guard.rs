//! Abuse protection for the public repeater: per-IP connection caps, global session caps,
//! and sliding-window rate limiting on failed session-code lookups.
//!
//! All state stays strictly in memory and is never logged to disk.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Enforces concurrency limits and anti-enumeration rate limits across all repeater threads.
pub struct AbuseGuard {
    max_per_ip: usize,
    max_sessions: usize,
    max_failed_lookups: usize,
    rate_window: Duration,
    state: Mutex<GuardState>,
}

#[derive(Default)]
struct GuardState {
    active_per_ip: HashMap<IpAddr, usize>,
    active_sessions: usize,
    failed_lookups: HashMap<IpAddr, VecDeque<Instant>>,
}

/// RAII permit representing one active connection from `ip`; decrements automatically on drop.
pub struct IpConnectionPermit {
    guard: Arc<AbuseGuard>,
    ip: IpAddr,
}

impl Drop for IpConnectionPermit {
    fn drop(&mut self) {
        let mut state = self.guard.state.lock().unwrap();
        if let Some(count) = state.active_per_ip.get_mut(&self.ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.active_per_ip.remove(&self.ip);
            }
        }
    }
}

/// RAII permit representing one active relayed session; decrements automatically on drop.
pub struct SessionSlotPermit {
    guard: Arc<AbuseGuard>,
}

impl Drop for SessionSlotPermit {
    fn drop(&mut self) {
        let mut state = self.guard.state.lock().unwrap();
        state.active_sessions = state.active_sessions.saturating_sub(1);
    }
}

impl AbuseGuard {
    pub fn new(
        max_per_ip: usize,
        max_sessions: usize,
        max_failed_lookups: usize,
        rate_window: Duration,
    ) -> Self {
        Self {
            max_per_ip,
            max_sessions,
            max_failed_lookups,
            rate_window,
            state: Mutex::new(GuardState::default()),
        }
    }

    /// Reserves a connection slot for `ip`, or returns `None` if `ip` hit `max_per_ip`.
    pub fn acquire_ip_permit(self: &Arc<Self>, ip: IpAddr) -> Option<IpConnectionPermit> {
        let mut state = self.state.lock().unwrap();
        let count = state.active_per_ip.entry(ip).or_insert(0);
        if *count >= self.max_per_ip {
            return None;
        }
        *count += 1;
        Some(IpConnectionPermit {
            guard: Arc::clone(self),
            ip,
        })
    }

    /// Reserves a global relayed session slot, or returns `None` if `max_sessions` is reached.
    pub fn acquire_session_permit(self: &Arc<Self>) -> Option<SessionSlotPermit> {
        let mut state = self.state.lock().unwrap();
        if state.active_sessions >= self.max_sessions {
            return None;
        }
        state.active_sessions += 1;
        Some(SessionSlotPermit {
            guard: Arc::clone(self),
        })
    }

    /// Returns true if `ip` has already exceeded the failed-lookup rate limit in `rate_window`.
    pub fn is_lookup_rate_limited(&self, ip: IpAddr) -> bool {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        let Some(entries) = state.failed_lookups.get_mut(&ip) else {
            return false;
        };
        Self::prune_window(entries, now, self.rate_window);
        let limited = entries.len() >= self.max_failed_lookups;
        if entries.is_empty() {
            state.failed_lookups.remove(&ip);
        }
        limited
    }

    /// Records a failed session-code lookup for `ip` and returns whether `ip` is now rate-limited.
    pub fn record_failed_lookup(&self, ip: IpAddr) -> bool {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        let entries = state.failed_lookups.entry(ip).or_default();
        Self::prune_window(entries, now, self.rate_window);
        entries.push_back(now);
        entries.len() >= self.max_failed_lookups
    }

    /// Removes stale IP rate-limit buckets so memory stays bounded under long uptimes.
    pub fn evict_stale_rate_buckets(&self) {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        let window = self.rate_window;
        state.failed_lookups.retain(|_, entries| {
            Self::prune_window(entries, now, window);
            !entries.is_empty()
        });
    }

    fn prune_window(entries: &mut VecDeque<Instant>, now: Instant, window: Duration) {
        while let Some(&oldest) = entries.front() {
            if now.saturating_duration_since(oldest) >= window {
                entries.pop_front();
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn ip_and_session_permits_release_on_drop() {
        let guard = Arc::new(AbuseGuard::new(2, 1, 5, Duration::from_secs(60)));
        let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

        let p1 = guard.acquire_ip_permit(ip).unwrap();
        let p2 = guard.acquire_ip_permit(ip).unwrap();
        assert!(guard.acquire_ip_permit(ip).is_none());
        drop(p1);
        assert!(guard.acquire_ip_permit(ip).is_some());
        drop(p2);

        let s1 = guard.acquire_session_permit().unwrap();
        assert!(guard.acquire_session_permit().is_none());
        drop(s1);
        assert!(guard.acquire_session_permit().is_some());
    }

    #[test]
    fn failed_lookup_rate_limit_blocks_then_recovers_after_window() {
        let guard = Arc::new(AbuseGuard::new(10, 10, 3, Duration::from_millis(40)));
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7));

        assert!(!guard.is_lookup_rate_limited(ip));
        assert!(!guard.record_failed_lookup(ip));
        assert!(!guard.record_failed_lookup(ip));
        assert!(guard.record_failed_lookup(ip));
        assert!(guard.is_lookup_rate_limited(ip));

        std::thread::sleep(Duration::from_millis(50));
        assert!(!guard.is_lookup_rate_limited(ip));
    }
}
