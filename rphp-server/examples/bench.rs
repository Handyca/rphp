//! Loopback throughput bench: healthz via real TCP+threads. Not a load-test claim.
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

fn hit(addr: &str) -> bool {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    write!(s, "GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
    let mut b = Vec::new();
    s.read_to_end(&mut b).is_ok() && b.starts_with(b"HTTP/1.1 200")
}

fn main() {
    let mut cfg = rphp_server::ServerConfig::default();
    cfg.bind = "127.0.0.1:0".to_string();
    cfg.max_conns = 64;
    let srv = rphp_server::Server::bind(cfg).unwrap();
    let addr = srv.listener().unwrap().local_addr().unwrap();
    srv.seed_children(vec![
        rphp_supervisor::Child::idle(1, 1000),
        rphp_supervisor::Child::idle(2, 1000),
    ]);
    let srv2 = srv.clone();
    std::thread::spawn(move || srv2.run());
    // warmup
    for _ in 0..20 {
        assert!(hit(&addr.to_string()));
    }
    let t = Instant::now();
    let n = 1000;
    let mut ok = 0;
    for _ in 0..n {
        if hit(&addr.to_string()) {
            ok += 1;
        }
    }
    let dt = t.elapsed();
    println!("sequential: {}/{} in {:?} = {:.0} req/s", ok, n, dt, ok as f64 / dt.as_secs_f64());
    let t = Instant::now();
    let mut hs = Vec::new();
    for _ in 0..8 {
        let a = addr.to_string();
        hs.push(std::thread::spawn(move || {
            let mut ok = 0;
            for _ in 0..250 {
                if hit(&a) {
                    ok += 1;
                }
            }
            ok
        }));
    }
    let ok: u32 = hs.into_iter().map(|h| h.join().unwrap()).sum();
    let dt = t.elapsed();
    println!("concurrent8x250: {}/2000 in {:?} = {:.0} req/s", ok, dt, ok as f64 / dt.as_secs_f64());
    srv.drain();
}
