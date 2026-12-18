//! Script timeout (max_execution_time) over real TCP, isolated in its own test
//! binary (own process, own singleton). Requires `--features php-embed`.
//!
//! Contract: a script that exceeds the configured CPU budget fails with 504
//! Gateway Timeout, the runtime is NOT poisoned (the next request is served),
//! and non-PHP routes keep working.
#![cfg(feature = "php-embed")]

use rphp_server::{Server, ServerConfig};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

fn exchange(addr: std::net::SocketAddr, req: &[u8]) -> Vec<u8> {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(req).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    out
}

fn status(resp: &[u8]) -> u16 {
    let end = resp.windows(2).position(|w| w == b"\r\n").unwrap_or(resp.len());
    String::from_utf8_lossy(&resp[..end])
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

#[test]
fn script_timeout_is_504_and_leaves_runtime_usable() {
    let base = PathBuf::from("/tmp/opencode").join(format!("r-php-timeout-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("spin.php"), "<?php while (true) { }\n").unwrap();
    std::fs::write(base.join("ok.php"), "<?php echo 'ok';\n").unwrap();
    std::fs::write(
        base.join("lockcheck.php"),
        "<?php var_export(ini_set('max_execution_time', '0')); echo '|' . ini_get('max_execution_time');\n",
    )
    .unwrap();

    let cfg = ServerConfig {
        php_embed: true,
        php_docroot: Some(base.clone()),
        php_embed_timeout: 1,
        ..ServerConfig::default()
    };
    let srv = Server::bind_with_pool(cfg, rphp_supervisor::Pool::new(0)).unwrap();
    let addr = srv.listener().unwrap().local_addr().unwrap();
    let runner = srv.clone();
    std::thread::spawn(move || runner.run());

    let get = |path: &str| exchange(addr, format!("GET {} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n", path).as_bytes());

    // The timer is locked ZEND_INI_SYSTEM: scripts cannot raise or disable it.
    let lock = get("/lockcheck.php");
    assert_eq!(status(&lock), 200, "{}", String::from_utf8_lossy(&lock));
    assert!(String::from_utf8_lossy(&lock).contains("false|1"), "{}", String::from_utf8_lossy(&lock));

    // The busy loop exceeds the 1s budget: 504, not a hang and not a 500.
    let t0 = std::time::Instant::now();
    let timed_out = get("/spin.php");
    assert_eq!(status(&timed_out), 504, "{}", String::from_utf8_lossy(&timed_out));
    assert!(t0.elapsed() >= Duration::from_millis(500), "script must actually run before the timeout fires");

    // A timeout is a per-request failure: the runtime keeps serving.
    let ok = get("/ok.php");
    assert_eq!(status(&ok), 200, "runtime must serve after a timeout: {}", String::from_utf8_lossy(&ok));
    assert_eq!(String::from_utf8_lossy(&ok).contains("ok"), true);

    let health = get("/healthz");
    assert_eq!(status(&health), 200, "non-PHP route must keep serving");
    srv.drain();
    let _ = std::fs::remove_dir_all(&base);
}
