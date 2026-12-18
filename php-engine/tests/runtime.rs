//! Real embedded PHP (no stub). Runs with `cargo test --offline`.
//!
//! The runtime is process-wide, so the main scenarios share `shared_worker()`.
//! Scenarios that need different limits, a depth-1 queue, or that poison the
//! runtime run as child processes: the test binary re-executes itself with
//! `RPHP_CHILD=<scenario>` and only that child body runs.

use r_php::{shared_worker, PhpContext, PhpResponse, PhpWorker, RequestError, RequestInput, RuntimeConfig};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const FIXTURES: &[(&str, &str)] = &[
    (
        "echo_get.php",
        "<?php echo 'n=' . ($_GET['n'] ?? '-') . \"\\n\";\n",
    ),
    (
        "cgi.php",
        "<?php\n\
         header('Content-Type: text/plain');\n\
         echo 'get.x=' . ($_GET['x'] ?? '') . \"\\n\";\n\
         echo 'get.y=' . ($_GET['y'] ?? '') . \"\\n\";\n\
         echo 'post.a=' . ($_POST['a'] ?? '') . \"\\n\";\n\
         echo 'post.b=' . ($_POST['b'] ?? '') . \"\\n\";\n\
         echo 'cookie.sid=' . ($_COOKIE['sid'] ?? '') . \"\\n\";\n\
         echo 'cookie.theme=' . ($_COOKIE['theme'] ?? '') . \"\\n\";\n\
         foreach (['REQUEST_METHOD','QUERY_STRING','SCRIPT_NAME','PHP_SELF','HTTP_X_TEST','HTTP_HOST','HTTP_X_MULTI','REMOTE_ADDR','SERVER_PROTOCOL','REQUEST_SCHEME','HTTPS','CONTENT_TYPE','CONTENT_LENGTH','DOCUMENT_ROOT','REQUEST_URI'] as $k) {\n\
             echo \"srv.$k=\" . ($_SERVER[$k] ?? '-') . \"\\n\";\n\
         }\n\
         echo 'srv.file=' . basename($_SERVER['SCRIPT_FILENAME']) . \"\\n\";\n",
    ),
    (
        "raw.php",
        "<?php echo bin2hex(file_get_contents('php://input'));\n",
    ),
    (
        "json.php",
        "<?php header('Content-Type: application/json'); echo file_get_contents('php://input');\n",
    ),
    (
        "headers.php",
        "<?php\n\
         header('Set-Cookie: a=1; Path=/', false);\n\
         header('Set-Cookie: b=2; Path=/', false);\n\
         header('X-Dup: one', false);\n\
         header('X-Dup: two', false);\n\
         http_response_code(201);\n\
         echo \"\\x00\\xff\\x80\\r\\n\\r\\n\\x7f\";\n",
    ),
    (
        "exit.php",
        "<?php header('Location: /ok.php'); http_response_code(302); echo 'bye'; exit(7);\n",
    ),
    (
        "leak_a.php",
        "<?php\n\
         function rphp_leak_fn() { return 1; }\n\
         class RphpLeak {}\n\
         $GLOBALS['rphp_leak'] = 1;\n\
         http_response_code(418);\n\
         echo 'a';\n",
    ),
    (
        "leak_b.php",
        "<?php\n\
         echo (function_exists('rphp_leak_fn') ? 'fn' : 'nofn') . ' ';\n\
         echo (class_exists('RphpLeak', false) ? 'cls' : 'nocls') . ' ';\n\
         echo (isset($GLOBALS['rphp_leak']) ? 'g' : 'nog') . \"\\n\";\n",
    ),
    (
        "ini.php",
        "<?php echo ini_get('max_execution_time') . '|' . ini_get('display_errors') . \"\\n\";\n",
    ),
    (
        "basedir.php",
        "<?php echo (@file_get_contents('/etc/passwd') === false) ? 'blocked' : 'open', \"\\n\";\n",
    ),
    (
        "head.php",
        "<?php echo 'body-for-head';\n",
    ),
    (
        "ok.php",
        "<?php echo 'ok';\n",
    ),
    (
        "big.php",
        "<?php echo str_repeat('x', 100000);\n",
    ),
    (
        "hdrbig.php",
        "<?php for ($i = 0; $i < 200; $i++) { header(\"X-Big-$i: \" . str_repeat('v', 100), false); } echo 'h';\n",
    ),
    (
        "warn.php",
        "<?php for ($i = 0; $i < 2000; $i++) { trigger_error(\"warn $i\", E_USER_WARNING); } echo 'w';\n",
    ),
    (
        "fatal.php",
        "<?php trigger_error('fatal for test', E_USER_ERROR);\n",
    ),
    (
        "throws.php",
        "<?php throw new RuntimeException('uncaught for test');\n",
    ),
    ("spin.php", "<?php while (true) { }\n"),
    (
        "lockcheck.php",
        "<?php var_export(ini_set('max_execution_time', '0')); echo '|' . ini_get('max_execution_time');\n",
    ),
    (
        "upload.php",
        "<?php\n\
         header('Content-Type: text/plain');\n\
         $f = $_FILES['up'] ?? null;\n\
         echo 'count=' . count($_FILES) . \"\\n\";\n\
         echo 'name=' . ($f['name'] ?? '-') . \"\\n\";\n\
         echo 'err=' . ($f['error'] ?? '-') . \"\\n\";\n\
         echo 'size=' . ($f['size'] ?? '-') . \"\\n\";\n\
         echo 'field=' . ($_POST['field1'] ?? '-') . \"\\n\";\n",
    ),
    (
        "slow.php",
        "<?php\n\
         touch(__DIR__ . '/started');\n\
         $deadline = microtime(true) + 20;\n\
         while (!file_exists(__DIR__ . '/release') && microtime(true) < $deadline) { usleep(5000); }\n\
         echo 'slow';\n",
    ),
];

