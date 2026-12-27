//! Waiting-host rendezvous table indexed by 9-digit session code.
//!
//! Guarantees:
//! - A code already held by a live waiting host cannot be registered a second time (prevents hijacking),
//!   except by that same host, which proves it with its token after its connection dropped.
//! - Unpaired hosts expire after `wait_ttl` and are evicted when their socket closes early.
//! - The table is capped at `max_waiting` entries to bound memory and file descriptors.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{Shutdown, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::abuse_guard::IpConnectionPermit;
use super::protocol::{write_registered_ok, write_wait};
use crate::shared::crypto::constant_time_eq;

/// A host socket waiting in the rendezvous table for a viewer with the matching code.
pub struct WaitingHost {
    pub stream: TcpStream,
    pub ip_permit: IpConnectionPermit,
    token: String,
    registered_at: Instant,
}

impl WaitingHost {
    fn is_expired(&self, now: Instant, ttl: Duration) -> bool {
        now.saturating_duration_since(self.registered_at) >= ttl
    }

    /// Non-blocking peek to detect if the waiting host already closed its TCP socket.
    fn is_peer_disconnected(&self) -> bool {
        let mut probe = [0u8; 1];
        let _ = self.stream.set_nonblocking(true);
        let disconnected = match self.stream.peek(&mut probe) {
            Ok(0) => true,
            Ok(_) => false,
            Err(e) if e.kind() == ErrorKind::WouldBlock => false,
            Err(_) => true,
        };
        let _ = self.stream.set_nonblocking(false);
        disconnected
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterError {
    CodeInUse,
    TableFull,
    HostGone,
}

/// Thread-safe table pairing waiting hosts with incoming viewers by session code.
pub struct RendezvousTable {
    entries: Mutex<HashMap<String, WaitingHost>>,
    max_waiting: usize,
    wait_ttl: Duration,
}

impl RendezvousTable {
    pub fn new(max_waiting: usize, wait_ttl: Duration) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            max_waiting,
            wait_ttl,
        }
    }

    /// Inserts a waiting host under `code` and tells it `OK`. Rejects duplicates while the existing host is
    /// still alive. `OK` goes out under the lock, so no `WAIT` or `PAIRED` can overtake it.
    pub fn register_waiting_host(
        &self,
        code: String,
        token: String,
        mut stream: TcpStream,
        ip_permit: IpConnectionPermit,
    ) -> Result<(), RegisterError> {
        let mut map = self.entries.lock().unwrap();
        let now = Instant::now();
        // If an entry exists for this code, keep it if alive; evict it only if expired or already closed.
        if let Some(existing) = map.get(&code) {
            let same_host = constant_time_eq(existing.token.as_bytes(), token.as_bytes());
            if !same_host
                && !existing.is_expired(now, self.wait_ttl)
                && !existing.is_peer_disconnected()
            {
                return Err(RegisterError::CodeInUse);
            }
            if let Some(stale) = map.remove(&code) {
                let _ = stale.stream.shutdown(Shutdown::Both);
            }
        }
        if map.len() >= self.max_waiting {
            Self::prune_locked(&mut map, now, self.wait_ttl);
            if map.len() >= self.max_waiting {
                return Err(RegisterError::TableFull);
            }
        }
        write_registered_ok(&mut stream).map_err(|_| RegisterError::HostGone)?;
        map.insert(
            code,
            WaitingHost {
                stream,
                ip_permit,
                token,
                registered_at: now,
            },
        );
        Ok(())
    }

    /// Removes and returns the waiting host for `code` if it is still alive and within `wait_ttl`.
    pub fn take_waiting_host(&self, code: &str) -> Option<WaitingHost> {
        let mut map = self.entries.lock().unwrap();
        let host = map.remove(code)?;
        let now = Instant::now();
        if host.is_expired(now, self.wait_ttl) || host.is_peer_disconnected() {
            let _ = host.stream.shutdown(Shutdown::Both);
            return None;
        }
        Some(host)
    }

    /// Evicts expired or disconnected waiting hosts and returns how many were removed.
    pub fn evict_expired_hosts(&self) -> usize {
        let mut map = self.entries.lock().unwrap();
        Self::prune_locked(&mut map, Instant::now(), self.wait_ttl)
    }

