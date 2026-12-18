use rphp_cookie::RequestCookies;
use rphp_server::{Server, ServerConfig};
use rphp_supervisor::{Child, Pool, Probe};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

struct AlwaysTrue;
impl Probe for AlwaysTrue {
    fn probe(&self, _id: usize) -> bool { true }
}

fn http_status(stream: &mut TcpStream) -> u16 {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => { buf.extend_from_slice(&tmp[..n]); if buf.windows(4).any(|w|w==b"\r\n\r\n") { break; } }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let line = text.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    let _ = parts.next();
    parts.next().and_then(|s| s.parse().ok()).unwrap_or(0)
}

#[test]
fn integration_loopback() {
    let cfg = ServerConfig {
        max_conns: 8,
        header_timeout: Duration::from_millis(100),
        idle_timeout: Duration::from_millis(100),
        ..ServerConfig::default()
    };
    let srv = Server::bind(cfg).unwrap();
    let addr = srv.listener().unwrap().local_addr().unwrap();
    let srv2 = srv.clone();
    std::thread::spawn(move || srv2.run());

    // pool with two stub children
    let mut pool = Pool::new(2);
    pool.children.push(Child::idle(1, 10));
    pool.children.push(Child::idle(2, 10));
    let probe = AlwaysTrue;
    assert!(pool.acquire_idle().is_some());

    // GET /healthz
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(200))).ok();
    write!(s, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    s.flush().unwrap();
    let st = http_status(&mut s);
    println!("healthz status body: {}", st);
    assert_eq!(st, 200);

    // GET /readyz with empty pool -> 503
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(200))).ok();
    write!(s, "GET /readyz HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    s.flush().unwrap();
    assert_eq!(http_status(&mut s), 503);

    // seed pool explicitly, then /readyz -> 200
    {
        srv.seed_children(vec![
            rphp_supervisor::Child::idle(1, 100),
            rphp_supervisor::Child::idle(2, 100),
        ]);

    }
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(200))).ok();
    write!(s, "GET /readyz HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    s.flush().unwrap();
    assert_eq!(http_status(&mut s), 200);

    // GET / with duplicate cookie
    let raw_cookie = "session=a; session=b";
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(200))).ok();
    write!(s, "GET / HTTP/1.1\r\nHost: localhost\r\nCookie: {}\r\n\r\n", raw_cookie).unwrap();
    s.flush().unwrap();
    assert_eq!(http_status(&mut s), 404);

    // canonical cookie view: first-wins
    let rc = RequestCookies::parse(raw_cookie).unwrap();
    assert_eq!(rc.get("session"), Some("a"));
    assert_eq!(rc.ordered.len(), 2);
    assert_eq!(rc.raw.as_str(), raw_cookie);

    // throughput smoke
    let start = Instant::now();
    for _ in 0..200 {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(200))).ok();
        write!(s, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        s.flush().unwrap();
        assert_eq!(http_status(&mut s), 200);
    }
    let elapsed = start.elapsed();
    println!("loopback 200 /healthz elapsed: {:?}", elapsed);
    let _ = probe;

    srv.drain();
}
