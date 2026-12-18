use rphp_server::{Server, RphpConfig};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};
fn main() {
    let mut cfg = RphpConfig::from_env();
    cfg.server.bind = "127.0.0.1:0".to_string();
    let srv = Server::bind(cfg.server.clone()).unwrap();
    let addr = srv.listener().unwrap().local_addr().unwrap();
    let srv2 = srv.clone();
    std::thread::spawn(move || srv2.run());
    std::thread::sleep(Duration::from_millis(800));
    let hit = |cookie: &str| -> bool {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        write!(s, "GET /envdump.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\nCookie: session={}\r\n\r\n", cookie).unwrap();
        s.flush().unwrap();
        let mut b = Vec::new(); let _ = s.read_to_end(&mut b);
        b.windows(4).any(|w| w == b"200 ") || String::from_utf8_lossy(&b).starts_with("HTTP/1.1 200")
    };
    // warmup
    for _ in 0..20 { let _ = hit("warm"); }
    // sequential
    let t = Instant::now(); let mut ok = 0;
    for i in 0..100 { if hit(&format!("s{}", i)) { ok += 1; } }
    let dt = t.elapsed();
    println!("rphp PHP seq 500: {} ok in {:?} = {:.0} req/s", ok, dt, ok as f64/dt.as_secs_f64());
    // concurrent 8x
    let t = Instant::now();
    let mut hs = Vec::new();
    for w in 0..8 {
        let a = addr;
        hs.push(std::thread::spawn(move || {
            let mut ok = 0;
            for i in 0..8 {
                let mut s = TcpStream::connect(a).unwrap();
                s.set_read_timeout(Some(Duration::from_secs(5))).ok();
                write!(s, "GET /envdump.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\nCookie: session=c{}{}\r\n\r\n", w, i).unwrap();
                s.flush().unwrap();
                let mut b = Vec::new(); let _ = s.read_to_end(&mut b);
                if String::from_utf8_lossy(&b).starts_with("HTTP/1.1 200") { ok += 1; }
            }
            ok
        }));
    }
    let ok: u32 = hs.into_iter().map(|h| h.join().unwrap()).sum();
    let dt = t.elapsed();
    println!("rphp PHP conc 8x62: {} ok in {:?} = {:.0} req/s", ok, dt, ok as f64/dt.as_secs_f64());
    srv.drain();
}
