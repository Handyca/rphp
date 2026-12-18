//! Embedded-PHP HTTP gate over real TCP, default build (no `php-embed` feature).
//!
//! These tests do not need PHP. They prove that every malformed, oversized,
//! traversal, or symlink-escape request is stopped with its specific 4xx before
//! reaching the executor. A request that passes the gate reaches the executor,
//! which in this build answers 503 ("not compiled"), never 404 or LSAPI.

use rphp_server::{tls::TlsConfig, RphpConfig, Server, ServerConfig};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn tmp_tree(tag: &str) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let base = PathBuf::from("/tmp/opencode").join(format!("rphp-embed-{}-{}-{}", tag, std::process::id(), nanos));
    let root = base.join("www");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("index.php"), "<?php echo 'hi';").unwrap();
    std::fs::write(root.join("ok.php"), "<?php echo 'ok';").unwrap();
    std::fs::write(root.join("sub/a.php"), "<?php echo 'a';").unwrap();
    std::fs::write(root.join(".hidden.php"), "<?php echo 'h';").unwrap();
    std::fs::write(base.join("secret.php"), "<?php echo 'SECRET';").unwrap();
    std::os::unix::fs::symlink(base.join("secret.php"), root.join("evil.php")).unwrap();
    root
}

fn start(root: &Path, tweak: impl FnOnce(&mut ServerConfig)) -> (std::net::SocketAddr, Server) {
    let mut cfg = ServerConfig {
        max_conns: 32,
        php_embed: true,
        php_docroot: Some(root.to_path_buf()),
        header_timeout: Duration::from_secs(2),
        body_timeout: Duration::from_secs(1),
        idle_timeout: Duration::from_secs(2),
        ..ServerConfig::default()
    };
    tweak(&mut cfg);
    let srv = Server::bind_with_pool(cfg, rphp_supervisor::Pool::new(0)).unwrap();
    let addr = srv.listener().unwrap().local_addr().unwrap();
    let runner = srv.clone();
    std::thread::spawn(move || runner.run());
    (addr, srv)
}

fn connect(addr: std::net::SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    s
}

/// Send raw bytes, then read until the server closes. Returns the full response.
fn exchange(addr: std::net::SocketAddr, req: &[u8]) -> Vec<u8> {
    let mut s = connect(addr);
    s.write_all(req).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    out
}

fn status(resp: &[u8]) -> u16 {
    let line_end = resp.windows(2).position(|w| w == b"\r\n").unwrap_or(resp.len());
    String::from_utf8_lossy(&resp[..line_end])
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn body_of(resp: &[u8]) -> &[u8] {
    match resp.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(i) => &resp[i + 4..],
        None => &[],
    }
}

fn get(path: &str) -> Vec<u8> {
    format!("GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", path).into_bytes()
}

#[test]
fn malformed_bodies_are_rejected_before_dispatch() {
    let root = tmp_tree("malformed");
    let (addr, srv) = start(&root, |_| {});
    let cases: Vec<(&str, Vec<u8>, u16)> = vec![
        (
            "te_chunked",
            b"POST /ok.php HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".to_vec(),
            400,
        ),
        (
            "te_identity",
            b"POST /ok.php HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: identity\r\n\r\n".to_vec(),
            400,
        ),
        (
            "cl_and_te",
            b"POST /ok.php HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\nx".to_vec(),
            400,
        ),
        (
            "dup_cl",
            b"POST /ok.php HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\nx".to_vec(),
            400,
        ),
        (
            "cl_plus_sign",
            b"POST /ok.php HTTP/1.1\r\nHost: x\r\nContent-Length: +1\r\n\r\nx".to_vec(),
            400,
        ),
        (
            "cl_non_numeric",
            b"POST /ok.php HTTP/1.1\r\nHost: x\r\nContent-Length: abc\r\n\r\n".to_vec(),
            400,
        ),
        (
            "invalid_host_space",
            b"GET /ok.php HTTP/1.1\r\nHost: a b\r\n\r\n".to_vec(),
            400,
        ),
        ("missing_host", b"GET /ok.php HTTP/1.1\r\n\r\n".to_vec(), 400),
        (
            "duplicate_host",
            b"GET /ok.php HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n".to_vec(),
            400,
        ),
        (
            "put_method",
            b"PUT /ok.php HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n".to_vec(),
            400,
        ),
        (
            "bad_version",
            b"GET /ok.php HTTP/2.0\r\nHost: x\r\n\r\n".to_vec(),
            400,
        ),
        (
            "oversize_header",
            format!("GET /ok.php HTTP/1.1\r\nHost: x\r\nX-Big: {}\r\n\r\n", "a".repeat(9000)).into_bytes(),
            431,
        ),
        (
            "expect_continue_no_body_sent",
            b"POST /ok.php HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\n".to_vec(),
            417,
        ),
    ];
    for (name, req, want) in &cases {
        let resp = exchange(addr, req);
        assert_eq!(status(&resp), *want, "{}: {}", name, String::from_utf8_lossy(&resp));
        assert!(String::from_utf8_lossy(&resp).contains("Connection: close"), "{}", name);
    }
    srv.drain();
}

