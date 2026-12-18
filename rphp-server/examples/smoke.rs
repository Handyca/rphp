use rphp_server::RphpConfig;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;
fn main() {
    let mut cfg = RphpConfig::from_env();
    cfg.server.bind = "127.0.0.1:0".to_string();
    eprintln!("DBG php_bin={:?}", cfg.server.php_bin);
    let srv = rphp_server::Server::bind(cfg.server.clone()).unwrap();
    let addr = srv.listener().unwrap().local_addr().unwrap();
    let srv2 = srv.clone();
    std::thread::spawn(move || srv2.run());
    std::thread::sleep(Duration::from_millis(500));
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    write!(s, "GET /envdump.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\nCookie: session=smoke42\r\n\r\n").unwrap();
    s.flush().unwrap();
    let mut b = Vec::new(); s.read_to_end(&mut b).unwrap();
    println!("{}", String::from_utf8_lossy(&b));
    srv.drain();
}
