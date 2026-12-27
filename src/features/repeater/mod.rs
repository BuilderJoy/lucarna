//! Lucarna's built-in single-port repeater (`lucarna --repeater`) and its client helpers.
//!
//! # Vertical slice layout
//!
//! | File | Responsibility |
//! |---|---|
//! | `protocol.rs` | Single-port `LUCREP1` wire handshake and 9-digit session-code validation. |
//! | `rendezvous.rs` | Waiting-host table indexed by session code (no duplicates, TTL expiry). |
//! | `abuse_guard.rs` | Per-IP connection caps, global session cap, and failed-lookup rate limiter. |
//! | `relay.rs` | TCP accept loop, blind bidirectional byte bridge, and aggregate-only metrics. |

mod abuse_guard;
mod protocol;
mod relay;
mod rendezvous;

use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::shared::crypto::normalize_code;

pub use relay::{RepeaterConfig, RepeaterServer};

/// Repeater used when the user enters only a session code and PIN. `None` until Lucarna runs one on a
/// domain it owns: whoever owns the name sees the IP addresses and codes of everybody who shares.
/// The `LUCARNA_REPEATER` environment variable sets one at run time.
const DEFAULT_REPEATER: Option<&str> = None;

const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// A waiting host hears `WAIT` every 15 s; this long without it means the connection is dead.
const WAIT_TIMEOUT: Duration = Duration::from_secs(60);

/// The active default repeater: `LUCARNA_REPEATER` if set and not empty, otherwise [`DEFAULT_REPEATER`].
/// `None` means that session codes work on the local network only.
pub fn default_repeater_addr() -> Option<String> {
    match std::env::var("LUCARNA_REPEATER") {
        Ok(val) if !val.trim().is_empty() => Some(val.trim().to_string()),
        _ => DEFAULT_REPEATER.map(str::to_string),
    }
}

/// A random token for one share; see `protocol.rs`.
pub fn new_host_token() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the system has a random source");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Host client: connects to Lucarna's `LUCREP1` repeater, registers `session_code`, and waits for `OK\n`.
/// Call [`wait_for_viewer_pair`] on the returned stream to block until a viewer joins.
pub fn register_host_with_repeater(
    repeater_addr: &str,
    session_code: &str,
    token: &str,
) -> io::Result<TcpStream> {
    let clean = normalize_code(session_code);
    let mut stream = dial_with_timeout(repeater_addr)?;
    stream.set_read_timeout(Some(DIAL_TIMEOUT))?;
    stream.set_write_timeout(Some(DIAL_TIMEOUT))?;
    protocol::write_host_registration(&mut stream, &clean, token)?;
    protocol::expect_status(&mut stream, "OK")?;
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    Ok(stream)
}

/// Host client: blocks on a registered repeater socket until the repeater sends `PAIRED\n`. Fails when the
/// connection died, so the caller can register again.
pub fn wait_for_viewer_pair(stream: &mut TcpStream) -> io::Result<()> {
    stream.set_read_timeout(Some(WAIT_TIMEOUT))?;
    protocol::wait_for_paired(stream)?;
    stream.set_read_timeout(None)
}

/// Viewer client: connects to Lucarna's `LUCREP1` repeater, requests `session_code`, and waits for `PAIRED\n`.
/// The returned stream is immediately ready for `viewer_e2ee_handshake`.
pub fn join_session_via_repeater(repeater_addr: &str, session_code: &str) -> io::Result<TcpStream> {
    let clean = normalize_code(session_code);
    let mut stream = dial_with_timeout(repeater_addr)?;
    stream.set_read_timeout(Some(DIAL_TIMEOUT))?;
    stream.set_write_timeout(Some(DIAL_TIMEOUT))?;
    protocol::write_viewer_join(&mut stream, &clean)?;
    protocol::expect_status(&mut stream, "PAIRED")?;
    Ok(stream)
}

