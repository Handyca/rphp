//! In-process embedded PHP benchmark (real runtime, real requests, no HTTP/UDS).
//! Loopback-free measurement of the worker path only. Not a load-test claim.
//!
//! Run: cargo run --release --example bench_inprocess
//! Scratch docroot: /tmp/opencode/rphp-embed-bench (approved scratch dir).

use r_php::{shared_worker, PhpWorker, RequestError, RequestInput};
use std::path::PathBuf;
use std::time::Instant;

fn run_once(w: &PhpWorker, root: &PathBuf, n: usize) -> Result<(), String> {
    let mut input = RequestInput::new(root.join("bench.php"), root.clone());
    input.query_string = format!("n={}", n);
    input.uri = format!("/bench.php?n={}", n);
    input.script_name = "/bench.php".into();
    input.cookie_raw = Some(format!("session=s{}", n));
    input.headers = vec![("Host".into(), "bench.local".into()), ("Cookie".into(), format!("session=s{}", n))];
    let resp = loop {
        match w.execute(input.clone()) {
            Ok(r) => break r,
            Err(RequestError::QueueFull) => std::thread::yield_now(),
            Err(e) => return Err(e.to_string()),
        }
    };
    let want = format!("n={} s=s{}\n", n, n);
    if resp.status == 200 && resp.body == want.as_bytes() {
        Ok(())
    } else {
        Err(format!("bad response status={} body={:?}", resp.status, String::from_utf8_lossy(&resp.body)))
    }
}

fn main() {
    let root = PathBuf::from("/tmp/opencode/rphp-embed-bench");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create bench docroot");
    std::fs::write(
        root.join("bench.php"),
        "<?php echo 'n=' . $_GET['n'] . ' s=' . $_COOKIE['session'] . \"\\n\";\n",
    )
    .expect("write bench script");

    let w = shared_worker().expect("php worker");

    for i in 0..50 {
        run_once(&w, &root, i).expect("warmup");
    }

    let seq = 1000;
    let t = Instant::now();
    for i in 0..seq {
        run_once(&w, &root, i).expect("sequential request");
    }
    let dt = t.elapsed();
    println!(
        "r-php sequential: {} requests in {:?} = {:.0} req/s ({:.1} us/req)",
        seq,
        dt,
        seq as f64 / dt.as_secs_f64(),
        dt.as_micros() as f64 / seq as f64
    );

    let callers = 8;
    let per = 250;
    let t = Instant::now();
    let handles: Vec<_> = (0..callers)
        .map(|c| {
            let w = w.clone();
            let root = root.clone();
            std::thread::spawn(move || {
                for i in 0..per {
                    run_once(&w, &root, c * per + i).expect("concurrent request");
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("caller thread");
    }
    let dt = t.elapsed();
    let total = callers * per;
    println!(
        "r-php concurrent ({} callers): {} requests in {:?} = {:.0} req/s",
        callers,
        total,
        dt,
        total as f64 / dt.as_secs_f64()
    );
    let _ = std::fs::remove_dir_all(&root);
}
