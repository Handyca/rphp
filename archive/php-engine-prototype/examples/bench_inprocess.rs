use rphp_php::PhpContext;
use std::time::Instant;

fn main() {
    let mut ctx = PhpContext::new().expect("php init");

    // warmup
    for _ in 0..20 {
        let _ = ctx.eval("echo 'warm';").unwrap();
    }

    // sequential
    let t = Instant::now();
    let mut ok = 0;
    for i in 0..100 {
        let out = ctx.eval(&format!("echo 's{}';", i)).unwrap();
        if out == format!("s{}", i) { ok += 1; }
    }
    let dt = t.elapsed();
    println!("rphp-php in-process seq 100: {} ok in {:?} = {:.0} req/s", ok, dt, ok as f64 / dt.as_secs_f64());

    // Execute a real PHP file through php_execute_script (no HTTP/UDS).
    let script = std::env::temp_dir().join(format!("rphp-embed-bench-{}.php", std::process::id()));
    std::fs::write(&script, "<?php echo 'inproc';").expect("write benchmark PHP file");
    let t = Instant::now();
    let mut file_ok = 0;
    for _ in 0..100 {
        if matches!(ctx.run_file(&script), Ok(ref output) if output == "inproc") {
            file_ok += 1;
        }
    }
    let dt = t.elapsed();
    println!("rphp-php script seq 100: {} ok in {:?} = {:.0} req/s", file_ok, dt, file_ok as f64 / dt.as_secs_f64());
    let _ = std::fs::remove_file(script);
}
