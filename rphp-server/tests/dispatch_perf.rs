use rphp_server::php_upstream::PhpUpstream;
use std::path::PathBuf;
use std::time::Instant;
#[test]
fn dispatch_perf() {
    let bin = PathBuf::from("/var/www/vhosts/universe-reverse/php-lsapi/install/bin/lsphp");
    let fixture = PathBuf::from("/var/www/vhosts/universe-reverse/ols-live/req-1834.bin");
    if !bin.exists() || !fixture.exists() { return; }
    let dir = std::env::temp_dir().join(format!("rphp-perf-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let sock = dir.join("lsphp.sock");
    let err = dir.join("lsphp.log");
    let _ = std::fs::remove_file(&sock); let _ = std::fs::remove_file(&err);
    let mut up = PhpUpstream::from_fixture(&bin, sock.clone(), PathBuf::from("/tmp"), &fixture, None).unwrap();
    up.ensure_php(&err).unwrap();
    for i in 0..5 {
        let t = Instant::now();
        let head = format!("GET /envdump.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\nCookie: session=p{}\r\n\r\n", i);
        match up.dispatch_head(head.as_bytes()) {
            Ok((st, _, body)) => println!("dispatch {} : {}ms status={} bodylen={}", i, t.elapsed().as_millis(), st, body.len()),
            Err(e) => println!("dispatch {} : ERR {}", i, e),
        }
    }
    up.kill();
    let _ = std::fs::remove_dir_all(&dir);
}
