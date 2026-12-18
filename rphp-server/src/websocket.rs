//! WebSocket upgrade handling (RFC 6455) for the rphp front server.
//!
//! Policy (fail-closed, std-only transport, `openssl` only for SHA-1):
//! - An `Upgrade: websocket` request is detected on the raw head before any
//!   PHP or static dispatch. PHP is request/response and never sees a
//!   WebSocket connection.
//! - With `ws_backend` configured, the server completes the HTTP/1.1 101
//!   Switching Protocols handshake (`Sec-WebSocket-Accept` is base64 of
//!   SHA-1(key + RFC 6455 GUID)) and then tunnels bytes bidirectionally
//!   between client and backend until either side closes.
//! - Without a backend the upgrade is refused with 501 Not Implemented;
//!   malformed handshakes are refused with 400 (or 426 on a bad
//!   `Sec-WebSocket-Version`). No tunnel is ever opened to PHP.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use crate::ConnIo;

/// RFC 6455 magic GUID appended to the client key before hashing.
const WEBSOCKET_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Poll interval for the single-threaded tunnel loop: both legs use short
/// read timeouts and the loop multiplexes them (std-only, no async runtime).
const TUNNEL_POLL: Duration = Duration::from_millis(50);

/// True when the request head carries a WebSocket upgrade: an `Upgrade`
/// header whose value contains the `websocket` token and a `Connection`
/// header containing the `upgrade` token (both case-insensitive, per RFC
/// 7230 token matching). Detection is deliberately lenient (raw byte scan of
/// the head); strict handshake validation happens in [`handle_upgrade`].
pub fn is_websocket_upgrade(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    let mut upgrade_websocket = false;
    let mut connection_upgrade = false;
    for line in text.split("\r\n").skip(1) {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else { continue };
        let name = name.trim();
        if name.eq_ignore_ascii_case("upgrade") {
            if header_tokens(value).any(|t| t.eq_ignore_ascii_case("websocket")) {
                upgrade_websocket = true;
            }
        } else if name.eq_ignore_ascii_case("connection") {
            if header_tokens(value).any(|t| t.eq_ignore_ascii_case("upgrade")) {
                connection_upgrade = true;
            }
        }
    }
    upgrade_websocket && connection_upgrade
}

/// Compute the RFC 6455 `Sec-WebSocket-Accept` value for a client key:
/// base64(SHA-1(client_key + GUID)). SHA-1 comes from the existing
/// `openssl` dependency; base64 is implemented locally (std only).
pub fn compute_accept_key(client_key: &str) -> String {
    let mut input = String::with_capacity(client_key.len() + WEBSOCKET_GUID.len());
    input.push_str(client_key.trim());
    input.push_str(WEBSOCKET_GUID);
    let digest = openssl::sha::sha1(input.as_bytes());
    base64_encode(&digest)
}

/// Validate the RFC 6455 opening handshake on a raw request head.
/// Returns the client key on success, or the rejection status code.
pub(crate) fn validate_handshake(head: &[u8]) -> Result<String, u16> {
    let text = String::from_utf8_lossy(head);
    let request_line = text.split("\r\n").next().unwrap_or("");
    let mut tokens = request_line.split_whitespace();
    let method = tokens.next().unwrap_or("");
    let _target = tokens.next().unwrap_or("");
    let version = tokens.next().unwrap_or("");

    // RFC 6455 §4.2.1: the handshake must be a GET with at least HTTP/1.1.
    if method != "GET" {
        return Err(400);
    }
    let http11 = version.starts_with("HTTP/1.")
        && version.as_bytes().get(7).is_some_and(|b| *b >= b'1');
    if !http11 {
        return Err(400);
    }
    if header_lookup(&text, "host").is_none() {
        return Err(400);
    }
    let key = match header_lookup(&text, "sec-websocket-key") {
        Some(k) if !k.is_empty() => k.to_string(),
        _ => return Err(400),
    };
    match header_lookup(&text, "sec-websocket-version") {
        Some(v) if v == "13" => {}
        _ => return Err(426),
    }
    Ok(key)
}

