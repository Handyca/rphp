//! Fatal-error recovery and poisoning, isolated in its own test binary (own
//! process, own singleton) so it cannot poison `php_embed.rs`. Requires
//! `--features php-embed`.
//!
//! Contract: a fatal-class error fails that request with 500. The runtime then
//! needs recovery: the NEXT embed request runs a full request startup and, if
//! clean, the runtime is revived (200). After 3 CONSECUTIVE fatals the runtime
//! is poisoned for good: every later embed request is 503, never a revived PHP,
//! never a 404 or LSAPI fallback. Non-PHP routes live.
#![cfg(feature = "php-embed")]

use rphp_server::{Server, ServerConfig};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

fn exchange(addr: std::net::SocketAddr, req: &[u8]) -> Vec<u8> {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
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
fn fatal_recovers_once_then_three_consecutive_fatals_poison_fail_closed() {
    let base = PathBuf::from("/tmp/opencode").join(format!("r-php-fatal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("fatal.php"), "<?php rphp_undefined_function_for_fatal();\n").unwrap();
    std::fs::write(base.join("ok.php"), "<?php echo 'ok';\n").unwrap();

    let cfg = ServerConfig {
        php_embed: true,
        php_docroot: Some(base.clone()),
        ..ServerConfig::default()
    };
    let srv = Server::bind_with_pool(cfg, rphp_supervisor::Pool::new(0)).unwrap();
    let addr = srv.listener().unwrap().local_addr().unwrap();
    let runner = srv.clone();
    std::thread::spawn(move || runner.run());

    let get = |path: &str| exchange(addr, format!("GET {} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n", path).as_bytes());

    // 1st fatal: 500, runtime needs recovery but is not poisoned.
    let fatal = get("/fatal.php");
    assert_eq!(status(&fatal), 500, "{}", String::from_utf8_lossy(&fatal));

    // The next request revives the runtime (in-process recovery).
    let after = get("/ok.php");
    assert_eq!(status(&after), 200, "runtime must recover after one fatal: {}", String::from_utf8_lossy(&after));

    // Three consecutive fatals (recovery is attempted for each) poison it.
    for i in 1..=3 {
        assert_eq!(status(&get("/fatal.php")), 500, "fatal #{} must be 500", i);
    }
    let poisoned = get("/ok.php");
    assert_eq!(status(&poisoned), 503, "3 consecutive fatals must poison: {}", String::from_utf8_lossy(&poisoned));
    assert_eq!(status(&get("/fatal.php")), 503, "poison is sticky");
    assert_eq!(status(&get("/ok.php")), 503, "poison is sticky");

    let health = get("/healthz");
    assert_eq!(status(&health), 200, "non-PHP route must keep serving");
    srv.drain();
    let _ = std::fs::remove_dir_all(&base);
}
