//! Concurrency limits of the blocking (sync) front server.
//!
//! The sync front hands every accepted connection to a fixed pool of worker
//! threads, and a connection **keeps its thread** while it waits for the next
//! request on a keep-alive connection. So the number of worker threads is the
//! number of connections that can be served at the same time; if it is lower
//! than the connection cap, idle keep-alive connections starve new ones.
//!
//! Regression: with 8 worker threads and 8 idle keep-alive connections, a
//! ninth connection waited for the idle read timeout (5 s by default) before
//! it was served at all. The thread count must therefore be able to cover
//! every accepted connection.

use rphp_server::{Server, ServerConfig};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// Open a connection and leave it idle (no request written), so the server
/// parks a worker thread on it waiting for a head.
fn idle_connection(addr: std::net::SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    s
}

/// Send one request and read the response head. Returns the elapsed time.
fn timed_request(addr: std::net::SocketAddr) -> Duration {
    let t0 = Instant::now();
    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        match s.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    assert!(
        buf.starts_with(b"HTTP/1.1 200"),
        "expected 200, got {:?}",
        String::from_utf8_lossy(&buf[..buf.len().min(80)])
    );
    t0.elapsed()
}

/// Idle keep-alive connections must not starve a new connection.
#[test]
fn idle_keepalive_connections_do_not_starve_new_ones() {
    // The connection cap is deliberately above the historic hard-coded
    // thread count (8), so the test fails if the thread count is not derived
    // from the connection cap.
    let cfg = ServerConfig {
        max_conns: 16,
        ..ServerConfig::default()
    };
    let srv = Server::bind(cfg).unwrap();
    let addr = srv.listener().unwrap().local_addr().unwrap();
    let srv2 = srv.clone();
    std::thread::spawn(move || srv2.run());

    // Let the server settle so a plain request is fast.
    assert!(timed_request(addr) < Duration::from_secs(2));

    // Occupy every connection slot with an idle keep-alive connection.
    let idles: Vec<TcpStream> = (0..8).map(|_| idle_connection(addr)).collect();
    // Give the accept loop time to hand them to the worker pool.
    std::thread::sleep(Duration::from_millis(300));

    // A new connection must still be served promptly. Before the fix this
    // waited for the idle read timeout (5 s) because every worker thread was
    // blocked on an idle keep-alive connection.
    let elapsed = timed_request(addr);
    assert!(
        elapsed < Duration::from_secs(2),
        "a new connection waited {elapsed:?} behind idle keep-alive connections"
    );

    drop(idles);
}

/// The worker-thread count is configurable and is honoured.
#[test]
fn worker_thread_count_is_configurable() {
    let cfg = ServerConfig {
        max_conns: 32,
        threads: 4,
        ..ServerConfig::default()
    };
    let srv = Server::bind(cfg).unwrap();
    assert_eq!(
        srv.config.resolved_threads(),
        4,
        "the configured thread count is kept"
    );

    // With fewer threads than connections, idle connections are expected to
    // serialise — that is the configured behaviour, not a bug.
    let addr = srv.listener().unwrap().local_addr().unwrap();
    let srv2 = srv.clone();
    std::thread::spawn(move || srv2.run());
    assert!(timed_request(addr) < Duration::from_secs(2));
}

/// The default thread count covers the connection cap, so idle connections
/// cannot starve new ones at the default settings.
#[test]
fn default_thread_count_covers_the_connection_cap() {
    let cfg = ServerConfig::default();
    let srv = Server::bind(cfg).unwrap();
    let threads = srv.config.resolved_threads();
    let max_conns = srv.config.max_conns;
    assert!(
        threads >= max_conns,
        "the default thread count ({threads}) must cover the connection cap \
         ({max_conns}); otherwise idle keep-alive connections starve new ones"
    );
}