/// Detect and perform a WebSocket upgrade on `stream`.
///
/// * `head`   — the full request head (through the terminating `\r\n\r\n`).
/// * `remote` — peer address for logging.
/// * `backend`— optional `host:port` tunnel target. `None` rejects 501.
/// * `pending`— bytes already buffered past the head; they belong to the
///   WebSocket stream and are forwarded to the backend first.
///
/// On success (101 + tunnel until either side closes) returns the number of
/// buffered bytes consumed (`head` + `pending`) so the caller may continue
/// the connection loop. On any rejection the response is written and `None`
/// is returned (caller closes).
pub(crate) fn handle_upgrade<S: ConnIo>(
    stream: &mut S,
    head: &[u8],
    remote: &str,
    backend: Option<&str>,
    pending: &[u8],
) -> Option<usize> {
    let key = match validate_handshake(head) {
        Ok(k) => k,
        Err(426) => {
            reject(stream, 426, &[("Sec-WebSocket-Version", "13")]);
            return None;
        }
        Err(code) => {
            reject(stream, code, &[]);
            return None;
        }
    };

    // No backend configured: never tunnel, never dispatch to PHP (it is
    // request/response). Refuse with 501 before touching the socket further.
    let Some(addr) = backend else {
        reject(stream, 501, &[]);
        return None;
    };

    // Connect before the 101 so a dead backend yields 502, not a socket that
    // switches protocols and immediately dies.
    let mut upstream = match TcpStream::connect(addr) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                r#"{{"ws":"backend_connect_failed","remote":"{}","backend":"{}","err":"{}"}}"#,
                remote,
                addr,
                e
            );
            reject(stream, 502, &[]);
            return None;
        }
    };

    let accept = compute_accept_key(&key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        accept
    );
    if stream.write_all(resp.as_bytes()).and_then(|()| stream.flush()).is_err() {
        return None;
    }
    eprintln!(r#"{{"ws":"tunnel_open","remote":"{}","backend":"{}"}}"#, remote, addr);

    tunnel(stream, &mut upstream, pending);
    Some(head.len() + pending.len())
}

/// Bidirectional byte tunnel between client and backend, std-only: both legs
/// are polled with a short read timeout instead of one reader thread (the
/// client transport is generic and not guaranteed `Send`). Ends when either
/// side closes or errors.
fn tunnel<S: ConnIo>(client: &mut S, upstream: &mut TcpStream, pending: &[u8]) {
    // Buffered bytes past the upgrade head belong to the WebSocket stream
    // (uncommon: RFC 6455 clients wait for the 101 before framing).
    if !pending.is_empty()
        && upstream.write_all(pending).and_then(|()| upstream.flush()).is_err()
    {
        return;
    }
    let _ = client.set_io_read_timeout(Some(TUNNEL_POLL));
    let _ = upstream.set_read_timeout(Some(TUNNEL_POLL));
    let mut buf = [0u8; 4096];
    loop {
        // client -> backend
        match client.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if upstream.write_all(&buf[..n]).and_then(|()| upstream.flush()).is_err() {
                    break;
                }
            }
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
        // backend -> client
        match upstream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if client.write_all(&buf[..n]).and_then(|()| client.flush()).is_err() {
                    break;
                }
            }
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
    }
}

/// Write a close-after error response for a rejected upgrade.
fn reject<S: Write>(stream: &mut S, code: u16, extra: &[(&str, &str)]) {
    let body = crate::status_text(code);
    let mut out = format!("HTTP/1.1 {} {}\r\n", code, crate::reason_phrase(code));
    out.push_str(&format!("Content-Length: {}\r\n", body.len()));
    out.push_str("Connection: close\r\n");
    for (k, v) in extra {
        out.push_str(k);
        out.push_str(": ");
        out.push_str(v);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    out.push_str(body);
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.flush();
}

/// Comma-separated header value tokens, trimmed and non-empty.
fn header_tokens(value: &str) -> impl Iterator<Item = &str> {
    value.split(',').map(|t| t.trim()).filter(|t| !t.is_empty())
}

/// First value of header `want` (case-insensitive) in the raw head text.
fn header_lookup<'a>(text: &'a str, want: &str) -> Option<&'a str> {
    for line in text.split("\r\n").skip(1) {
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case(want) {
            return Some(value.trim());
        }
    }
    None
}

