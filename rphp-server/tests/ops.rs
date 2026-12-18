use rphp_server::{Metrics, RphpConfig, Server, ServerConfig};
use std::io::{Read, Write};
use std::net::TcpStream;

#[test]
fn env_override() {
    unsafe { std::env::set_var("RPHP_BIND", "127.0.0.1:9999"); }
    unsafe { std::env::set_var("RPHP_MAX_CONNS", "7"); }
    unsafe { std::env::set_var("RPHP_TIMEOUT_MS", "1234"); }
    unsafe { std::env::set_var("RPHP_ALLOW_PUBLIC", "true"); }
    unsafe { std::env::set_var("RPHP_SHADOW_RATIO", "0.5"); }
    let cfg = RphpConfig::from_env();
    assert_eq!(cfg.bind, "127.0.0.1:9999");
    assert_eq!(cfg.max_conns, 7);
    assert_eq!(cfg.timeout_ms, 1234);
    assert!(cfg.allow_public);
    assert_eq!(cfg.shadow_ratio, 0.5);
    assert_eq!(cfg.version, rphp_server::RPHP_VERSION);
    unsafe { std::env::remove_var("RPHP_BIND"); }
    unsafe { std::env::remove_var("RPHP_MAX_CONNS"); }
    unsafe { std::env::remove_var("RPHP_TIMEOUT_MS"); }
    unsafe { std::env::remove_var("RPHP_ALLOW_PUBLIC"); }
    unsafe { std::env::remove_var("RPHP_SHADOW_RATIO"); }
}

#[test]
fn metrics_format() {
    let m = Metrics::default();
    m.record_request(200);
    m.record_request(404);
    m.pool_acquires.fetch_add(2, std::sync::atomic::Ordering::SeqCst);
    m.inc_shadow();
    let t = m.render();
    assert!(t.contains("requests_total 2"), "{}", t);
    assert!(t.contains("pool_acquires 2"), "{}", t);
    assert!(t.contains("by_status{status=\"200\"} 1"), "{}", t);
    assert!(t.contains("shadowed_total 1"), "{}", t);
}

#[test]
fn shadow_counting() {
    let cfg = ServerConfig {
        shadow_ratio: 1.0,
        ..ServerConfig::default()
    };
    let srv = Server::bind(cfg).unwrap();
    let addr = srv.listener().unwrap().local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    write!(client, "GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
    client.flush().unwrap();
    srv.accept_one(srv.listener().unwrap()).unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).unwrap();
    let m = srv.metrics();
    assert!(m.shadowed_total.load(std::sync::atomic::Ordering::SeqCst) >= 1);
}
