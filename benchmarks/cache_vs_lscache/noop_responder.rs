//! Minimal no-op HTTP/1.1 responder: the reference for the benchmark's
//! client-ceiling control.
//!
//! It answers every request with a fixed 533-byte body and does no work at
//! all (no file I/O, no PHP, no caching). Whatever rate the client sustains
//! against this server is the client's ceiling: a real server cannot be
//! measured faster than the client can ask.
//!
//! Built standalone (no cargo project, no dependencies):
//!   rustc -O -o noop_responder noop_responder.rs
//!
//! Listens on 127.0.0.1:18999 by default (override with argv[1]).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

const BODY_LEN: usize = 533;

fn handle(mut stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut chunk = [0u8; 4096];
    let mut body = vec![b'x'; BODY_LEN];
    let mut head = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
        BODY_LEN
    )
    .into_bytes();
    head.extend_from_slice(&body);

    loop {
        // Read until the end of the request head.
        let head_end = loop {
            if let Some(i) = find_head_end(&buf) {
                break i;
            }
            match stream.read(&mut chunk) {
                Ok(0) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => return,
            }
        };
        // Drain the body if the request declared one.
        let consumed = head_end;
        let cl = content_length(&buf[..head_end]);
        let mut have = buf.len() - consumed;
        let mut need = cl.saturating_sub(have);
        while need > 0 {
            match stream.read(&mut chunk) {
                Ok(0) => return,
                Ok(n) => {
                    have += n;
                    need = need.saturating_sub(n);
                }
                Err(_) => return,
            }
        }
        buf.drain(..consumed + have.min(cl));
        if stream.write_all(&head).is_err() {
            return;
        }
        let _ = stream.flush();
        body.clear();
    }
}

/// Index just past the `\r\n\r\n` terminator, if present.
fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// Declared Content-Length of a request head (0 when absent).
fn content_length(head: &[u8]) -> usize {
    let text = String::from_utf8_lossy(head).to_ascii_lowercase();
    for line in text.split("\r\n") {
        if let Some(rest) = line.strip_prefix("content-length:") {
            return rest.trim().parse().unwrap_or(0);
        }
    }
    0
}

fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|p| p.parse().ok())
        .unwrap_or(18999);
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("noop_responder: bind 127.0.0.1:{port}: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("noop_responder: listening on 127.0.0.1:{port}");
    for stream in listener.incoming() {
        if let Ok(s) = stream {
            std::thread::spawn(move || handle(s));
        }
    }
}