fn write_fixtures(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    for (name, src) in FIXTURES {
        std::fs::write(dir.join(name), src).unwrap();
    }
}

fn shared_root() -> &'static PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("docroot-shared");
        write_fixtures(&dir);
        dir
    })
}

fn shared() -> PhpWorker {
    shared_worker().expect("shared php worker")
}

fn req(root: &Path, script: &str) -> RequestInput {
    RequestInput::new(root.join(script), root.to_path_buf())
}

fn text(r: &PhpResponse) -> String {
    String::from_utf8_lossy(&r.body).into_owned()
}

fn header_values<'a>(r: &'a PhpResponse, name: &str) -> Vec<&'a str> {
    r.headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
        .collect()
}

/// Spawns this test binary again, running only `child` with the scenario set.
fn run_child(child: &str, scenario: &str) {
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .args(["--exact", child, "--nocapture", "--test-threads=1"])
        .env("RPHP_CHILD", scenario)
        .output()
        .expect("spawn child test binary");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success() && combined.contains("CHILD_OK"),
        "child {} ({}) failed:\n{}",
        child,
        scenario,
        combined
    );
}

fn child_scenario(name: &str) -> bool {
    std::env::var("RPHP_CHILD").map(|v| v == name).unwrap_or(false)
}

// ---- shared-runtime scenarios ----