    /// Sends `WAIT` to every waiting host and drops the ones that cannot be reached.
    pub fn ping_waiting_hosts(&self) {
        // A few bytes per ping until `wait_ttl`: they always fit in the socket buffer, so this never blocks.
        let mut map = self.entries.lock().unwrap();
        map.retain(|_, host| write_wait(&mut host.stream).is_ok());
    }

    /// Closes and drops every waiting host (used during server shutdown).
    pub fn clear_all(&self) {
        let mut map = self.entries.lock().unwrap();
        for (_, host) in map.drain() {
            let _ = host.stream.shutdown(Shutdown::Both);
        }
    }

    pub fn waiting_count(&self) -> usize {
        self.entries.lock().unwrap().len()
    }

    fn prune_locked(map: &mut HashMap<String, WaitingHost>, now: Instant, ttl: Duration) -> usize {
        let before = map.len();
        map.retain(|_, host| {
            let keep = !host.is_expired(now, ttl) && !host.is_peer_disconnected();
            if !keep {
                let _ = host.stream.shutdown(Shutdown::Both);
            }
            keep
        });
        before - map.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::repeater::abuse_guard::AbuseGuard;
    use std::net::{IpAddr, Ipv4Addr, TcpListener};
    use std::sync::Arc;

    fn socket_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    #[test]
    fn rejects_duplicate_code_while_host_is_alive() {
        let guard = Arc::new(AbuseGuard::new(10, 10, 10, Duration::from_secs(60)));
        let table = RendezvousTable::new(10, Duration::from_secs(60));
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

        let (_c1, s1) = socket_pair();
        let (_c2, s2) = socket_pair();
        let p1 = guard.acquire_ip_permit(ip).unwrap();
        let p2 = guard.acquire_ip_permit(ip).unwrap();

        table
            .register_waiting_host("123456789".into(), "token".into(), s1, p1)
            .unwrap();
        let err = table
            .register_waiting_host("123456789".into(), "other".into(), s2, p2)
            .unwrap_err();
        assert_eq!(err, RegisterError::CodeInUse);
        assert_eq!(table.waiting_count(), 1);
    }

    #[test]
    fn the_same_host_takes_its_code_back_and_gets_the_next_keepalive() {
        use std::io::Read;
        let guard = Arc::new(AbuseGuard::new(10, 10, 10, Duration::from_secs(60)));
        let table = RendezvousTable::new(10, Duration::from_secs(60));
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        // Its old connection still looks alive to the repeater, as after a network change.
        let (_old, s1) = socket_pair();
        let (mut new, s2) = socket_pair();
        for stream in [s1, s2] {
            let permit = guard.acquire_ip_permit(ip).unwrap();
            table
                .register_waiting_host("123456789".into(), "token".into(), stream, permit)
                .unwrap();
        }
        table.ping_waiting_hosts();
        let mut got = [0u8; 8];
        new.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"OK\nWAIT\n");
        assert_eq!(table.waiting_count(), 1);
    }

    #[test]
    fn evicts_expired_host_after_ttl() {
        let guard = Arc::new(AbuseGuard::new(10, 10, 10, Duration::from_secs(60)));
        let table = RendezvousTable::new(10, Duration::from_millis(20));
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

        let (_c1, s1) = socket_pair();
        let p1 = guard.acquire_ip_permit(ip).unwrap();
        table
            .register_waiting_host("222333444".into(), "token".into(), s1, p1)
            .unwrap();
        std::thread::sleep(Duration::from_millis(35));
        assert!(table.take_waiting_host("222333444").is_none());
        assert_eq!(table.waiting_count(), 0);
    }

    #[test]
    fn allows_reregistration_after_previous_host_disconnects() {
        let guard = Arc::new(AbuseGuard::new(10, 10, 10, Duration::from_secs(60)));
        let table = RendezvousTable::new(10, Duration::from_secs(60));
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

        let (c1, s1) = socket_pair();
        let p1 = guard.acquire_ip_permit(ip).unwrap();
        table
            .register_waiting_host("555666777".into(), "token".into(), s1, p1)
            .unwrap();
        drop(c1);
        std::thread::sleep(Duration::from_millis(15));

        let (_c2, s2) = socket_pair();
        let p2 = guard.acquire_ip_permit(ip).unwrap();
        table
            .register_waiting_host("555666777".into(), "other".into(), s2, p2)
            .unwrap();
        assert!(table.take_waiting_host("555666777").is_some());
    }
}
