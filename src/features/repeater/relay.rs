//! TCP repeater server, blind bidirectional byte bridge, and privacy-preserving aggregate metrics.
//!
//! No per-session logs, IP addresses, or session codes are ever printed or stored on disk.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::abuse_guard::{AbuseGuard, IpConnectionPermit, SessionSlotPermit};
use super::protocol::{PeerRole, read_session_handshake, write_paired, write_rejection};
use super::rendezvous::{RegisterError, RendezvousTable};

/// A session silent both ways for this long gives its slot back. The viewer's 2 s round-trip ping keeps a live
/// one open.
const IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Runtime configuration for `lucarna --repeater`.
#[derive(Debug, Clone)]
pub struct RepeaterConfig {
    pub listen_addr: String,
    pub max_sessions: usize,
    pub max_waiting: usize,
    pub max_per_ip: usize,
    pub max_failed_lookups: usize,
    pub rate_window: Duration,
    pub wait_ttl: Duration,
    pub handshake_timeout: Duration,
    /// Optional interval for printing aggregate-only counters to stderr (`None` = silent).
    pub stats_interval: Option<Duration>,
}

impl Default for RepeaterConfig {
    fn default() -> Self {
        Self {
            listen_addr: String::from("0.0.0.0:443"),
            max_sessions: 500,
            max_waiting: 2_000,
            max_per_ip: 16,
            max_failed_lookups: 20,
            rate_window: Duration::from_secs(60),
            wait_ttl: Duration::from_secs(15 * 60),
            handshake_timeout: Duration::from_secs(10),
            stats_interval: None,
        }
    }
}

/// Aggregate-only counters; contains no IPs, codes, or session correlation.
#[derive(Default)]
pub struct RelayMetrics {
    pub active_sessions: AtomicU64,
    pub total_sessions: AtomicU64,
    pub bytes_relayed: AtomicU64,
    pub rejected_connections: AtomicU64,
}

/// Running single-port Lucarna repeater server.
pub struct RepeaterServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    config: RepeaterConfig,
    rendezvous: Arc<RendezvousTable>,
    guard: Arc<AbuseGuard>,
    metrics: Arc<RelayMetrics>,
    stop: Arc<AtomicBool>,
}