fn dial_with_timeout(addr: &str) -> io::Result<TcpStream> {
    let mut last = io::Error::new(
        io::ErrorKind::NotFound,
        "repeater address could not be resolved",
    );
    for sock in addr.to_socket_addrs()? {
        match TcpStream::connect_timeout(&sock, DIAL_TIMEOUT) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// CLI entry point for `lucarna --repeater [options]`. Returns `None` if `--repeater` was not passed.
pub fn cli_repeater() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.iter().any(|a| a == "--repeater") {
        return None;
    }

    let config = match parse_cli_args(&args) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return Some(0), // --help
        Err(msg) => {
            eprintln!("error: {msg}");
            return Some(2);
        }
    };

    let server = match RepeaterServer::bind(config.clone()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "lucarna-repeater: failed to bind {}: {e}",
                config.listen_addr
            );
            return Some(1);
        }
    };

    eprintln!(
        "lucarna-repeater listening on {} (max_sessions={}, max_waiting={}, max_per_ip={}, wait_ttl={}s)",
        server.local_addr(),
        config.max_sessions,
        config.max_waiting,
        config.max_per_ip,
        config.wait_ttl.as_secs(),
    );
    server.serve();
    Some(0)
}

fn parse_cli_args(args: &[String]) -> Result<Option<RepeaterConfig>, String> {
    let mut cfg = RepeaterConfig::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repeater" => {}
            "-h" | "--help" => {
                print_help();
                return Ok(None);
            }
            "--listen" => {
                i += 1;
                cfg.listen_addr = args
                    .get(i)
                    .ok_or("--listen requires an address (e.g. 0.0.0.0:443)")?
                    .clone();
            }
            "--max-sessions" => {
                i += 1;
                cfg.max_sessions = parse_usize(args.get(i), "--max-sessions")?;
            }
            "--max-waiting" => {
                i += 1;
                cfg.max_waiting = parse_usize(args.get(i), "--max-waiting")?;
            }
            "--max-per-ip" => {
                i += 1;
                cfg.max_per_ip = parse_usize(args.get(i), "--max-per-ip")?;
            }
            "--rate-limit" => {
                i += 1;
                cfg.max_failed_lookups = parse_usize(args.get(i), "--rate-limit")?;
            }
            "--wait-ttl" => {
                i += 1;
                let secs = parse_usize(args.get(i), "--wait-ttl")? as u64;
                cfg.wait_ttl = Duration::from_secs(secs);
            }
            "--stats-interval" => {
                i += 1;
                let secs = parse_usize(args.get(i), "--stats-interval")? as u64;
                cfg.stats_interval = (secs > 0).then(|| Duration::from_secs(secs));
            }
            other => return Err(format!("unknown flag for --repeater: {other}")),
        }
        i += 1;
    }
    Ok(Some(cfg))
}

fn parse_usize(raw: Option<&String>, flag: &str) -> Result<usize, String> {
    raw.ok_or_else(|| format!("{flag} requires a positive integer"))?
        .parse::<usize>()
        .map_err(|_| format!("{flag} must be a positive integer"))
}

fn print_help() {
    println!(
        "Usage: lucarna --repeater [OPTIONS]\n\n\
         Runs Lucarna's blind single-port session-code repeater (LUCREP1).\n\n\
         Options:\n\
           --listen <addr:port>      Address to bind (default: 0.0.0.0:443)\n\
           --max-sessions <n>        Max simultaneous relayed sessions (default: 500)\n\
           --max-waiting <n>         Max waiting hosts in table (default: 2000)\n\
           --max-per-ip <n>          Max concurrent sockets per IP (default: 16)\n\
           --rate-limit <n>          Max failed code lookups per IP per minute (default: 20)\n\
           --wait-ttl <secs>         Seconds before an unpaired host expires (default: 900)\n\
           --stats-interval <secs>   Print aggregate counters every N seconds (0 = off)"
    );
}
