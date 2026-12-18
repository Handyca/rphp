//! Micro-benchmark of the worker-pool IPC round-trip, with no HTTP involved.
//!
//! The front's per-request cost on the PHP path is ~193 us, while the cached
//! path (no IPC, no PHP) is ~70 us. This measures the middle piece: encode
//! the request, write the frame, read the frame, decode the response — the
//! exact work `WorkerPool::dispatch` does around the PHP execution.
//!
//! Run: cargo run --release --features worker-pool -p rphp-server --example ipc_cost

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Instant;

use rphp_ipc::{decode_request, decode_response, encode_request, encode_response, IpcRequest, IpcResponse};

fn sample(method: &str, uri: &str, query: &str, script: &str, root: &str,
          vars: Vec<(String, String)>) -> IpcRequest {
    IpcRequest {
        method: method.into(),
        uri: uri.into(),
        query: query.into(),
        content_type: None,
        cookie: None,
        remote_addr: "127.0.0.1".into(),
        https: false,
        proto_num: 0,
        head_only: false,
        script_path: script.into(),
        document_root: root.into(),
        open_basedir: None,
        body: Vec::new(),
        vars,
        max_out: 8 * 1024 * 1024,
        max_hdr: 64 * 1024,
        max_log: 64 * 1024,
        max_execution_time: 30,
    }
}

fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);

    // A request shaped like a real one: the head's headers become the
    // environment, plus a script path and a URI.
    let headers: Vec<(String, String)> = (0..8)
        .map(|i| (format!("X-Header-{i}"), format!("value-{i}")))
        .collect();

    let (a, b) = UnixStream::pair().expect("socketpair");

    // The "worker" side: echo a response frame back.
    let worker = std::thread::spawn(move || {
        let mut b = b;
        let mut len = [0u8; 4];
        let mut payload = Vec::new();
        for _ in 0..n {
            b.read_exact(&mut len).unwrap();
            let l = u32::from_le_bytes(len) as usize;
            payload.resize(l, 0);
            b.read_exact(&mut payload).unwrap();
            let _req = decode_request(&payload).unwrap();
            // Reply with a response frame, like a real worker does.
            let out = encode_response(&IpcResponse {
                flags: 0,
                status: 200,
                exit_status: 0,
                body: b"BENCH-CACHE-BODY-V1\n".to_vec(),
                log: Vec::new(),
                headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            })
            .unwrap();
            b.write_all(&(out.len() as u32).to_le_bytes()).unwrap();
            b.write_all(&out).unwrap();
        }
    });

    let mut a = a;
    let mut len = [0u8; 4];
    let mut payload = Vec::new();
    let mut total_bytes = 0usize;

    let (mut t_enc, mut t_wr, mut t_rd, mut t_dec) = (0u128, 0u128, 0u128, 0u128);
    let t0 = Instant::now();
    for _ in 0..n {
        let req = sample(
            "GET",
            "/bench_cache.php",
            "c=12345-6789",
            "/var/www/vhosts/universe-reverse/ols-live/Example/html/bench_cache.php",
            "/var/www/vhosts/universe-reverse/ols-live/Example/html",
            headers.clone(),
        );
        let t = Instant::now();
        let out = encode_request(&req).unwrap();
        t_enc += t.elapsed().as_nanos();
        total_bytes += out.len();
        let t = Instant::now();
        a.write_all(&(out.len() as u32).to_le_bytes()).unwrap();
        a.write_all(&out).unwrap();
        t_wr += t.elapsed().as_nanos();
        let t = Instant::now();
        a.read_exact(&mut len).unwrap();
        let l = u32::from_le_bytes(len) as usize;
        payload.resize(l, 0);
        a.read_exact(&mut payload).unwrap();
        t_rd += t.elapsed().as_nanos();
        let t = Instant::now();
        let _ = decode_response(&payload).unwrap();
        t_dec += t.elapsed().as_nanos();
    }
    let el = t0.elapsed();
    worker.join().unwrap();

    println!("IPC round-trip (encode + 2 writes + 2 reads + decode), no HTTP:");
    println!("  {n} round-trips in {:.1} ms", el.as_secs_f64() * 1000.0);
    println!("  {:8.2} us per round-trip", el.as_secs_f64() * 1e6 / n as f64);
    println!("  {:8.0} bytes per request payload", total_bytes as f64 / n as f64);
    println!("\n  breakdown (us per round-trip):");
    println!("    encode_request  {:8.2}", t_enc as f64 / 1000.0 / n as f64);
    println!("    write (2x)     {:8.2}", t_wr as f64 / 1000.0 / n as f64);
    println!("    read  (2x)     {:8.2}", t_rd as f64 / 1000.0 / n as f64);
    println!("    decode_response{:8.2}", t_dec as f64 / 1000.0 / n as f64);
}