#[test]
fn oversize_body_is_413_without_waiting_for_the_body() {
    let root = tmp_tree("oversize");
    let (addr, srv) = start(&root, |c| c.php_embed_max_body = 16);
    // Declares 17 bytes and sends none: must answer 413 immediately, not wait.
    let t0 = std::time::Instant::now();
    let resp = exchange(addr, b"POST /ok.php HTTP/1.1\r\nHost: x\r\nContent-Length: 17\r\n\r\n");
    assert_eq!(status(&resp), 413, "{}", String::from_utf8_lossy(&resp));
    assert!(t0.elapsed() < Duration::from_secs(2));
    srv.drain();
}

#[test]
fn incomplete_body_is_400_and_slow_body_is_408() {
    let root = tmp_tree("incomplete");
    let (addr, srv) = start(&root, |c| c.body_timeout = Duration::from_millis(200));
    // Client closes its write side after 3 of 10 declared bytes.
    let mut s = connect(addr);
    s.write_all(b"POST /ok.php HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\nabc").unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    assert_eq!(status(&out), 400, "{}", String::from_utf8_lossy(&out));

    // Client keeps the socket open but stalls: body timeout → 408.
    let mut s = connect(addr);
    s.write_all(b"POST /ok.php HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\nabc").unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    assert_eq!(status(&out), 408, "{}", String::from_utf8_lossy(&out));
    srv.drain();
}

#[test]
fn traversal_and_symlink_escape_never_resolve() {
    let root = tmp_tree("traversal");
    let (addr, srv) = start(&root, |_| {});
    let cases: Vec<(&str, u16)> = vec![
        ("/../secret.php", 400),
        ("/sub/../../secret.php", 400),
        ("/%2e%2e/secret.php", 400),
        ("/%2E%2E%2Fsecret.php", 400),
        ("/%2fsecret.php", 400),
        ("/..%5csecret.php", 400),
        ("/evil.php", 403),
        ("/.hidden.php", 403),
        ("/missing.php", 404),
        ("/index.txt", 404),
    ];
    for (path, want) in &cases {
        let resp = exchange(addr, &get(path));
        let body = String::from_utf8_lossy(body_of(&resp)).to_string();
        assert_eq!(status(&resp), *want, "{} -> {}", path, body);
        assert!(!body.contains("SECRET"), "{}", path);
    }
    srv.drain();
}

#[test]
fn valid_embed_request_reaches_executor_and_reports_503_when_not_compiled() {
    let root = tmp_tree("valid");
    let (addr, srv) = start(&root, |_| {});
    let resp = exchange(
        addr,
        b"POST /ok.php?x=1 HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
    );
    if rphp_server::PHP_EMBED_COMPILED {
        // Feature build: the real executor answers (covered by php_embed.rs).
        assert_ne!(status(&resp), 0);
    } else {
        assert_eq!(status(&resp), 503, "{}", String::from_utf8_lossy(&resp));
        assert!(!String::from_utf8_lossy(&resp).contains("not found"));
    }
    srv.drain();
}

#[test]
fn unusable_docroot_is_503_not_404_or_lsapi() {
    let missing = PathBuf::from("/tmp/opencode/rphp-embed-does-not-exist-xyz");
    let _ = std::fs::remove_dir_all(&missing);
    let (addr, srv) = start(&missing, |_| {});
    let resp = exchange(addr, &get("/ok.php"));
    assert_eq!(status(&resp), 503, "{}", String::from_utf8_lossy(&resp));
    srv.drain();
}

