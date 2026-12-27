//! Wire protocol for Lucarna's single-port repeater (`LUCREP1`).
//!
//! Both peers connect outbound to the same TCP port (443 by default):
//! - Host sends:   `LUCREP1 H <9-digit-code> <token>\n` -> receives `OK\n`, then waits for `PAIRED\n`.
//!   While it waits the repeater sends `WAIT\n` every few seconds: that keeps NAT entries alive and lets
//!   either side notice a dead connection. The token (32 hex digits, random per share) lets the same host
//!   take its code back after its network dropped, and nobody else.
//! - Viewer sends: `LUCREP1 V <9-digit-code>\n` -> receives `PAIRED\n` if the host is waiting.
//! - On any rejection, the repeater replies `ERR <reason>\n` and closes the socket.
//!
//! Once `PAIRED\n` is delivered to both sides, the repeater stops parsing and copies raw bytes
//! blindly; the E2EE SPAKE2 + ChaCha20-Poly1305 session runs end-to-end inside that pipe.

use std::io::{self, Read, Write};

use crate::shared::crypto::SESSION_CODE_DIGITS;
use crate::shared::wire::invalid;

const PROTOCOL_PREFIX: &str = "LUCREP1 ";
const MAX_LINE_BYTES: usize = 64;
const TOKEN_DIGITS: usize = 32;

/// Which side of a session is connecting to the repeater.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRole {
    Host,
    Viewer,
}

/// Validated first line sent by a connecting peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHandshake {
    pub role: PeerRole,
    pub session_code: String,
    /// Proof that a host re-registering a code is the one that holds it. Empty for viewers.
    pub token: String,
}

/// Validates that `code` is strictly a 9-digit numeric session code (never `host:port`).
pub fn validate_nine_digit_code(code: &str) -> io::Result<()> {
    if code.len() == SESSION_CODE_DIGITS && code.bytes().all(|b| b.is_ascii_digit()) {
        Ok(())
    } else {
        Err(invalid(
            "repeater accepts only 9-digit numeric session codes",
        ))
    }
}

fn validate_token(token: &str) -> io::Result<()> {
    if token.len() == TOKEN_DIGITS && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(invalid("malformed repeater host token"))
    }
}

/// Writes the host registration line (`LUCREP1 H <code> <token>\n`).
pub fn write_host_registration(
    stream: &mut impl Write,
    session_code: &str,
    token: &str,
) -> io::Result<()> {
    validate_nine_digit_code(session_code)?;
    validate_token(token)?;
    writeln!(stream, "{PROTOCOL_PREFIX}H {session_code} {token}")?;
    stream.flush()
}

/// Writes the viewer join line (`LUCREP1 V <code>\n`).
pub fn write_viewer_join(stream: &mut impl Write, session_code: &str) -> io::Result<()> {
    validate_nine_digit_code(session_code)?;
    writeln!(stream, "{PROTOCOL_PREFIX}V {session_code}")?;
    stream.flush()
}

/// Reads and validates a peer's opening `LUCREP1` handshake line (bounded to `MAX_LINE_BYTES`).
pub fn read_session_handshake(stream: &mut impl Read) -> io::Result<SessionHandshake> {
    let line = read_bounded_line(stream)?;
    let rest = line
        .strip_prefix(PROTOCOL_PREFIX)
        .ok_or_else(|| invalid("not a Lucarna repeater handshake"))?;
    let (role, rest) = rest
        .split_once(' ')
        .ok_or_else(|| invalid("malformed repeater handshake"))?;
    let (role, code, token) = match role {
        "H" => {
            let (code, token) = rest
                .split_once(' ')
                .ok_or_else(|| invalid("malformed repeater handshake"))?;
            validate_token(token)?;
            (PeerRole::Host, code, token)
        }
        "V" => (PeerRole::Viewer, rest, ""),
        _ => return Err(invalid("unknown repeater peer role")),
    };
    validate_nine_digit_code(code)?;
    Ok(SessionHandshake {
        role,
        session_code: code.to_string(),
        token: token.to_string(),
    })
}

/// Writes `OK\n` to confirm a host's session code is registered and waiting.
pub fn write_registered_ok(stream: &mut impl Write) -> io::Result<()> {
    stream.write_all(b"OK\n")?;
    stream.flush()
}

/// Writes `WAIT\n`, the keepalive for a host that waits for a viewer.
pub fn write_wait(stream: &mut impl Write) -> io::Result<()> {
    stream.write_all(b"WAIT\n")?;
    stream.flush()
}