/// Minimal base64 (RFC 4648, with padding). std only.
fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};

    fn loopback_pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = l.accept().unwrap();
        (server, client)
    }

    const RFC_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
    const RFC_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

    fn upgrade_head() -> Vec<u8> {
        format!(
            "GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
            RFC_KEY
        )
        .into_bytes()
    }

    #[test]
    fn accept_key_rfc6455_vector() {
        assert_eq!(compute_accept_key(RFC_KEY), RFC_ACCEPT);
        // Trimming a padded header value must not change the digest.
        assert_eq!(compute_accept_key("  dGhlIHNhbXBsZSBub25jZQ==  "), RFC_ACCEPT);
    }

    #[test]
    fn base64_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn upgrade_detection() {
        assert!(is_websocket_upgrade(&upgrade_head()));
        // Case-insensitive names and values.
        assert!(is_websocket_upgrade(
            b"GET / HTTP/1.1\r\nHOST: x\r\nUPGRADE: WebSocket\r\nCONNECTION: UPGRADE\r\n\r\n"
        ));
        // Multi-token Connection header.
        assert!(is_websocket_upgrade(
            b"GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: keep-alive, Upgrade\r\n\r\n"
        ));
        // Not an upgrade: missing Connection: upgrade.
        assert!(!is_websocket_upgrade(
            b"GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: keep-alive\r\n\r\n"
        ));
        // Not websocket: other upgrade token.
        assert!(!is_websocket_upgrade(
            b"GET / HTTP/1.1\r\nHost: x\r\nUpgrade: h2c\r\nConnection: Upgrade\r\n\r\n"
        ));
        // No Upgrade header at all.
        assert!(!is_websocket_upgrade(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"));
        assert!(!is_websocket_upgrade(b""));
    }

    #[test]
    fn handshake_rejects_without_key_or_version() {
        let text = "GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
        assert_eq!(validate_handshake(text.as_bytes()), Err(400));
        let text = format!(
            "GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 8\r\n\r\n",
            RFC_KEY
        );
        assert_eq!(validate_handshake(text.as_bytes()), Err(426));
        let text = format!(
            "POST /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
            RFC_KEY
        );
        assert_eq!(validate_handshake(text.as_bytes()), Err(400));
        let text = format!(
            "GET /ws HTTP/1.0\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
            RFC_KEY
        );
        assert_eq!(validate_handshake(text.as_bytes()), Err(400));
    }

    #[test]
    fn upgrade_without_backend_yields_501() {
        let (mut server, mut client) = loopback_pair();
        let head = upgrade_head();
        let res = handle_upgrade(&mut server, &head, "127.0.0.1", None, &[]);
        assert!(res.is_none());
        drop(server);
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 501"), "got: {}", text);
        assert!(text.contains("Connection: close"));
    }

    #[test]
    fn upgrade_wrong_version_yields_426_with_version_header() {
        let (mut server, mut client) = loopback_pair();
        let head = format!(
            "GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 8\r\n\r\n",
            RFC_KEY
        )
        .into_bytes();
        let res = handle_upgrade(&mut server, &head, "127.0.0.1", None, &[]);
        assert!(res.is_none());
        drop(server);
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 426"), "got: {}", text);
        assert!(text.contains("Sec-WebSocket-Version: 13"), "got: {}", text);
    }

    /// Echo server used as the tunnel backend.
    fn echo_backend() -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            if let Ok((mut s, _)) = l.accept() {
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 4096];
                loop {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if s.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });
        (addr, h)
    }

    #[test]
    fn upgrade_performs_101_and_tunnels() {
        let (backend_addr, backend) = echo_backend();
        let (mut server, mut client) = loopback_pair();
        let head = upgrade_head();
        let head_len = head.len();
        let remote = "127.0.0.1".to_string();
        let backend_addr = backend_addr.to_string();
        let srv = std::thread::spawn(move || {
            let res = handle_upgrade(&mut server, &head, &remote, Some(&backend_addr), &[]);
            assert_eq!(res, Some(head_len));
        });

        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // Read the 101 head byte-wise (robust against segmentation).
        let mut resp = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = client.read(&mut byte).unwrap();
            assert!(n > 0, "EOF before 101");
            resp.push(byte[0]);
            if resp.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&resp).to_string();
        assert!(text.starts_with("HTTP/1.1 101"), "got: {}", text);
        assert!(
            text.contains(&format!("Sec-WebSocket-Accept: {}", RFC_ACCEPT)),
            "got: {}",
            text
        );

        // Tunnel is live: echo round-trip through the backend.
        client.write_all(b"ping").unwrap();
        client.flush().unwrap();
        let mut echo = [0u8; 4];
        client.read_exact(&mut echo).unwrap();
        assert_eq!(&echo, b"ping");

        // Closing the client ends the tunnel; the server thread finishes.
        drop(client);
        srv.join().unwrap();
        backend.join().unwrap();
    }

    /// Full wiring check: `Server.handle_stream` must detect the upgrade
    /// before PHP/static dispatch and tunnel to the configured backend.
    #[test]
    fn server_routes_upgrade_to_ws_backend() {
        use crate::{Server, ServerConfig};
        let (backend_addr, backend) = echo_backend();
        let cfg = ServerConfig {
            ws_backend: Some(backend_addr.to_string()),
            ..ServerConfig::default()
        };
        let srv = Server::bind(cfg).unwrap();
        let addr = srv.listener().unwrap().local_addr().unwrap();
        let runner = srv.clone();
        let accept = std::thread::spawn(move || {
            runner.accept_one(runner.listener().unwrap()).unwrap();
        });

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(&upgrade_head()).unwrap();
        client.flush().unwrap();

        let mut resp = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = client.read(&mut byte).unwrap();
            assert!(n > 0, "EOF before 101");
            resp.push(byte[0]);
            if resp.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&resp).to_string();
        assert!(text.starts_with("HTTP/1.1 101"), "got: {}", text);
        assert!(
            text.contains(&format!("Sec-WebSocket-Accept: {}", RFC_ACCEPT)),
            "got: {}",
            text
        );

        // Tunneled both ways through the configured backend.
        client.write_all(b"pong").unwrap();
        client.flush().unwrap();
        let mut echo = [0u8; 4];
        client.read_exact(&mut echo).unwrap();
        assert_eq!(&echo, b"pong");

        drop(client);
        accept.join().unwrap();
        backend.join().unwrap();
    }
}