#[test]
fn embed_disabled_leaves_php_targets_on_the_legacy_route() {
    let root = tmp_tree("disabled");
    let (addr, srv) = start(&root, |c| c.php_embed = false);
    // With embed off and no LSAPI configured, .php is a plain route miss (404),
    // and a POST body still hits the legacy 400 rule.
    let resp = exchange(addr, &get("/ok.php"));
    assert_eq!(status(&resp), 404);
    let resp = exchange(addr, b"POST /ok.php HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhello");
    assert_eq!(status(&resp), 400);
    srv.drain();
}

#[test]
fn embed_config_from_env() {
    // Only this test in this binary touches these variables.
    unsafe {
        std::env::set_var("RPHP_EMBED", "1");
        std::env::set_var("RPHP_EMBED_MAX_BODY", "2048");
        std::env::set_var("RPHP_EMBED_QUEUE", "4");
    }
    let cfg = RphpConfig::from_env();
    assert!(cfg.server.php_embed);
    assert_eq!(cfg.server.php_embed_max_body, 2048);
    assert_eq!(cfg.server.php_embed_queue, 4);
    unsafe {
        std::env::remove_var("RPHP_EMBED");
        std::env::remove_var("RPHP_EMBED_MAX_BODY");
        std::env::remove_var("RPHP_EMBED_QUEUE");
    }
    let defaults = ServerConfig::default();
    assert!(!defaults.php_embed);
    assert_eq!(defaults.php_embed_max_body, 1024 * 1024);
    assert_eq!(defaults.php_embed_queue, 16);
}

fn self_signed(dir: &Path) -> Option<TlsConfig> {
    let cert = dir.join("t.crt");
    let key = dir.join("t.key");
    let st = std::process::Command::new("openssl")
        .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout"])
        .arg(&key)
        .args(["-out"])
        .arg(&cert)
        .args(["-days", "1", "-subj", "/CN=127.0.0.1"])
        .output()
        .ok()?;
    if !st.status.success() { return None; }
    Some(TlsConfig { cert_pem: cert, key_pem: key })
}

#[test]
fn tls_connections_share_one_server_and_keep_the_same_gate() {
    let dir = PathBuf::from("/tmp/opencode").join(format!("rphp-embed-tls-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let Some(tls) = self_signed(&dir) else {
        eprintln!("SKIP: openssl CLI unavailable");
        return;
    };
    let acceptor = std::sync::Arc::new(rphp_server::tls::make_acceptor(&tls).unwrap());
    let root = tmp_tree("tls");
    let cfg = ServerConfig {
        php_embed: true,
        php_docroot: Some(root.clone()),
        ..ServerConfig::default()
    };
    // One shared Server for all TLS connections, as serve_tls does.
    let srv = Server::new(cfg);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv2 = srv.clone();
    let acc = acceptor.clone();
    std::thread::spawn(move || {
        loop {
            let Ok((tcp, _)) = listener.accept() else { break };
            let s = srv2.clone();
            let a = acc.clone();
            std::thread::spawn(move || {
                if let Ok(ssl) = a.accept(tcp) {
                    s.handle_tls_connection(ssl);
                }
            });
        }
    });
    let tls_req = |req: &[u8]| -> Vec<u8> {
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut conn = openssl::ssl::SslConnector::builder(openssl::ssl::SslMethod::tls()).unwrap();
        conn.set_verify(openssl::ssl::SslVerifyMode::NONE);
        let mut ssl = conn.build().connect("127.0.0.1", stream).unwrap();
        ssl.write_all(req).unwrap();
        let mut out = Vec::new();
        let _ = ssl.read_to_end(&mut out);
        out
    };
    let r = tls_req(b"GET /../secret.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert_eq!(status(&r), 400);
    let r = tls_req(b"POST /ok.php HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
    assert_eq!(status(&r), 400);
    let r = tls_req(b"GET /ok.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    if !rphp_server::PHP_EMBED_COMPILED {
        assert_eq!(status(&r), 503);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn metrics_still_count_embed_responses() {
    let root = tmp_tree("metrics");
    let (addr, srv) = start(&root, |_| {});
    let before = rphp_server::metrics().requests_total.load(std::sync::atomic::Ordering::SeqCst);
    let _ = exchange(addr, &get("/missing.php"));
    let after = rphp_server::metrics().requests_total.load(std::sync::atomic::Ordering::SeqCst);
    assert!(after > before);
    srv.drain();
}