impl RepeaterServer {
    pub fn bind(config: RepeaterConfig) -> io::Result<Self> {
        let listener = TcpListener::bind(&config.listen_addr)?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let rendezvous = Arc::new(RendezvousTable::new(config.max_waiting, config.wait_ttl));
        let guard = Arc::new(AbuseGuard::new(
            config.max_per_ip,
            config.max_sessions,
            config.max_failed_lookups,
            config.rate_window,
        ));
        Ok(Self {
            listener,
            local_addr,
            config,
            rendezvous,
            guard,
            metrics: Arc::new(RelayMetrics::default()),
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    #[cfg(test)]
    pub fn stop_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    /// Runs the accept loop until `stop_handle()` is set to `true`.
    pub fn serve(&self) {
        let janitor = self.spawn_janitor();
        while !self.stop.load(Ordering::Relaxed) {
            match self.listener.accept() {
                Ok((stream, peer)) => {
                    let rendezvous = Arc::clone(&self.rendezvous);
                    let guard = Arc::clone(&self.guard);
                    let metrics = Arc::clone(&self.metrics);
                    let timeout = self.config.handshake_timeout;
                    // Out of threads, `thread::spawn` would panic and take every session down; this only
                    // drops the new connection.
                    let spawned = thread::Builder::new().spawn(move || {
                        handle_incoming_peer(
                            stream,
                            peer.ip(),
                            rendezvous,
                            guard,
                            metrics,
                            timeout,
                        );
                    });
                    if spawned.is_err() {
                        self.metrics
                            .rejected_connections
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(15));
                }
                Err(_) => {
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
        self.rendezvous.clear_all();
        let _ = janitor.join();
    }

    fn spawn_janitor(&self) -> thread::JoinHandle<()> {
        let stop = Arc::clone(&self.stop);
        let rendezvous = Arc::clone(&self.rendezvous);
        let guard = Arc::clone(&self.guard);
        let metrics = Arc::clone(&self.metrics);
        let stats_interval = self.config.stats_interval;
        thread::spawn(move || {
            let mut elapsed_clean = Duration::ZERO;
            let mut elapsed_stats = Duration::ZERO;
            let tick = Duration::from_millis(250);
            let clean_every = Duration::from_secs(15);
            while !stop.load(Ordering::Relaxed) {
                thread::sleep(tick);
                elapsed_clean += tick;
                if elapsed_clean >= clean_every {
                    elapsed_clean = Duration::ZERO;
                    rendezvous.evict_expired_hosts();
                    rendezvous.ping_waiting_hosts();
                    guard.evict_stale_rate_buckets();
                }
                if let Some(interval) = stats_interval {
                    elapsed_stats += tick;
                    if elapsed_stats >= interval {
                        elapsed_stats = Duration::ZERO;
                        eprintln!(
                            "lucarna-repeater stats: waiting={} active={} total={} bytes={} rejected={}",
                            rendezvous.waiting_count(),
                            metrics.active_sessions.load(Ordering::Relaxed),
                            metrics.total_sessions.load(Ordering::Relaxed),
                            metrics.bytes_relayed.load(Ordering::Relaxed),
                            metrics.rejected_connections.load(Ordering::Relaxed),
                        );
                    }
                }
            }
        })
    }
}

fn handle_incoming_peer(
    mut stream: TcpStream,
    peer_ip: IpAddr,
    rendezvous: Arc<RendezvousTable>,
    guard: Arc<AbuseGuard>,
    metrics: Arc<RelayMetrics>,
    handshake_timeout: Duration,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(handshake_timeout));
    let _ = stream.set_write_timeout(Some(handshake_timeout));

    let Some(ip_permit) = guard.acquire_ip_permit(peer_ip) else {
        metrics.rejected_connections.fetch_add(1, Ordering::Relaxed);
        let _ = write_rejection(&mut stream, "server_busy");
        return;
    };

    let handshake = match read_session_handshake(&mut stream) {
        Ok(h) => h,
        Err(_) => {
            metrics.rejected_connections.fetch_add(1, Ordering::Relaxed);
            let _ = write_rejection(&mut stream, "invalid_code");
            return;
        }
    };

    match handshake.role {
        PeerRole::Host => {
            handle_host_registration(
                stream,
                handshake.session_code,
                handshake.token,
                ip_permit,
                rendezvous,
                metrics,
            );
        }
        PeerRole::Viewer => {
            handle_viewer_join(
                stream,
                peer_ip,
                handshake.session_code,
                ip_permit,
                rendezvous,
                guard,
                metrics,
            );
        }
    }
}

fn handle_host_registration(
    stream: TcpStream,
    session_code: String,
    token: String,
    ip_permit: IpConnectionPermit,
    rendezvous: Arc<RendezvousTable>,
    metrics: Arc<RelayMetrics>,
) {
    // Clear timeouts before entering the waiting table (host may wait up to wait_ttl).
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(None);

    let Ok(mut reject_clone) = stream.try_clone() else {
        return;
    };
    match rendezvous.register_waiting_host(session_code, token, stream, ip_permit) {
        Ok(()) | Err(RegisterError::HostGone) => {}
        Err(RegisterError::CodeInUse) => {
            metrics.rejected_connections.fetch_add(1, Ordering::Relaxed);
            let _ = write_rejection(&mut reject_clone, "code_in_use");
        }
        Err(RegisterError::TableFull) => {
            metrics.rejected_connections.fetch_add(1, Ordering::Relaxed);
            let _ = write_rejection(&mut reject_clone, "server_busy");
        }
    }
}

fn handle_viewer_join(
    mut viewer_stream: TcpStream,
    peer_ip: IpAddr,
    session_code: String,
    _viewer_ip_permit: IpConnectionPermit,
    rendezvous: Arc<RendezvousTable>,
    guard: Arc<AbuseGuard>,
    metrics: Arc<RelayMetrics>,
) {
    if guard.is_lookup_rate_limited(peer_ip) {
        metrics.rejected_connections.fetch_add(1, Ordering::Relaxed);
        let _ = write_rejection(&mut viewer_stream, "rate_limited");
        return;
    }

    let Some(session_permit) = guard.acquire_session_permit() else {
        metrics.rejected_connections.fetch_add(1, Ordering::Relaxed);
        let _ = write_rejection(&mut viewer_stream, "server_busy");
        return;
    };

    let Some(mut waiting_host) = rendezvous.take_waiting_host(&session_code) else {
        let limited = guard.record_failed_lookup(peer_ip);
        metrics.rejected_connections.fetch_add(1, Ordering::Relaxed);
        let reason = if limited { "rate_limited" } else { "not_found" };
        let _ = write_rejection(&mut viewer_stream, reason);
        return;
    };

    // Notify both sides right before switching both sockets to blind byte relay.
    if write_paired(&mut waiting_host.stream).is_err() {
        metrics.rejected_connections.fetch_add(1, Ordering::Relaxed);
        let _ = write_rejection(&mut viewer_stream, "not_found");
        return;
    }
    if write_paired(&mut viewer_stream).is_err() {
        let _ = waiting_host.stream.shutdown(Shutdown::Both);
        return;
    }

    bridge_encrypted_streams(
        waiting_host.stream,
        viewer_stream,
        waiting_host.ip_permit,
        _viewer_ip_permit,
        session_permit,
        metrics,
        IDLE_TIMEOUT,
    );
}

/// Copies encrypted bytes both ways until either side closes or both stay silent for `idle`, then closes
/// both sockets and releases all permits.
fn bridge_encrypted_streams(
    mut host_stream: TcpStream,
    mut viewer_stream: TcpStream,
    _host_ip_permit: IpConnectionPermit,
    _viewer_ip_permit: IpConnectionPermit,
    _session_permit: SessionSlotPermit,
    metrics: Arc<RelayMetrics>,
    idle: Duration,
) {
    let (Ok(mut host_read), Ok(mut viewer_write)) =
        (host_stream.try_clone(), viewer_stream.try_clone())
    else {
        return;
    };

    metrics.active_sessions.fetch_add(1, Ordering::Relaxed);
    metrics.total_sessions.fetch_add(1, Ordering::Relaxed);

    // Shared by both directions: a transfer one way keeps the quiet way open.
    let last_activity = Mutex::new(Instant::now());
    thread::scope(|scope| {
        scope.spawn(|| {
            relay_one_way(
                &mut host_read,
                &mut viewer_write,
                &last_activity,
                idle,
                &metrics,
            );
        });
        relay_one_way(
            &mut viewer_stream,
            &mut host_stream,
            &last_activity,
            idle,
            &metrics,
        );
    });
    metrics.active_sessions.fetch_sub(1, Ordering::Relaxed);
}

/// Copies `from` into `to`. When it ends, for any reason, it closes both sockets, which ends the other way.
fn relay_one_way(
    from: &mut TcpStream,
    to: &mut TcpStream,
    last_activity: &Mutex<Instant>,
    idle: Duration,
    metrics: &RelayMetrics,
) {
    let _ = from.set_read_timeout(Some(idle));
    let _ = to.set_write_timeout(Some(idle));
    let mut buf = [0u8; 16 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                *last_activity.lock().unwrap() = Instant::now();
                if to.write_all(&buf[..n]).is_err() {
                    break;
                }
                metrics.bytes_relayed.fetch_add(n as u64, Ordering::Relaxed);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if last_activity.lock().unwrap().elapsed() >= idle {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = to.shutdown(Shutdown::Both);
    let _ = from.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::repeater::{
        join_session_via_repeater, register_host_with_repeater, wait_for_viewer_pair,
    };

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const OTHER_TOKEN: &str = "fedcba9876543210fedcba9876543210";

    fn start_test_repeater(
        config: RepeaterConfig,
    ) -> (SocketAddr, Arc<AtomicBool>, thread::JoinHandle<()>) {
        let server = RepeaterServer::bind(config).unwrap();
        let addr = server.local_addr();
        let stop = server.stop_handle();
        let handle = thread::spawn(move || server.serve());
        (addr, stop, handle)
    }

    #[test]
    fn pairs_host_and_viewer_and_relays_bytes_both_ways() {
        let server = RepeaterServer::bind(RepeaterConfig {
            listen_addr: "127.0.0.1:0".into(),
            ..Default::default()
        })
        .unwrap();
        let addr = server.local_addr();
        let stop = server.stop_handle();
        let metrics = Arc::clone(&server.metrics);
        let handle = thread::spawn(move || server.serve());

        let mut host = register_host_with_repeater(&addr.to_string(), "123456789", TOKEN).unwrap();
        let host_thread = thread::spawn(move || {
            wait_for_viewer_pair(&mut host).unwrap();
            host.write_all(b"hello-from-host").unwrap();
            let mut reply = [0u8; 17];
            host.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"hello-from-viewer");
        });

        let mut viewer = join_session_via_repeater(&addr.to_string(), "123456789").unwrap();
        let mut msg = [0u8; 15];
        viewer.read_exact(&mut msg).unwrap();
        assert_eq!(&msg, b"hello-from-host");
        viewer.write_all(b"hello-from-viewer").unwrap();

        host_thread.join().unwrap();
        drop(viewer);
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        assert_eq!(metrics.total_sessions.load(Ordering::Relaxed), 1);
        assert!(metrics.bytes_relayed.load(Ordering::Relaxed) >= 32);
    }

    #[test]
    fn rejects_host_port_target_and_duplicate_registration() {
        let (addr, stop, handle) = start_test_repeater(RepeaterConfig {
            listen_addr: "127.0.0.1:0".into(),
            ..Default::default()
        });

        // Raw wire attempt to use repeater as an open proxy must fail.
        let mut raw = TcpStream::connect(addr).unwrap();
        raw.write_all(b"LUCREP1 V 127.0.0.1:5900\n").unwrap();
        let mut resp = String::new();
        raw.read_to_string(&mut resp).unwrap();
        assert_eq!(resp.trim(), "ERR invalid_code");

        // Duplicate host registration for an active code must fail with AddrInUse.
        let _host1 = register_host_with_repeater(&addr.to_string(), "444555666", TOKEN).unwrap();
        let err =
            register_host_with_repeater(&addr.to_string(), "444555666", OTHER_TOKEN).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);

        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
    }

    #[test]
    fn rate_limits_repeated_unknown_code_lookups() {
        let (addr, stop, handle) = start_test_repeater(RepeaterConfig {
            listen_addr: "127.0.0.1:0".into(),
            max_failed_lookups: 2,
            rate_window: Duration::from_secs(30),
            ..Default::default()
        });

        let err1 = join_session_via_repeater(&addr.to_string(), "111111111").unwrap_err();
        assert_eq!(err1.kind(), ErrorKind::NotFound);

        let err2 = join_session_via_repeater(&addr.to_string(), "222222222").unwrap_err();
        assert_eq!(err2.kind(), ErrorKind::PermissionDenied);

        let err3 = join_session_via_repeater(&addr.to_string(), "333333333").unwrap_err();
        assert_eq!(err3.kind(), ErrorKind::PermissionDenied);

        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
    }

    #[test]
    fn a_silent_session_gives_its_slot_back() {
        let guard = Arc::new(AbuseGuard::new(2, 1, 5, Duration::from_secs(60)));
        let ip = IpAddr::from([127, 0, 0, 1]);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let pair = || {
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            (client, listener.accept().unwrap().0)
        };
        // Both ends stay open and say nothing.
        let (_host, host_side) = pair();
        let (_viewer, viewer_side) = pair();
        bridge_encrypted_streams(
            host_side,
            viewer_side,
            guard.acquire_ip_permit(ip).unwrap(),
            guard.acquire_ip_permit(ip).unwrap(),
            guard.acquire_session_permit().unwrap(),
            Arc::default(),
            Duration::from_millis(50),
        );
        assert!(guard.acquire_session_permit().is_some());
    }

    #[test]
    fn full_e2ee_rfb_session_through_own_repeater() {
        use crate::features::connection::{Credentials, handshake};
        use crate::features::host::{HostConfig, serve_stream};
        use crate::shared::crypto::{
            BruteForceLimiter, E2eeStream, host_e2ee_handshake, viewer_e2ee_handshake,
        };

        let (addr, stop, handle) = start_test_repeater(RepeaterConfig {
            listen_addr: "127.0.0.1:0".into(),
            ..Default::default()
        });

        let code = "739204815";
        let pin = "482910";
        let mut host_stream = register_host_with_repeater(&addr.to_string(), code, TOKEN).unwrap();
        let host_thread = thread::spawn(move || {
            wait_for_viewer_pair(&mut host_stream).unwrap();
            let mut limiter = BruteForceLimiter::new();
            let keys = host_e2ee_handshake(&mut host_stream, pin, &mut limiter).unwrap();
            let mut e2ee = E2eeStream::new(&mut host_stream, keys);
            let cfg = HostConfig {
                desktop_name: "Repeater E2EE Test".into(),
                ..Default::default()
            };
            let _ = serve_stream(cfg, &mut e2ee);
        });

        let viewer_stream = join_session_via_repeater(&addr.to_string(), code).unwrap();
        let mut viewer_stream = viewer_stream;
        let keys = viewer_e2ee_handshake(&mut viewer_stream, pin).unwrap();
        let mut e2ee = E2eeStream::new(viewer_stream, keys);
        let init = handshake::perform(
            &mut e2ee,
            &Credentials {
                user: String::new(),
                password: String::new(),
                pin: pin.into(),
            },
        )
        .unwrap();
        assert_eq!(init.name, "Repeater E2EE Test");
        drop(e2ee);

        host_thread.join().unwrap();
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
    }
}