/// Writes `PAIRED\n` right before the repeater begins relaying encrypted bytes.
pub fn write_paired(stream: &mut impl Write) -> io::Result<()> {
    stream.write_all(b"PAIRED\n")?;
    stream.flush()
}

/// Writes `ERR <reason>\n` before closing a rejected connection.
pub fn write_rejection(stream: &mut impl Write, reason: &str) -> io::Result<()> {
    writeln!(stream, "ERR {reason}")?;
    stream.flush()
}

/// Blocks until the repeater says `PAIRED`, skipping the `WAIT` keepalives.
pub fn wait_for_paired(stream: &mut impl Read) -> io::Result<()> {
    loop {
        let line = read_bounded_line(stream)?;
        if line != "WAIT" {
            return check_status(&line, "PAIRED");
        }
    }
}

/// Reads a single status line from the repeater and checks it matches `expected` (`"OK"` or `"PAIRED"`).
pub fn expect_status(stream: &mut impl Read, expected: &str) -> io::Result<()> {
    check_status(&read_bounded_line(stream)?, expected)
}

fn check_status(line: &str, expected: &str) -> io::Result<()> {
    if line == expected {
        return Ok(());
    }
    if let Some(reason) = line.strip_prefix("ERR ") {
        return Err(repeater_error_from_reason(reason));
    }
    Err(invalid(format!("unexpected repeater reply: {line}")))
}

fn repeater_error_from_reason(reason: &str) -> io::Error {
    match reason {
        "not_found" => io::Error::new(
            io::ErrorKind::NotFound,
            "No device is sharing under that session code",
        ),
        "code_in_use" => io::Error::new(
            io::ErrorKind::AddrInUse,
            "That session code is already active on the repeater",
        ),
        "rate_limited" => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Too many failed attempts; wait a moment and try again",
        ),
        "server_busy" => io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "The repeater is busy; try again shortly",
        ),
        "invalid_code" => invalid("Session code must be 9 digits"),
        other => invalid(format!("Repeater rejected connection ({other})")),
    }
}

/// Reads one `\n`-terminated ASCII line byte-by-byte so we never over-read into the E2EE stream
/// that follows `PAIRED\n`.
fn read_bounded_line(stream: &mut impl Read) -> io::Result<String> {
    let mut buf = Vec::with_capacity(32);
    let mut byte = [0u8; 1];
    loop {
        if buf.len() >= MAX_LINE_BYTES {
            return Err(invalid("repeater header too long"));
        }
        stream.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            break;
        }
        if byte[0] != b'\r' {
            buf.push(byte[0]);
        }
    }
    String::from_utf8(buf).map_err(|_| invalid("repeater header is not valid UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn host_and_viewer_handshakes_round_trip() {
        let mut wire = Vec::new();
        let token = "0123456789abcdef0123456789abcdef";
        write_host_registration(&mut wire, "123456789", token).unwrap();
        let parsed = read_session_handshake(&mut Cursor::new(&wire)).unwrap();
        assert_eq!(parsed.role, PeerRole::Host);
        assert_eq!(parsed.session_code, "123456789");
        assert_eq!(parsed.token, token);
        for bad in ["", " short", " 0123456789abcdef0123456789abcdeZ"] {
            let line = format!("LUCREP1 H 123456789{bad}\n");
            assert!(read_session_handshake(&mut Cursor::new(line.as_bytes())).is_err());
        }

        wire.clear();
        write_viewer_join(&mut wire, "987654321").unwrap();
        let parsed = read_session_handshake(&mut Cursor::new(&wire)).unwrap();
        assert_eq!(parsed.role, PeerRole::Viewer);
        assert_eq!(parsed.session_code, "987654321");
    }

    #[test]
    fn rejects_host_port_and_non_nine_digit_codes() {
        for bad in [
            "127.0.0.1:5900",
            "example.com:22",
            "123456",
            "1234567890",
            "12345a789",
            "",
        ] {
            assert!(
                validate_nine_digit_code(bad).is_err(),
                "should reject {bad:?}"
            );
            let line = format!("LUCREP1 V {bad}\n");
            assert!(
                read_session_handshake(&mut Cursor::new(line.as_bytes())).is_err(),
                "wire handshake should reject {bad:?}"
            );
        }
    }

    #[test]
    fn does_not_consume_bytes_after_paired_newline() {
        let mut cursor = Cursor::new(b"WAIT\nWAIT\nPAIRED\nLUCE2E02payload");
        wait_for_paired(&mut cursor).unwrap();
        let mut rest = Vec::new();
        cursor.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"LUCE2E02payload");
    }
}
