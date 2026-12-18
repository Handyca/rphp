//! End-to-end embedded PHP over real TCP. Requires `--features php-embed`.
//!
//! The embedded runtime is a process-wide singleton, so every test in this
//! binary shares ONE server. Fatal-error poisoning is exercised in its own
//! binary (`php_embed_fatal.rs`) so it cannot poison this suite.
#![cfg(feature = "php-embed")]

use rphp_server::{Server, ServerConfig};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

struct Fixture {
    addr: SocketAddr,
    base: PathBuf,
}

static FIXTURE: OnceLock<Fixture> = OnceLock::new();

fn fixture() -> &'static Fixture {
    FIXTURE.get_or_init(|| {
        let base = PathBuf::from("/tmp/opencode").join(format!("r-php-embed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("www");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let executed = base.join("executed");
        let files: &[(&str, String)] = &[
            (
                "env.php",
                "<?php echo 'm=' . $_SERVER['REQUEST_METHOD'], \"\\n\";\n\
                 echo 'qs=' . $_SERVER['QUERY_STRING'], \"\\n\";\n\
                 echo 'x=' . ($_GET['x'] ?? ''), \"\\n\";\n\
                 echo 'c=' . ($_COOKIE['a'] ?? '') . '|' . ($_COOKIE['b'] ?? ''), \"\\n\";\n\
                 echo 'h=' . ($_SERVER['HTTP_X_TEST'] ?? ''), \"\\n\";\n\
                 echo 'sn=' . $_SERVER['SCRIPT_NAME'], \"\\n\";\n\
                 echo 'pself=' . $_SERVER['PHP_SELF'], \"\\n\";\n\
                 echo 'sf=' . basename($_SERVER['SCRIPT_FILENAME']), \"\\n\";\n\
                 echo 'ra=' . $_SERVER['REMOTE_ADDR'], \"\\n\";\n\
                 echo 'ru=' . $_SERVER['REQUEST_URI'], \"\\n\";\n"
                    .to_string(),
            ),
            (
                "post.php",
                "<?php echo 'a=' . ($_POST['a'] ?? ''), \"\\n\";\n\
                 echo 'b=' . ($_POST['b'] ?? ''), \"\\n\";\n"
                    .to_string(),
            ),
            (
                "raw.php",
                "<?php echo bin2hex(file_get_contents('php://input'));\n".to_string(),
            ),
            (
                "json.php",
                "<?php header('Content-Type: application/json'); echo file_get_contents('php://input');\n"
                    .to_string(),
            ),
            (
                "bin.php",
                "<?php echo \"\\x00\\xff\\x80\\r\\n\\r\\n\\x7f\";\n".to_string(),
            ),
            (
                "redir.php",
                "<?php header('Location: /ok.php'); http_response_code(302); exit;\n".to_string(),
            ),
            (
                "cookies.php",
                "<?php header('Set-Cookie: a=1; Path=/', false); header('Set-Cookie: b=2; Path=/', false); echo 'c';\n"
                    .to_string(),
            ),
            (
                "status.php",
                "<?php if (isset($_GET['s'])) { http_response_code((int)$_GET['s']); } echo 'st';\n".to_string(),
            ),
            ("ok.php", "<?php echo 'ok';\n".to_string()),
            (
                "head.php",
                "<?php echo 'body-for-head';\n".to_string(),
            ),
            (
                "marker.php",
                format!("<?php file_put_contents('{}', 'x'); echo 'ran';\n", executed.display()),
            ),
            (
                "upload.php",
                "<?php\n\
                 $f = $_FILES['up'] ?? null;\n\
                 echo 'count=' . count($_FILES), \"\\n\";\n\
                 echo 'name=' . ($f['name'] ?? '-'), \"\\n\";\n\
                 echo 'err=' . ($f['error'] ?? '-'), \"\\n\";\n\
                 echo 'size=' . ($f['size'] ?? '-'), \"\\n\";\n\
                 echo 'field=' . ($_POST['field1'] ?? '-'), \"\\n\";\n"
                    .to_string(),
            ),
        ];
        for (name, src) in files {
            std::fs::write(root.join(name), src).unwrap();
        }
        std::fs::write(base.join("secret.php"), format!("<?php file_put_contents('{}', 'x'); echo 'SECRET';\n", executed.display())).unwrap();
        std::os::unix::fs::symlink(base.join("secret.php"), root.join("evil.php")).unwrap();

        let cfg = ServerConfig {
            max_conns: 64,
            php_embed: true,
            php_docroot: Some(root),
            header_timeout: Duration::from_secs(5),
            body_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(5),
            ..ServerConfig::default()
        };
        let srv = Server::bind_with_pool(cfg, rphp_supervisor::Pool::new(0)).unwrap();
        let addr = srv.listener().unwrap().local_addr().unwrap();
        std::thread::spawn(move || srv.run());
        Fixture { addr, base }
    })
}

fn connect() -> TcpStream {
    let s = TcpStream::connect(fixture().addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s
}

fn exchange(req: &[u8]) -> Vec<u8> {
    let mut s = connect();
    s.write_all(req).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    out
}

fn status(resp: &[u8]) -> u16 {
    let end = resp.windows(2).position(|w| w == b"\r\n").unwrap_or(resp.len());
    String::from_utf8_lossy(&resp[..end])
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn split(resp: &[u8]) -> (String, Vec<u8>) {
    let at = resp.windows(4).position(|w| w == b"\r\n\r\n").expect("header end");
    (String::from_utf8_lossy(&resp[..at]).into_owned(), resp[at + 4..].to_vec())
}

/// Read exactly one Content-Length framed response from a persistent connection.
fn read_one(s: &mut TcpStream, expect_body: bool) -> (String, Vec<u8>) {
    let mut head = Vec::new();
    let mut one = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(s.read(&mut one).unwrap(), 1, "eof before end of headers");
        head.push(one[0]);
    }
    let text = String::from_utf8(head).unwrap();
    let cl = text
        .lines()
        .find_map(|l| l.strip_prefix("Content-Length: "))
        .map(|v| v.trim().parse::<usize>().unwrap())
        .unwrap_or(0);
    let mut body = vec![0u8; if expect_body { cl } else { 0 }];
    s.read_exact(&mut body).unwrap();
    (text, body)
}

fn executed() -> bool {
    fixture().base.join("executed").exists()
}

fn clear_executed() {
    let _ = std::fs::remove_file(fixture().base.join("executed"));
}

#[test]
fn get_query_cookies_headers_and_server_vars() {
    let resp = exchange(
        b"GET /env.php?x=1&y=2 HTTP/1.1\r\nHost: localhost\r\nCookie: a=one; b=two\r\nX-Test: hello\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status(&resp), 200, "{}", String::from_utf8_lossy(&resp));
    let (_, body) = split(&resp);
    let text = String::from_utf8_lossy(&body).to_string();
    assert!(text.contains("m=GET\n"), "{}", text);
    assert!(text.contains("qs=x=1&y=2\n"), "{}", text);
    assert!(text.contains("x=1\n"), "{}", text);
    assert!(text.contains("c=one|two\n"), "{}", text);
    assert!(text.contains("h=hello\n"), "{}", text);
    assert!(text.contains("sn=/env.php\n"), "{}", text);
    assert!(text.contains("pself=/env.php\n"), "{}", text);
    assert!(text.contains("sf=env.php\n"), "{}", text);
    assert!(text.contains("ra=127.0.0.1\n"), "{}", text);
    assert!(text.contains("ru=/env.php?x=1&y=2\n"), "{}", text);
}

#[test]
fn post_form_and_php_input_are_exact() {
    let form = b"a=1&b=two";
    let mut req = format!(
        "POST /post.php HTTP/1.1\r\nHost: x\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        form.len()
    )
    .into_bytes();
    req.extend_from_slice(form);
    let resp = exchange(&req);
    assert_eq!(status(&resp), 200);
    let (_, body) = split(&resp);
    let text = String::from_utf8_lossy(&body).to_string();
    assert!(text.contains("a=1\n") && text.contains("b=two\n"), "{}", text);

    let payload: Vec<u8> = (0u8..=255).collect();
    let mut req = format!(
        "POST /raw.php HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    )
    .into_bytes();
    req.extend_from_slice(&payload);
    let resp = exchange(&req);
    let (_, body) = split(&resp);
    let hex: String = payload.iter().map(|b| format!("{:02x}", b)).collect();
    assert_eq!(String::from_utf8_lossy(&body), hex);

    let json = br#"{"k":"v"}"#;
    let mut req = format!(
        "POST /json.php HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        json.len()
    )
    .into_bytes();
    req.extend_from_slice(json);
    let resp = exchange(&req);
    let (head, body) = split(&resp);
    assert!(head.to_ascii_lowercase().contains("content-type: application/json"), "{}", head);
    assert_eq!(body, json);
}

#[test]
fn multipart_upload_populates_files_and_post() {
    let boundary = "rphp-embed-boundary";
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
    let mut req = format!(
        "POST /upload.php HTTP/1.1\r\nHost: x\r\nContent-Type: multipart/form-data; boundary={}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        boundary,
        body.len()
    )
    .into_bytes();
    req.extend_from_slice(&body);
    let resp = exchange(&req);
    assert_eq!(status(&resp), 200, "{}", String::from_utf8_lossy(&resp));
    let (_, body) = split(&resp);
    let text = String::from_utf8_lossy(&body).to_string();
    for needle in [
        "count=1\n",
        "name=hello.txt\n",
        "err=0\n",
        "size=11\n",
        "field=value1\n",
    ] {
        assert!(text.contains(needle), "missing {:?} in:\n{}", needle, text);
    }
}

#[test]
fn binary_non_utf8_response_is_byte_exact() {
    let resp = exchange(b"GET /bin.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert_eq!(status(&resp), 200);
    let (_, body) = split(&resp);
    assert_eq!(body, b"\x00\xff\x80\r\n\r\n\x7f");
}

#[test]
fn status_location_and_exit() {
    let resp = exchange(b"GET /redir.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert_eq!(status(&resp), 302, "{}", String::from_utf8_lossy(&resp));
    let (head, body) = split(&resp);
    assert!(head.contains("Location: /ok.php"), "{}", head);
    assert!(body.is_empty());
}

#[test]
fn duplicate_set_cookie_lines_are_preserved() {
    let resp = exchange(b"GET /cookies.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    let (head, body) = split(&resp);
    assert_eq!(body, b"c");
    assert_eq!(head.matches("Set-Cookie: ").count(), 2, "{}", head);
    assert!(head.contains("Set-Cookie: a=1; Path=/"));
    assert!(head.contains("Set-Cookie: b=2; Path=/"));
}

#[test]
fn status_is_reset_between_requests() {
    let r1 = exchange(b"GET /status.php?s=418 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert_eq!(status(&r1), 418, "{}", String::from_utf8_lossy(&r1));
    let r2 = exchange(b"GET /status.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert_eq!(status(&r2), 200);
    assert_eq!(split(&r2).1, b"st");
}

#[test]
fn head_then_get_on_one_keepalive_connection() {
    let mut s = connect();
    s.write_all(b"HEAD /head.php HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let (h1, b1) = read_one(&mut s, false);
    assert!(h1.starts_with("HTTP/1.1 200 OK\r\n"), "{}", h1);
    assert!(h1.contains("Content-Length: 13\r\n"), "{}", h1);
    assert!(h1.contains("Connection: keep-alive\r\n"), "{}", h1);
    assert!(b1.is_empty());

    s.write_all(b"GET /head.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
    let (h2, b2) = read_one(&mut s, true);
    assert!(h2.contains("Connection: close"), "{}", h2);
    assert_eq!(b2, b"body-for-head");
}

#[test]
fn pipelined_post_body_is_consumed_exactly_then_next_request_served() {
    let mut s = connect();
    let body = b"hello-pipeline";
    let mut req = format!(
        "POST /raw.php HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    req.extend_from_slice(body);
    req.extend_from_slice(b"GET /ok.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    s.write_all(&req).unwrap();
    let (h1, b1) = read_one(&mut s, true);
    assert!(h1.contains("Connection: keep-alive"), "{}", h1);
    let hex: String = body.iter().map(|b| format!("{:02x}", b)).collect();
    assert_eq!(b1, hex.as_bytes());
    let (h2, b2) = read_one(&mut s, true);
    assert!(h2.contains("Connection: close"), "{}", h2);
    assert_eq!(b2, b"ok");
}

#[test]
fn malformed_and_escaping_requests_never_execute_the_script() {
    clear_executed();
    let cases: Vec<(&str, Vec<u8>, u16)> = vec![
        (
            "te_chunked",
            b"POST /marker.php HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".to_vec(),
            400,
        ),
        (
            "cl_and_te",
            b"POST /marker.php HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\nx".to_vec(),
            400,
        ),
        (
            "dup_cl",
            b"POST /marker.php HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\nx".to_vec(),
            400,
        ),
        (
            "oversize_cl",
            b"POST /marker.php HTTP/1.1\r\nHost: x\r\nContent-Length: 1048577\r\n\r\n".to_vec(),
            413,
        ),
        (
            "expect",
            b"POST /marker.php HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\nExpect: 100-continue\r\n\r\n".to_vec(),
            417,
        ),
        ("traversal", b"GET /../secret.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".to_vec(), 400),
        ("encoded_dotdot", b"GET /%2e%2e/secret.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".to_vec(), 400),
        ("encoded_slash", b"GET /%2fsecret.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".to_vec(), 400),
        ("symlink_escape", b"GET /evil.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".to_vec(), 403),
        ("bad_host", b"GET /marker.php HTTP/1.1\r\nHost: a b\r\n\r\n".to_vec(), 400),
    ];
    for (name, req, want) in &cases {
        let resp = exchange(req);
        assert_eq!(status(&resp), *want, "{}: {}", name, String::from_utf8_lossy(&resp));
        assert!(!executed(), "{}: script executed", name);
    }
}

#[test]
fn post_body_at_exact_limit_is_served() {
    let payload = vec![b'z'; 1024 * 1024];
    let mut req = format!(
        "POST /raw.php HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    )
    .into_bytes();
    req.extend_from_slice(&payload);
    let mut s = connect();
    s.write_all(&req).unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).unwrap();
    assert_eq!(status(&out), 200);
    assert_eq!(split(&out).1.len(), payload.len() * 2);
}

#[test]
fn healthz_and_lsapi_free_routes_still_work_beside_embed() {
    let resp = exchange(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert_eq!(status(&resp), 200);
    assert_eq!(split(&resp).1, b"alive");
}