#[test]
fn concurrent_callers_each_get_their_own_response() {
    let worker = shared();
    let root = shared_root().clone();
    let mut handles = Vec::new();
    for t in 0..8 {
        let w = worker.clone();
        let root = root.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..10 {
                let n = format!("{}-{}", t, i);
                let mut input = req(&root, "echo_get.php");
                input.query_string = format!("n={}", n);
                input.uri = format!("/echo_get.php?n={}", n);
                let resp = loop {
                    match w.execute(input.clone()) {
                        Ok(r) => break r,
                        Err(RequestError::QueueFull) => std::thread::sleep(Duration::from_millis(2)),
                        Err(e) => panic!("unexpected error: {}", e),
                    }
                };
                assert_eq!(resp.status, 200);
                assert_eq!(text(&resp), format!("n={}\n", n));
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert!(!worker.is_poisoned());
}

#[test]
fn cgi_get_post_cookie_server_vars_are_populated() {
    let worker = shared();
    let root = shared_root().clone();
    let mut input = req(&root, "cgi.php");
    input.method = "POST".into();
    input.uri = "/cgi.php?x=1&y=two%20words".into();
    input.script_name = "/cgi.php".into();
    input.query_string = "x=1&y=two%20words".into();
    input.content_type = Some("application/x-www-form-urlencoded".into());
    input.body = b"a=1&b=two+words".to_vec();
    input.cookie_raw = Some("sid=abc123; theme=dark".into());
    input.headers = vec![
        ("Host".into(), "example.test".into()),
        ("X-Test".into(), "hello".into()),
        ("X-Multi".into(), "one".into()),
        ("x-multi".into(), "two".into()),
        ("Cookie".into(), "sid=abc123; theme=dark".into()),
    ];
    input.remote_addr = "203.0.113.9".into();
    input.protocol = "HTTP/1.1".into();
    input.https = true;
    let resp = worker.execute(input).expect("cgi request");
    let body = text(&resp);
    assert_eq!(resp.status, 200, "{}", body);
    for needle in [
        "get.x=1\n",
        "get.y=two words\n",
        "post.a=1\n",
        "post.b=two words\n",
        "cookie.sid=abc123\n",
        "cookie.theme=dark\n",
        "srv.REQUEST_METHOD=POST\n",
        "srv.QUERY_STRING=x=1&y=two%20words\n",
        "srv.SCRIPT_NAME=/cgi.php\n",
        "srv.PHP_SELF=/cgi.php\n",
        "srv.HTTP_X_TEST=hello\n",
        "srv.HTTP_HOST=example.test\n",
        "srv.HTTP_X_MULTI=one, two\n",
        "srv.REMOTE_ADDR=203.0.113.9\n",
        "srv.SERVER_PROTOCOL=HTTP/1.1\n",
        "srv.REQUEST_SCHEME=https\n",
        "srv.HTTPS=on\n",
        "srv.CONTENT_TYPE=application/x-www-form-urlencoded\n",
        "srv.CONTENT_LENGTH=15\n",
        "srv.file=cgi.php\n",
    ] {
        assert!(body.contains(needle), "missing {:?} in:\n{}", needle, body);
    }
}

#[test]
fn raw_body_and_json_are_byte_exact() {
    let worker = shared();
    let root = shared_root().clone();
    let payload: Vec<u8> = (0u8..=255).chain(std::iter::once(0)).collect();
    let mut input = req(&root, "raw.php");
    input.method = "POST".into();
    input.content_type = Some("application/octet-stream".into());
    input.body = payload.clone();
    let resp = worker.execute(input).unwrap();
    let hex: String = payload.iter().map(|b| format!("{:02x}", b)).collect();
    assert_eq!(text(&resp), hex);

    let json = br#"{"k":"v","n":[1,2]}"#.to_vec();
    let mut input = req(&root, "json.php");
    input.method = "POST".into();
    input.content_type = Some("application/json".into());
    input.body = json.clone();
    let resp = worker.execute(input).unwrap();
    assert_eq!(resp.body, json);
    assert_eq!(header_values(&resp, "Content-Type"), vec!["application/json"]);
}

#[test]
fn binary_body_status_and_duplicate_headers_are_preserved() {
    let worker = shared();
    let root = shared_root().clone();
    let resp = worker.execute(req(&root, "headers.php")).unwrap();
    assert_eq!(resp.status, 201);
    assert_eq!(resp.body, b"\x00\xff\x80\r\n\r\n\x7f");
    assert_eq!(
        header_values(&resp, "Set-Cookie"),
        vec!["a=1; Path=/", "b=2; Path=/"]
    );
    assert_eq!(header_values(&resp, "X-Dup"), vec!["one", "two"]);
}

#[test]
fn head_runs_the_script_like_get_and_keeps_the_body_length() {
    let worker = shared();
    let root = shared_root().clone();
    let mut input = req(&root, "head.php");
    input.method = "HEAD".into();
    let resp = worker.execute(input).unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(text(&resp), "body-for-head", "HEAD must carry the full GET body for the front to suppress");
}

#[test]
fn exit_status_and_redirect_do_not_poison() {
    let worker = shared();
    let root = shared_root().clone();
    let resp = worker.execute(req(&root, "exit.php")).unwrap();
    assert_eq!(resp.status, 302);
    assert_eq!(resp.exit_status, 7);
    assert_eq!(header_values(&resp, "Location"), vec!["/ok.php"]);
    assert_eq!(text(&resp), "bye");
    assert!(!worker.is_poisoned());
    assert_eq!(text(&worker.execute(req(&root, "ok.php")).unwrap()), "ok");
}

#[test]
fn request_state_does_not_leak_between_requests() {
    let worker = shared();
    let root = shared_root().clone();
    let a = worker.execute(req(&root, "leak_a.php")).unwrap();
    assert_eq!(a.status, 418);
    assert_eq!(text(&a), "a");
    let b = worker.execute(req(&root, "leak_b.php")).unwrap();
    assert_eq!(b.status, 200, "status must reset per request");
    assert_eq!(text(&b), "nofn nocls nog\n");
}

#[test]
fn server_runs_with_safe_ini_and_open_basedir_confinement() {
    let worker = shared();
    let root = shared_root().clone();
    let ini = worker.execute(req(&root, "ini.php")).unwrap();
    assert_eq!(text(&ini), "30|0\n", "max_execution_time=30 (config default) and display_errors=0");
    // The timer is locked ZEND_INI_SYSTEM: a script cannot raise or disable it.
    let lock = worker.execute(req(&root, "lockcheck.php")).unwrap();
    assert_eq!(text(&lock), "false|30", "ini_set on max_execution_time must fail and keep the value");
    let basedir = worker.execute(req(&root, "basedir.php")).unwrap();
    assert_eq!(text(&basedir), "blocked\n", "reads outside the docroot must be refused");
}

#[test]
fn multipart_form_data_populates_files_and_post() {
    let worker = shared();
    let root = shared_root().clone();
    let boundary = "rphp-test-boundary";
    let mut body: Vec<u8> = Vec::new();
    body.extend_from_slice(
        format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"field1\"\r\n\r\nvalue1\r\n",
            b = boundary
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"up\"; filename=\"hello.txt\"\r\nContent-Type: text/plain\r\n\r\nFILECONTENT\r\n--{b}--\r\n",
            b = boundary
        )
        .as_bytes(),
    );
    let mut input = req(&root, "upload.php");
    input.method = "POST".into();
    input.content_type = Some(format!("multipart/form-data; boundary={}", boundary));
    input.body = body;
    let resp = worker.execute(input).expect("multipart request");
    assert_eq!(resp.status, 200, "{}", text(&resp));
    let body = text(&resp);
    for needle in [
        "count=1\n",
        "name=hello.txt\n",
        "err=0\n",
        "size=11\n",
        "field=value1\n",
    ] {
        assert!(body.contains(needle), "missing {:?} in:\n{}", needle, body);
    }
}

#[test]
fn body_over_limit_is_rejected_before_queueing() {
    let worker = shared();
    let root = shared_root().clone();
    let mut input = req(&root, "raw.php");
    input.method = "POST".into();
    input.body = vec![b'a'; RuntimeConfig::default().max_body_bytes + 1];
    assert_eq!(
        worker.execute(input),
        Err(RequestError::BodyTooLarge(RuntimeConfig::default().max_body_bytes + 1))
    );
}

#[test]
fn invalid_input_is_rejected_without_running_php() {
    let worker = shared();
    let root = shared_root().clone();
    let mut bad = req(&root, "ok.php");
    bad.headers = vec![("X-Bad".into(), "a\0b".into())];
    assert!(matches!(worker.execute(bad), Err(RequestError::InvalidInput(_))));
    let missing = req(&root, "does-not-exist.php");
    assert!(matches!(worker.execute(missing), Err(RequestError::InvalidInput(_))));
    let relative = RequestInput::new(PathBuf::from("ok.php"), root.clone());
    assert!(matches!(worker.execute(relative), Err(RequestError::InvalidInput(_))));
    assert!(!worker.is_poisoned());
}

#[test]
fn adapter_eval_and_run_file_use_fresh_requests() {
    let mut ctx = PhpContext::new().expect("php context");
    assert_eq!(ctx.eval("echo 'hello from php';").unwrap(), "hello from php");
    assert_eq!(ctx.eval("echo (string)(1 + 2);").unwrap(), "3");
    assert_eq!(ctx.eval("function rphp_adapter_only() {} echo 'd';").unwrap(), "d");
    assert_eq!(
        ctx.eval("echo function_exists('rphp_adapter_only') ? 'y' : 'n';").unwrap(),
        "n",
        "state must not carry across eval calls"
    );
    let root = shared_root().clone();
    assert_eq!(ctx.run_file(&root.join("ok.php")).unwrap(), "ok");
}

#[test]
fn duplicate_runtime_start_is_rejected_without_disturbing_the_first() {
    let first = shared();
    let second = PhpWorker::spawn(RuntimeConfig::default(), 4);
    assert!(second.is_err(), "a second runtime in one process must be refused");
    assert!(!first.is_poisoned());
    let root = shared_root().clone();
    assert_eq!(text(&first.execute(req(&root, "ok.php")).unwrap()), "ok");
}

// ---- isolated scenarios (child processes) ----

#[test]
fn isolated_output_cap_fails_only_that_request() {
    if !child_scenario("out_cap") {
        return run_child("isolated_output_cap_fails_only_that_request", "out_cap");
    }
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("docroot-out-cap");
    write_fixtures(&dir);
    let cfg = RuntimeConfig { max_output_bytes: 1000, ..RuntimeConfig::default() };
    let w = PhpWorker::spawn(cfg, 4).unwrap();
    assert_eq!(w.execute(req(&dir, "big.php")), Err(RequestError::LimitExceeded));
    assert!(!w.is_poisoned(), "output cap must not poison");
    let ok = w.execute(req(&dir, "ok.php")).unwrap();
    assert_eq!(text(&ok), "ok");
    println!("CHILD_OK");
}

#[test]
fn isolated_header_cap_fails_only_that_request() {
    if !child_scenario("hdr_cap") {
        return run_child("isolated_header_cap_fails_only_that_request", "hdr_cap");
    }
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("docroot-hdr-cap");
    write_fixtures(&dir);
    let cfg = RuntimeConfig { max_header_bytes: 500, ..RuntimeConfig::default() };
    let w = PhpWorker::spawn(cfg, 4).unwrap();
    assert_eq!(w.execute(req(&dir, "hdrbig.php")), Err(RequestError::LimitExceeded));
    assert!(!w.is_poisoned());
    assert_eq!(text(&w.execute(req(&dir, "ok.php")).unwrap()), "ok");
    println!("CHILD_OK");
}

#[test]
fn isolated_log_cap_truncates_without_failing() {
    if !child_scenario("log_cap") {
        return run_child("isolated_log_cap_truncates_without_failing", "log_cap");
    }
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("docroot-log-cap");
    write_fixtures(&dir);
    let cfg = RuntimeConfig { max_log_bytes: 1000, ..RuntimeConfig::default() };
    let w = PhpWorker::spawn(cfg, 4).unwrap();
    let resp = w.execute(req(&dir, "warn.php")).unwrap();
    assert_eq!(text(&resp), "w");
    assert!(resp.log.len() <= 1000, "log kept {} bytes", resp.log.len());
    assert!(!resp.log.is_empty());
    assert!(!w.is_poisoned());
    println!("CHILD_OK");
}

#[test]
fn isolated_first_fatal_recovers_on_next_clean_request() {
    // Contract: a fatal-class error fails that request with `Fatal` but does
    // not poison the runtime. The next request attempts a fresh request
    // startup; when it completes cleanly the runtime is recovered and keeps
    // serving (like a PHP-FPM worker after a fatal).
    if !child_scenario("recover") {
        return run_child("isolated_first_fatal_recovers_on_next_clean_request", "recover");
    }
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("docroot-recover");
    write_fixtures(&dir);
    let w = PhpWorker::spawn(RuntimeConfig::default(), 4).unwrap();
    assert_eq!(w.execute(req(&dir, "fatal.php")), Err(RequestError::Fatal));
    assert!(!w.is_poisoned(), "a single fatal must not poison");
    let ok = w.execute(req(&dir, "ok.php")).expect("runtime must recover after one fatal");
    assert_eq!(text(&ok), "ok");
    assert_eq!(w.eval_code("echo 1;").unwrap().body, b"1");
    assert!(!w.is_poisoned());
    println!("CHILD_OK");
}

#[test]
fn isolated_three_consecutive_fatals_poison_stickily() {
    // Contract: fatal-class errors are retried up to 3 consecutive times (each
    // still returns `Fatal`). The third consecutive fatal poisons the runtime:
    // later jobs get `Poisoned` without touching PHP. A clean request in
    // between resets the consecutive count.
    if !child_scenario("fatal3") {
        return run_child("isolated_three_consecutive_fatals_poison_stickily", "fatal3");
    }
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("docroot-fatal3");
    write_fixtures(&dir);
    let w = PhpWorker::spawn(RuntimeConfig::default(), 4).unwrap();
    assert_eq!(w.execute(req(&dir, "fatal.php")), Err(RequestError::Fatal));
    assert!(!w.is_poisoned());
    assert_eq!(w.execute(req(&dir, "fatal.php")), Err(RequestError::Fatal));
    assert!(!w.is_poisoned(), "only the 3rd consecutive fatal poisons");
    // A clean request resets the consecutive-fatal count.
    assert_eq!(text(&w.execute(req(&dir, "ok.php")).unwrap()), "ok");
    assert_eq!(w.execute(req(&dir, "fatal.php")), Err(RequestError::Fatal));
    assert_eq!(w.execute(req(&dir, "fatal.php")), Err(RequestError::Fatal));
    assert!(!w.is_poisoned());
    assert_eq!(w.execute(req(&dir, "fatal.php")), Err(RequestError::Fatal));
    assert!(w.is_poisoned(), "3 consecutive fatals must poison");
    assert_eq!(w.execute(req(&dir, "ok.php")), Err(RequestError::Poisoned));
    assert_eq!(w.eval_code("echo 1;").err(), Some(RequestError::Poisoned));
    println!("CHILD_OK");
}

#[test]
fn isolated_timeout_fails_request_not_runtime_and_is_locked() {
    // Contract: a script that exceeds max_execution_time fails with `Timeout`
    // (HTTP 504 at the server layer) and must NOT poison the runtime: PHP runs
    // request shutdown and the next request is served. The value is locked
    // ZEND_INI_SYSTEM, so scripts cannot raise or disable it.
    if !child_scenario("timeout") {
        return run_child("isolated_timeout_fails_request_not_runtime_and_is_locked", "timeout");
    }
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("docroot-timeout");
    write_fixtures(&dir);
    let cfg = RuntimeConfig { max_execution_time: 1, ..RuntimeConfig::default() };
    let w = PhpWorker::spawn(cfg, 4).unwrap();
    let lock = w.execute(req(&dir, "lockcheck.php")).unwrap();
    assert_eq!(text(&lock), "false|1", "ini_set on max_execution_time must fail and keep the value");
    let t0 = Instant::now();
    assert_eq!(w.execute(req(&dir, "spin.php")), Err(RequestError::Timeout));
    assert!(
        t0.elapsed() >= Duration::from_millis(500),
        "the script must actually run for the timeout to fire"
    );
    assert!(!w.is_poisoned(), "a timeout is a per-request failure");
    let ok = w.execute(req(&dir, "ok.php")).expect("runtime must serve after a timeout");
    assert_eq!(text(&ok), "ok");
    println!("CHILD_OK");
}

#[test]
fn isolated_uncaught_exception_is_fatal_and_recovers_like_other_fatals() {
    // Contract: uncaught exceptions are fatal-class, like parse and E_USER_ERROR.
    // The request fails with `Fatal`; the next clean request recovers.
    if !child_scenario("uncaught") {
        return run_child("isolated_uncaught_exception_is_fatal_and_recovers_like_other_fatals", "uncaught");
    }
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("docroot-uncaught");
    write_fixtures(&dir);
    let w = PhpWorker::spawn(RuntimeConfig::default(), 4).unwrap();
    assert_eq!(w.execute(req(&dir, "throws.php")), Err(RequestError::Fatal));
    assert!(!w.is_poisoned(), "a single uncaught exception must not poison");
    let ok = w.execute(req(&dir, "ok.php")).expect("runtime must recover after one uncaught exception");
    assert_eq!(text(&ok), "ok");
    println!("CHILD_OK");
}

#[test]
fn isolated_queue_pressure_is_deterministic() {
    if !child_scenario("queue") {
        return run_child("isolated_queue_pressure_is_deterministic", "queue");
    }
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("docroot-queue");
    write_fixtures(&dir);
    let w = PhpWorker::spawn(RuntimeConfig::default(), 1).unwrap();

    // A occupies the worker until the release file exists.
    let wa = w.clone();
    let root_a = dir.clone();
    let a = std::thread::spawn(move || wa.execute(req(&root_a, "slow.php")));
    let started = dir.join("started");
    let t0 = Instant::now();
    while !started.exists() {
        assert!(t0.elapsed() < Duration::from_secs(20), "worker never started slow.php");
        std::thread::sleep(Duration::from_millis(5));
    }
    // B fills the single queue slot (worker busy, so it stays queued).
    let wb = w.clone();
    let root_b = dir.clone();
    let b = std::thread::spawn(move || wb.execute(req(&root_b, "ok.php")));
    while w.pending_jobs() < 1 {
        assert!(t0.elapsed() < Duration::from_secs(20), "B never queued");
        std::thread::sleep(Duration::from_millis(1));
    }
    // C must be refused immediately: the queue is full.
    assert_eq!(w.execute(req(&dir, "ok.php")), Err(RequestError::QueueFull));

    std::fs::write(dir.join("release"), "go").unwrap();
    let ra = a.join().unwrap().expect("A completes");
    assert_eq!(text(&ra), "slow");
    let rb = b.join().unwrap().expect("B completes");
    assert_eq!(text(&rb), "ok");
    assert!(!w.is_poisoned());
    println!("CHILD_OK");
}

#[test]
fn isolated_concurrency_limit_round_trip_on_queue_depth_one() {
    if !child_scenario("depth_one_serial") {
        return run_child("isolated_concurrency_limit_round_trip_on_queue_depth_one", "depth_one_serial");
    }
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("docroot-depth1");
    write_fixtures(&dir);
    let w = PhpWorker::spawn(RuntimeConfig::default(), 1).unwrap();
    // Sequential submissions never see QueueFull when callers wait for replies.
    for _ in 0..20 {
        let r: PhpResponse = w.execute(req(&dir, "ok.php")).unwrap();
        assert_eq!(text(&r), "ok");
    }
    println!("CHILD_OK");
}
