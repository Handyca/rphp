//! rphp-server — std-only HTTP front validation + routing (offline, no listener).
//!
//! Owns request validation and routing decisions only. No socket bind, no
//! process spawn, no unsafe. Cookie parsing is delegated to `rphp-cookie`.

// #![forbid(unsafe_code)]  // Relaxed for worker-pool fd passing (pre_exec). Unsafe is contained in worker_pool::Worker::spawn.

use rphp_supervisor::Pool;
use std::fmt;

mod docroot;
mod embed;
#[cfg(feature = "worker-pool")]
pub mod worker_pool;
mod cache;
mod websocket;
/// URL rewrite rules (opt-in via `ServerConfig::rewrite_rules` /
/// `RPHP_REWRITE_RULES`); regex rules need the `rewrites` feature.
mod rewrite;

/// Async HTTP/1.1 front server foundation (Tokio). Opt-in via the
/// `async-http` feature; a separate code path from the blocking thread-pool
/// server, delegating dispatch to the same sync handlers.
#[cfg(feature = "async-http")]
pub mod async_http;

/// TLS termination for the async front (feature `async-tls`).
#[cfg(feature = "async-tls")]
pub mod async_tls;

/// Bounded async PHP admission/backpressure (body + execution slots). Owned by
/// `Server` and used by the async front; the blocking front keeps its existing
/// dispatch path.
#[cfg(feature = "async-http")]
mod php_admission;

/// Async HTTP/2 front server (h2). Opt-in via the `http2` feature (implies
/// `async-http`); multiplexes request streams per connection and dispatches
/// them to the same sync handlers as every other front (`spawn_blocking`).
#[cfg(feature = "http2")]
pub mod http2;

/// QUIC transport foundation (quinn). Opt-in via the `quic` feature (implies
/// `async-http`): binds a QUIC endpoint with rustls TLS from PEM certs and
/// echoes bidirectional streams — the transport layer HTTP/3 would run on.
/// HTTP/3 framing itself is deferred (the `h3` crate is not available
/// offline); see src/quic.rs.
#[cfg(feature = "quic")]
pub mod quic;
#[cfg(feature = "http3")]
pub mod http3;

pub use websocket::{compute_accept_key, is_websocket_upgrade};

pub use rphp_cookie::{Cookie, ParseError, RawHeader, RequestCookies};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    MethodNotAllowed,
    /// Path missing or does not start with '/'.
    InvalidPath,
    PathMustStartSlash,
    PathTooLong,
    TooManyHeaders,
    HeaderNameTooLarge,
    HeaderValueTooLarge,
    ObsFold,
    CrlfInValue,
    CrlfInHeader,
    NulByte,
    InvalidHeader,
    HeaderTooLarge,
    AggregateHeaderBytesTooLarge,
    BadPercentEncoding,
    InvalidPercentEncoding,
    PercentDecoding,
    DecodedControl,
    DecodedSpace,
    EncodedSlash,
    EncodedDotDot,
    PathNormalization,
    DotSegmentEscape,
    MissingHost,
    DuplicateHost,
    InvalidHost,
    BadHost,
    /// Embedded-PHP body policy: any Transfer-Encoding is unsupported.
    UnsupportedTransferEncoding,
    /// Embedded-PHP body policy: Content-Length is not a plain decimal value.
    BadContentLength,
    /// Embedded-PHP body policy: declared Content-Length exceeds the cap (413).
    BodyTooLarge,
    /// Embedded-PHP body policy: any Expect header (417; never read body).
    ExpectationFailed,
}

/// Body framing policy applied by request validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyMode {
    /// Original LSAPI/routing policy: no body parsing; POST with nonzero CL rejected.
    Legacy,
    /// Embedded PHP: bounded Content-Length body after strict framing checks.
    Embedded { max_body: usize },
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}

impl std::error::Error for ValidationError {}

/// Compatibility alias for callers using a more generic error name.
pub type ServerError = ValidationError;
pub type RequestError = ValidationError;
pub type ValidateError = ValidationError;
pub type HttpError = ValidationError;

/// Maximum request path length in bytes.
pub const MAX_PATH_LEN: usize = 2048;
pub const MAX_PATH_BYTES: usize = 2048;
/// Maximum number of request headers.
pub const MAX_HEADERS: usize = 100;
/// Maximum byte length for a single header name or value.
pub const MAX_HEADER_BYTES: usize = 8 * 1024;
pub const MAX_HEADER_LEN: usize = MAX_HEADER_BYTES;

pub type Header = (String, String);

/// HTTP front request. `raw_cookie` reuses `rphp_cookie::RawHeader`; this crate
/// performs no private cookie parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request<'a> {
    pub method: String,
    pub path: String,
    /// Raw request URI exactly as supplied by the client (path + optional query).
    pub request_uri: String,
    pub headers: Vec<(String, String)>,
    pub raw_cookie: Option<RawHeader<'a>>,
}

impl<'a> Request<'a> {
    pub fn new(method: impl Into<String>, path: impl Into<String>) -> Self {
        let path = path.into();
        Self {
            method: method.into(),
            request_uri: path.clone(),
            path,
            headers: Vec::new(),
            raw_cookie: None,
        }
    }

    pub fn with_cookie(mut self, raw: RawHeader<'a>) -> Self {
        self.raw_cookie = Some(raw);
        self
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        self.validate_with(BodyMode::Legacy).map(|_| ())
    }

    /// Validate with an explicit body policy. Returns the declared Content-Length
    /// (0 when absent; always 0 under `BodyMode::Legacy`).
    pub(crate) fn validate_with(&self, mode: BodyMode) -> Result<usize, ValidationError> {
        // Method allowlist.
        match self.method.as_str() {
            "GET" | "HEAD" | "POST" => {}
            _ => return Err(ValidationError::MethodNotAllowed),
        }

        // Path constraints.
        if self.path.is_empty() || !self.path.starts_with('/') {
            return Err(ValidationError::PathMustStartSlash);
        }
        if self.path.len() > MAX_PATH_LEN {
            return Err(ValidationError::PathTooLong);
        }
        if self.path.bytes().any(|b| b == 0) {
            return Err(ValidationError::NulByte);
        }
        if self.path.contains('\r') || self.path.contains('\n') {
            return Err(ValidationError::CrlfInValue);
        }
        // aggregate path policy (percent-decode, dot-segment normalization)
        let _ = normalize_path(&self.path)?;

        // Header constraints.
        if self.headers.len() > MAX_HEADERS {
            return Err(ValidationError::TooManyHeaders);
        }
        for (name, value) in &self.headers {
            if name.len() > MAX_HEADER_BYTES {
                return Err(ValidationError::HeaderNameTooLarge);
            }
            if value.len() > MAX_HEADER_BYTES {
                return Err(ValidationError::HeaderValueTooLarge);
            }
            // CRLF in values.
            if value.contains('\r') || value.contains('\n') {
                return Err(ValidationError::CrlfInValue);
            }
            if name.contains('\r') || name.contains('\n') {
                return Err(ValidationError::CrlfInHeader);
            }
            // NUL bytes.
            if name.bytes().any(|b| b == 0) || value.bytes().any(|b| b == 0) {
                return Err(ValidationError::NulByte);
            }
            // obs-fold: CRLF followed by SP or HTAB.
            if value.contains("\r\n ") || value.contains("\r\n\t") {
                return Err(ValidationError::ObsFold);
            }
            if name.contains("\r\n ") || name.contains("\r\n\t") {
                return Err(ValidationError::ObsFold);
            }
        }

        // Aggregate header byte budget (names + values), reject (no truncation).
        let total_header_bytes: usize = self.headers.iter().map(|(n, v)| n.len() + v.len()).sum();
        if total_header_bytes > 32 * 1024 {
            return Err(ValidationError::HeaderTooLarge);
        }

        // Body policy.
        let body_len = match mode {
            BodyMode::Legacy => {
                // Header uniqueness + body policy (no body parsing supported yet).
                let mut cl_count = 0usize;
                let mut te_count = 0usize;
                let mut content_length = 0usize;
                let mut has_cl = false;
                let mut has_te = false;
                for (name, value) in &self.headers {
                    if name.eq_ignore_ascii_case("content-length") {
                        cl_count += 1;
                        if cl_count > 1 {
                            return Err(ValidationError::InvalidHeader);
                        }
                        let n = value.trim().parse::<usize>().map_err(|_| ValidationError::InvalidHeader)?;
                        content_length = n;
                        has_cl = true;
                    }
                    if name.eq_ignore_ascii_case("transfer-encoding") {
                        te_count += 1;
                        if te_count > 1 {
                            return Err(ValidationError::InvalidHeader);
                        }
                        has_te = true;
                        let v = value.trim().to_ascii_lowercase();
                        if v != "identity" && v != "none" {
                            return Err(ValidationError::InvalidHeader);
                        }
                    }
                }
                if has_cl && has_te {
                    return Err(ValidationError::InvalidHeader);
                }
                // Body not supported on LSAPI: reject POST carrying a nonzero Content-Length.
                if self.method.eq_ignore_ascii_case("post") && has_cl && content_length != 0 {
                    return Err(ValidationError::InvalidHeader);
                }
                0
            }
            BodyMode::Embedded { max_body } => {
                // Strict: no Transfer-Encoding at all, exactly one plain-decimal
                // Content-Length, no Expect (we never send 100-continue).
                let mut cl_count = 0usize;
                let mut cl: Option<usize> = None;
                for (name, value) in &self.headers {
                    if name.eq_ignore_ascii_case("transfer-encoding") {
                        return Err(ValidationError::UnsupportedTransferEncoding);
                    }
                    if name.eq_ignore_ascii_case("expect") {
                        return Err(ValidationError::ExpectationFailed);
                    }
                    if name.eq_ignore_ascii_case("content-length") {
                        cl_count += 1;
                        if cl_count > 1 {
                            return Err(ValidationError::InvalidHeader);
                        }
                        let v = value.trim_matches(|c| c == ' ' || c == '\t');
                        if v.is_empty() || v.len() > 19 || !v.bytes().all(|b| b.is_ascii_digit()) {
                            return Err(ValidationError::BadContentLength);
                        }
                        let n: usize = v.parse().map_err(|_| ValidationError::BadContentLength)?;
                        cl = Some(n);
                    }
                }
                let n = cl.unwrap_or(0);
                if n > max_body {
                    return Err(ValidationError::BodyTooLarge);
                }
                n
            }
        };

        // Host required exactly once.
        let host_headers: Vec<&(String, String)> = self
            .headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case("host"))
            .collect();
        if host_headers.is_empty() {
            return Err(ValidationError::MissingHost);
        }
        if host_headers.len() > 1 {
            return Err(ValidationError::DuplicateHost);
        }
        let host_value = &host_headers[0].1;
        if host_value.is_empty() {
            return Err(ValidationError::InvalidHost);
        }
        for b in host_value.bytes() {
            let ok = b.is_ascii_alphanumeric()
                || matches!(b, b'.' | b'-' | b':' | b'[' | b']' | b'_');
            if !ok {
                return Err(ValidationError::InvalidHost);
            }
        }

        Ok(body_len)
    }

    pub fn is_valid(&self) -> bool {
        self.validate().is_ok()
    }

    /// Primary routing entrypoint.
    pub fn route(&self, pool: &mut Pool) -> Response {
        self.route_core(pool)
    }

    fn route_core(&self, pool: &mut Pool) -> Response {
        if let Err(_) = self.validate() {
            return Response {
                status: 400,
                status_code: 400,
                code: 400,
                body: "bad request".to_string(),
                method: self.method.clone(),
                path: self.path.clone(),
                request_uri: self.request_uri.clone(),
                normalized_path: normalize_path(&self.path).unwrap_or_else(|_| self.path.clone()),
                header_count: self.headers.len(),
                lsapi_env: Vec::new(),
                lsapi_pairs: Vec::new(),
                extra_headers: Vec::new(),
            };
        }
        let normalized = normalize_path(&self.path).unwrap_or_else(|_| self.path.clone());
        match normalized.as_str() {
            "/healthz" => Response {
                status: 200,
                status_code: 200,
                code: 200,
                body: "alive".to_string(),
                method: self.method.clone(),
                path: normalize_path(&self.path).unwrap_or_else(|_| self.path.clone()),
                request_uri: self.request_uri.clone(),
                normalized_path: normalize_path(&self.path).unwrap_or_else(|_| self.path.clone()),
                header_count: self.headers.len(),
                lsapi_env: Vec::new(),
                lsapi_pairs: Vec::new(),
                extra_headers: Vec::new(),
            },
            "/readyz" => {
                if pool.acquire_idle().is_some() {
                    Response {
                        status: 200,
                        status_code: 200,
                        code: 200,
                        body: "ready".to_string(),
                        method: self.method.clone(),
                        path: normalize_path(&self.path).unwrap_or_else(|_| self.path.clone()),
                        request_uri: self.request_uri.clone(),
                        normalized_path: normalize_path(&self.path).unwrap_or_else(|_| self.path.clone()),
                        header_count: self.headers.len(),
                        lsapi_env: Vec::new(),
                        lsapi_pairs: Vec::new(),
                        extra_headers: Vec::new(),
                    }
                } else {
                    Response {
                        status: 503,
                        status_code: 503,
                        code: 503,
                        body: "not ready".to_string(),
                        method: self.method.clone(),
                        path: normalize_path(&self.path).unwrap_or_else(|_| self.path.clone()),
                        request_uri: self.request_uri.clone(),
                        normalized_path: normalize_path(&self.path).unwrap_or_else(|_| self.path.clone()),
                        header_count: self.headers.len(),
                        lsapi_env: Vec::new(),
                        lsapi_pairs: Vec::new(),
                        extra_headers: Vec::new(),
                    }
                }
            }
            "/metrics" => Response {
                status: 200,
                status_code: 200,
                code: 200,
                body: metrics().render(),
                method: self.method.clone(),
                path: normalize_path(&self.path).unwrap_or_else(|_| self.path.clone()),
                request_uri: self.request_uri.clone(),
                normalized_path: normalize_path(&self.path).unwrap_or_else(|_| self.path.clone()),
                header_count: self.headers.len(),
                lsapi_env: Vec::new(),
                lsapi_pairs: Vec::new(),
                extra_headers: Vec::new(),
            },
            _ => {
                let pairs: Vec<(String, String)> = {
                    let mut v = Vec::new();
                    v.push(("REQUEST_METHOD".to_string(), self.method.clone()));
                    // Raw request URI as received; PHP sees the original client target.
                    v.push(("REQUEST_URI".to_string(), self.request_uri.clone()));
                    // Normalized path PHP should route on (dot-segments resolved).
                    v.push(("PATH_INFO".to_string(), normalized.clone()));
                    v.push(("NORMALIZED_PATH".to_string(), normalized.clone()));
                    v.push(("HTTP_X_HEADER_COUNT".to_string(), self.headers.len().to_string()));
                    v
                };
                // LSAPI env mapping stub: encode using rphp-lsapi helpers, no socket.
                let byte_pairs: Vec<(Vec<u8>, Vec<u8>)> =
                    pairs.iter().map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec())).collect();
                let env_bytes = rphp_lsapi::encode_env_block(&byte_pairs).unwrap_or_default();

                Response {
                    status: 404,
                    status_code: 404,
                    code: 404,
                    body: "not found".to_string(),
                    method: self.method.clone(),
                    path: normalize_path(&self.path).unwrap_or_else(|_| self.path.clone()),
                    request_uri: self.request_uri.clone(),
                    normalized_path: normalize_path(&self.path).unwrap_or_else(|_| self.path.clone()),
                    header_count: self.headers.len(),
                    lsapi_env: env_bytes,
                    lsapi_pairs: pairs,
                    extra_headers: Vec::new(),
                }
            }
        }
    }

    /// Cookie view reusing the single `RequestCookies` type from rphp-cookie.
    pub fn cookies(&self) -> Option<Result<RequestCookies<'a>, rphp_cookie::ParseError>> {
        self.raw_cookie.map(|raw| raw.parse())
    }

    pub fn request_cookies(&self) -> Option<Result<RequestCookies<'a>, rphp_cookie::ParseError>> {
        self.cookies()
    }

    pub fn parse_cookies(&self) -> Option<Result<RequestCookies<'a>, rphp_cookie::ParseError>> {
        self.cookies()
    }
}

impl<'a> Request<'a> {
    // Lifetime-neutral constructors for static cookie strings.

    pub fn normalized_path(&self) -> Result<String, ValidationError> {
        normalize_path(&self.path)
    }
}

/// Convenience for free-function style routing.
pub fn route(request: &Request<'_>, pool: &mut Pool) -> Response {
    request.route(pool)
}

pub fn validate_request(request: &Request<'_>) -> Result<(), ValidationError> {
    request.validate()
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub status_code: u16,
    pub code: u16,
    pub body: String,
    pub method: String,
    pub path: String,
    pub request_uri: String,
    pub normalized_path: String,
    pub header_count: usize,
    pub lsapi_env: Vec<u8>,
    pub lsapi_pairs: Vec<(String, String)>,
    extra_headers: Vec<(String, String)>,
}

impl Response {
    pub fn status(&self) -> u16 {
        self.status
    }
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

impl Response {
    /// Validated view of extra headers (read-only). Headers are only ever set
    /// through `set_extra_headers`, which rejects CRLF/control injection.
    pub fn extra_headers(&self) -> &[(String, String)] {
        &self.extra_headers
    }

    /// Set extra headers after validating each name/value for CRLF, NUL, and
    /// control bytes. Returns an error (and leaves the field unchanged) on
    /// any unsafe value.
    pub fn set_extra_headers(&mut self, headers: Vec<(String, String)>) -> Result<(), ValidationError> {
        for (k, v) in &headers {
            if k.is_empty() || k.bytes().any(|b| b < 0x21 || b == 0x7f || b == b':' || b == b'\r' || b == b'\n')
                || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
                return Err(ValidationError::InvalidHeader);
            }
        }
        self.extra_headers = headers;
        Ok(())
    }
}

impl PartialEq<u16> for Response {
    fn eq(&self, other: &u16) -> bool {
        self.status == *other
    }
}

impl PartialEq<Response> for u16 {
    fn eq(&self, other: &Response) -> bool {
        *self == other.status
    }
}

impl PartialEq for Response {
    fn eq(&self, other: &Self) -> bool {
        self.status == other.status
            && self.body == other.body
            && self.method == other.method
            && self.path == other.path
            && self.header_count == other.header_count
    }
}

impl Eq for Response {}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use super::*;
    use rphp_supervisor::Child;

    fn child_pool() -> Pool {
        let mut pool = Pool::new(1);
        pool.children.push(Child::idle(1, 5));
        pool
    }

    #[test]
    fn smoke() {
        assert!(true);
    }


    #[test]
    fn method_reject() {
        let mut req = Request::new("PUT", "/x");
        req.headers = vec![("Host".into(), "localhost".into())];
        assert!(req.validate().is_err());
        req.method = "GET".into();
        assert!(req.validate().is_ok());
    }

    #[test]
    fn path_cap() {
        let mut req = Request::new("GET", "/".to_string() + &"a".repeat(2048));
        req.headers = vec![("Host".into(), "localhost".into())];
        assert!(req.validate().is_err());
        req.path = "/ok".into();
        req.headers = vec![("Host".into(), "localhost".into())];
        assert!(req.validate().is_ok());
    }

    #[test]
    fn header_cap() {
        let mut req = Request::new("GET", "/x");
        req.headers = (0..101).map(|i| (format!("h{}", i), "v".into())).collect();
        req.headers.push(("Host".into(), "localhost".into()));
        assert!(req.validate().is_err());
        req.headers = vec![("h".into(), "v".repeat(9000)), ("Host".into(), "localhost".into())];
        assert!(req.validate().is_err());
    }

    #[test]
    fn obsfold_crlf_nul() {
        let mut req = Request::new("GET", "/x");
        req.headers = vec![("h".into(), "a\r\n b".into()), ("Host".into(), "localhost".into())];
        assert!(req.validate().is_err());
        req.headers = vec![("h".into(), "a\0b".into()), ("Host".into(), "localhost".into())];
        assert!(req.validate().is_err());
        req.headers = vec![("h".into(), "a\r\nb".into()), ("Host".into(), "localhost".into())];
        assert!(req.validate().is_err());
    }

    #[test]
    fn metrics_route() {
        let mut req = Request::new("GET", "/metrics");
        req.headers = vec![("Host".into(), "localhost".into())];
        let mut pool = child_pool();
        let resp = req.route(&mut pool);
        assert_eq!(resp, 200);
        assert!(resp.body.contains("requests_total") || !resp.body.is_empty());
    }
    #[test]
    fn hsts_render() {
        let plain = render_response(200, "OK", "alive", &[], false);
        let s = String::from_utf8(plain).unwrap();
        assert!(!s.contains("Strict-Transport-Security"));
        let extra = vec![("X-Test".to_string(), "1".to_string())];
        let secured = render_response(200, "OK", "alive", &extra, true);
        let s = String::from_utf8(secured).unwrap();
        assert!(s.contains("X-Test: 1\r\n"));
        assert!(s.contains("Strict-Transport-Security: max-age=63072000; includeSubDomains\r\n"));
        assert!(ServerConfig::default().hsts == false);
    }

    #[test]
    fn healthz() {
        let mut req = Request::new("GET", "/healthz");
        req.headers = vec![("Host".into(), "localhost".into())];
        assert!(req.validate().is_ok());
        let mut pool = child_pool();
        let resp = req.route(&mut pool);
        assert_eq!(resp, 200);
    }

    #[test]
    fn readyz() {
        let mut req = Request::new("GET", "/readyz");
        req.headers = vec![("Host".into(), "localhost".into())];
        assert!(req.validate().is_ok());
        // 200 path
        let mut pool = child_pool();
        let resp = req.route(&mut pool);
        assert_eq!(resp, 200);
        // 503 path
        let mut pool2 = Pool::new(1);
        let resp2 = req.route(&mut pool2);
        assert_eq!(resp2, 503);
    }

    #[test]
    fn cookie_single_type() {
        let raw = RawHeader::new("session=abc; theme=light");
        let rc = raw.parse().unwrap();
        assert_eq!(rc.get("session"), Some("abc"));
        let mut req = Request::new("GET", "/x").with_cookie(raw);
        req.headers = vec![("Host".into(), "localhost".into())];
        let parsed = req.cookies().unwrap().unwrap();
        assert_eq!(parsed, rc);
    }

    #[test]
    fn listener_bind_ok() {
        let cfg = ServerConfig::default();
        let listener = cfg.bind().unwrap();
        assert!(listener.local_addr().unwrap().ip().is_loopback());
    }

    #[test]
    fn listener_drain() {
        let cfg = ServerConfig::default();
        let srv = Server::bind(cfg).unwrap();
        assert!(!srv.is_draining());
        srv.drain();
        assert!(srv.is_draining());
        let l = ServerConfig::default().bind().unwrap();
        assert!(!srv.accept_one(&l).unwrap());
    }

    #[test]
    fn listener_over_cap_reject() {
        let cfg = ServerConfig { max_conns: 1, header_timeout: std::time::Duration::from_millis(50), ..ServerConfig::default() };
        let srv = Server::bind(cfg).unwrap();
        let addr = srv.listener().unwrap().local_addr().unwrap();
        let srv2 = srv.clone();
        let _handle = std::thread::spawn(move || srv2.run());
        let _hold = std::net::TcpStream::connect(addr).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let mut second = std::net::TcpStream::connect(addr).unwrap();
        second.set_read_timeout(Some(std::time::Duration::from_millis(200))).unwrap();
        let mut buf = [0u8; 1];
        let r = second.read(&mut buf);
        assert!(r.is_err() || r.map(|n| n == 0).unwrap_or(false));
        srv.drain();
    }

    #[test]
    fn listener_timeout_config() {
        let cfg = ServerConfig { header_timeout: std::time::Duration::from_millis(10), ..ServerConfig::default() };
        let listener = cfg.bind().unwrap();
        let addr = listener.local_addr().unwrap();
        let stream = std::net::TcpStream::connect(addr).unwrap();
        // set timeouts the same way server does
        let _ = stream.set_read_timeout(Some(cfg.header_timeout));
        let _ = stream.set_write_timeout(Some(cfg.idle_timeout));
        assert!(stream.read_timeout().unwrap().is_some());
    }

    /// End-to-end response-cache revalidation over loopback: first GET stores
    /// the response with ETag/Last-Modified + Cache-Control: max-age; a
    /// conditional GET is answered with 304 (no body); a mismatching validator
    /// serves the full cached response again.
    #[test]
    fn static_cache_conditional_requests() {
        let dir = std::env::temp_dir().join(format!("rphp-cache-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello.txt"), b"hello cache").unwrap();

        let cfg = ServerConfig {
            cache_enabled: true,
            php_docroot: Some(dir.clone()),
            ..ServerConfig::default()
        };
        let srv = Server::bind(cfg).unwrap();
        let addr = srv.listener().unwrap().local_addr().unwrap();
        let srv2 = srv.clone();
        let _handle = std::thread::spawn(move || srv2.run());

        fn roundtrip(addr: std::net::SocketAddr, request: &str) -> (u16, String, Vec<u8>) {
            use std::io::{Read as _, Write as _};
            let mut s = std::net::TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(std::time::Duration::from_millis(500))).ok();
            write!(s, "{}", request).unwrap();
            s.flush().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            loop {
                match s.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    Err(_) => break,
                }
            }
            let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(buf.len());
            let head_text = String::from_utf8_lossy(&buf[..split]).to_string();
            let status: u16 = head_text
                .lines()
                .next()
                .unwrap_or("")
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let body = if split + 4 <= buf.len() { buf[split + 4..].to_vec() } else { Vec::new() };
            (status, head_text, body)
        }

        // 1st request: full 200 with validators + Cache-Control: max-age.
        let (st1, head1, body1) =
            roundtrip(addr, "GET /hello.txt HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert_eq!(st1, 200);
        assert_eq!(body1, b"hello cache".to_vec());
        let etag_line = head1.lines().find(|l| l.to_lowercase().starts_with("etag:")).expect("ETag stored/served");
        let etag = etag_line.split_once(':').unwrap().1.trim().to_string();
        assert!(etag.starts_with('"'), "quoted ETag, got: {etag}");
        let lm_line = head1.lines().find(|l| l.to_lowercase().starts_with("last-modified:")).expect("Last-Modified");

        // 2nd request: If-None-Match matching the stored ETag -> 304, no body.
        let (st2, head2, body2) = roundtrip(
            addr,
            &format!("GET /hello.txt HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {}\r\n\r\n", etag),
        );
        assert_eq!(st2, 304);
        assert!(body2.is_empty(), "304 must not carry a body");
        assert!(head2.lines().any(|l| l.to_lowercase().starts_with("etag:")));
        // 304 replies carry cache guidance for the client's stored copy.
        assert!(head2.lines().any(|l| l.to_lowercase().starts_with("cache-control: max-age=")));

        // 3rd request: If-Modified-Since equal to Last-Modified -> 304.
        let lm = lm_line.split_once(':').unwrap().1.trim().to_string();
        let (st3, _, body3) = roundtrip(
            addr,
            &format!("GET /hello.txt HTTP/1.1\r\nHost: localhost\r\nIf-Modified-Since: {}\r\n\r\n", lm),
        );
        assert_eq!(st3, 304);
        assert!(body3.is_empty());

        // 4th request: mismatching validator -> full cached response again,
        // served with a fresh Cache-Control: max-age.
        let (st4, head4, body4) = roundtrip(
            addr,
            "GET /hello.txt HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: \"bogus\"\r\n\r\n",
        );
        assert_eq!(st4, 200);
        assert_eq!(body4, b"hello cache".to_vec());
        assert!(head4.lines().any(|l| l.to_lowercase().starts_with("cache-control: max-age=")));

        srv.drain();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---- byte-level request-line + header splitter ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawParts<'a> {
    pub request_line: &'a [u8],
    pub method: &'a [u8],
    pub target: &'a [u8],
    pub path: &'a [u8],
    pub version: &'a [u8],
    pub headers: Vec<(&'a [u8], &'a [u8])>,
    pub header_lines: Vec<&'a [u8]>,
    pub raw_headers: Vec<&'a [u8]>,
}

pub type RawRequestParts<'a> = RawParts<'a>;
pub type RequestParts<'a> = RawParts<'a>;
pub type HttpParts<'a> = RawParts<'a>;
pub type ParsedRequestHead<'a> = RawParts<'a>;
pub type RequestHead<'a> = RawParts<'a>;
pub type RawRequest<'a> = RawParts<'a>;
pub type RawRequestHead<'a> = RawParts<'a>;

fn trim_ascii_bytes(b: &[u8]) -> &[u8] {
    let start = b.iter().position(|x| !matches!(x, b' ' | b'\t')).unwrap_or(b.len());
    let mut end = b.len();
    while end > start && matches!(b[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    &b[start..end]
}

fn validate_request_bytes(input: &[u8]) -> Result<(), ValidationError> {
    if input.contains(&0) {
        return Err(ValidationError::NulByte);
    }
    // bare CR / LF detection
    for (i, b) in input.iter().enumerate() {
        if *b == b'\n' {
            if i == 0 || input[i - 1] != b'\r' {
                return Err(ValidationError::CrlfInHeader);
            }
        }
        if *b == b'\r' {
            if i + 1 >= input.len() || input[i + 1] != b'\n' {
                return Err(ValidationError::CrlfInHeader);
            }
        }
    }
    // obs-fold reject
    if input.windows(3).any(|w| w == b"\r\n " || w == b"\r\n\t") {
        return Err(ValidationError::ObsFold);
    }
    if !input.ends_with(b"\r\n\r\n") {
        return Err(ValidationError::InvalidHeader);
    }
    Ok(())
}

fn build_raw_parts<'a>(input: &'a [u8]) -> Result<RawParts<'a>, ValidationError> {
    validate_request_bytes(input)?;
    let end = input
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or(ValidationError::InvalidHeader)?;
    let head = &input[..end];
    let mut parts_iter = head.split(|b| *b == b'\n');
    let request_line_raw = parts_iter.next().ok_or(ValidationError::InvalidHeader)?;
    let request_line = request_line_raw.strip_suffix(b"\r").unwrap_or(request_line_raw);

    let mut header_lines = Vec::new();
    for l in parts_iter {
        if l.is_empty() {
            continue;
        }
        let l = l.strip_suffix(b"\r").unwrap_or(l);
        header_lines.push(l);
    }

    let mut rl_parts = request_line.splitn(3, |b| *b == b' ');
    let method = rl_parts.next().ok_or(ValidationError::InvalidHeader)?;
    let target = rl_parts.next().ok_or(ValidationError::InvalidPath)?;
    let version = rl_parts.next().ok_or(ValidationError::InvalidHeader)?;
    let path = target;

    let mut headers = Vec::new();
    let mut raw_headers = Vec::new();
    for line in &header_lines {
        raw_headers.push(*line);
        let colon = line.iter().position(|b| *b == b':').ok_or(ValidationError::InvalidHeader)?;
        let name = trim_ascii_bytes(&line[..colon]);
        let value = trim_ascii_bytes(&line[colon + 1..]);
        if name.is_empty() {
            return Err(ValidationError::InvalidHeader);
        }
        headers.push((name, value));
    }

    Ok(RawParts {
        request_line,
        method,
        target,
        path,
        version,
        headers,
        header_lines,
        raw_headers,
    })
}


/// Reconstruct an HTTP/1.1-style request head from an HTTP/2 or HTTP/3
/// request, so the existing byte-level gate parses it unchanged.
///
/// `:authority` fills `Host` when the client sent no explicit one. Framing and
/// connection-class fields are dropped: both transports own framing themselves.
/// `None` when there is no routable target (CONNECT, missing `:path`).
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) fn head_from_http_request<T>(request: &http::Request<T>) -> Option<Vec<u8>> {
    let uri = request.uri();
    let target = uri.path_and_query()?.as_str();
    let mut head = format!("{} {} HTTP/1.1\r\n", request.method().as_str(), target);
    let mut has_host = false;
    for (name, value) in request.headers() {
        let name = name.as_str();
        if name.eq_ignore_ascii_case("host") {
            has_host = true;
        }
        if matches!(
            name,
            "content-length"
                | "transfer-encoding"
                | "connection"
                | "keep-alive"
                | "upgrade"
                | "te"
                | "trailer"
                | "proxy-connection"
        ) {
            continue;
        }
        head.push_str(name);
        head.push_str(": ");
        head.push_str(&String::from_utf8_lossy(value.as_bytes()));
        head.push_str("\r\n");
    }
    if !has_host {
        if let Some(authority) = uri.authority() {
            head.push_str(&format!("Host: {}\r\n", authority));
        }
    }
    head.push_str("\r\n");
    Some(head.into_bytes())
}

/// Insert a `Content-Length` header into a reconstructed head.
///
/// HTTP/2 and HTTP/3 carry framing outside the field list, but the sync PHP
/// backends read the declared body length from the head. Without this a POST
/// over those transports would deliver an empty body.
#[cfg(any(feature = "http2", feature = "http3"))]

/// Split a rendered HTTP/1.1 response into status, headers and body for the
/// HTTP/2/3 transports. Connection-class fields are dropped: both transports
/// own framing, and RFC 9113 forbids them.
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) fn split_rendered_response(bytes: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let (head, body) = match bytes.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(i) => (&bytes[..i], bytes[i + 4..].to_vec()),
        None => (bytes, Vec::new()),
    };
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let code = lines
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);
    let mut headers = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let name = name.trim();
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "connection" | "keep-alive" | "transfer-encoding" | "upgrade" | "proxy-connection"
        ) {
            continue;
        }
        headers.push((name.to_string(), value.trim().to_string()));
    }
    (code, headers, body)
}

#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) fn head_with_content_length(head: &[u8], len: usize) -> Vec<u8> {
    match head.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(end) => {
            let mut out = Vec::with_capacity(head.len() + 32);
            out.extend_from_slice(&head[..end]);
            out.extend_from_slice(format!("\r\nContent-Length: {}", len).as_bytes());
            out.extend_from_slice(b"\r\n\r\n");
            out
        }
        // Not a head this crate produced: hand it back untouched so the gate
        // answers its canonical rejection.
        None => head.to_vec(),
    }
}

pub fn split_request<'a>(input: &'a [u8]) -> Result<RawParts<'a>, ValidationError> {
    build_raw_parts(input)
}

impl<'a> Request<'a> {
    /// Build a request from already-parsed parts.
    ///
    /// Splitting the head is the expensive part (a full byte scan plus a
    /// `Vec` of header slices), so callers that already hold the parsed
    /// parts reuse them instead of re-splitting the same bytes.
    fn from_parts(parts: &RawParts<'a>) -> Result<Self, ValidationError> {
        let method = String::from_utf8(parts.method.to_vec())
            .map_err(|_| ValidationError::InvalidHeader)?;
        let target = String::from_utf8(parts.target.to_vec())
            .map_err(|_| ValidationError::InvalidHeader)?;
        let (raw_path, _query) = split_path_query(&target);
        let path = normalize_path(raw_path)?;
        let request_uri = target;
        let mut headers = Vec::with_capacity(parts.headers.len());
        for (n, v) in &parts.headers {
            let name = String::from_utf8(n.to_vec())
                .map_err(|_| ValidationError::InvalidHeader)?;
            let value = String::from_utf8(v.to_vec())
                .map_err(|_| ValidationError::InvalidHeader)?;
            headers.push((name, value));
        }
        Ok(Self { method, path, request_uri, headers, raw_cookie: None })
    }

    pub fn from_bytes(input: &'a [u8]) -> Result<Self, ValidationError> {
        let parts = build_raw_parts(input)?;
        Self::from_parts(&parts)
    }
    pub fn parse_bytes(input: &'a [u8]) -> Result<Self, ValidationError> {
        Self::from_bytes(input)
    }
    pub fn parse_request(input: &'a [u8]) -> Result<Self, ValidationError> {
        Self::from_bytes(input)
    }
}

// free-function aliases already? route etc.
// ---- path policy helpers ----

fn head_str_host(head: &[u8]) -> String {
    let s = std::str::from_utf8(head).unwrap_or("");
    for line in s.lines() {
        // ASCII case-insensitive prefix test: no lowercased copy per line.
        // The byte slice is used (not `line[..5]`) so a multi-byte character
        // can never split a char boundary.
        let b = line.as_bytes();
        if b.len() >= 5 && b[..5].eq_ignore_ascii_case(b"host:") {
            // The first five bytes are ASCII, so byte 5 is a char boundary.
            return line[5..].trim().to_string();
        }
    }
    String::new()
}

pub fn split_path_query(raw: &str) -> (&str, &str) {
    match raw.find('?') {
        Some(i) => (&raw[..i], &raw[i + 1..]),
        None => (raw, ""),
    }
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn percent_decode_path(input: &str) -> Result<String, ValidationError> {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut had_encoded_in_segment: Vec<bool> = Vec::new();
    // track encoded per segment approximately by scanning
    let mut seg_idx = 0;
    // First pass decode with per-segment encoded tracking already; simpler: record encoded when '%' seen.
    let mut current_segment_encoded = false;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(ValidationError::BadPercentEncoding);
            }
            let hi = hex_value(bytes[i + 1]).ok_or(ValidationError::InvalidPercentEncoding)?;
            let lo = hex_value(bytes[i + 2]).ok_or(ValidationError::InvalidPercentEncoding)?;
            let decoded = (hi << 4) | lo;
            if decoded == b'/' {
                return Err(ValidationError::EncodedSlash);
            }
            if decoded == b'\\' {
                return Err(ValidationError::EncodedSlash);
            }
            if decoded < 0x20 || decoded == 0x7f {
                return Err(ValidationError::DecodedControl);
            }
            if decoded == b' ' {
                return Err(ValidationError::DecodedSpace);
            }
            current_segment_encoded = true;
            out.push(decoded);
            i += 3;
        } else {
            let b = bytes[i];
            if b < 0x20 || b == 0x7f || b == b' ' {
                return Err(ValidationError::DecodedSpace);
            }
            out.push(b);
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'/' {
            // segment boundary: record
            if seg_idx < had_encoded_in_segment.len() {
                had_encoded_in_segment[seg_idx] = current_segment_encoded;
            }
            seg_idx += 1;
            current_segment_encoded = false;
        }
    }
    // final segment
    if seg_idx < had_encoded_in_segment.len() {
        had_encoded_in_segment[seg_idx] = current_segment_encoded;
    }
    let decoded = String::from_utf8(out).map_err(|_| ValidationError::InvalidPath)?;
    // Reject encoded '..' escapes that survive as dot segments.
    let dec_segs: Vec<&str> = decoded.split('/').collect();
    for (idx, seg) in dec_segs.iter().enumerate() {
        if *seg == ".." {
            let original_had_percent = idx < had_encoded_in_segment.len() && had_encoded_in_segment[idx];
            if original_had_percent {
                return Err(ValidationError::EncodedDotDot);
            }
        }
    }
    let _ = ();
    Ok(decoded)
}

pub fn normalize_path(raw: &str) -> Result<String, ValidationError> {
    if raw.is_empty() || !raw.starts_with('/') {
        return Err(ValidationError::PathMustStartSlash);
    }
    if raw.len() > MAX_PATH_LEN {
        return Err(ValidationError::PathTooLong);
    }
    if raw.bytes().any(|b| b == 0) {
        return Err(ValidationError::NulByte);
    }
    let (raw_path, _query) = split_path_query(raw);
    // reject SP/CTL in raw path (query not decoded here).
    for &b in raw_path.as_bytes() {
        if b < 0x20 || b == 0x7f || b == b' ' {
            return Err(ValidationError::DecodedSpace);
        }
    }
    let decoded = percent_decode_path(raw_path)?;
    // normalize dot segments per RFC 3986
    let mut output: Vec<String> = Vec::new();
    for seg in decoded.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if output.is_empty() {
                return Err(ValidationError::DotSegmentEscape);
            }
            output.pop();
        } else {
            output.push(seg.to_string());
        }
    }
    let mut result = String::from("/");
    if !output.is_empty() {
        result.push_str(&output.join("/"));
    }
    Ok(result)
}

// aliases
pub fn validate_path(raw: &str) -> Result<String, ValidationError> {
    normalize_path(raw)
}
pub fn sanitize_path(raw: &str) -> Result<String, ValidationError> {
    normalize_path(raw)
}
pub fn decode_path(raw: &str) -> Result<String, ValidationError> {
    percent_decode_path(raw)
}
pub fn percent_decode(input: &str) -> Result<String, ValidationError> {
    percent_decode_path(input)
}


// ---- minimal threaded front server (TLS terminates upstream) ----
//
// TLS terminates upstream: this crate speaks plaintext HTTP on loopback/UDS.
// UDS 0700 + peercred is a TODO and fails closed: no peercred checks are
// implemented here, so untrusted local callers must not be admitted by
// callers until that support lands.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::sync::OnceLock;
use std::time::Duration;

/// Lower bound for the derived worker-thread count.
pub const MIN_WORKER_THREADS: usize = 8;
/// Upper bound for the derived worker-thread count.
pub const MAX_WORKER_THREADS: usize = 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct ServerConfig {
    pub bind: String,
    pub allow_public: bool,
    pub shadow_ratio: f64,
    pub max_children: usize,
    pub max_conns: usize,
    /// Worker-thread count of the blocking (sync) front.
    ///
    /// The front hands every accepted connection to a worker thread, and a
    /// connection KEEPS its thread while it waits for the next request on a
    /// keep-alive connection. The thread count is therefore the number of
    /// connections that can be served at the same time: if it is lower than
    /// the connection cap, idle keep-alive connections starve new ones.
    ///
    /// `0` (the default) derives the count from `max_conns` — one thread per
    /// accepted connection, so a connection can never starve another. A
    /// thread costs a few tens of KiB of resident memory, so this stays
    /// cheap; set it explicitly to trade memory for fewer threads.
    pub threads: usize,
    pub header_timeout: Duration,
    pub body_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_field_bytes: usize,
    pub max_aggregate_header_bytes: usize,
    /// Emit Strict-Transport-Security on all responses. Only enable behind TLS.
    pub hsts: bool,
    /// True only when TLS is terminated by this process (or a trusted local
    /// terminator). HSTS is never emitted on a plaintext front.
    pub tls_terminated: bool,
    /// Optional LSAPI PHP upstream. All required fields must be Some to enable.
    pub php_bin: Option<std::path::PathBuf>,
    pub php_sock: Option<std::path::PathBuf>,
    pub php_docroot: Option<std::path::PathBuf>,
    /// Virtual host document roots: (host_pattern, docroot_path).
    pub vhosts: Vec<(String, std::path::PathBuf)>,
    /// URL rewrite rules applied to the request path before dispatch, in
    /// order, first match wins: `"/path"` exact match, `"/prefix*"` prefix
    /// match, `"~regex"` regex (feature `rewrites`). A replacement starting
    /// with `http(s)://` answers a 301 (302 with a `"302 "` prefix) redirect;
    /// anything else is an internal rewrite. Empty list = rewriting disabled.
    /// When rules are configured, a request whose file is missing from the
    /// docroot falls through to the front controller (`/index.php`).
    pub rewrite_rules: Vec<(String, String)>,
    pub php_fixture: Option<std::path::PathBuf>,
    pub php_two_line_fixture: Option<std::path::PathBuf>,
    pub php_err_log: Option<std::path::PathBuf>,
    /// Opt-in embedded PHP backend (`r-php`, requires the `php-embed` feature
    /// to actually execute). When set, `.php` targets are served only by the
    /// embedded runtime and never by LSAPI. Initialization or runtime failure
    /// returns 503; it never falls back to LSAPI or 404.
    /// Uses `php_docroot` as the document root.
    pub php_embed: bool,
    /// Maximum bounded Content-Length accepted for embedded PHP requests (bytes).
    pub php_embed_max_body: usize,
    /// Bounded embedded-PHP work queue depth.
    pub php_embed_queue: usize,
    /// Script CPU-time budget in seconds for embedded PHP (PHP
    /// `max_execution_time`, ITIMER_PROF/SIGPROF). 0 disables the limit.
    /// Scripts cannot raise or disable it (locked `ZEND_INI_SYSTEM`).
    pub php_embed_timeout: u32,
    /// Opt-in worker-pool PHP backend (`worker-pool` feature). When set, `.php`
    /// targets are served by supervised NTS PHP worker processes over a Unix
    /// socketpair. Uses `php_docroot` as the document root.
    pub php_worker_pool: bool,
    /// Number of worker processes in the pool.
    pub php_worker_pool_size: usize,
    /// Max requests per worker before recycling (0 = never).
    pub php_worker_pool_max_requests: u64,
    /// Script CPU-time budget in seconds for worker-pool PHP.
    pub php_worker_pool_timeout: u32,
    /// Queue deadline for async PHP admission (body slot and execution slot).
    ///
    /// Separate from every execution timeout above: it bounds only how long a
    /// request waits for capacity, never how long PHP may run. When it expires
    /// the async front answers 503 + `Retry-After: 1` and closes the
    /// connection (the body may not have been read, so the stream cannot be
    /// reused). Default 5s; env `RPHP_PHP_ADMIT_TIMEOUT_MS`.
    pub php_admit_timeout: Duration,
    /// Worker-pool primer / prefork model (`RPHP_OPCACHE_PRIMER=1`, default
    /// off = exec model): one primer process initializes PHP + OPcache,
    /// compiles the warm-up file, forks the worker children (which inherit
    /// the OPcache SHM) and supervises them.
    pub php_opcache_primer: bool,
    /// Enable in-memory response cache for anonymous GET responses
    /// (`RPHP_CACHE_ENABLED`). Default off (opt-in).
    pub cache_enabled: bool,
    /// Cache TTL in seconds (default 60).
    pub cache_ttl: u64,
    /// Max cache size in bytes (default 64 MiB).
    pub cache_max_bytes: usize,
    /// Stale-while-revalidate window in seconds: an expired cached response
    /// stays servable (flagged with `Warning: 110 - "Response is stale"`)
    /// for this long beyond the TTL (default 60). A response's own
    /// `Cache-Control: stale-while-revalidate=N` directive overrides it.
    pub cache_stale_window: u64,
    /// Private caching (per-user cache partitioning, `RPHP_CACHE_PRIVATE`).
    /// When enabled, GET requests carrying a `Cookie` header are cached too:
    /// entries are stored under a per-user key (hash of the cookie value), so
    /// a cached response is only ever served to requests with the same
    /// cookies. `Authorization` requests are never cached. Default off
    /// (cookie requests bypass the cache).
    pub cache_private: bool,
    /// Optional WebSocket tunnel backend ("host:port"). When an `Upgrade:
    /// websocket` request is detected, the connection is handed to this
    /// backend after the 101 handshake. When unset, websocket upgrades are
    /// refused with 501 and never dispatched to PHP (which is
    /// request/response only).
    pub ws_backend: Option<String>,
}

/// True when this binary was compiled with the `worker-pool` feature.
pub const PHP_WORKER_POOL_COMPILED: bool = cfg!(feature = "worker-pool");

/// Default worker-pool size.
pub const PHP_WORKER_POOL_DEFAULT_SIZE: usize = 4;
/// Default worker-pool max requests per worker.
pub const PHP_WORKER_POOL_DEFAULT_MAX_REQUESTS: u64 = 10000;
/// Default worker-pool script timeout (30s).
pub const PHP_WORKER_POOL_DEFAULT_TIMEOUT: u32 = 30;
/// Default async PHP queue deadline (5s).
pub const PHP_ADMIT_DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// True when this binary was compiled with the `php-embed` feature. When
/// `false`, `php_embed` requests fail closed with 503 at runtime.
pub const PHP_EMBED_COMPILED: bool = cfg!(feature = "php-embed");

/// Default embedded-PHP body cap (1 MiB).
pub const PHP_EMBED_DEFAULT_MAX_BODY: usize = 1024 * 1024;
/// Default embedded-PHP queue depth.
pub const PHP_EMBED_DEFAULT_QUEUE: usize = 16;
/// Default embedded-PHP script CPU-time budget (30s, PHP's own default).
pub const PHP_EMBED_DEFAULT_TIMEOUT: u32 = 30;

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:0".to_string(),
            allow_public: false,
            shadow_ratio: 0.0,
            max_children: 0,
            max_conns: 64,
            threads: 0,
            header_timeout: Duration::from_secs(5),
            body_timeout: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(60),
            max_field_bytes: MAX_HEADER_BYTES,
            max_aggregate_header_bytes: 32 * 1024,
            hsts: false,
            tls_terminated: false,
            php_bin: None,
            php_sock: None,
            php_docroot: None,
            vhosts: Vec::new(),
            rewrite_rules: Vec::new(),
            php_fixture: None,
            php_two_line_fixture: None,
            php_err_log: None,
            php_embed: false,
            php_embed_max_body: PHP_EMBED_DEFAULT_MAX_BODY,
            php_embed_queue: PHP_EMBED_DEFAULT_QUEUE,
            php_embed_timeout: PHP_EMBED_DEFAULT_TIMEOUT,
            php_worker_pool: false,
            php_worker_pool_size: PHP_WORKER_POOL_DEFAULT_SIZE,
            php_worker_pool_max_requests: PHP_WORKER_POOL_DEFAULT_MAX_REQUESTS,
            php_worker_pool_timeout: PHP_WORKER_POOL_DEFAULT_TIMEOUT,
            php_admit_timeout: PHP_ADMIT_DEFAULT_TIMEOUT,
            php_opcache_primer: false,
            cache_enabled: false,
            cache_ttl: 60,
            cache_max_bytes: 64 * 1024 * 1024,
            cache_stale_window: 60,
            cache_private: false,
            ws_backend: None,
        }
    }
}

impl ServerConfig {
    /// The effective worker-thread count of the blocking front.
    ///
    /// `threads` when set; otherwise derived from `max_conns` so that every
    /// accepted connection can have its own thread (see the `threads` field
    /// documentation for why that matters).
    pub fn resolved_threads(&self) -> usize {
        if self.threads > 0 {
            return self.threads;
        }
        self.max_conns.clamp(MIN_WORKER_THREADS, MAX_WORKER_THREADS)
    }

    pub fn bind(&self) -> std::io::Result<TcpListener> {
        TcpListener::bind(self.bind.as_str())
    }
    pub fn bind_listener(&self) -> std::io::Result<TcpListener> {
        self.bind()
    }
    pub fn bind_addr(&self) -> std::io::Result<std::net::SocketAddr> {
        self.bind.parse().map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
    }
}




#[derive(Clone)]
pub struct ThreadPool {
    tx: crossbeam_channel::Sender<Box<dyn FnOnce() + Send + 'static>>,
}
impl ThreadPool {
    pub fn new(size: usize) -> Self {
        let (tx, rx): (crossbeam_channel::Sender<Box<dyn FnOnce() + Send + 'static>>, crossbeam_channel::Receiver<Box<dyn FnOnce() + Send + 'static>>) = crossbeam_channel::unbounded();
        for _ in 0..size.max(1) {
            let rx = rx.clone();
            std::thread::spawn(move || {
                while let Ok(job) = rx.recv() {
                    job();
                }
            });
        }
        Self { tx }
    }
    pub fn execute<F>(&self, f: F) where F: FnOnce() + Send + 'static {
        let _ = self.tx.send(Box::new(f));
    }
}

#[derive(Clone)]
pub struct Server {
    pub config: ServerConfig,
    listeners: std::sync::Arc<Vec<TcpListener>>,
    active: Arc<AtomicUsize>,
    draining: Arc<AtomicBool>,
    pub pool: Arc<Mutex<Pool>>,
    php: Arc<Mutex<Option<php_upstream::PhpUpstream>>>,
    /// Shared embedded-PHP runtime slot (singleton; see `embed` module).
    embed: Arc<embed::Slot>,
    /// Response cache.
    cache: Arc<cache::ResponseCache>,
    /// Shared worker-pool PHP backend (feature `worker-pool`).
    ///
    /// The pool is held behind an `Arc` so the lock that guards the slot
    /// only covers "get or create the pool" — never the dispatch itself.
    /// Holding it across the dispatch serialized every PHP request in the
    /// process, which defeated the point of a pool of N workers.
    #[cfg(feature = "worker-pool")]
    worker_pool: Arc<Mutex<Option<Arc<worker_pool::WorkerPool>>>>,
    /// Bounded async PHP admission (body + execution slots). Built from the
    /// configured backend; the async front validates it before accepting.
    #[cfg(feature = "async-http")]
    php_admission: php_admission::PhpAdmission,
    /// Canonical document root, resolved on first use.
    ///
    /// `Path::canonicalize` costs ~20 µs (a dozen `readlink` syscalls) and the
    /// document root is static configuration, so resolving it per request was
    /// pure overhead. Only a SUCCESS is cached: a document root that does not
    /// exist yet (a volume mounted after start, a generated tree) must be
    /// retried on later requests, exactly as the per-request resolution did.
    docroot_canonical: Arc<OnceLock<PathBuf>>,
    threads: ThreadPool,
}

impl Server {
    /// Admission for direct `Server` construction.
    ///
    /// Request-serving entry points validate the configured capacity first
    /// (`async_http::serve_listener` returns `InvalidInput` for an invalid
    /// worker-pool size before accepting). A constructor cannot return an
    /// error, so an invalid direct configuration falls back to the safe
    /// single-slot admission instead of panicking; the sync front never uses
    /// admission anyway.
    #[cfg(feature = "async-http")]
    fn admission_for(config: &ServerConfig) -> php_admission::PhpAdmission {
        php_admission::PhpAdmission::for_config(config)
            .unwrap_or_else(|_| php_admission::PhpAdmission::single(config.php_admit_timeout))
    }

    /// The canonical document root, resolved once and cached.
    ///
    /// `None` when the document root is missing or is not a directory. A
    /// failure is NOT cached, so a document root that appears later (a volume
    /// mounted after start) is picked up on a later request — the behaviour
    /// the per-request resolution had.
    fn canonical_docroot(&self) -> Option<&Path> {
        // Fast path: already resolved.
        if let Some(root) = self.docroot_canonical.get() {
            return Some(root.as_path());
        }
        let docroot = self.config.php_docroot.as_deref()?;
        let root = docroot::canonical_root(docroot)?;
        // A concurrent request may have won the race; either way the cached
        // value is the same directory.
        let _ = self.docroot_canonical.set(root);
        self.docroot_canonical.get().map(|p| p.as_path())
    }

    pub fn new(config: ServerConfig) -> Self {
        let p = rphp_supervisor::Pool::new(config.max_children);
        let cache = Arc::new(response_cache_for(&config));
        let docroot_canonical = Arc::new(OnceLock::new());
        #[cfg(feature = "async-http")]
        let php_admission = Self::admission_for(&config);
        Self {
            config: config.clone(),
            listeners: std::sync::Arc::new(Vec::new()),
            active: Arc::new(AtomicUsize::new(0)),
            draining: Arc::new(AtomicBool::new(false)),
            pool: Arc::new(Mutex::new(p)),
            php: Arc::new(Mutex::new(None)),
            embed: Arc::new(embed::Slot::default()),
            cache,
            #[cfg(feature = "worker-pool")]
            worker_pool: Arc::new(Mutex::new(None)),
            #[cfg(feature = "async-http")]
            php_admission,
            docroot_canonical,
            threads: ThreadPool::new(config.resolved_threads()),
        }
    }

    /// Constructor for the async front (`async_http`): the same shared state as
    /// `new`, but the sync front's `ThreadPool` starts with a single worker
    /// instead of `resolved_threads()`. The async front dispatches on Tokio's
    /// blocking pool and never uses this pool; building it for the full
    /// connection count would eagerly spawn up to `MAX_WORKER_THREADS` (1024)
    /// idle OS threads at large `max_conns`.
    pub fn new_async(config: ServerConfig) -> Self {
        let p = rphp_supervisor::Pool::new(config.max_children);
        let cache = Arc::new(response_cache_for(&config));
        let docroot_canonical = Arc::new(OnceLock::new());
        #[cfg(feature = "async-http")]
        let php_admission = Self::admission_for(&config);
        Self {
            config,
            listeners: std::sync::Arc::new(Vec::new()),
            active: Arc::new(AtomicUsize::new(0)),
            draining: Arc::new(AtomicBool::new(false)),
            pool: Arc::new(Mutex::new(p)),
            php: Arc::new(Mutex::new(None)),
            embed: Arc::new(embed::Slot::default()),
            cache,
            #[cfg(feature = "worker-pool")]
            worker_pool: Arc::new(Mutex::new(None)),
            #[cfg(feature = "async-http")]
            php_admission,
            docroot_canonical,
            threads: ThreadPool::new(1),
        }
    }
    pub fn bind_with_pool(config: ServerConfig, pool: rphp_supervisor::Pool) -> std::io::Result<Self> {
        if !config.allow_public {
            let ip = config.bind.split(':').next().unwrap_or("");
            if ip != "127.0.0.1" && ip != "localhost" && ip != "::1" {
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "refusing non-loopback bind (set allow_public)"));
            }
        }
        let l = TcpListener::bind(config.bind.as_str())?;
        let cache = Arc::new(response_cache_for(&config));
        let docroot_canonical = Arc::new(OnceLock::new());
        let thread_count = config.resolved_threads();
        #[cfg(feature = "async-http")]
        let php_admission = Self::admission_for(&config);
        Ok(Self {
            config,
            listeners: std::sync::Arc::new(vec![l]),
            active: Arc::new(AtomicUsize::new(0)),
            draining: Arc::new(AtomicBool::new(false)),
            pool: Arc::new(Mutex::new(pool)),
            php: Arc::new(Mutex::new(None)),
            embed: Arc::new(embed::Slot::default()),
            cache,
            #[cfg(feature = "worker-pool")]
            worker_pool: Arc::new(Mutex::new(None)),
            #[cfg(feature = "async-http")]
            php_admission,
            docroot_canonical,
            threads: ThreadPool::new(thread_count),
        })
    }

    pub fn seed_children(&self, children: Vec<rphp_supervisor::Child>) {
        let mut p = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        p.children = children;
    }
    pub fn bind(config: ServerConfig) -> std::io::Result<Self> {
        if !config.allow_public {
            let ip = config.bind.split(':').next().unwrap_or("");
            if ip != "127.0.0.1" && ip != "localhost" && ip != "::1" {
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "refusing non-loopback bind (set allow_public)"));
            }
        }
        let n = std::thread::available_parallelism().map(|x| x.get()).unwrap_or(4).min(8).max(1);
        let ls = bind_reuseport(&config.bind, n).unwrap_or_else(|_| {
            TcpListener::bind(config.bind.as_str()).map(|l| vec![l]).unwrap_or_default()
        });
        let p = rphp_supervisor::Pool::new(0);
        let cache = Arc::new(response_cache_for(&config));
        let docroot_canonical = Arc::new(OnceLock::new());
        let thread_count = config.resolved_threads();
        #[cfg(feature = "async-http")]
        let php_admission = Self::admission_for(&config);
        Ok(Self {
            config,
            listeners: std::sync::Arc::new(ls),
            active: Arc::new(AtomicUsize::new(0)),
            draining: Arc::new(AtomicBool::new(false)),
            pool: Arc::new(Mutex::new(p)),
            php: Arc::new(Mutex::new(None)),
            embed: Arc::new(embed::Slot::default()),
            cache,
            #[cfg(feature = "worker-pool")]
            worker_pool: Arc::new(Mutex::new(None)),
            #[cfg(feature = "async-http")]
            php_admission,
            docroot_canonical,
            threads: ThreadPool::new(thread_count),
        })
    }
    pub fn listener(&self) -> Option<&TcpListener> {
        self.listeners.first()
    }
    pub fn active_conns(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }
    pub fn drain(&self) {
        self.draining.store(true, Ordering::SeqCst);
    }
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    pub fn run(&self) {
        if self.listeners.is_empty() { return; }
        let listeners: Vec<TcpListener> = self.listeners.iter().map(|l| l.try_clone().unwrap()).collect();
        for l in listeners {
            let server = self.clone();
            let draining = self.draining.clone();
            let active = self.active.clone();
            let maxc = self.config.max_conns;
            let threads = self.threads.clone();
            std::thread::spawn(move || {
                for incoming in l.incoming() {
                    if draining.load(Ordering::Relaxed) { break; }
                    let stream = match incoming { Ok(s) => s, Err(_) => continue };
                    // Disable Nagle: an HTTP response is one small write, and
                    // Nagle would hold it back when unacknowledged data is
                    // outstanding. HTTP servers want the response out now.
                    let _ = stream.set_nodelay(true);
                    let prior = active.fetch_add(1, Ordering::SeqCst);
                    if prior >= maxc { active.fetch_sub(1, Ordering::SeqCst); drop(stream); continue; }
                    let srv = server.clone();
                    let act = active.clone();
                    threads.execute(move || {
                        srv.handle_connection(stream);
                        act.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            });
        }
        // keep main thread alive
        loop {
            if self.draining.load(Ordering::Relaxed) { break; }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn accept_one(&self, listener: &TcpListener) -> std::io::Result<bool> {
        if self.draining.load(Ordering::Relaxed) { return Ok(false); }
        let (stream, _) = listener.accept()?;
        // Disable Nagle (see the accept loop in `run`).
        let _ = stream.set_nodelay(true);
        let prior = self.active.fetch_add(1, Ordering::SeqCst);
        if prior >= self.config.max_conns {
            self.active.fetch_sub(1, Ordering::SeqCst);
            drop(stream);
            return Ok(false);
        }
        self.handle_connection(stream);
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(true)
    }

    pub fn handle_connection(&self, mut stream: TcpStream) {
        // Disable Nagle: an HTTP response is one small write, and Nagle would
        // hold it back when unacknowledged data is outstanding.
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(self.config.header_timeout));
        let _ = stream.set_write_timeout(Some(self.config.idle_timeout));
        self.handle_stream(&mut stream, false);
    }

    /// TLS connection on the shared `Server` (no per-connection rebuild, so the
    /// embedded runtime and all other backend state are shared across clients).
    pub fn handle_tls_connection(&self, mut stream: openssl::ssl::SslStream<TcpStream>) {
        {
            let tcp = stream.get_ref();
            // Disable Nagle (see `handle_connection`).
            let _ = tcp.set_nodelay(true);
            let _ = tcp.set_read_timeout(Some(self.config.header_timeout));
            let _ = tcp.set_write_timeout(Some(self.config.idle_timeout));
        }
        self.handle_stream(&mut stream, true);
    }

    fn handle_stream<S: ConnIo>(&self, stream: &mut S, tls: bool) {
        // HTTPS is reported only when TLS is really terminated here or the
        // operator declared a trusted terminator. X-Forwarded-* is never trusted.
        let https = tls || self.config.tls_terminated;
        let remote = stream.peer_ip();
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 2048];
        loop {
            // read until a complete header or EOF/idle; a pipelined request already
            // buffered from the previous read is served without touching the socket.
            let mut header_seen = buf.windows(4).any(|w| w == b"\r\n\r\n");
            while !header_seen {
                if buf.len() >= self.config.max_aggregate_header_bytes { break; }
                match stream.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") { header_seen = true; }
                    }
                    Err(_) => { return; }
                }
            }
            if !header_seen {
                if buf.len() >= self.config.max_aggregate_header_bytes {
                    let _ = write!(stream, "HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    let _ = stream.flush();
                }
                return;
            }
            let mut end = match buf.windows(4).position(|w| w == b"\r\n\r\n") {
                Some(i) => i + 4,
                None => return,
            };
            let mut head = buf[..end].to_vec();

            // WebSocket upgrades are decided before PHP/static dispatch: PHP
            // is request/response and never sees a tunneled connection. With
            // `ws_backend` configured the socket is handed to the backend
            // after a 101 handshake; without one the upgrade is refused 501.
            if websocket::is_websocket_upgrade(&head) {
                let pending = buf[end..].to_vec();
                let outcome = websocket::handle_upgrade(
                    stream,
                    &head,
                    &remote,
                    self.config.ws_backend.as_deref(),
                    &pending,
                );
                // The tunnel polls with a shortened socket timeout; restore
                // the configured one for any subsequent keep-alive request.
                stream.set_io_read_timeout(Some(self.config.header_timeout));
                match outcome {
                    Some(consumed) => {
                        buf.drain(..consumed);
                        continue;
                    }
                    None => return,
                }
            }

            // URL rewrites (opt-in via `rewrite_rules`; empty list = no change).
            // Runs after the websocket gate and before any dispatch so embed,
            // worker-pool, static and upstream routing all observe the rewritten
            // target. Absolute-form targets (proxy-style) are never rewritten.
            if !self.config.rewrite_rules.is_empty() {
                let target = extract_path_head(&head);
                if target.starts_with('/') {
                    let (path_only, query) = split_path_query(&target);
                    let next = match rewrite::apply_rewrites(path_only, &self.config.rewrite_rules) {
                        Some(v) => Some(v),
                        // Front-controller: when rules are configured, a request
                        // whose file is absent from the docroot is routed to
                        // /index.php instead of 404.
                        None => match self.resolve_docroot(&head) {
                            Some(docroot)
                                if path_only != "/index.php"
                                    && rewrite::is_front_controller_path(&docroot, path_only) =>
                            {
                                Some("/index.php".to_string())
                            }
                            _ => None,
                        },
                    };
                    if let Some(v) = next {
                        if let Some((code, url)) = rewrite::redirect_target(&v) {
                            // External redirect: 301 (or 302 with a "302 " prefix).
                            self.account(&head, code);
                            let extra = vec![
                                ("Location".to_string(), url.to_string()),
                                ("Content-Type".to_string(), "text/html; charset=utf-8".to_string()),
                            ];
                            let body = format!("Redirect: {url}").into_bytes();
                            let _ = stream.write_all(&render_response_with(
                                code, reason_phrase(code), &body, &extra,
                                self.config.hsts && self.config.tls_terminated,
                                false, request_is_head(&head),
                            ));
                            let _ = stream.flush();
                            return;
                        } else if v != path_only && v.len() <= MAX_PATH_LEN {
                            // Internal rewrite: splice the new target into the
                            // request line, preserving the query string.
                            let mut new_target = v;
                            if !query.is_empty() && !new_target.contains('?') {
                                new_target = format!("{new_target}?{query}");
                            }
                            let new_head = rewrite::replace_request_target(&head, &new_target);
                            let tail = buf[end..].to_vec();
                            buf.clear();
                            buf.extend_from_slice(&new_head);
                            buf.extend_from_slice(&tail);
                            end = new_head.len();
                            head = new_head;
                        }
                    }
                }
            }

            // The request target is extracted once here and reused by every
            // dispatch check below. It must be computed AFTER the rewrite
            // block, which may have replaced the request line.
            let target = extract_path_head(&head);

            // Embedded PHP owns every `.php` target when enabled (never LSAPI, never
            // a silent fallback). Its gate runs before any body byte is read.
            if self.config.php_embed && is_php_target(&target) {
                match self.serve_embedded(stream, &mut buf, end, &head, https, &remote) {
                    Some(consumed) => {
                        buf.drain(..consumed);
                        continue;
                    }
                    None => return,
                }
            }

            // Worker-pool PHP backend: supervised NTS processes over Unix socketpair.
            #[cfg(feature = "worker-pool")]
            if self.config.php_worker_pool && is_php_target(&target) {
                match self.serve_worker_pool(stream, &mut buf, end, &head, https, &remote) {
                    Some(consumed) => {
                        buf.drain(..consumed);
                        continue;
                    }
                    None => return,
                }
            }

            // Static file serving: if target is not .php and file exists in docroot,
            // serve it directly (no PHP). This makes rphp a real web server.
            if !is_php_target(&target) {
                if let Some(docroot) = self.resolve_docroot(&head) {
                    if let Some(consumed) = self.serve_static(stream, &head, &docroot, https) {
                        // Keep the connection usable when the response was
                        // framed that way. The framing decision lives in
                        // `serve_static` (it must match every response it
                        // writes), so the caller follows the same rule.
                        let keep_alive =
                            keep_alive_requested(&head, 200) && !request_declares_body(&head);
                        if !keep_alive {
                            return;
                        }
                        buf.drain(..consumed);
                        continue;
                    }
                }
            }

            // Parse the head ONCE. The same parse drives the routing result,
            // the PHP gate and the cache's header list — they used to split
            // the head three times over.
            let parsed = self.parse_valid_head(&head);
            let is_parse_err =
                parsed.is_err() && !matches!(parsed, Err(ValidationError::HeaderTooLarge));
            if is_parse_err {
                metrics().parse_errors.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            let status = match &parsed {
                Ok(req) => self.route_parsed(req),
                Err(e) => Err(e.clone()),
            };
            let mut code: u16 = 500;
            let mut body: Vec<u8> = Vec::new();
            let mut extra: Vec<(String, String)> = Vec::new();
            // Cache purge: PURGE method clears the response cache. A
            // `X-Cache-Tags` header scopes the purge to entries carrying
            // those tags (purge-by-tag); without it, everything is purged.
            let head_str = std::str::from_utf8(&head).unwrap_or("");
            let request_line = head_str.lines().next().unwrap_or("");
            let is_purge = request_line.starts_with("PURGE ");
            if is_purge && self.config.cache_enabled {
                let purge_tags = cache_tags_from_headers(&header_pairs_from_head(&head));
                if purge_tags.is_empty() {
                    self.cache.purge();
                } else {
                    for tag in &purge_tags {
                        self.cache.purge_by_tag(tag);
                    }
                }
                let _ = stream.write_all(b"HTTP/1.1 200 OK
Content-Length: 0
Connection: close

");
                let _ = stream.flush();
                return;
            }

            // PHP dispatch only for requests that pass the same parse/limit/validate
            // gate as every other route. Route outcome (e.g. 404) does not matter.
            let php_gate = is_php_target(&target) && parsed.is_ok();

            // Response-cache plumbing for the dispatch path below: request
            // header pairs (variants + revalidation) and the base cache key
            // (cacheable GET; Authorization never cached, Cookie only with
            // private mode — partitioned per user by the cache itself).
            //
            // The headers come from the parse above. When the parse failed the
            // request is rejected anyway (`php_gate` is false), so the empty
            // slice is never consulted.
            let cache_headers: &[(String, String)] = match &parsed {
                Ok(req) => &req.headers,
                Err(_) => &[],
            };
            let php_cache_key = if self.config.cache_enabled && request_is_get(&head) {
                let host = head_str_host(&head);
                // The key includes the query string: a PHP response usually
                // depends on it, so keying on the path alone would serve one
                // user's `?id=1` response to a request for `?id=2`.
                match self.cache.is_request_cacheable(&cache_headers) {
                    Some(_) => cache::ResponseCache::cache_key_for_target("GET", &host, &target),
                    None => None,
                }
            } else {
                None
            };
            // Cache hit on the dispatch path: serve from cache (with conditional
            // revalidation) without touching the upstream. Stale entries within
            // the stale-while-revalidate window are served with a Warning while
            // a background thread re-fetches the entry from the backend.
            if php_gate {
                if let Some(key) = &php_cache_key {
                    if let Some(hit) = self.cache.get_with_meta(key, &cache_headers) {
                        self.serve_dispatch_cache_hit(stream, &head, key, &cache_headers, hit);
                        return;
                    }
                }
            }

            // In-flight fill coalescing on a dispatch-path miss: the first
            // request for a key (the leader) fetches from the backend while
            // concurrent requests wait for its published result (bounded by
            // the waiter timeout, after which they fetch independently).
            let mut fill_guard: Option<cache::FillGuard<'_>> = None;
            if php_gate {
                if let Some(key) = &php_cache_key {
                    match self.cache.begin_fill(key, &cache_headers) {
                        cache::Fill::Filled(_) => {
                            // The leader published. Re-check the cache, which is
                            // variant-aware: the leader may have filled a
                            // different `Vary` variant than this request asked
                            // for, and only a matching variant may be served. A
                            // miss here (non-cacheable leader reply, different
                            // variant, eviction) falls through to an
                            // independent dispatch.
                            if let Some(hit) = self.cache.get_with_meta(key, &cache_headers) {
                                self.serve_dispatch_cache_hit(stream, &head, key, &cache_headers, hit);
                                return;
                            }
                        }
                        cache::Fill::Leader(guard) => { fill_guard = Some(guard); }
                        cache::Fill::Timeout => { /* fetch independently */ }
                    }
                }
            }

            let php_handled = if php_gate && self.ensure_php_upstream() {
                let mut g = self.php.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(up) = g.as_mut() {
                    match up.dispatch_head(&head) {
                        Ok((st, hdrs, b)) => {
                            // Final responses must be 200..=599; anything else is a bad backend reply.
                            code = if (200..=599).contains(&st) { st } else { 502 };
                            body = b;
                            extra = hdrs;
                            true
                        }
                        Err(_) => {
                            code = 502;
                            body = b"bad gateway".to_vec();
                            extra = Vec::new();
                            true
                        }
                    }
                } else { false }
            } else { false };
            if !php_handled {
                let (c, b, e): (u16, Vec<u8>, Vec<(String, String)>) = match &status {
                    Ok(resp) => (resp.status, resp.body.clone().into_bytes(), resp.extra_headers().to_vec()),
                    Err(ValidationError::HeaderTooLarge) => (431, b"Request Header Fields Too Large".to_vec(), Vec::new()),
                    Err(_) => (400, b"bad request".to_vec(), Vec::new()),
                };
                code = c; body = b; extra = e;
            }
            self.account(&head, code);

            // Store dispatch response in cache (if cacheable GET). Vary variants
            // are selected by the request headers; ETag/Last-Modified validators
            // are extracted from the response headers for later revalidation.
            // `X-Cache-Tags` response headers feed purge-by-tag; the in-flight
            // fill slot (if any) is published so waiters see the response.
            if let Some(key) = &php_cache_key {
                let cacheable =
                    !request_is_head(&head) && cache::ResponseCache::is_response_cacheable(code, &extra);
                if cacheable {
                    let tags = cache_tags_from_headers(&extra);
                    self.cache.put_with_tags(key.clone(), &cache_headers, code, extra.clone(), body.clone(), &tags);
                    if let Some(guard) = fill_guard.take() {
                        guard.complete(cache::CachedResponse {
                            status: code,
                            headers: extra.clone(),
                            body: body.clone(),
                            expires: std::time::Instant::now()
                                + std::time::Duration::from_secs(self.config.cache_ttl),
                            etag: None,
                            last_modified: None,
                            vary: cache::ResponseCache::vary_of(&extra),
                            tags,
                            private: self.config.cache_private
                                && cache::cookie_partition(&cache_headers).is_some(),
                        });
                    }
                } else {
                    // Nothing publishable: release the slot so waiters fetch
                    // independently.
                    drop(fill_guard);
                }
            }

            // Keep-alive only when the client asked for it and the request declares
            // no body (body bytes would otherwise be parsed as the next request).
            let keep_alive = keep_alive_requested(&head, code) && !request_declares_body(&head);
            let head_only = request_is_head(&head);

            // Dynamic compression: gzip the body if client accepts it and body is compressible
            let (final_body, mut final_extra) = if body.len() > 256 {
                let head_str = std::str::from_utf8(&head).unwrap_or("").to_lowercase();
                let accepts_gzip = head_str.contains("accept-encoding") && head_str.contains("gzip");
                if accepts_gzip {
                    #[cfg(feature = "compression")]
                    {
                        use std::io::Write;
                        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                        let _ = encoder.write_all(&body);
                        if let Ok(compressed) = encoder.finish() {
                            if compressed.len() < body.len() {
                                let mut e = extra.clone();
                                e.push(("Content-Encoding".to_string(), "gzip".to_string()));
                                (compressed, e)
                            } else {
                                (body.clone(), extra.clone())
                            }
                        } else {
                            (body.clone(), extra.clone())
                        }
                    }
                    #[cfg(not(feature = "compression"))]
                    { (body.clone(), extra.clone()) }
                } else {
                    (body.clone(), extra.clone())
                }
            } else {
                (body.clone(), extra.clone())
            };
            final_extra.retain(|(k, _)| k != "Content-Length");
            // Dispatch-path cache status: this response did not come from the
            // cache (hits return earlier). Reported only for requests whose
            // dispatch engaged the cache machinery (cache-enabled GETs).
            if php_handled && php_cache_key.is_some() {
                final_extra.push(("X-Cache".to_string(), "MISS".to_string()));
            }
            let _ = stream.write_all(&render_response_with(
                code, reason_phrase(code), &final_body, &final_extra,
                self.config.hsts && self.config.tls_terminated,
                keep_alive, head_only,
            ));
            let _ = stream.flush();
            if !keep_alive { return; }
            // Consume the served request; the next iteration serves any buffered pipelined request.
            buf.drain(..end);
        }
    }

    /// Serve a dispatch-path cache hit: conditional revalidation (304 when the
    /// client's validators match) or the full response, with `X-Cache` /
    /// `X-Cache-Variant` status headers. A stale hit additionally spawns a
    /// background revalidation (stale-while-revalidate) that re-fetches the
    /// entry from the backend without blocking this response.
    fn serve_dispatch_cache_hit<S: ConnIo>(
        &self,
        stream: &mut S,
        head: &[u8],
        key: &str,
        request_headers: &[(String, String)],
        hit: cache::CacheHit,
    ) {
        self.serve_php_cache_hit(stream, head, key, request_headers, hit, false, false, true);
    }

    /// Serve a cached PHP response for any backend (LSAPI, embedded, worker
    /// pool): conditional revalidation (304 when the client's validators
    /// match) or the full cached response, with `X-Cache` /
    /// `X-Cache-Variant` status headers.
    ///
    /// `keep_alive`/`head_only` mirror the framing of the backend path this
    /// replaces, so a cache hit is framed exactly like the response it stands
    /// in for. `spawn_revalidation` enables the stale-while-revalidate
    /// background refresh, which needs a backend that can re-dispatch the
    /// original request off-thread (the LSAPI upstream); the embedded and
    /// worker-pool backends serve stale entries without a background refresh.
    #[allow(clippy::too_many_arguments)]
    fn serve_php_cache_hit<S: ConnIo>(
        &self,
        stream: &mut S,
        head: &[u8],
        key: &str,
        request_headers: &[(String, String)],
        hit: cache::CacheHit,
        keep_alive: bool,
        head_only: bool,
        spawn_revalidation: bool,
    ) {
        let bytes = self.render_php_cache_hit(
            head,
            key,
            request_headers,
            hit,
            keep_alive,
            head_only,
            spawn_revalidation,
        );
        let _ = stream.write_all(&bytes);
        let _ = stream.flush();
    }

    /// Render a cached PHP response without any connection or backend work.
    ///
    /// This is the single cache-hit renderer: the sync backend paths write its
    /// bytes to their `ConnIo`, and the async front writes them straight to the
    /// socket. Metrics accounting, conditional revalidation, stale serving and
    /// the exact header/framing set all live here so every front stays
    /// byte-identical.
    #[allow(clippy::too_many_arguments)]
    fn render_php_cache_hit(
        &self,
        head: &[u8],
        key: &str,
        request_headers: &[(String, String)],
        hit: cache::CacheHit,
        keep_alive: bool,
        head_only: bool,
        spawn_revalidation: bool,
    ) -> Vec<u8> {
        let cache::CacheHit { response: cached, stale, variant } = hit;
        let variant_header =
            variant.as_deref().and_then(cache::ResponseCache::variant_header_value);
        match cache::ResponseCache::revalidate(&cached, request_headers) {
            Some(cache::Revalidation::NotModified) => {
                // Client copy is current: 304 with the stored validators.
                self.account(head, 304);
                let mut h304 = cache::ResponseCache::not_modified_headers(&cached);
                h304.push(("X-Cache".to_string(), "HIT".to_string()));
                if let Some(v) = &variant_header {
                    h304.push(("X-Cache-Variant".to_string(), v.clone()));
                }
                render_response_with(
                    304, reason_phrase(304), &[], &h304,
                    self.config.hsts && self.config.tls_terminated, keep_alive, head_only,
                )
            }
            _ => {
                if stale && spawn_revalidation {
                    // Stale-while-revalidate: refresh the entry in the
                    // background; this response goes out immediately.
                    self.spawn_stale_revalidation(
                        head.to_vec(),
                        key.to_string(),
                        request_headers.to_vec(),
                    );
                }
                self.account(head, cached.status);
                let mut headers = cached_serve_headers(&cached, stale);
                headers.push((
                    "X-Cache".to_string(),
                    if stale { "STALE" } else { "HIT" }.to_string(),
                ));
                if let Some(v) = &variant_header {
                    headers.push(("X-Cache-Variant".to_string(), v.clone()));
                }
                render_response_with(
                    cached.status, reason_phrase(cached.status), &cached.body, &headers,
                    self.config.hsts && self.config.tls_terminated, keep_alive, head_only,
                )
            }
        }
    }

    /// Spawn a background revalidation for a stale cache entry: re-dispatch
    /// the original request to the PHP backend off-thread and publish the
    /// fresh response to the cache. Deduplicated per key: `false` when
    /// another revalidation for the key is already running.
    fn spawn_stale_revalidation(
        &self,
        head: Vec<u8>,
        key: String,
        request_headers: Vec<(String, String)>,
    ) -> bool {
        if !self.config.cache_enabled {
            return false;
        }
        let Some(guard) = self.cache.try_begin_revalidate(&key, &request_headers) else {
            return false;
        };
        let srv = self.clone();
        std::thread::spawn(move || srv.revalidate_stale_entry(head, key, request_headers, guard));
        true
    }

    /// Background revalidation body: one unconditional backend dispatch, then
    /// a plain cache put — a cacheable reply refreshes the entry with a fresh
    /// TTL (and updated validators/variants), a non-cacheable one invalidates
    /// the stale copy. Runs on its own thread; never blocks the response it
    /// was spawned for.
    fn revalidate_stale_entry(
        &self,
        head: Vec<u8>,
        key: String,
        request_headers: Vec<(String, String)>,
        _guard: cache::RevalidateGuard,
    ) {
        if !self.ensure_php_upstream() {
            return;
        }
        let mut g = self.php.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(up) = g.as_mut() {
            if let Ok((st, hdrs, b)) = up.dispatch_head(&head) {
                // Final responses must be 200..=599; anything else is a bad
                // backend reply (the put then stores nothing and invalidates).
                let code = if (200..=599).contains(&st) { st } else { 502 };
                let tags = cache_tags_from_headers(&hdrs);
                self.cache.put_with_tags(key, &request_headers, code, hdrs, b, &tags);
            }
        }
        // Dropping `_guard` frees the key for the next stale cycle.
    }

    /// Cache key for a PHP request, or `None` when the request must never
    /// touch the cache.
    ///
    /// Policy, shared by the read-only probe and [`Server::php_cache_lookup`]
    /// so both apply exactly the same rules:
    /// - cache enabled;
    /// - GET only (HEAD/POST never read from or write to the cache);
    /// - request-level cacheability (`Authorization` never; `Cookie` only in
    ///   private mode, partitioned by the cache itself);
    /// - the raw `Host` and the verbatim request target (query included), so
    ///   hosts and query strings never share an entry.
    fn php_cache_key_for_request(
        &self,
        head: &[u8],
        request_headers: &[(String, String)],
        host: &str,
        target: &str,
    ) -> Option<String> {
        if !self.config.cache_enabled || !request_is_get(head) {
            return None;
        }
        if self.cache.is_request_cacheable(request_headers).is_none() {
            return None;
        }
        cache::ResponseCache::cache_key_for_target("GET", host, target)
    }

    /// Read-only cache probe for an already-parsed, bodyless PHP request.
    ///
    /// On a hit, returns the key and the cached response so a caller that
    /// already paid for parsing can serve it without acquiring a PHP
    /// execution slot or re-entering the backend. A miss returns `None` and
    /// never elects a fill leader or waits for coalescing: only the full
    /// [`Server::php_cache_lookup`] owns in-flight fill semantics.
    #[cfg(feature = "async-http")]
    fn php_cache_probe(
        &self,
        head: &[u8],
        request_headers: &[(String, String)],
        host: &str,
        target: &str,
    ) -> Option<(String, cache::CacheHit)> {
        let key = self.php_cache_key_for_request(head, request_headers, host, target)?;
        let hit = self.cache.get_with_meta(&key, request_headers)?;
        Some((key, hit))
    }

    /// Look up the response cache for a PHP request and, on a miss, elect the
    /// in-flight fill leader.
    ///
    /// Returns the cache key when the request is cacheable (a cacheable GET
    /// whose headers make it storable), plus an optional cached response to
    /// serve immediately and the fill guard when this request leads the fill.
    ///
    /// Shared by every PHP backend (LSAPI, embedded, worker pool) so all of
    /// them get the same variants, revalidation, coalescing and stale
    /// behaviour.
    fn php_cache_lookup(
        &self,
        head: &[u8],
        request_headers: &[(String, String)],
        host: &str,
        target: &str,
    ) -> (Option<String>, Option<cache::CacheHit>, Option<cache::FillGuard<'_>>) {
        let Some(key) = self.php_cache_key_for_request(head, request_headers, host, target) else {
            return (None, None, None);
        };
        if let Some(hit) = self.cache.get_with_meta(&key, request_headers) {
            return (Some(key), Some(hit), None);
        }
        // Miss: elect the fill leader so concurrent misses for the same key
        // coalesce onto one backend fetch.
        match self.cache.begin_fill(&key, request_headers) {
            cache::Fill::Leader(guard) => (Some(key), None, Some(guard)),
            cache::Fill::Filled(_) => {
                // The leader published between our lookup and the fill
                // election: re-check the cache (variant-aware) and serve the
                // published variant when it matches this request.
                let hit = self.cache.get_with_meta(&key, request_headers);
                (Some(key), hit, None)
            }
            // Waiter timed out (or the leader vanished): fetch independently.
            cache::Fill::Timeout => (Some(key), None, None),
        }
    }

    /// Store a PHP response in the cache and publish it to the coalesced
    /// waiters. Mirrors the dispatch path's store step so every PHP backend
    /// populates the cache identically.
    fn php_cache_store(
        &self,
        key: &str,
        request_headers: &[(String, String)],
        code: u16,
        headers: &[(String, String)],
        body: &[u8],
        guard: Option<cache::FillGuard<'_>>,
    ) {
        let cacheable = cache::ResponseCache::is_response_cacheable(code, headers);
        if !cacheable {
            // Nothing publishable: release the slot so waiters fetch on their own.
            drop(guard);
            return;
        }
        let tags = cache_tags_from_headers(headers);
        self.cache.put_with_tags(
            key.to_string(),
            request_headers,
            code,
            headers.to_vec(),
            body.to_vec(),
            &tags,
        );
        if let Some(guard) = guard {
            guard.complete(cache::CachedResponse {
                status: code,
                headers: headers.to_vec(),
                body: body.to_vec(),
                expires: std::time::Instant::now()
                    + std::time::Duration::from_secs(self.config.cache_ttl),
                etag: None,
                last_modified: None,
                vary: cache::ResponseCache::vary_of(headers),
                tags,
                private: self.config.cache_private
                    && cache::cookie_partition(request_headers).is_some(),
            });
        }
    }

    /// Bring up the shared LSAPI PHP upstream once (idempotent). `true` when
    /// an upstream is available for dispatch. Shared by the request dispatch
    /// path and by background cache revalidation.
    fn ensure_php_upstream(&self) -> bool {
        let mut g = self.php.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            if let (Some(bin), Some(sock), Some(docroot), Some(fix)) = (
                self.config.php_bin.as_ref(),
                self.config.php_sock.as_ref(),
                self.config.php_docroot.as_ref(),
                self.config.php_fixture.as_ref(),
            ) {
                if let Ok(mut up) = php_upstream::PhpUpstream::from_fixture(
                    bin, sock.clone(), docroot.clone(), fix,
                    self.config.php_two_line_fixture.as_deref(),
                ) {
                    let err = self.config.php_err_log.clone().unwrap_or_else(|| sock.with_extension("log"));
                    if up.ensure_php(&err).is_ok() { *g = Some(up); }
                }
            }
        }
        g.is_some()
    }

    /// Per-response accounting shared by the LSAPI and embedded routes.
    fn account(&self, head: &[u8], code: u16) {
        metrics().record_request(code);
        if cookie_dup_in_head(head) {
            metrics().cookie_dup_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let ratio = self.config.shadow_ratio;
        if ratio > 0.0 && shadow_selected(ratio) {
            metrics().inc_shadow();
        }
    }

    /// Write a close-after error for the embedded route. The body (if any) is
    /// never read, so the connection is always closed after this response.
    fn embed_reject<S: ConnIo>(&self, stream: &mut S, head: &[u8], code: u16) -> Option<usize> {
        self.account(head, code);
        let _ = stream.write_all(&render_response_with(
            code, reason_phrase(code), status_text(code).as_bytes(), &[],
            self.config.hsts && self.config.tls_terminated,
            false, request_is_head(head),
        ));
        let _ = stream.flush();
        None
    }

    /// Embedded PHP request: strict head gate, docroot resolution, bounded body
    /// read, dispatch, response. Returns the buffered bytes consumed when the
    /// connection may continue (keep-alive), or `None` when it must close.
    /// Nothing reaches PHP unless every check below has passed.
    /// Resolve document root based on Host header (virtual hosts).
    ///
    /// The returned path is the CANONICAL document root: the canonical form
    /// is what the traversal check compares against, and resolving it per
    /// request costs ~20 us of `readlink` syscalls.
    fn resolve_docroot(&self, head: &[u8]) -> Option<PathBuf> {
        let host = head_str_host(head);
        // Check vhosts first (exact match, then wildcard)
        for (pattern, docroot) in &self.config.vhosts {
            if pattern == "*" || pattern.eq_ignore_ascii_case(&host) {
                return Some(self.canonical_vhost_docroot(docroot));
            }
            // Wildcard: *.example.com
            if pattern.starts_with("*.") {
                let suffix = &pattern[1..]; // .example.com
                if host.ends_with(suffix) || host == &pattern[2..] {
                    return Some(self.canonical_vhost_docroot(docroot));
                }
            }
        }
        // Fall back to default docroot
        self.canonical_docroot().map(|p| p.to_path_buf())
    }

    /// The canonical form of a virtual host's document root.
    ///
    /// Vhost roots are static configuration, so they are canonicalized once
    /// at startup. A root that cannot be canonicalized keeps its configured
    /// form; the traversal check then rejects everything under it, exactly as
    /// the per-request canonicalization did.
    fn canonical_vhost_docroot(&self, docroot: &Path) -> PathBuf {
        docroot::canonical_root(docroot).unwrap_or_else(|| docroot.to_path_buf())
    }

    /// Cached file metadata (mtime, size) to avoid repeated stat syscalls.
    /// Thread-safe via a global mutex; entries expire after 60 s.
    fn cached_file_metadata(path: &std::path::Path) -> Option<std::fs::Metadata> {
        use std::collections::HashMap;
        use std::sync::Mutex;
        use std::time::{Duration, Instant};

        static CACHE: std::sync::OnceLock<Mutex<HashMap<std::path::PathBuf, (Instant, std::fs::Metadata)>>> =
            std::sync::OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));

        let now = Instant::now();
        // Fast path: check cache under lock
        {
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ts, meta)) = guard.get(path) {
                if now.duration_since(*ts) < Duration::from_secs(60) {
                    return Some(meta.clone());
                }
            }
        }
        // Slow path: stat + insert
        let meta = std::fs::metadata(path).ok()?;
        {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(path.to_path_buf(), (now, meta.clone()));
            // Evict if too large
            if guard.len() > 1024 {
                guard.clear();
            }
        }
        Some(meta)
    }

    fn serve_static<S: ConnIo>(
        &self,
        stream: &mut S,
        head: &[u8],
        docroot: &Path,
        _https: bool,
    ) -> Option<usize> {
        // Request header pairs for cache variants + conditional revalidation.
        let req_headers = header_pairs_from_head(head);

        // Whether the connection may stay open after this response. Every
        // response on this path must frame it the SAME way: a client that
        // sees "keep-alive" and then "close" (or the reverse) ends up with a
        // connection it cannot reuse.
        let keep_alive = keep_alive_requested(head, 200) && !request_declares_body(head);

        // Check cache first (Vary variants + If-None-Match/If-Modified-Since
        // revalidation). HEAD falls through: cached bodies are never sent.
        let host = head_str_host(head);
        let head_str = std::str::from_utf8(head).unwrap_or("");
        let request_line = head_str.lines().next().unwrap_or("");
        // The target is the second whitespace-separated token of the request
        // line. Iterated rather than collected: the `Vec` was a per-request
        // allocation for three items.
        let mut toks = request_line.split_whitespace();
        let _method = toks.next();
        let target = toks.next().unwrap_or("/");
        // In-flight fill coalescing slot (leader only): published once the
        // file has been read, dropped on any early return so waiters proceed.
        let mut static_fill: Option<cache::FillGuard<'_>> = None;
        if !request_is_head(head) {
            // The key includes the query string: a response that varies by
            // query must not be served for a different query.
            if let Some(key) = cache::ResponseCache::cache_key_for_target("GET", &host, &target) {
                if let Some((cached, stale)) = self.cache.get(&key, &req_headers) {
                    match cache::ResponseCache::revalidate(&cached, &req_headers) {
                        Some(cache::Revalidation::NotModified) => {
                            // Client copy is current: 304, no body.
                            let h304 = cache::ResponseCache::not_modified_headers(&cached);
                            let _ = stream.write_all(&render_response_with(
                                304, reason_phrase(304), &[], &h304,
                                self.config.hsts && self.config.tls_terminated, keep_alive, false,
                            ));
                            let _ = stream.flush();
                            return Some(head.len());
                        }
                        _ => {
                            // Full cached response with a fresh max-age;
                            // stale hits carry a Warning: 110.
                            let headers = cached_serve_headers(&cached, stale);
                            let _ = stream.write_all(&render_response_with(
                                cached.status, reason_phrase(cached.status), &cached.body, &headers,
                                self.config.hsts && self.config.tls_terminated, keep_alive, false,
                            ));
                            let _ = stream.flush();
                            return Some(head.len());
                        }
                    }
                } else if self.config.cache_enabled {
                    // Miss with caching on: either wait for a concurrent fill
                    // of the same key or lead it ourselves (bounded waiter
                    // timeout).
                    match self.cache.begin_fill(&key, &req_headers) {
                        cache::Fill::Filled(cached) => {
                            let headers = cache::ResponseCache::serve_headers(&cached);
                            let _ = stream.write_all(&render_response_with(
                                cached.status, reason_phrase(cached.status), &cached.body, &headers,
                                self.config.hsts && self.config.tls_terminated, keep_alive, false,
                            ));
                            let _ = stream.flush();
                            return Some(head.len());
                        }
                        cache::Fill::Leader(guard) => { static_fill = Some(guard); }
                        cache::Fill::Timeout => { /* fetch independently */ }
                    }
                }
            }
        }

        // Extract path from request line
        let head_str = std::str::from_utf8(head).unwrap_or("");
        let request_line = head_str.lines().next().unwrap_or("");
        let parts: Vec<&str> = request_line.split_whitespace().collect();
        if parts.len() < 2 { return None; }
        let target = parts[1];
        let (raw_path, _query) = split_path_query(target);
        if raw_path.contains("..") || raw_path.contains('\\') { return None; }

        // Resolve the file path. The document root is already canonical
        // (resolved once per server), so the path below it is resolved
        // component-wise: `canonicalize` on the joined path re-resolved every
        // component of the root too (~13 us of `readlink` syscalls per
        // request).
        let rel = raw_path.trim_start_matches('/');
        let canonical = match crate::docroot::resolve_static_under(docroot, rel) {
            Ok(p) => p,
            // Not found, or outside the root: fall through to the normal
            // routing, exactly as the previous canonicalize-based check did.
            Err(_) => return None,
        };

        // Read file
        let data = match std::fs::read(&canonical) {
            Ok(d) => d,
            Err(_) => return None,
        };

        // Determine MIME type
        let mime = match canonical.extension().and_then(|e| e.to_str()) {
            Some("html") | Some("htm") => "text/html; charset=utf-8",
            Some("css") => "text/css; charset=utf-8",
            Some("js") => "application/javascript; charset=utf-8",
            Some("json") => "application/json; charset=utf-8",
            Some("png") => "image/png",
            Some("jpg") | Some("jpeg") => "image/jpeg",
            Some("gif") => "image/gif",
            Some("svg") => "image/svg+xml",
            Some("ico") => "image/x-icon",
            Some("txt") => "text/plain; charset=utf-8",
            Some("xml") => "application/xml; charset=utf-8",
            Some("pdf") => "application/pdf",
            Some("woff") => "font/woff",
            Some("woff2") => "font/woff2",
            _ => "application/octet-stream",
        };

        let is_head = request_line.starts_with("HEAD ");
        let code = 200u16;

        // Check if client accepts gzip
        let accepts_gzip = head_str.lines().any(|l| {
            l.to_lowercase().starts_with("accept-encoding:") && l.to_lowercase().contains("gzip")
        });

        let (body, extra_headers) = if is_head {
            (Vec::new(), Vec::new())
        } else if accepts_gzip {
            // Compress with gzip
            #[cfg(feature = "compression")]
            {
                use std::io::Write;
                let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                let _ = encoder.write_all(&data);
                match encoder.finish() {
                    Ok(compressed) if compressed.len() < data.len() => {
                        (compressed, vec![("Content-Encoding".to_string(), "gzip".to_string())])
                    }
                    _ => (data, Vec::new()),
                }
            }
            #[cfg(not(feature = "compression"))]
            {
                (data, Vec::new())
            }
        } else {
            (data, Vec::new())
        };

        let mut headers = vec![("Content-Type".to_string(), mime.to_string())];
        headers.extend(extra_headers);

        // Validators for conditional revalidation (also sent on the wire):
        // Last-Modified from the file mtime, ETag from size + mtime.
        // Cached file metadata: avoids a stat syscall on every static request.
        // The cache is keyed by path and invalidated after 60 s so file
        // changes are still picked up.
        let meta = Self::cached_file_metadata(&canonical);
        let mtime_secs = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        if let Some(secs) = mtime_secs {
            let file_len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            headers.push(("Last-Modified".to_string(), cache::http_date(secs)));
            headers.push(("ETag".to_string(), format!("\"{:x}-{:x}\"", file_len, secs)));
        }

        // Store in cache (if cacheable). ETag/Last-Modified validators ride in
        // the headers; static responses carry no Vary (single variant). The
        // in-flight fill slot is published so coalesced waiters see the file.
        // Authorization requests are never cached; Cookie requests only in
        // private mode (the cache partitions their entries per user).
        if self.config.cache_enabled && !is_head {
            if let Some(key) = cache::ResponseCache::cache_key_for_target("GET", &host, &target) {
                let cacheable = self.cache.is_request_cacheable(&req_headers).is_some();
                if cacheable {
                    self.cache.put(key, &req_headers, code, headers.clone(), body.clone());
                    if let Some(guard) = static_fill.take() {
                        guard.complete(cache::CachedResponse {
                            status: code,
                            headers: headers.clone(),
                            body: body.clone(),
                            expires: std::time::Instant::now()
                                + std::time::Duration::from_secs(self.config.cache_ttl),
                            etag: None,
                            last_modified: None,
                            vary: cache::ResponseCache::vary_of(&headers),
                            tags: Vec::new(),
                            private: self.config.cache_private
                                && cache::cookie_partition(&req_headers).is_some(),
                        });
                    }
                } else {
                    // Not publishable: release the slot; waiters fetch on their own.
                    drop(static_fill);
                }
            } else {
                // No cache key (unexpected for GET): release the slot.
                drop(static_fill);
            }
        }

        let _ = stream.write_all(&render_response_with(
            code, reason_phrase(code), &body, &headers,
            self.config.hsts && self.config.tls_terminated,
            keep_alive,
            is_head,
        ));
        let _ = stream.flush();
        Some(head.len())
    }

    fn serve_embedded<S: ConnIo>(
        &self,
        stream: &mut S,
        buf: &mut Vec<u8>,
        end: usize,
        head: &[u8],
        https: bool,
        remote: &str,
    ) -> Option<usize> {
        // 1. Full head gate (limits, method, CL/TE framing, Host, cookies). No body read yet.
        let (req, framing) = match self.parse_embed_head(head) {
            Ok(v) => v,
            Err(e) => {
                metrics().parse_errors.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return self.embed_reject(stream, head, embed_error_status(&e));
            }
        };
        self.serve_embedded_parsed(stream, buf, end, head, &req, &framing, https, remote)
    }

    /// Embedded-PHP dispatch with an already-parsed, validated request.
    ///
    /// The async front runs the head gate before it dispatches, so re-parsing
    /// the same head inside the backend duplicated every allocation in the
    /// gate. The wrapper above parses (the sync front and every existing
    /// caller keep that behaviour); this entry point skips that work.
    #[allow(clippy::too_many_arguments)]
    fn serve_embedded_parsed<S: ConnIo>(
        &self,
        stream: &mut S,
        buf: &mut Vec<u8>,
        end: usize,
        head: &[u8],
        req: &Request<'_>,
        framing: &embed::Framing,
        https: bool,
        remote: &str,
    ) -> Option<usize> {

        // 2. Script resolution beneath the canonical docroot (404/403/503) before any body read.
        //
        // The canonical docroot was resolved once at startup: resolving it per
        // request costs ~20 us of `readlink` syscalls and the root is static
        // configuration.
        let root = match self.canonical_docroot() {
            Some(r) => r,
            None => return self.embed_reject(stream, head, 503),
        };
        let script = match docroot::resolve_script_under(root, &req.path) {
            Ok(s) => s,
            Err(e) => return self.embed_reject(stream, head, e.status()),
        };

        // 3. Bounded body: `content_length` was capped by the gate; the read is
        //    time-limited by body_timeout and consumes exactly that many bytes.
        let cl = framing.content_length;
        let body = if cl == 0 {
            Vec::new()
        } else {
            stream.set_io_read_timeout(Some(self.config.body_timeout));
            let r = read_body(stream, buf, end, cl);
            stream.set_io_read_timeout(Some(self.config.header_timeout));
            match r {
                Ok(b) => b,
                Err(BodyReadError::Timeout) => return self.embed_reject(stream, head, 408),
                Err(BodyReadError::Closed) => return self.embed_reject(stream, head, 400),
            }
        };
        let consumed = end + cl;

        // 3b. Response cache: a cacheable GET may be served from the cache
        // without running PHP at all. The lookup happens after the head gate
        // (so a malformed request is still rejected) but before the backend
        // call, and it is variant-aware (Vary) and revalidation-aware
        // (conditional GET -> 304).
        //
        // The head was already parsed into `req`, so its headers are reused
        // instead of re-splitting the head into a second header list.
        let request_headers: &[(String, String)] = &req.headers;
        let host = head_str_host(head);
        let (cache_key, cache_hit, fill_guard) =
            self.php_cache_lookup(head, request_headers, &host, &req.request_uri);
        if let Some(hit) = cache_hit {
            // The cached response must be framed and the connection returned
            // with the same keep-alive decision: an explicit close (or
            // HTTP/1.0 without keep-alive) closes instead of leaving the
            // caller free to serve a pipelined tail.
            let keep_alive = keep_alive_requested(head, 200);
            self.serve_php_cache_hit(
                stream,
                head,
                &cache_key.unwrap_or_default(),
                request_headers,
                hit,
                keep_alive,
                request_is_head(head),
                false,
            );
            return if keep_alive { Some(consumed) } else { None };
        }

        // 4. Dispatch. The backend mutex-free worker call happens without holding any lock.
        let (_, query) = split_path_query(&req.request_uri);
        let cookie_raw = {
            let vals: Vec<&str> = req.headers.iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case("cookie"))
                .map(|(_, v)| v.as_str())
                .collect();
            if vals.is_empty() { None } else { Some(vals.join("; ")) }
        };
        let content_type = req.headers.iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.clone());
        let request = embed::EmbedRequest {
            method: req.method.clone(),
            uri: req.request_uri.clone(),
            script_name: req.path.clone(),
            query_string: query.to_string(),
            script_path: script.clone(),
            document_root: root.to_path_buf(),
            content_type,
            cookie_raw,
            headers: req.headers.clone(),
            body,
            remote_addr: remote.to_string(),
            protocol: framing.protocol.clone(),
            https,
        };
        match self.embed.execute(&self.config, request) {
            Ok(reply) => {
                let code = if (200..=599).contains(&reply.status) { reply.status } else { 502 };
                self.account(head, code);
                // Store the response so the next request for this key is a
                // cache hit, and publish it to any coalesced waiters.
                if let Some(key) = &cache_key {
                    self.php_cache_store(
                        key,
                        &request_headers,
                        code,
                        &reply.headers,
                        &reply.body,
                        fill_guard,
                    );
                }
                let keep_alive = keep_alive_requested(head, code);
                let mut extra = reply.headers.clone();
                if cache_key.is_some() {
                    extra.push(("X-Cache".to_string(), "MISS".to_string()));
                }
                let _ = stream.write_all(&render_response_with(
                    code, reason_phrase(code), &reply.body, &extra,
                    self.config.hsts && self.config.tls_terminated,
                    keep_alive, request_is_head(head),
                ));
                let _ = stream.flush();
                if keep_alive { Some(consumed) } else { None }
            }
            Err((code, _why)) => {
                // The backend failed: nothing publishable, release the slot.
                drop(fill_guard);
                self.embed_reject(stream, head, code)
            }
        }
    }

    #[cfg(feature = "worker-pool")]
    fn serve_worker_pool<S: ConnIo>(
        &self,
        stream: &mut S,
        buf: &mut Vec<u8>,
        end: usize,
        head: &[u8],
        https: bool,
        remote: &str,
    ) -> Option<usize> {
        // 1. Parse head (same gate as embed).
        let (req, framing) = match self.parse_embed_head(head) {
            Ok(v) => v,
            Err(e) => {
                metrics().parse_errors.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return self.embed_reject(stream, head, embed_error_status(&e));
            }
        };
        self.serve_worker_pool_parsed(stream, buf, end, head, &req, &framing, https, remote)
    }

    /// Worker-pool dispatch with an already-parsed, validated request.
    ///
    /// See [`Server::serve_embedded_parsed`]: the async front already ran the
    /// head gate, so this entry point skips the duplicate parse and allocation.
    #[cfg(feature = "worker-pool")]
    #[allow(clippy::too_many_arguments)]
    fn serve_worker_pool_parsed<S: ConnIo>(
        &self,
        stream: &mut S,
        buf: &mut Vec<u8>,
        end: usize,
        head: &[u8],
        req: &Request<'_>,
        framing: &embed::Framing,
        https: bool,
        remote: &str,
    ) -> Option<usize> {
        let _ = https;
        use rphp_ipc::IpcRequest;
        let docroot = match self.config.php_docroot.as_deref() {
            Some(d) => d,
            None => return self.embed_reject(stream, head, 503),
        };
        // The canonical docroot was resolved once at startup (see the embed
        // path): resolving it per request costs ~20 us of syscalls.
        let root = match self.canonical_docroot() {
            Some(r) => r,
            None => return self.embed_reject(stream, head, 503),
        };
        let script = match docroot::resolve_script_under(root, &req.path) {
            Ok(s) => s,
            Err(e) => return self.embed_reject(stream, head, e.status()),
        };
        let cl = framing.content_length;
        let body = if cl == 0 {
            Vec::new()
        } else {
            stream.set_io_read_timeout(Some(self.config.body_timeout));
            let r = read_body(stream, buf, end, cl);
            stream.set_io_read_timeout(Some(self.config.header_timeout));
            match r {
                Ok(b) => b,
                Err(BodyReadError::Timeout) => return self.embed_reject(stream, head, 408),
                Err(BodyReadError::Closed) => return self.embed_reject(stream, head, 400),
            }
        };
        let consumed = end + cl;

        // Response cache: a cacheable GET may be served from the cache
        // without touching the worker pool. Same lookup/store semantics as
        // the embedded and LSAPI paths.
        //
        // The head was already parsed into `req`, so its headers are reused
        // instead of re-splitting the head into a second header list.
        let request_headers: &[(String, String)] = &req.headers;
        let host = head_str_host(head);
        let (cache_key, cache_hit, fill_guard) =
            self.php_cache_lookup(head, request_headers, &host, &req.request_uri);
        if let Some(hit) = cache_hit {
            // Same keep-alive decision as the embedded path: an explicit close
            // (or HTTP/1.0 without keep-alive) must close here.
            let keep_alive = keep_alive_requested(head, 200);
            self.serve_php_cache_hit(
                stream,
                head,
                &cache_key.unwrap_or_default(),
                request_headers,
                hit,
                keep_alive,
                request_is_head(head),
                false,
            );
            return if keep_alive { Some(consumed) } else { None };
        }

        let (_, query) = split_path_query(&req.request_uri);
        let cookie_raw = {
            let vals: Vec<&str> = req.headers.iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case("cookie"))
                .map(|(_, v)| v.as_str())
                .collect();
            if vals.is_empty() { None } else { Some(vals.join("; ")) }
        };
        let content_type = req.headers.iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.clone());

        let ipc_req = IpcRequest {
            method: req.method.clone(),
            uri: req.request_uri.clone(),
            query: query.to_string(),
            content_type,
            cookie: cookie_raw,
            remote_addr: remote.to_string(),
            https,
            proto_num: if framing.protocol == "HTTP/1.0" { 1000 } else { 1001 },
            head_only: request_is_head(head),
            script_path: script.to_string_lossy().to_string(),
            document_root: docroot.to_string_lossy().to_string(),
            open_basedir: None,
            body,
            vars: req.headers.clone(),
            max_out: 8 * 1024 * 1024,
            max_hdr: 64 * 1024,
            max_log: 64 * 1024,
            max_execution_time: self.config.php_worker_pool_timeout,
        };

        // Get or create worker pool.
        //
        // The pool lock is held ONLY while the pool is created or fetched —
        // never across the dispatch. Holding it across the dispatch
        // serialized every PHP request in the process, which defeated the
        // point of a pool of N workers.
        let pool = {
            let mut pool_guard = self.worker_pool.lock().unwrap_or_else(|e| e.into_inner());
            if pool_guard.is_none() {
                let cfg = worker_pool::WorkerPoolConfig {
                    size: self.config.php_worker_pool_size,
                    worker_bin: std::env::var("RPHP_WORKER_BIN")
                        .unwrap_or_else(|_| "rphp-worker".to_string()),
                    docroot: docroot.to_string_lossy().to_string(),
                    max_requests: self.config.php_worker_pool_max_requests,
                    request_timeout: self.config.php_worker_pool_timeout,
                    ini_overrides: String::new(),
                    open_basedir: None,
                    primer: self.config.php_opcache_primer,
                };
                match worker_pool::WorkerPool::new(cfg) {
                    Ok(p) => *pool_guard = Some(Arc::new(p)),
                    Err(e) => {
                        eprintln!("worker-pool init failed: {}", e);
                        return self.embed_reject(stream, head, 503);
                    }
                }
            }
            match pool_guard.as_ref() {
                Some(p) => p.clone(),
                None => return self.embed_reject(stream, head, 503),
            }
        };

        match pool.dispatch(&ipc_req) {
            Ok(reply) => {
                let code = if (200..=599).contains(&reply.status) { reply.status as u16 } else { 502 };
                self.account(head, code);
                let headers: Vec<(String, String)> = reply.headers;
                // Store the response so the next request for this key is a
                // cache hit, and publish it to any coalesced waiters.
                if let Some(key) = &cache_key {
                    self.php_cache_store(
                        key,
                        &request_headers,
                        code,
                        &headers,
                        &reply.body,
                        fill_guard,
                    );
                }
                let keep_alive = keep_alive_requested(head, code);
                let mut extra = headers.clone();
                if cache_key.is_some() {
                    extra.push(("X-Cache".to_string(), "MISS".to_string()));
                }
                let _ = stream.write_all(&render_response_with(
                    code, reason_phrase(code), &reply.body, &extra,
                    self.config.hsts && self.config.tls_terminated,
                    keep_alive, request_is_head(head),
                ));
                let _ = stream.flush();
                if keep_alive { Some(consumed) } else { None }
            }
            Err(_) => {
                // The backend failed: nothing publishable, release the slot.
                drop(fill_guard);
                self.embed_reject(stream, head, 502)
            }
        }
    }
}

/// Transport operations the connection loop needs beyond `Read + Write`.
pub(crate) trait ConnIo: Read + Write {
    /// Set the read timeout on the underlying socket (TLS included).
    fn set_io_read_timeout(&self, d: Option<Duration>);
    /// Peer IP address (no port); empty when unknown.
    fn peer_ip(&self) -> String;
}

impl ConnIo for TcpStream {
    fn set_io_read_timeout(&self, d: Option<Duration>) {
        let _ = self.set_read_timeout(d);
    }
    fn peer_ip(&self) -> String {
        self.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default()
    }
}

impl ConnIo for openssl::ssl::SslStream<TcpStream> {
    fn set_io_read_timeout(&self, d: Option<Duration>) {
        let _ = self.get_ref().set_read_timeout(d);
    }
    fn peer_ip(&self) -> String {
        self.get_ref().peer_addr().map(|a| a.ip().to_string()).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyReadError {
    /// Socket read timed out before the declared body arrived (408).
    Timeout,
    /// EOF or I/O error before the declared body arrived (400).
    Closed,
}

/// Read exactly the bytes up to `start + cl` into `buf`, returning the body.
/// Bytes beyond that (pipelined requests) stay buffered for the caller.
fn read_body<S: Read>(stream: &mut S, buf: &mut Vec<u8>, start: usize, cl: usize) -> Result<Vec<u8>, BodyReadError> {
    let need = start + cl;
    let mut tmp = [0u8; 4096];
    while buf.len() < need {
        match stream.read(&mut tmp) {
            Ok(0) => return Err(BodyReadError::Closed),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                return Err(BodyReadError::Timeout)
            }
            Err(_) => return Err(BodyReadError::Closed),
        }
    }
    Ok(buf[start..need].to_vec())
}

/// Status for a head-gate failure on the embedded route.
fn embed_error_status(e: &ValidationError) -> u16 {
    match e {
        ValidationError::BodyTooLarge => 413,
        ValidationError::ExpectationFailed => 417,
        ValidationError::HeaderTooLarge => 431,
        _ => 400,
    }
}

/// Short plain-text body for generated error responses.
fn status_text(code: u16) -> &'static str {
    match code {
        400 => "bad request",
        403 => "forbidden",
        404 => "not found",
        408 => "request timeout",
        413 => "payload too large",
        417 => "expectation failed",
        431 => "request header fields too large",
        500 => "internal server error",
        501 => "not implemented",
        502 => "bad gateway",
        503 => "service unavailable",
        _ => "error",
    }
}

/// Reason phrase for the status line. Unknown codes use a generic phrase.
fn reason_phrase(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        417 => "Expectation Failed",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

/// Render a full HTTP/1.1 response with a binary-safe body. `Content-Length`
/// and `Connection: close` are always generated here; reserved and invalid
/// `extra` headers are dropped (see `sanitize_backend_headers`). When HSTS is
/// enabled, the server's value replaces any backend `Strict-Transport-Security`.
pub fn render_response_bytes(
    code: u16,
    reason: &str,
    body: &[u8],
    extra: &[(String, String)],
    hsts: bool,
) -> Vec<u8> {
    render_response_with(code, reason, body, extra, hsts, false, false)
}

/// Full renderer. `keep_alive` selects the truthful `Connection` value.
/// `head_only` (HEAD) keeps the representation `Content-Length` but sends no body.
/// 1xx/204/304 never carry `Content-Length` or a body.
pub fn render_response_with(
    code: u16,
    reason: &str,
    body: &[u8],
    extra: &[(String, String)],
    hsts: bool,
    keep_alive: bool,
    head_only: bool,
) -> Vec<u8> {
    let no_body = code < 200 || code == 204 || code == 304;
    let mut out: Vec<u8> = format!("HTTP/1.1 {} {}\r\n", code, reason).into_bytes();
    if !no_body {
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    out.extend_from_slice(if keep_alive {
        b"Connection: keep-alive\r\n"
    } else {
        b"Connection: close\r\n"
    });
    for (k, v) in sanitize_backend_headers(extra) {
        if hsts && k.eq_ignore_ascii_case("strict-transport-security") {
            continue;
        }
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(v.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if hsts {
        out.extend_from_slice(b"Strict-Transport-Security: max-age=63072000; includeSubDomains\r\n");
    }
    out.extend_from_slice(b"\r\n");
    if !head_only && !no_body {
        out.extend_from_slice(body);
    }
    out
}

/// Request method is HEAD (first token of the request line).
fn request_is_head(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    text.split("\r\n")
        .next()
        .and_then(|rl| rl.split_whitespace().next())
        .map_or(false, |m| m.eq_ignore_ascii_case("HEAD"))
}

/// Request method is GET (first token of the request line).
///
/// Cheap equivalent of lowercasing the whole head and testing the prefix
/// `"get "`. Two details of the original are preserved deliberately:
/// - the trailing space is required, so a bare `"GET"` request line is not
///   a GET here;
/// - the whole head had to be valid UTF-8 (the original lowercased the
///   whole head, and an invalid head became an empty string that never
///   matched).
///
/// Only the four leading bytes are inspected otherwise: no lowercase copy of
/// the head is allocated.
fn request_is_get(head: &[u8]) -> bool {
    if std::str::from_utf8(head).is_err() {
        return false;
    }
    head.len() >= 4 && head[..4].eq_ignore_ascii_case(b"GET ")
}

/// Case-insensitive ASCII search for `needle` in `haystack`.
///
/// Avoids allocating a lowercased copy of the haystack: HTTP header values
/// are ASCII in practice, and the ASCII case-folding rules are exactly what
/// the previous `to_ascii_lowercase()` + `contains()` pair applied.
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let hay = haystack.as_bytes();
    let ned = needle.as_bytes();
    if hay.len() < ned.len() {
        return false;
    }
    hay.windows(ned.len()).any(|w| w.eq_ignore_ascii_case(ned))
}

/// Best-effort request header pairs from a raw head, used for cache variants
/// and conditional revalidation (If-None-Match/If-Modified-Since). Tolerant:
/// unparsable lines are skipped and names/values are trimmed.
fn header_pairs_from_head(head: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(head);
    text.lines()
        .skip(1) // request line
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect()
}

/// Response-cache instance for a server configuration: default 64 MiB / 60s
/// TTL with the configured stale-while-revalidate window
/// (`ServerConfig::cache_stale_window`, `RPHP_CACHE_STALE_WINDOW`) and the
/// private (per-user cookie-partitioned) caching mode
/// (`ServerConfig::cache_private`, `RPHP_CACHE_PRIVATE`).
fn response_cache_for(config: &ServerConfig) -> cache::ResponseCache {
    cache::ResponseCache::new(config.cache_max_bytes, std::time::Duration::from_secs(config.cache_ttl))
        .with_stale_window(std::time::Duration::from_secs(config.cache_stale_window))
        .with_private_mode(config.cache_private)
}

/// Headers for serving a cached response: the stored headers plus a fresh
/// `max-age`, and the RFC 9111 `Warning: 110` when serving stale
/// (stale-while-revalidate).
fn cached_serve_headers(cached: &cache::CachedResponse, stale: bool) -> Vec<(String, String)> {
    let mut headers = cache::ResponseCache::serve_headers(cached);
    if stale {
        headers.push(("Warning".to_string(), "110 - \"Response is stale\"".to_string()));
    }
    headers
}

/// Cache tags carried by backend response headers (`X-Cache-Tags:
/// comma-separated`) for group invalidation via `purge_by_tag`.
fn cache_tags_from_headers(headers: &[(String, String)]) -> Vec<String> {
    headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("x-cache-tags"))
        .flat_map(|(_, v)| {
            v.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect::<Vec<_>>()
        })
        .collect()
}

/// Request declares a message body (nonzero Content-Length or any Transfer-Encoding).
fn request_declares_body(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    text.split("\r\n").skip(1).any(|line| match line.split_once(':') {
        Some((name, value)) => {
            let name = name.trim();
            (name.eq_ignore_ascii_case("content-length") && value.trim() != "0")
                || name.eq_ignore_ascii_case("transfer-encoding")
        }
        None => false,
    })
}

/// Text-body convenience wrapper over `render_response_bytes`.
pub fn render_response(
    code: u16,
    reason: &str,
    body: &str,
    extra: &[(String, String)],
    hsts: bool,
) -> Vec<u8> {
    render_response_bytes(code, reason, body.as_bytes(), extra, hsts)
}

/// Path component of a request target for PHP dispatch gating: the query
/// string is stripped, nothing is percent-decoded.
fn is_php_target(target: &str) -> bool {
    let (path, _query) = split_path_query(target);
    path.ends_with(".php")
}

/// Response-header names the server owns (framing / connection management).
/// Backend-supplied copies are dropped so generated framing is unambiguous.
const RESERVED_RESPONSE_HEADERS: &[&str] = &[
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "upgrade",
];

/// Keep only headers that are safe to emit verbatim: token-shaped names,
/// values free of CR/LF/NUL and other controls (HTAB allowed), and not
/// reserved framing/hop-by-hop names.
pub fn sanitize_backend_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(k, v)| {
            !k.is_empty()
                && k.bytes().all(|b| b > 0x20 && b < 0x7f && b != b':')
                && v.bytes().all(|b| b == b'\t' || (b >= 0x20 && b != 0x7f))
                && !RESERVED_RESPONSE_HEADERS.iter().any(|r| k.eq_ignore_ascii_case(r))
        })
        .cloned()
        .collect()
}

impl Server {
    pub fn metrics(&self) -> Arc<Metrics> { metrics() }

    /// Parse + field-limit + validate. Shared by routing and PHP dispatch gating.
    /// Shared parse + limit + validate gate. `mode` selects the body policy.
    ///
    /// The head is split exactly once: `build_raw_parts` both validates the
    /// bytes and yields the parsed slices, and the `Request` is built from
    /// those slices. Re-splitting the same bytes here would repeat the
    /// validation scan and the header `Vec` allocation.
    fn parse_head_with<'a>(&self, head: &'a [u8], mode: BodyMode) -> Result<(Request<'a>, usize), ValidationError> {
        let parts = split_request(head)?;
        let req = Request::from_parts(&parts)?;
        // req.path/request_uri already split + validated (reject, never lossy-default).
        if req.headers.iter().any(|(n, v)| n.len() > self.config.max_field_bytes || v.len() > self.config.max_field_bytes) {
            return Err(ValidationError::HeaderTooLarge);
        }
        let content_length = req.validate_with(mode)?;
        Ok((req, content_length))
    }

    fn parse_valid_head<'a>(&self, head: &'a [u8]) -> Result<Request<'a>, ValidationError> {
        self.parse_head_with(head, BodyMode::Legacy).map(|(req, _)| req)
    }

    /// Embedded-PHP head gate: same shared gate with the bounded-body policy,
    /// plus HTTP/1.0 or HTTP/1.1 only.
    fn parse_embed_head<'a>(&self, head: &'a [u8]) -> Result<(Request<'a>, embed::Framing), ValidationError> {
        // Split once and reuse the parts for both the version check and the
        // request itself (the previous code split the head three times).
        let parts = split_request(head)?;
        let protocol = if parts.version == b"HTTP/1.1" {
            "HTTP/1.1"
        } else if parts.version == b"HTTP/1.0" {
            "HTTP/1.0"
        } else {
            return Err(ValidationError::InvalidHeader);
        };
        let req = Request::from_parts(&parts)?;
        if req.headers.iter().any(|(n, v)| n.len() > self.config.max_field_bytes || v.len() > self.config.max_field_bytes) {
            return Err(ValidationError::HeaderTooLarge);
        }
        let mode = BodyMode::Embedded { max_body: self.config.php_embed_max_body };
        let content_length = req.validate_with(mode)?;
        Ok((req, embed::Framing { content_length, protocol: protocol.to_string() }))
    }

    pub fn handle_head(&self, head: &[u8]) -> Result<Response, ValidationError> {
        let req = self.parse_valid_head(head)?;
        self.route_parsed(&req)
    }

    /// Route an already-parsed request.
    ///
    /// Split out so a caller that has already parsed the head (the request
    /// loop) does not have to parse it again just to route it.
    fn route_parsed(&self, req: &Request<'_>) -> Result<Response, ValidationError> {
        // Fail-open on poisoned mutex: recover guard rather than panic (documented policy).
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        Ok(req.route(&mut *pool))
    }
}


fn bind_reuseport(addr: &str, n: usize) -> std::io::Result<Vec<TcpListener>> {
    use socket2::{Domain, Protocol, Socket, Type};
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        sock.set_reuse_address(true)?;
        sock.set_reuse_port(true)?;
        let a: std::net::SocketAddr = addr.parse().map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        sock.bind(&a.into())?;
        sock.listen(1024)?;
        out.push(sock.into());
    }
    Ok(out)
}

pub fn bind_server(config: ServerConfig) -> std::io::Result<Server> {
    Server::bind(config)
}
pub fn serve(config: ServerConfig) {
    let nf = env_new_or_old("RPHP_NOFILE", "RPHPP_NOFILE").and_then(|v| v.parse().ok()).unwrap_or(65536u64);
    let np = env_new_or_old("RPHP_NPROC", "RPHPP_NPROC").and_then(|v| v.parse().ok()).unwrap_or(4096u64);
    let _ = apply_rlimits(nf, np);
    if let Ok(s) = Server::bind(config) { s.run(); }
}

/// Best-effort resource limits via `prlimit(1)` (util-linux). No unsafe in
/// this crate. Returns Ok(()) if prlimit is unavailable (best-effort).
pub fn apply_rlimits(nofile: u64, nproc: u64) -> std::io::Result<()> {
    let pid = std::process::id().to_string();
    let _ = std::process::Command::new("prlimit")
        .args(["--pid", &pid, &format!("--nofile={}:{}", nofile, nofile),
               &format!("--nproc={}:{}", nproc, nproc)])
        .status();
    Ok(())
}

pub fn serve_tls(config: ServerConfig, acceptor: std::sync::Arc<openssl::ssl::SslAcceptor>) {
    let nf = env_new_or_old("RPHP_NOFILE", "RPHPP_NOFILE").and_then(|v| v.parse().ok()).unwrap_or(65536u64);
    let np = env_new_or_old("RPHP_NPROC", "RPHPP_NPROC").and_then(|v| v.parse().ok()).unwrap_or(4096u64);
    let _ = apply_rlimits(nf, np);
    // One shared Server for every TLS connection: backend state (embedded runtime,
    // LSAPI upstream, pool) must not be rebuilt per connection.
    let srv = Server::new(config.clone());
    if let Ok(listener) = TcpListener::bind(config.bind.as_str()) {
        for incoming in listener.incoming() {
            if let Ok(tcp) = incoming {
                let acc = acceptor.clone();
                let srv = srv.clone();
                let hdr = config.header_timeout;
                std::thread::spawn(move || {
                    // Bound the TLS handshake by the header timeout as well.
                    let _ = tcp.set_read_timeout(Some(hdr));
                    if let Ok(ssl) = acc.accept(tcp) {
                        srv.handle_tls_connection(ssl);
                    }
                });
            }
        }
    }
}


// ---- global request id + metrics ----

pub static METRICS_GLOBAL: OnceLock<Arc<Metrics>> = OnceLock::new();

pub fn metrics() -> Arc<Metrics> {
    METRICS_GLOBAL.get_or_init(|| Arc::new(Metrics::default())).clone()
}

/// The request line of a head (everything before the first CRLF).
///
/// Only the request line carries the request target, so scanning the whole
/// head for it is wasted work on every request.
fn request_line_bytes(head: &[u8]) -> &[u8] {
    match head.windows(2).position(|w| w == b"\r\n") {
        Some(i) => &head[..i],
        None => head,
    }
}

/// The request target (the path) of a request head.
///
/// Scans only the request line, and lossy-decodes only the target itself:
/// the previous version lossy-decoded the entire head (allocating for every
/// request) just to read one token out of the first line.
fn extract_path_head(head: &[u8]) -> String {
    let line = request_line_bytes(head);
    let text = String::from_utf8_lossy(line);
    let mut parts = text.split_whitespace();
    let _m = parts.next();
    if let Some(t) = parts.next() { return t.to_string(); }
    String::new()
}


/// The request-line suffix that identifies HTTP/1.1 (leading space
/// included: the version is separated from the target by one space).
const HTTP11_REQUEST_SUFFIX: &[u8] = b" http/1.1";

fn keep_alive_requested(head: &[u8], status: u16) -> bool {
    if status >= 400 { return false; }
    let text = String::from_utf8_lossy(head);
    let mut http11 = false;
    let mut ka = false;
    let mut close = false;
    // HTTP/1.1 is persistent by default: the version lives on the request line.
    if let Some(rl) = text.split("\r\n").next() {
        let rl = rl.trim_end();
        let rb = rl.as_bytes();
        http11 = rb.len() >= HTTP11_REQUEST_SUFFIX.len()
            && rb[rb.len() - HTTP11_REQUEST_SUFFIX.len()..].eq_ignore_ascii_case(HTTP11_REQUEST_SUFFIX);
    }
    for line in text.split("\r\n") {
        let Some((n, v)) = line.split_once(':') else { continue };
        // The name must be exactly "connection": no leading whitespace and no
        // space before the colon (a lenient match here would accept a
        // malformed header the previous code rejected).
        if n.eq_ignore_ascii_case("connection") {
            if contains_ignore_ascii_case(v, "keep-alive") { ka = true; }
            if contains_ignore_ascii_case(v, "close") { close = true; }
        }
    }
    if close { return false; }
    ka || http11
}

fn cookie_dup_in_head(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    for line in text.split("\r\n") {
        // ASCII case-insensitive prefix test: no lowercased copy per line.
        let b = line.as_bytes();
        if b.len() >= 7 && b[..7].eq_ignore_ascii_case(b"cookie:") {
            // The prefix is ASCII, so byte 7 is a char boundary.
            let val = line[7..].trim();
            if let Ok(h) = RawHeader::from_bytes(val.as_bytes()) {
                if let Ok(rc) = h.parse() {
                    return rc.ordered.len() != rc.canonical.len();
                }
            }
        }
    }
    false
}

fn shadow_selected(ratio: f64) -> bool {
    if ratio >= 1.0 {
        return true;
    }
    if ratio <= 0.0 {
        return false;
    }
    use std::sync::atomic::AtomicU64;
    static C: AtomicU64 = AtomicU64::new(0);
    let n = C.fetch_add(1, Ordering::SeqCst);
    (n % 1000) < (ratio * 1000.0) as u64
}

// ---- Metrics ----

/// Status-code counters without a lock on the hot path.
///
/// `record_request` runs on EVERY request, and it used to take a global
/// `Mutex<BTreeMap>`. At high concurrency that mutex is a futex contention
/// point: measured on the worker-pool backend, the front's per-request cost
/// was 55-60% system time (futex + syscall), not computation.
///
/// Real HTTP status codes fit in a small fixed range, so they live in an
/// array of atomics. Anything outside that range goes to a rarely-taken map.
pub struct StatusCounts {
    /// Counters for status codes below `StatusCounts::FAST_LIMIT`.
    fast: Vec<AtomicU64>,
    /// Counter for status codes at or above `StatusCounts::FAST_LIMIT`.
    slow: std::sync::Mutex<std::collections::BTreeMap<u16, u64>>,
}

impl StatusCounts {
    /// Status codes below this are counted in the lock-free array.
    pub const FAST_LIMIT: usize = 1024;

    fn new() -> Self {
        let mut fast = Vec::with_capacity(Self::FAST_LIMIT);
        for _ in 0..Self::FAST_LIMIT {
            fast.push(AtomicU64::new(0));
        }
        Self {
            fast,
            slow: std::sync::Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    /// Count one response with this status.
    pub fn record(&self, status: u16) {
        if (status as usize) < Self::FAST_LIMIT {
            self.fast[status as usize].fetch_add(1, Ordering::Relaxed);
            return;
        }
        if let Ok(mut m) = self.slow.lock() {
            *m.entry(status).or_insert(0) += 1;
        }
    }

    /// A consistent-enough snapshot for the metrics exposition.
    pub fn snapshot(&self) -> std::collections::BTreeMap<u16, u64> {
        let mut out = std::collections::BTreeMap::new();
        for (i, c) in self.fast.iter().enumerate() {
            let v = c.load(Ordering::Relaxed);
            if v != 0 {
                out.insert(i as u16, v);
            }
        }
        if let Ok(m) = self.slow.lock() {
            for (k, v) in m.iter() {
                out.insert(*k, *v);
            }
        }
        out
    }
}

impl Default for StatusCounts {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Default)]
pub struct Metrics {
    pub requests_total: AtomicU64,
    pub by_status: StatusCounts,
    pub pool_acquires: AtomicU64,
    pub pool_misses: AtomicU64,
    pub parse_errors: AtomicU64,
    pub cookie_dup_hits: AtomicU64,
    // shadow aliases
    pub shadowed: AtomicU64,
    pub shadowed_total: AtomicU64,
    pub shadow_requests: AtomicU64,
    pub shadow_count: AtomicU64,
    pub canary_shadowed: AtomicU64,
    pub shadow_status_diffs: AtomicU64,
    pub shadow_diffs: AtomicU64,
    // convenience aliases (same value updated together not possible; methods update all)
}

impl Metrics {
    pub fn new() -> Self { Self::default() }
    pub fn record_request(&self, status: u16) {
        self.requests_total.fetch_add(1, Ordering::SeqCst);
        self.by_status.record(status);
    }
    pub fn pool_acquire(&self) { self.pool_acquires.fetch_add(1, Ordering::SeqCst); }
    pub fn pool_miss(&self) { self.pool_misses.fetch_add(1, Ordering::SeqCst); }
    pub fn parse_error(&self) { self.parse_errors.fetch_add(1, Ordering::SeqCst); }
    pub fn cookie_dup(&self) { self.cookie_dup_hits.fetch_add(1, Ordering::SeqCst); }
    pub fn inc_shadow(&self) {
        self.shadowed.fetch_add(1, Ordering::SeqCst);
        self.shadowed_total.fetch_add(1, Ordering::SeqCst);
        self.shadow_requests.fetch_add(1, Ordering::SeqCst);
        self.shadow_count.fetch_add(1, Ordering::SeqCst);
        self.canary_shadowed.fetch_add(1, Ordering::SeqCst);
    }
    pub fn inc_shadow_diff(&self) {
        self.shadow_status_diffs.fetch_add(1, Ordering::SeqCst);
        self.shadow_diffs.fetch_add(1, Ordering::SeqCst);
    }
    pub fn exposition(&self) -> String { self.to_string() }
    pub fn render(&self) -> String { self.to_string() }
    pub fn prometheus(&self) -> String { self.to_string() }
    pub fn to_prometheus_text(&self) -> String { self.to_string() }
}

impl std::fmt::Display for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let rt = self.requests_total.load(Ordering::SeqCst);
        writeln!(f, "# HELP requests_total Total requests handled")?;
        writeln!(f, "# TYPE requests_total counter")?;
        writeln!(f, "requests_total {}", rt)?;
        let map = self.by_status.snapshot();
        writeln!(f, "# HELP by_status Requests by status code")?;
        writeln!(f, "# TYPE by_status counter")?;
        for (status, count) in &map {
            writeln!(f, "by_status{{status=\"{}\"}} {}", status, count)?;
            writeln!(f, "requests_by_status{{status=\"{}\"}} {}", status, count)?;
        }
        let pa = self.pool_acquires.load(Ordering::SeqCst);
        let pm = self.pool_misses.load(Ordering::SeqCst);
        let pe = self.parse_errors.load(Ordering::SeqCst);
        let cd = self.cookie_dup_hits.load(Ordering::SeqCst);
        let sh = self.shadowed_total.load(Ordering::SeqCst);
        let sd = self.shadow_status_diffs.load(Ordering::SeqCst);
        macro_rules! line {
            ($name:expr, $val:expr) => {{
                writeln!(f, "# TYPE {} counter", $name)?;
                writeln!(f, "{} {}", $name, $val)?;
            }};
        }
        line!("pool_acquires", pa);
        line!("pool_misses", pm);
        line!("parse_errors", pe);
        line!("cookie_dup_hits", cd);
        line!("shadowed", sh);
        line!("shadowed_total", sh);
        line!("shadow_requests", sh);
        line!("shadow_count", sh);
        line!("canary_shadowed", sh);
        line!("shadow_status_diffs", sd);
        line!("shadow_diffs", sd);
        Ok(())
    }
}

// ---- RphpConfig ----

#[derive(Debug, Clone, PartialEq)]
pub struct RphpConfig {
    pub bind: String,
    pub max_conns: usize,
    pub timeout_ms: u64,
    pub allow_public: bool,
    pub shadow_ratio: f64,
    pub version: &'static str,
    pub server: ServerConfig,
}

impl Default for RphpConfig {
    fn default() -> Self {
        let sc = ServerConfig::default();
        Self {
            bind: sc.bind.clone(),
            max_conns: sc.max_conns,
            timeout_ms: sc.header_timeout.as_millis() as u64,
            allow_public: sc.allow_public,
            shadow_ratio: sc.shadow_ratio,
            version: RPHP_VERSION,
            server: sc,
        }
    }
}

/// Resolve a user-facing environment variable by its NEW `RPHP_` name,
/// falling back to the deprecated `RPHPP_` name for backwards compatibility.
/// When both are set, the new name wins.
fn env_new_or_old(new: &str, old: &str) -> Option<String> {
    std::env::var(new).ok().or_else(|| std::env::var(old).ok())
}

/// Parse a millisecond env value (async PHP admission deadline).
#[cfg(feature = "async-http")]
fn parse_ms_env(v: &str) -> Option<Duration> {
    v.trim().parse::<u64>().ok().map(Duration::from_millis)
}

#[cfg(test)]
mod env_alias_tests {
    use super::env_new_or_old;

    #[test]
    fn new_name_wins_then_deprecated_fallback() {
        // Unique names so parallel test binaries/threads never interfere.
        unsafe { std::env::set_var("RPHP_TEST_ALIAS_X", "new"); }
        unsafe { std::env::set_var("RPHPP_TEST_ALIAS_X", "old"); }
        assert_eq!(
            env_new_or_old("RPHP_TEST_ALIAS_X", "RPHPP_TEST_ALIAS_X").as_deref(),
            Some("new")
        );
        unsafe { std::env::remove_var("RPHP_TEST_ALIAS_X"); }
        assert_eq!(
            env_new_or_old("RPHP_TEST_ALIAS_X", "RPHPP_TEST_ALIAS_X").as_deref(),
            Some("old")
        );
        unsafe { std::env::remove_var("RPHPP_TEST_ALIAS_X"); }
        assert_eq!(env_new_or_old("RPHP_TEST_ALIAS_X", "RPHPP_TEST_ALIAS_X"), None);
    }

    /// The admission deadline has its own env variable and default; it must
    /// not silently inherit any execution timeout.
    #[test]
    fn admit_timeout_default_and_millisecond_parsing() {
        let cfg = super::ServerConfig::default();
        assert_eq!(cfg.php_admit_timeout, std::time::Duration::from_secs(5));
        assert_ne!(
            cfg.php_admit_timeout,
            std::time::Duration::from_secs(cfg.php_worker_pool_timeout as u64),
            "queue deadline must stay distinct from the execution timeout"
        );

        #[cfg(feature = "async-http")]
        {
            assert_eq!(
                super::parse_ms_env("250"),
                Some(std::time::Duration::from_millis(250))
            );
            assert_eq!(
                super::parse_ms_env(" 1500 "),
                Some(std::time::Duration::from_millis(1500))
            );
            assert_eq!(super::parse_ms_env("nope"), None);
            assert_eq!(super::parse_ms_env("-1"), None);
        }
    }
}

impl RphpConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Some(v) = env_new_or_old("RPHP_BIND", "RPHPP_BIND") {
            cfg.bind = v.clone();
            cfg.server.bind = v;
        }
        if let Some(v) = env_new_or_old("RPHP_THREADS", "RPHPP_THREADS") {
            if let Ok(n) = v.parse::<usize>() {
                cfg.server.threads = n;
            }
        }
        if let Some(v) = env_new_or_old("RPHP_MAX_CONNS", "RPHPP_MAX_CONNS") {
            if let Ok(n) = v.parse::<usize>() {
                cfg.max_conns = n;
                cfg.server.max_conns = n;
            }
        }
        if let Some(v) = env_new_or_old("RPHP_TIMEOUT_MS", "RPHPP_TIMEOUT_MS") {
            if let Ok(ms) = v.parse::<u64>() {
                cfg.timeout_ms = ms;
                let d = Duration::from_millis(ms);
                cfg.server.header_timeout = d;
                cfg.server.body_timeout = d;
                cfg.server.idle_timeout = d;
            }
        }
        if let Some(v) = env_new_or_old("RPHP_ALLOW_PUBLIC", "RPHPP_ALLOW_PUBLIC") {
            let b = v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes");
            cfg.allow_public = b;
            cfg.server.allow_public = b;
        }
        if let Some(v) = env_new_or_old("RPHP_SHADOW_RATIO", "RPHPP_SHADOW_RATIO") {
            if let Ok(r) = v.parse::<f64>() {
                let r = r.clamp(0.0, 1.0);
                cfg.shadow_ratio = r;
                cfg.server.shadow_ratio = r;
            }
        }
        if let Some(v) = env_new_or_old("RPHP_HSTS", "RPHPP_HSTS") {
            let b = v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes");
            cfg.server.hsts = b;
        }
        if let Some(v) = env_new_or_old("RPHP_PHP_BIN", "RPHPP_PHP_BIN") { cfg.server.php_bin = Some(std::path::PathBuf::from(v)); }
        if let Some(v) = env_new_or_old("RPHP_PHP_SOCK", "RPHPP_PHP_SOCK") { cfg.server.php_sock = Some(std::path::PathBuf::from(v)); }
        if let Some(v) = env_new_or_old("RPHP_DOCROOT", "RPHPP_PHP_DOCROOT") { cfg.server.php_docroot = Some(std::path::PathBuf::from(v)); }
        if let Some(v) = env_new_or_old("RPHP_PHP_FIXTURE", "RPHPP_PHP_FIXTURE") { cfg.server.php_fixture = Some(std::path::PathBuf::from(v)); }
        if let Some(v) = env_new_or_old("RPHP_PHP_TWO_LINE", "RPHPP_PHP_TWO_LINE") { cfg.server.php_two_line_fixture = Some(std::path::PathBuf::from(v)); }
        if let Some(v) = env_new_or_old("RPHP_PHP_ERR_LOG", "RPHPP_PHP_ERR_LOG") { cfg.server.php_err_log = Some(std::path::PathBuf::from(v)); }
        // Opt-in embedded PHP. Requires `--features php-embed` to execute; without
        // it, embed requests fail closed with 503 (see `PHP_EMBED_COMPILED`).
        if let Some(v) = env_new_or_old("RPHP_EMBED", "RPHPP_PHP_EMBED") {
            cfg.server.php_embed = v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes");
        }
        if let Some(v) = env_new_or_old("RPHP_EMBED_MAX_BODY", "RPHPP_PHP_EMBED_MAX_BODY") {
            if let Ok(n) = v.parse::<usize>() { cfg.server.php_embed_max_body = n; }
        }
        if let Some(v) = env_new_or_old("RPHP_EMBED_QUEUE", "RPHPP_PHP_EMBED_QUEUE") {
            if let Ok(n) = v.parse::<usize>() { cfg.server.php_embed_queue = n.max(1); }
        }
        if let Some(v) = env_new_or_old("RPHP_EMBED_TIMEOUT", "RPHPP_PHP_EMBED_TIMEOUT") {
            if let Ok(n) = v.parse::<u32>() { cfg.server.php_embed_timeout = n; }
        }
        // Opt-in worker-pool PHP. Requires `--features worker-pool` to execute.
        if let Some(v) = env_new_or_old("RPHP_WORKER_POOL", "RPHPP_PHP_WORKER_POOL") {
            cfg.server.php_worker_pool = v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes");
        }
        if let Some(v) = env_new_or_old("RPHP_WORKER_POOL_SIZE", "RPHPP_PHP_WORKER_POOL_SIZE") {
            if let Ok(n) = v.parse::<usize>() { cfg.server.php_worker_pool_size = n.max(1); }
        }
        if let Some(v) = env_new_or_old("RPHP_WORKER_POOL_MAX_REQUESTS", "RPHPP_PHP_WORKER_POOL_MAX_REQUESTS") {
            if let Ok(n) = v.parse::<u64>() { cfg.server.php_worker_pool_max_requests = n; }
        }
        if let Some(v) = env_new_or_old("RPHP_WORKER_POOL_TIMEOUT", "RPHPP_PHP_WORKER_POOL_TIMEOUT") {
            if let Ok(n) = v.parse::<u32>() { cfg.server.php_worker_pool_timeout = n; }
        }
        // Async PHP queue deadline, independent of the execution timeouts above.
        // Milliseconds; a non-numeric value keeps the 5s default.
        #[cfg(feature = "async-http")]
        if let Some(v) = env_new_or_old("RPHP_PHP_ADMIT_TIMEOUT_MS", "RPHPP_PHP_ADMIT_TIMEOUT_MS") {
            if let Some(t) = parse_ms_env(&v) { cfg.server.php_admit_timeout = t; }
        }
        // Worker-pool primer / prefork model (shared OPcache). Unset = off
        // (exec model).
        if let Some(v) = env_new_or_old("RPHP_OPCACHE_PRIMER", "RPHPP_OPCACHE_PRIMER") {
            cfg.server.php_opcache_primer =
                v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes");
        }
        // Worker binary: user-facing `RPHP_WORKER_BIN` (formerly
        // `RPHPP_PHP_WORKER_BIN`). Also re-exported as the internal
        // parent->child handoff var of the same name (read by worker_pool.rs).
        if let Some(v) = env_new_or_old("RPHP_WORKER_BIN", "RPHPP_PHP_WORKER_BIN") {
            unsafe { std::env::set_var("RPHP_WORKER_BIN", v); }
        }
        if let Some(v) = env_new_or_old("RPHP_TLS_TERMINATED", "RPHPP_TLS_TERMINATED") {
            let b = v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes");
            cfg.server.tls_terminated = b;
        }
        // WebSocket tunnel backend (host:port). Unset = websocket upgrades
        // are refused 501 (never dispatched to PHP).
        if let Some(v) = env_new_or_old("RPHP_WS_BACKEND", "RPHPP_WS_BACKEND") {
            cfg.server.ws_backend = Some(v);
        }
        // URL rewrite rules, comma-separated `pattern=replacement` pairs
        // (empty/unset = rewriting disabled).
        if let Some(v) = env_new_or_old("RPHP_REWRITE_RULES", "RPHPP_REWRITE_RULES") {
            cfg.server.rewrite_rules = rewrite::parse_rules(&v);
        }
        // Response cache master switch. Unset = off (the cache is opt-in, so
        // a default deployment never serves a stale or partitioned entry).
        if let Some(v) = env_new_or_old("RPHP_CACHE_ENABLED", "RPHPP_CACHE_ENABLED") {
            cfg.server.cache_enabled =
                v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes");
        }
        // Response-cache TTL in seconds. Unset = 60.
        if let Some(v) = env_new_or_old("RPHP_CACHE_TTL", "RPHPP_CACHE_TTL") {
            if let Ok(n) = v.parse::<u64>() { cfg.server.cache_ttl = n; }
        }
        // Response-cache size bound in bytes. Unset = 64 MiB.
        if let Some(v) = env_new_or_old("RPHP_CACHE_MAX_BYTES", "RPHPP_CACHE_MAX_BYTES") {
            if let Ok(n) = v.parse::<usize>() { cfg.server.cache_max_bytes = n; }
        }
        // Response-cache stale-while-revalidate window in seconds (time
        // beyond the TTL an expired response stays servable). Unset = 60.
        if let Some(v) = env_new_or_old("RPHP_CACHE_STALE_WINDOW", "RPHPP_CACHE_STALE_WINDOW") {
            if let Ok(n) = v.parse::<u64>() { cfg.server.cache_stale_window = n; }
        }
        // Private caching: per-user cache partitioning by Cookie value.
        // Unset = off (Cookie requests bypass the cache).
        if let Some(v) = env_new_or_old("RPHP_CACHE_PRIVATE", "RPHPP_CACHE_PRIVATE") {
            cfg.server.cache_private =
                v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes");
        }
        cfg.version = RPHP_VERSION;
        // also allow git hash override? version fixed compile-time
        cfg
    }
    pub fn to_server_config(&self) -> ServerConfig { self.server.clone() }
    pub fn server_config(&self) -> ServerConfig { self.server.clone() }
    pub fn into_server_config(self) -> ServerConfig { self.server }
}

impl From<RphpConfig> for ServerConfig {
    fn from(c: RphpConfig) -> Self { c.server }
}

// version constant
pub const RPHP_VERSION: &str = match option_env!("GIT_HASH") {
    Some(h) => h,
    None => "dev",
};
pub const VERSION: &str = RPHP_VERSION;
pub const GIT_HASH: Option<&str> = option_env!("GIT_HASH");

/// TLS termination (upstream-facing). Fail-closed: missing/invalid
/// cert+key is Err; plaintext and TLS never share a listener.
pub mod tls {
    use std::path::{Path, PathBuf};

    #[derive(Debug, Clone)]
    pub struct TlsConfig {
        pub cert_pem: PathBuf,
        pub key_pem: PathBuf,
    }

    #[derive(Debug)]
    pub enum TlsError {
        Io(String),
        Ssl(String),
    }

    impl std::fmt::Display for TlsError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                TlsError::Io(s) => write!(f, "tls io: {}", s),
                TlsError::Ssl(s) => write!(f, "tls ssl: {}", s),
            }
        }
    }

    impl std::error::Error for TlsError {}

    /// Build an OpenSSL acceptor from PEM chain + key. No verification
    /// fallback: callers present real certs; tests use ephemeral self-signed.
    pub fn make_acceptor(cfg: &TlsConfig) -> Result<openssl::ssl::SslAcceptor, TlsError> {
        if !Path::new(&cfg.cert_pem).exists() || !Path::new(&cfg.key_pem).exists() {
            return Err(TlsError::Io("cert or key file missing".into()));
        }
        let mut b = openssl::ssl::SslAcceptor::mozilla_intermediate(
            openssl::ssl::SslMethod::tls(),
        )
        .map_err(|e| TlsError::Ssl(e.to_string()))?;
        b.set_private_key_file(&cfg.key_pem, openssl::ssl::SslFiletype::PEM)
            .map_err(|e| TlsError::Ssl(e.to_string()))?;
        b.set_certificate_chain_file(&cfg.cert_pem)
            .map_err(|e| TlsError::Ssl(e.to_string()))?;
        b.check_private_key()
            .map_err(|e| TlsError::Ssl(e.to_string()))?;
        Ok(b.build())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::process::Command;

        fn openssl_cli() -> bool {
            Command::new("openssl").arg("version").output().map(|o| o.status.success()).unwrap_or(false)
        }

        fn self_signed(dir: &Path) -> Option<TlsConfig> {
            let cert = dir.join("t.crt");
            let key = dir.join("t.key");
            let st = Command::new("openssl")
                .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes",
                    "-keyout"]).arg(&key)
                .args(["-out"]).arg(&cert)
                .args(["-days", "1", "-subj", "/CN=127.0.0.1"])
                .output().ok()?;
            if !st.status.success() || !cert.exists() || !key.exists() { return None; }
            Some(TlsConfig { cert_pem: cert, key_pem: key })
        }

        #[test]
        fn tls_missing_files_reject() {
            let bad = TlsConfig {
                cert_pem: PathBuf::from("/nonexistent/x.crt"),
                key_pem: PathBuf::from("/nonexistent/x.key"),
            };
            assert!(matches!(make_acceptor(&bad), Err(TlsError::Io(_))));
        }

        #[test]
        fn tls_loopback_healthz() {
            if !openssl_cli() {
                eprintln!("SKIP: openssl CLI missing");
                return;
            }
            let dir = std::env::temp_dir().join(format!("rphp-tls-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = self_signed(&dir).expect("self-signed cert");
            let acceptor = make_acceptor(&cfg).expect("acceptor");
            let acceptor = std::sync::Arc::new(acceptor);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok();
                let mut tls = acceptor.accept(stream).unwrap();
                let mut buf = [0u8; 4096];
                let n = {
                    use std::io::Read;
                    tls.read(&mut buf).unwrap()
                };
                assert!(buf[..n].starts_with(b"GET /healthz"));
                let body = b"ok";
                write!(tls, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                tls.write_all(body).unwrap();
                tls.flush().unwrap();
            });
            let stream = std::net::TcpStream::connect(addr).unwrap();
            let mut connector = openssl::ssl::SslConnector::builder(openssl::ssl::SslMethod::tls()).unwrap();
            connector.set_verify(openssl::ssl::SslVerifyMode::NONE);
            let mut tls = connector.build().connect("127.0.0.1", stream).unwrap();
            write!(tls, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
            tls.flush().unwrap();
            let mut resp = Vec::new();
            tls.read_to_end(&mut resp).unwrap();
            assert!(resp.starts_with(b"HTTP/1.1 200"));
            server.join().unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// Live PHP dispatch over real LSAPI (evidence: packet-layout.md, req-*.bin).
/// Single-Cookie-line shape only; two-line shapes are template-replayable.
/// Fail-closed: any I/O, framing, or status anomaly → 502/503, never partial output.
pub mod php_upstream {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::Child;
    use std::time::Duration;

    pub struct PhpUpstream {
        pub bin: PathBuf,
        pub sock: PathBuf,
        pub docroot: PathBuf,
        /// Single-line-shape template packet (captured against this docroot).
        template_single: Vec<u8>,
        /// Optional two-Cookie-line-shape template packet.
        template_two: Option<Vec<u8>>,
        child: Option<Child>,
        pgid: Option<i32>,
    }

    impl PhpUpstream {
        /// Load templates. `fixture` is a captured type-1 packet for the docroot
        /// (single-line shape). `two_line_fixture`, if given, enables duplicate-
        /// Cookie-line forwarding.
        pub fn from_fixture(
            bin: &Path,
            sock: PathBuf,
            docroot: PathBuf,
            fixture: &Path,
            two_line_fixture: Option<&Path>,
        ) -> std::io::Result<Self> {
            let pkt = std::fs::read(fixture)?;
            if pkt.len() < 684 || &pkt[0..2] != b"LS" {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "bad fixture"));
            }
            let two = match two_line_fixture {
                Some(p) => {
                    let b = std::fs::read(p)?;
                    if b.len() < 700 || &b[0..2] != b"LS" { None } else { Some(b) }
                }
                None => None,
            };
            Ok(Self {
                bin: bin.to_path_buf(),
                sock,
                docroot,
                template_single: pkt,
                template_two: two,
                child: None,
                pgid: None,
            })
        }

        pub fn ensure_php(&mut self, err_log: &Path) -> std::io::Result<()> {
            if self.child.is_none() {
                let c = rphp_supervisor::real::spawn_lsphp(&self.bin, &self.sock, 10, 1000, false, err_log)?;
                self.pgid = Some(c.id() as i32);
                self.child = Some(c);
            }
            if !rphp_supervisor::real::wait_for_socket(&self.sock, Duration::from_secs(15)) {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "lsphp bind"));
            }
            Ok(())
        }

        fn rd(stream: &mut UnixStream, n: usize) -> std::io::Result<Vec<u8>> {
            let mut b = Vec::with_capacity(n);
            let mut tmp = [0u8; 2048];
            let t0 = std::time::Instant::now();
            stream.set_read_timeout(Some(Duration::from_millis(20))).ok();
            while b.len() < n {
                let want = (n - b.len()).min(tmp.len());
                match stream.read(&mut tmp[..want]) {
                    Ok(0) => break,
                    Ok(k) => { b.extend_from_slice(&tmp[..k]); }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {
                        if t0.elapsed() > Duration::from_millis(200) { break; }
                    }
                    Err(e) => return Err(e),
                }
            }
            stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
            Ok(b)
        }

        /// Forward a raw client request head to lsphp and return its response.
        pub fn dispatch_head(&mut self, raw_head: &[u8]) -> std::io::Result<(u16, Vec<(String, String)>, Vec<u8>)> {
            // count Cookie: lines -> shape
            let cookie_lines: Vec<&[u8]> = raw_head.split(|&b| b == b'\n')
                .filter(|l| l.to_ascii_lowercase().starts_with(b"cookie:"))
                .collect();
            let two = cookie_lines.len() >= 2;
            let tmpl = if two { self.template_two.as_ref().unwrap_or(&self.template_single) } else { &self.template_single };

            // find raw tail start in template
            let raw_start = tmpl.windows(4).rposition(|w| w == b"GET ").unwrap_or(0);
            // build raw tail from client head (ensure trailing blank line)
            let mut tail = raw_head.to_vec();
            // force keep-alive (case-insensitive) so lsphp keeps the UDS connection
            // reusable for pooling; rewrite in place over the same byte length.
            {
                let needle = b"connection:";
                let mut i = 0;
                while i + needle.len() <= tail.len() {
                    if tail[i..].starts_with(needle) {
                        // find end of this header line
                        let line_end = tail[i..].iter().position(|&b| b == b'\r' || b == b'\n').map(|p| i + p).unwrap_or(tail.len());
                        let val = &tail[i..line_end];
                        let vlow: Vec<u8> = val.iter().map(|b| b.to_ascii_lowercase()).collect();
                        if vlow.windows(6).any(|w| w == b"close ") || vlow.ends_with(b"close") {
                            // replace value portion after colon
                            if let Some(colon) = tail[i..line_end].iter().position(|&b| b == b':') {
                                let vs = i + colon + 1;
                                // overwrite value bytes with " keep-alive" padded to original len
                                let orig_len = line_end - vs;
                                let newv = b" keep-alive";
                                for k in 0..orig_len {
                                    tail[vs + k] = if k < newv.len() { newv[k] } else { b' ' };
                                }
                            }
                        }
                        i = line_end;
                    } else {
                        i += 1;
                    }
                }
            }
            if !tail.ends_with(b"\r\n\r\n") {
                if tail.ends_with(b"\r\n") { tail.extend_from_slice(b"\r\n"); }
                else { tail.extend_from_slice(b"\r\n\r\n"); }
            }
            // compute last-value length: value of last Cookie: line
            let mut last_val_len: usize = 0;
            for l in &cookie_lines {
                // value after "cookie:" (case-insensitive) trimmed
                let lower = l.to_ascii_lowercase();
                let idx = lower.iter().position(|&b| b == b':').map(|i| i + 1).unwrap_or(0);
                let v = &l[idx..];
                let v = v.trim_ascii();
                last_val_len = v.len();
            }
            if cookie_lines.is_empty() {
                // no cookie: use a single dummy? use 0
                last_val_len = 0;
            }

            // assemble
            let mut pkt = Vec::with_capacity(tmpl.len() + tail.len());
            pkt.extend_from_slice(&tmpl[..raw_start]);
            pkt.extend_from_slice(&tail);

            // fix lengths
            let total = pkt.len() as u32;
            // frame len @4 (magic+type at 0..4? magic 2 + type 2 = 4, len at 4)
            pkt[4..8].copy_from_slice(&total.to_le_bytes());
            // field0 @8 = tail_len + 4
            let field0 = (tail.len() as u32) + 4;
            pkt[8..12].copy_from_slice(&field0.to_le_bytes());

            // flag @32
            if two {
                pkt[32..36].copy_from_slice(&1u32.to_le_bytes());
            } else {
                pkt[32..36].copy_from_slice(&0u32.to_le_bytes());
            }
            // marker @680 (two-shape only): ensure 0x48 for two
            if two && pkt.len() > 684 {
                pkt[680..684].copy_from_slice(&0x48u32.to_le_bytes());
            } else if !two && pkt.len() > 684 {
                pkt[680..684].copy_from_slice(&0u32.to_le_bytes());
            }
            // u16 @544 (prefix offset 536) = last_val_len
            if pkt.len() >= 546 {
                pkt[544..546].copy_from_slice(&(last_val_len as u16).to_le_bytes());
            }

            // fresh connection per request (lsphp is one-request-per-connection)
            let mut s = UnixStream::connect(&self.sock)?;
            let h = Self::rd(&mut s, 8)?;
            if h.len() < 8 || &h[0..2] != b"LS" {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "no hello"));
            }
            let hlen = u32::from_le_bytes(h[4..8].try_into().unwrap()) as usize;
            let _ = Self::rd(&mut s, hlen.min(8))?;
            s.set_read_timeout(Some(Duration::from_secs(10))).ok();
            if let Err(e) = s.write_all(&pkt) {
                return Err(e);
            }
            // read response
            let mut carry: Option<[u8; 8]> = None;
            let mut status = 500u16;
            let mut headers = Vec::new();
            let mut body = Vec::new();
            loop {
                let h: [u8; 8] = match carry.take() {
                    Some(h) => h,
                    None => {
                        let v = Self::rd(&mut s, 8)?;
                        if v.len() < 8 { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "hdr")); }
                        v.try_into().unwrap()
                    }
                };
                if &h[0..2] != b"LS" { return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "magic")); }
                let typ = u16::from_le_bytes([h[2], h[3]]);
                let len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
                if typ == rphp_lsapi::wire::T_END { break; }
                let raw = Self::rd(&mut s, len)?;
                if raw.len() < 8 { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "body")); }
                let (p, nx) = raw.split_at(raw.len() - 8);
                let mut nh = [0u8; 8]; nh.copy_from_slice(nx); carry = Some(nh);
                match typ {
                    t if t == rphp_lsapi::wire::T_RESP_HEADERS => {
                        let (st, hd) = rphp_lsapi::wire::parse_resp_headers(p)
                            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "hdrs"))?;
                        status = st as u16;
                        headers = hd;
                    }
                    t if t == rphp_lsapi::wire::T_RESP_BODY => body.extend_from_slice(p),
                    _ => { return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "type")); }
                }
            }
            Ok((status, headers, body))
        }

        pub fn kill(&mut self) {
            if let Some(pgid) = self.pgid {
                // Avoid unsafe in this crate: shell out to kill(1).
                let _ = std::process::Command::new("kill")
                    .arg("-TERM")
                    .arg(format!("-{}", pgid))
                    .status();
            }
            if let Some(mut c) = self.child.take() { let _ = c.kill(); let _ = c.wait(); }
        }
    }

    impl Drop for PhpUpstream {
        fn drop(&mut self) { self.kill(); }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn dispatch_live_php() {
            let bin = Path::new("/var/www/vhosts/universe-reverse/php-lsapi/install/bin/lsphp");
            let fixture = Path::new("/var/www/vhosts/universe-reverse/ols-live/req-1834.bin");
            if !bin.exists() || !fixture.exists() { eprintln!("SKIP"); return; }
            let dir = std::env::temp_dir().join(format!("rphp-e2e2-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            let sock = dir.join("lsphp.sock");
            let err = dir.join("lsphp.log");
            let _ = std::fs::remove_file(&sock); let _ = std::fs::remove_file(&err);
            let mut up = PhpUpstream::from_fixture(bin, sock.clone(), PathBuf::from("/tmp"), fixture, None).unwrap();
            up.ensure_php(&err).unwrap();
            let head = b"GET /envdump.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\nCookie: session=e2e42\r\n\r\n";
            let (status, _, body) = up.dispatch_head(head).unwrap();
            let body = String::from_utf8_lossy(&body);
            assert_eq!(status, 200);
            assert!(body.contains("HTTP_COOKIE=[session=e2e42]"), "{}", &body[..body.len().min(120)]);
            up.kill();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// Regression tests for the PHP dispatch gate, binary-safe serialization and
/// backend header filtering. The backend is a Unix-socket stub bound at the
/// configured `php_sock`; `/bin/true` stands in for lsphp so the spawn path
/// runs without a real PHP binary.
#[cfg(test)]
mod php_gate_regression {
    use super::*;
    use std::io::{ErrorKind, Read, Write};
    use std::net::TcpStream;
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn frame_hdr(ptype: u16, len: u32) -> [u8; 8] {
        let mut h = [0u8; 8];
        h[0..2].copy_from_slice(b"LS");
        h[2..4].copy_from_slice(&ptype.to_le_bytes());
        h[4..8].copy_from_slice(&len.to_le_bytes());
        h
    }

    /// Byte stream lsphp would send: data frame lengths cover payload + the
    /// coalesced 8-byte next header (see `rphp_lsapi::wire::decode_coalesced`).
    fn backend_response(status: u32, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
        use rphp_lsapi::wire;
        let blobs: Vec<Vec<u8>> = headers
            .iter()
            .map(|(k, v)| {
                let mut b = format!("{}: {}", k, v).into_bytes();
                b.push(0);
                b
            })
            .collect();
        let mut t3 = Vec::new();
        t3.extend_from_slice(&(headers.len() as u32).to_le_bytes());
        t3.extend_from_slice(&status.to_le_bytes());
        for b in &blobs {
            t3.extend_from_slice(&(b.len() as u16).to_le_bytes());
        }
        for b in &blobs {
            t3.extend_from_slice(b);
        }
        let mut out = Vec::new();
        out.extend_from_slice(&frame_hdr(wire::T_RESP_HEADERS, t3.len() as u32 + 8));
        out.extend_from_slice(&t3);
        out.extend_from_slice(&frame_hdr(wire::T_RESP_BODY, body.len() as u32 + 8));
        out.extend_from_slice(body);
        out.extend_from_slice(&frame_hdr(wire::T_END, 0));
        out
    }

    /// Stub lsphp: send hello, read one request packet, reply with `response`.
    /// Returns the packet bytes it received.
    fn serve_one(listener: UnixListener, response: Vec<u8>) -> Vec<u8> {
        let (mut s, _) = listener.accept().expect("backend accept");
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(&frame_hdr(0, 0)).unwrap();
        let mut h = [0u8; 8];
        s.read_exact(&mut h).unwrap();
        let total = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
        let mut seen = h.to_vec();
        let mut rest = vec![0u8; total - 8];
        s.read_exact(&mut rest).unwrap();
        seen.extend_from_slice(&rest);
        s.write_all(&response).unwrap();
        seen
    }

    /// Full TCP round-trip through `accept_one`. `backend` = Some(response)
    /// means the stub serves; None means the stub must see no connection.
    fn run_case(name: &str, request: &[u8], backend: Option<Vec<u8>>) -> (Vec<u8>, Option<Vec<u8>>) {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("rphp-gate-{}-{}-{}", name, std::process::id(), nanos));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("lsphp.sock");
        let fixture = dir.join("fixture.bin");
        // Template: "LS" magic, "GET " marker at 100, zero padding (>= 684 bytes).
        let mut fx = vec![0u8; 700];
        fx[0..2].copy_from_slice(b"LS");
        fx[100..104].copy_from_slice(b"GET ");
        std::fs::write(&fixture, &fx).unwrap();
        let stub = UnixListener::bind(&sock).unwrap();

        let cfg = ServerConfig {
            max_conns: 8,
            php_bin: Some("/bin/true".into()),
            php_sock: Some(sock.clone()),
            php_docroot: Some(dir.clone()),
            php_fixture: Some(fixture),
            php_err_log: Some(dir.join("lsphp.log")),
            ..ServerConfig::default()
        };
        let srv = Server::bind_with_pool(cfg, rphp_supervisor::Pool::new(0)).unwrap();
        let addr = srv.listener().unwrap().local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        client.write_all(request).unwrap();

        let seen = match backend {
            Some(resp) => {
                let h = std::thread::spawn(move || serve_one(stub, resp));
                srv.accept_one(srv.listener().unwrap()).unwrap();
                Some(h.join().unwrap())
            }
            None => {
                stub.set_nonblocking(true).unwrap();
                srv.accept_one(srv.listener().unwrap()).unwrap();
                match stub.accept() {
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    other => panic!("{}: backend contacted for rejected request: {:?}", name, other.map(|_| ())),
                }
                None
            }
        };
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        (resp, seen)
    }

    fn status_of(resp: &[u8]) -> u16 {
        let end = resp.windows(2).position(|w| w == b"\r\n").unwrap_or(resp.len());
        String::from_utf8_lossy(&resp[..end])
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    }

    fn split_head(resp: &[u8]) -> (String, &[u8]) {
        let at = resp.windows(4).position(|w| w == b"\r\n\r\n").expect("header end");
        (String::from_utf8_lossy(&resp[..at]).into_owned(), &resp[at + 4..])
    }

    #[test]
    fn php_target_gate_strips_query_and_does_not_decode() {
        assert!(is_php_target("/a.php"));
        assert!(is_php_target("/a.php?x=1"));
        assert!(!is_php_target("/a.php.txt"));
        assert!(!is_php_target("/a?x=.php"));
        assert!(!is_php_target("/a.ph%70"));
    }

    #[test]
    fn malformed_php_requests_never_reach_backend() {
        let big = format!("GET /x.php HTTP/1.1\r\nHost: x\r\nX-Big: {}\r\n\r\n", "a".repeat(9000));
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("post_body", b"POST /x.php HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhello".to_vec()),
            ("no_host", b"GET /x.php HTTP/1.1\r\n\r\n".to_vec()),
            ("dup_host", b"GET /x.php HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n".to_vec()),
            ("cl_and_te", b"GET /x.php HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec()),
            ("dup_cl", b"POST /x.php HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\n".to_vec()),
            ("bad_method", b"PUT /x.php HTTP/1.1\r\nHost: x\r\n\r\n".to_vec()),
            ("bad_host_chars", b"GET /x.php HTTP/1.1\r\nHost: a b\r\n\r\n".to_vec()),
            ("oversize_header", big.into_bytes()),
        ];
        for (name, req) in &cases {
            let (resp, seen) = run_case(name, req, None);
            assert!(seen.is_none(), "{}", name);
            let st = status_of(&resp);
            assert!(st == 400 || st == 431, "{}: status {}", name, st);
        }
    }

    #[test]
    fn valid_php_request_with_query_reaches_backend_and_serves_binary_body() {
        let body: &[u8] = &[0x00, 0xff, 0x80, b'\r', b'\n', b'\r', b'\n', 0x7f];
        let backend = backend_response(
            200,
            &[
                ("X-Ok", "1"),
                ("Content-Length", "999"),
                ("Connection", "keep-alive"),
                ("Transfer-Encoding", "chunked"),
                ("Set-Cookie", "a=b; Path=/"),
                ("X-Evil", "a\r\nInjected: 1"),
            ],
            body,
        );
        let (resp, seen) = run_case(
            "php_ok",
            b"GET /x.php?y=1 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            Some(backend),
        );
        let seen = seen.expect("backend must be reached");
        assert!(seen.windows(14).any(|w| w == b"GET /x.php?y=1"));
        assert_eq!(status_of(&resp), 200);
        let (head, got_body) = split_head(&resp);
        assert_eq!(got_body, body);
        assert_eq!(head.matches("Content-Length: ").count(), 1, "{}", head);
        assert!(head.contains(&format!("Content-Length: {}", body.len())));
        assert_eq!(head.matches("Connection: ").count(), 1, "{}", head);
        assert!(head.contains("Connection: close"));
        assert!(head.contains("\r\nX-Ok: 1\r\n"));
        assert!(head.contains("\r\nSet-Cookie: a=b; Path=/"));
        let lower = head.to_ascii_lowercase();
        assert!(!lower.contains("transfer-encoding"));
        assert!(!lower.contains("keep-alive"));
        assert!(!head.contains("999"));
        assert!(!head.contains("Injected"));
    }

    #[test]
    fn php_dispatch_is_not_gated_by_route_404() {
        let backend = backend_response(200, &[], b"ok");
        let (resp, seen) = run_case(
            "php_unrouted",
            b"GET /not-a-route.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            Some(backend),
        );
        assert!(seen.is_some());
        assert_eq!(status_of(&resp), 200);
        assert_eq!(split_head(&resp).1, b"ok");
    }

    #[test]
    fn backend_invalid_status_maps_to_502() {
        let backend = backend_response(0, &[], b"");
        let (resp, seen) = run_case(
            "php_bad_status",
            b"GET /x.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            Some(backend),
        );
        assert!(seen.is_some());
        assert_eq!(status_of(&resp), 502);
    }

    #[test]
    fn render_preserves_binary_body_bytes() {
        let body = [0xffu8, 0x00, 0x80, b'\r', b'\n', b'\r', b'\n'];
        let out = render_response_bytes(200, "OK", &body, &[], false);
        let (head, got) = split_head(&out);
        assert_eq!(got, &body);
        assert!(head.contains("Content-Length: 7\r\n"));
    }

    #[test]
    fn render_filters_reserved_and_invalid_headers() {
        let extra: Vec<(String, String)> = vec![
            ("Content-Length".into(), "1".into()),
            ("transfer-encoding".into(), "chunked".into()),
            ("Connection".into(), "keep-alive".into()),
            ("Keep-Alive".into(), "timeout=5".into()),
            ("Upgrade".into(), "h2c".into()),
            ("Bad Name".into(), "x".into()),
            ("X-Ctl".into(), "a\u{1}b".into()),
            ("X-Crlf".into(), "a\r\nInjected: 1".into()),
            ("X-Ok".into(), "1\t2".into()),
            ("Set-Cookie".into(), "a=b".into()),
        ];
        let kept = sanitize_backend_headers(&extra);
        let names: Vec<&str> = kept.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, vec!["X-Ok", "Set-Cookie"]);

        let out = render_response_bytes(200, "OK", b"", &extra, false);
        let (head, _) = split_head(&out);
        assert_eq!(head.matches("Content-Length: ").count(), 1);
        assert_eq!(head.matches("Connection: ").count(), 1);
        assert!(!head.contains("Injected"));
        assert!(!head.contains("Keep-Alive"));
        assert!(!head.contains("Upgrade"));
    }

    #[test]
    fn render_hsts_replaces_backend_value() {
        let extra = vec![("Strict-Transport-Security".to_string(), "max-age=1".to_string())];
        let out = render_response_bytes(200, "OK", b"", &extra, true);
        let (head, _) = split_head(&out);
        assert_eq!(head.matches("Strict-Transport-Security: ").count(), 1);
        assert!(head.contains("max-age=63072000"));
    }

    /// Read exactly one response off a persistent connection (Content-Length framed).
    fn read_one_response(s: &mut TcpStream, expect_body: bool) -> (String, Vec<u8>) {
        let mut head = Vec::new();
        let mut one = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            let n = s.read(&mut one).unwrap();
            assert_eq!(n, 1, "eof before end of headers");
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

    /// Server that handles exactly one (possibly persistent) connection.
    fn one_conn_server() -> (std::net::SocketAddr, std::thread::JoinHandle<bool>) {
        let cfg = ServerConfig { max_conns: 8, ..ServerConfig::default() };
        let srv = Server::bind_with_pool(cfg, rphp_supervisor::Pool::new(0)).unwrap();
        let addr = srv.listener().unwrap().local_addr().unwrap();
        let h = std::thread::spawn(move || srv.accept_one(srv.listener().unwrap()).unwrap());
        (addr, h)
    }

    fn client(addr: std::net::SocketAddr) -> TcpStream {
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s
    }

    #[test]
    fn keepalive_serves_two_requests_on_one_connection() {
        let (addr, h) = one_conn_server();
        let mut s = client(addr);
        s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let (head1, body1) = read_one_response(&mut s, true);
        assert!(head1.starts_with("HTTP/1.1 200 OK\r\n"), "{}", head1);
        assert!(head1.contains("\r\nConnection: keep-alive\r\n"), "{}", head1);
        assert_eq!(body1, b"alive");

        s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
        let (head2, body2) = read_one_response(&mut s, true);
        assert!(head2.contains("\r\nConnection: close\r\n"), "{}", head2);
        assert_eq!(body2, b"alive");

        let mut rest = Vec::new();
        s.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty());
        assert!(h.join().unwrap());
    }

    #[test]
    fn pipelined_requests_in_one_write_are_served_without_waiting_for_socket() {
        let (addr, h) = one_conn_server();
        let mut s = client(addr);
        // Both requests arrive in one segment; the second must come from the buffer.
        s.write_all(
            b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\nGET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        let (head1, _) = read_one_response(&mut s, true);
        assert!(head1.contains("\r\nConnection: keep-alive\r\n"), "{}", head1);
        let (head2, body2) = read_one_response(&mut s, true);
        assert!(head2.contains("\r\nConnection: close\r\n"), "{}", head2);
        assert_eq!(body2, b"alive");
        let mut rest = Vec::new();
        s.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty());
        assert!(h.join().unwrap());
    }

    #[test]
    fn head_keeps_content_length_without_body_and_connection_stays_usable() {
        let (addr, h) = one_conn_server();
        let mut s = client(addr);
        s.write_all(b"HEAD /healthz HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let (head1, body1) = read_one_response(&mut s, false);
        assert!(head1.starts_with("HTTP/1.1 200 OK\r\n"), "{}", head1);
        assert!(head1.contains("\r\nContent-Length: 5\r\n"), "{}", head1);
        assert!(head1.contains("\r\nConnection: keep-alive\r\n"), "{}", head1);
        assert!(body1.is_empty());

        s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
        let (_, body2) = read_one_response(&mut s, true);
        assert_eq!(body2, b"alive");
        assert!(h.join().unwrap());
    }

    #[test]
    fn request_with_body_or_http10_closes_after_response() {
        let (addr, h) = one_conn_server();
        let mut s = client(addr);
        s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\n\r\nabc").unwrap();
        let mut all = Vec::new();
        s.read_to_end(&mut all).unwrap();
        let (head, body) = split_head(&all);
        assert!(head.ends_with("\r\nConnection: close"), "{}", head);
        assert_eq!(body, b"alive");
        assert!(h.join().unwrap());

        let (addr, h) = one_conn_server();
        let mut s = client(addr);
        s.write_all(b"GET /healthz HTTP/1.0\r\nHost: x\r\n\r\n").unwrap();
        let mut all = Vec::new();
        s.read_to_end(&mut all).unwrap();
        let (head, _) = split_head(&all);
        assert!(head.ends_with("\r\nConnection: close"), "{}", head);
        assert!(h.join().unwrap());
    }

    #[test]
    fn render_binary_keepalive_head_and_no_body_statuses() {
        let bin = [0xffu8, 0x00, 0x80, b'\r', b'\n', b'\r', b'\n'];

        let out = render_response_with(200, "OK", &bin, &[], false, true, false);
        let (head, got) = split_head(&out);
        assert!(head.contains("Content-Length: 7\r\n"));
        assert!(head.contains("Connection: keep-alive"));
        assert_eq!(got, &bin);

        let out = render_response_with(200, "OK", &bin, &[], false, false, true);
        let (head, got) = split_head(&out);
        assert!(head.contains("Content-Length: 7\r\n"));
        assert!(head.contains("Connection: close"));
        assert!(got.is_empty());

        let out = render_response_with(204, "No Content", &bin, &[], false, true, false);
        let (head, got) = split_head(&out);
        assert!(!head.contains("Content-Length"));
        assert!(head.starts_with("HTTP/1.1 204 No Content\r\n"));
        assert!(got.is_empty());

        let out = render_response_with(304, "Not Modified", &bin, &[], false, false, false);
        let (head, got) = split_head(&out);
        assert!(!head.contains("Content-Length"));
        assert!(got.is_empty());
    }

    #[test]
    fn backend_204_sends_no_body_and_no_content_length() {
        let backend = backend_response(204, &[], b"ignored");
        let (resp, seen) = run_case(
            "php_204",
            b"GET /x.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            Some(backend),
        );
        assert!(seen.is_some());
        assert_eq!(status_of(&resp), 204);
        let (head, body) = split_head(&resp);
        assert!(!head.contains("Content-Length"), "{}", head);
        assert!(body.is_empty());
    }

    // --- Dispatch-path response cache: HIT/MISS/STALE, Vary variants,
    // --- coalescing and background stale-while-revalidate.

    /// Cache-mode harness: a cache-enabled server with a stub lsphp backend.
    /// Unlike `run_case`, it serves any number of requests (one TCP connection
    /// each) and any number of backend connections.
    struct CacheHarness {
        dir: std::path::PathBuf,
        addr: std::net::SocketAddr,
        stub: UnixListener,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl CacheHarness {
        fn new(name: &str, tweak: impl FnOnce(&mut ServerConfig)) -> Self {
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::path::PathBuf::from("/tmp/opencode")
                .join(format!("rphp-cache-{}-{}-{}", name, std::process::id(), nanos));
            std::fs::create_dir_all(&dir).unwrap();
            let sock = dir.join("lsphp.sock");
            let fixture = dir.join("fixture.bin");
            let mut fx = vec![0u8; 700];
            fx[0..2].copy_from_slice(b"LS");
            fx[100..104].copy_from_slice(b"GET ");
            std::fs::write(&fixture, &fx).unwrap();
            let stub = UnixListener::bind(&sock).unwrap();

            let mut cfg = ServerConfig {
                cache_enabled: true,
                php_bin: Some("/bin/true".into()),
                php_sock: Some(sock),
                php_docroot: Some(dir.clone()),
                php_fixture: Some(fixture),
                php_err_log: Some(dir.join("lsphp.log")),
                ..ServerConfig::default()
            };
            tweak(&mut cfg);
            let srv = Server::bind_with_pool(cfg, rphp_supervisor::Pool::new(0)).unwrap();
            let addr = srv.listener().unwrap().local_addr().unwrap();

            // Accept loop for the lifetime of the harness; every connection is
            // handled on its own thread (mirrors `run`'s dispatch).
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let listener = srv.listener().unwrap().try_clone().unwrap();
            let stop2 = stop.clone();
            let srv_loop = srv.clone();
            std::thread::spawn(move || {
                let _ = listener.set_nonblocking(true);
                while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let srv = srv_loop.clone();
                            std::thread::spawn(move || srv.handle_connection(stream));
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            CacheHarness { dir, addr, stub, stop }
        }

        /// Spawn the stub backend: serves `responses` in order, one per
        /// incoming connection. Joined result = connections served.
        fn spawn_stub(&self, responses: Vec<Vec<u8>>) -> std::thread::JoinHandle<usize> {
            let listener = self.stub.try_clone().unwrap();
            std::thread::spawn(move || {
                listener.set_nonblocking(true).unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                let mut served = 0usize;
                for resp in responses {
                    let (mut s, _) = loop {
                        match listener.accept() {
                            Ok(a) => break a,
                            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                if std::time::Instant::now() > deadline { return served; }
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => return served,
                        }
                    };
                    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                    s.write_all(&frame_hdr(0, 0)).unwrap();
                    let mut h = [0u8; 8];
                    if s.read_exact(&mut h).is_err() { break; }
                    let total = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
                    let mut rest = vec![0u8; total.saturating_sub(8)];
                    let _ = s.read_exact(&mut rest);
                    if s.write_all(&resp).is_err() { break; }
                    served += 1;
                }
                served
            })
        }

        /// One request on a fresh TCP connection; returns (head, body).
        fn request(&self, req: &[u8]) -> (String, Vec<u8>) {
            let mut client = TcpStream::connect(self.addr).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            client.write_all(req).unwrap();
            let mut resp = Vec::new();
            let _ = client.read_to_end(&mut resp);
            let at = resp.windows(4).position(|w| w == b"\r\n\r\n").expect("header end");
            (String::from_utf8_lossy(&resp[..at]).into_owned(), resp[at + 4..].to_vec())
        }
    }

    impl Drop for CacheHarness {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn php_cache_serves_stale_then_revalidates_in_background() {
        let harness = CacheHarness::new("swr", |cfg| { cfg.cache_ttl = 1; });
        // The backend serves the initial fill ("v1") and the background
        // revalidation ("v2"); nothing else may reach it.
        let stub = harness.spawn_stub(vec![
            backend_response(200, &[("Content-Type", "text/plain")], b"v1"),
            backend_response(200, &[("Content-Type", "text/plain")], b"v2"),
        ]);
        let req = b"GET /swr.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
        let (head1, body1) = harness.request(req);
        assert_eq!(body1, b"v1");
        assert!(head1.contains("X-Cache: MISS"), "{}", head1);
        assert!(!head1.contains("X-Cache-Variant"), "{}", head1);
        // Still fresh (TTL 1s): served from cache, backend untouched.
        let (head2, body2) = harness.request(req);
        assert_eq!(body2, b"v1");
        assert!(head2.contains("X-Cache: HIT"), "{}", head2);
        // Past the TTL the stale entry is served immediately (Warning 110)
        // while a background thread re-fetches it from the backend.
        std::thread::sleep(Duration::from_millis(1100));
        let (head3, body3) = harness.request(req);
        assert_eq!(body3, b"v1");
        assert!(head3.contains("X-Cache: STALE"), "{}", head3);
        assert!(head3.contains("Warning: 110"), "{}", head3);
        // Exactly one extra backend connection: the background revalidation.
        assert_eq!(stub.join().unwrap(), 2, "stale serve must revalidate exactly once in the background");
        // The revalidation refreshed the entry: the next request is a fresh
        // HIT carrying the re-fetched body — the cache was updated without
        // blocking the stale response above.
        std::thread::sleep(Duration::from_millis(200));
        let (head4, body4) = harness.request(req);
        assert_eq!(body4, b"v2", "background revalidation must refresh the cached body");
        assert!(head4.contains("X-Cache: HIT"), "{}", head4);
    }

    #[test]
    fn php_cache_vary_variants_served_with_variant_header() {
        let harness = CacheHarness::new("vary", |_| {});
        let stub = harness.spawn_stub(vec![
            backend_response(
                200,
                &[("Content-Type", "text/plain"), ("Vary", "Accept-Encoding")],
                b"gzip-body",
            ),
            backend_response(
                200,
                &[("Content-Type", "text/plain"), ("Vary", "Accept-Encoding")],
                b"br-body",
            ),
        ]);
        let req_gzip = b"GET /v.php HTTP/1.1\r\nHost: x\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n";
        let req_br = b"GET /v.php HTTP/1.1\r\nHost: x\r\nAccept-Encoding: br\r\nConnection: close\r\n\r\n";
        // First request for the variant: MISS, stored under its variant key.
        let (head1, body1) = harness.request(req_gzip);
        assert_eq!(body1, b"gzip-body");
        assert!(head1.contains("X-Cache: MISS"), "{}", head1);
        // Same variant again: HIT, variant reported.
        let (head2, body2) = harness.request(req_gzip);
        assert_eq!(body2, b"gzip-body");
        assert!(head2.contains("X-Cache: HIT"), "{}", head2);
        assert!(head2.contains("X-Cache-Variant: accept-encoding=gzip"), "{}", head2);
        // A different Accept-Encoding is a different variant: backend fetch,
        // stored alongside the first variant under the same base key.
        let (head3, body3) = harness.request(req_br);
        assert_eq!(body3, b"br-body");
        assert!(head3.contains("X-Cache: MISS"), "{}", head3);
        // Both variants coexist: the gzip request hits its variant again.
        let (head4, body4) = harness.request(req_gzip);
        assert_eq!(body4, b"gzip-body");
        assert!(head4.contains("X-Cache: HIT"), "{}", head4);
        assert!(head4.contains("X-Cache-Variant: accept-encoding=gzip"), "{}", head4);
        assert_eq!(stub.join().unwrap(), 2);
    }

    /// The cache key must include the query string.
    ///
    /// A PHP response usually depends on the query, so keying on the path
    /// alone served one user's `?id=1` response to a request for `?id=2`
    /// (a cache-poisoning bug). Two different queries must be two different
    /// cache entries, and each must keep serving its own response.
    #[test]
    fn php_cache_key_includes_the_query_string() {
        let harness = CacheHarness::new("query", |_| {});
        let stub = harness.spawn_stub(vec![
            backend_response(200, &[("Content-Type", "text/plain")], b"id=AAA"),
            backend_response(200, &[("Content-Type", "text/plain")], b"id=BBB"),
        ]);
        let req_aaa = b"GET /q.php?id=AAA HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
        let req_bbb = b"GET /q.php?id=BBB HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";

        let (head1, body1) = harness.request(req_aaa);
        assert_eq!(body1, b"id=AAA");
        assert!(head1.contains("X-Cache: MISS"), "{}", head1);

        // A different query is a different cache entry: it must NOT be served
        // the first query's response.
        let (head2, body2) = harness.request(req_bbb);
        assert_eq!(
            body2, b"id=BBB",
            "a different query string must not be served the first query's cached body"
        );
        assert!(head2.contains("X-Cache: MISS"), "{}", head2);

        // Each query keeps serving its own response from the cache.
        let (head3, body3) = harness.request(req_aaa);
        assert_eq!(body3, b"id=AAA");
        assert!(head3.contains("X-Cache: HIT"), "{}", head3);
        let (head4, body4) = harness.request(req_bbb);
        assert_eq!(body4, b"id=BBB");
        assert!(head4.contains("X-Cache: HIT"), "{}", head4);

        // Exactly two backend fetches: one per distinct query.
        assert_eq!(stub.join().unwrap(), 2);
    }

    #[test]
    fn php_cache_coalesces_concurrent_misses_into_one_backend_fetch() {
        let harness = CacheHarness::new("coal", |_| {});
        let stub = harness.spawn_stub(vec![
            backend_response(200, &[("Content-Type", "text/plain")], b"once"),
        ]);
        // Two simultaneous requests for the same cacheable URL: the fill is
        // coalesced — the backend sees exactly one dispatch (whichever client
        // leads; the other waits for the published result).
        let addr = harness.addr;
        let mut clients: Vec<std::thread::JoinHandle<Vec<u8>>> = (0..2)
            .map(|_| {
                let req = b"GET /c.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".to_vec();
                std::thread::spawn(move || {
                    let mut s = TcpStream::connect(addr).unwrap();
                    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    s.write_all(&req).unwrap();
                    let mut resp = Vec::new();
                    let _ = s.read_to_end(&mut resp);
                    resp
                })
            })
            .collect();
        let resp1 = clients.remove(0).join().unwrap();
        let resp2 = clients.remove(0).join().unwrap();
        assert_eq!(status_of(&resp1), 200);
        assert_eq!(status_of(&resp2), 200);
        assert_eq!(split_head(&resp1).1, b"once");
        assert_eq!(split_head(&resp2).1, b"once");
        assert_eq!(
            stub.join().unwrap(),
            1,
            "concurrent misses must coalesce into one backend fetch"
        );
    }

    /// Virtual hosts: the document root is selected by the `Host` header
    /// (exact match, then wildcard), and the returned root is the CANONICAL
    /// path — the traversal check in `serve_static` compares against it, so a
    /// non-canonical root would silently break the containment check.
    #[test]
    fn vhost_docroot_selection_and_canonicalization() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("rphp-vhost-{}-{}", std::process::id(), nanos));
        let def_root = base.join("default");
        let vhost_root = base.join("vhost");
        let wild_root = base.join("wild");
        for d in [&def_root, &vhost_root, &wild_root] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("marker.txt"), d.to_string_lossy().as_bytes()).unwrap();
        }

        let cfg = ServerConfig {
            php_docroot: Some(def_root.clone()),
            vhosts: vec![
                ("example.com".to_string(), vhost_root.clone()),
                ("*.wild.test".to_string(), wild_root.clone()),
            ],
            ..ServerConfig::default()
        };
        let srv = Server::new(cfg);

        let head = |h: &str| format!("GET / HTTP/1.1\r\nHost: {h}\r\n\r\n").into_bytes();

        // Exact match wins over the default root.
        let d = srv.resolve_docroot(&head("example.com")).unwrap();
        assert_eq!(d, vhost_root.canonicalize().unwrap());
        assert!(d.is_absolute() && d.exists(), "vhost root must be canonical and exist");

        // Wildcard match: "*.wild.test" covers "a.wild.test".
        let d = srv.resolve_docroot(&head("a.wild.test")).unwrap();
        assert_eq!(d, wild_root.canonicalize().unwrap());

        // No match falls back to the default root.
        let d = srv.resolve_docroot(&head("other.test")).unwrap();
        assert_eq!(d, def_root.canonicalize().unwrap());

        // The default root is resolved once and cached; it must be canonical.
        assert_eq!(srv.canonical_docroot().unwrap(), def_root.canonicalize().unwrap());

        let _ = std::fs::remove_dir_all(&base);
    }

    // --- Response cache on the embedded-PHP and worker-pool paths.
    //
    // Regression guard: the cache was originally wired only into the LSAPI
    // dispatch path and static files, so a server running the embedded
    // engine or the worker pool silently served every request from PHP
    // (X-Cache never appeared). These tests assert that the cache is
    // consulted and populated on those paths too.

    /// One embedded-PHP server with the cache enabled and a script that
    /// reports how many times PHP actually ran.
    #[cfg(feature = "php-embed")]
    fn embed_cache_server(name: &str) -> (std::net::SocketAddr, std::path::PathBuf, std::path::PathBuf) {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("rphp-embed-cache-{}-{}-{}", name, std::process::id(), nanos));
        std::fs::create_dir_all(&dir).unwrap();
        // The script appends a byte to the counter file on every execution,
        // so the test can prove the second request never reached PHP.
        let counter = dir.join("runs.count");
        std::fs::write(&counter, b"").unwrap();
        let script = dir.join("c.php");
        std::fs::write(
            &script,
            format!(
                "<?php\nfile_put_contents({:?}, 'x', FILE_APPEND);\nheader('Content-Type: text/plain');\nheader('Cache-Control: public, max-age=300');\necho \"embed-body\\n\";\n",
                counter.to_string_lossy()
            ),
        )
        .unwrap();

        let cfg = ServerConfig {
            cache_enabled: true,
            cache_ttl: 300,
            php_embed: true,
            php_docroot: Some(dir.clone()),
            ..ServerConfig::default()
        };
        let srv = Server::bind_with_pool(cfg, rphp_supervisor::Pool::new(0)).unwrap();
        let addr = srv.listener().unwrap().local_addr().unwrap();
        let listener = srv.listener().unwrap().try_clone().unwrap();
        std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let srv = srv.clone();
                        std::thread::spawn(move || srv.handle_connection(stream));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (addr, dir, counter)
    }

    /// The embedded-PHP path must consult and populate the response cache:
    /// the second identical GET is served from the cache and PHP does not run
    /// again.
    #[test]
    #[cfg(feature = "php-embed")]
    fn embed_path_serves_second_request_from_cache() {
        let (addr, _dir, counter) = embed_cache_server("hit");
        let req = b"GET /c.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";

        fn get(addr: std::net::SocketAddr, req: &[u8]) -> (String, Vec<u8>) {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(req).unwrap();
            let mut resp = Vec::new();
            let _ = s.read_to_end(&mut resp);
            let at = resp.windows(4).position(|w| w == b"\r\n\r\n").expect("header end");
            (
                String::from_utf8_lossy(&resp[..at]).into_owned(),
                resp[at + 4..].to_vec(),
            )
        }

        let (head1, body1) = get(addr, req);
        assert_eq!(body1, b"embed-body\n");
        assert!(head1.contains("X-Cache: MISS"), "{}", head1);
        let runs_after_first = std::fs::read(&counter).unwrap().len();
        assert_eq!(runs_after_first, 1, "the first request must run PHP exactly once");

        let (head2, body2) = get(addr, req);
        assert_eq!(body2, b"embed-body\n");
        assert!(
            head2.contains("X-Cache: HIT"),
            "the second request must be served from the cache, got: {}",
            head2
        );
        let runs_after_second = std::fs::read(&counter).unwrap().len();
        assert_eq!(
            runs_after_second, 1,
            "a cache hit must not execute PHP again (counter grew from {} to {})",
            runs_after_first, runs_after_second
        );
    }

    /// A POST is never cached: the cache must not serve a POST response to a
    /// later GET, and must not store it either.
    #[test]
    #[cfg(feature = "php-embed")]
    fn embed_path_does_not_cache_post() {
        let (addr, _dir, counter) = embed_cache_server("post");
        let post = b"POST /c.php HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let get = b"GET /c.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";

        fn one(addr: std::net::SocketAddr, req: &[u8]) -> (String, Vec<u8>) {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(req).unwrap();
            let mut resp = Vec::new();
            let _ = s.read_to_end(&mut resp);
            let at = resp.windows(4).position(|w| w == b"\r\n\r\n").expect("header end");
            (
                String::from_utf8_lossy(&resp[..at]).into_owned(),
                resp[at + 4..].to_vec(),
            )
        }

        let (post_head, _) = one(addr, post);
        assert!(!post_head.contains("X-Cache"), "{}", post_head);
        // The following GET must reach PHP (the POST response was not stored).
        let (get_head, _) = one(addr, get);
        assert!(
            get_head.contains("X-Cache: MISS"),
            "a POST response must never be served from the cache, got: {}",
            get_head
        );
        assert_eq!(std::fs::read(&counter).unwrap().len(), 2);
    }

    /// A sync embedded cache hit with `Connection: close` must close before the
    /// pipelined request behind it. Returning `Some(consumed)` unconditionally
    /// let the loop serve the tail despite advertising close.
    #[test]
    #[cfg(feature = "php-embed")]
    fn embed_cache_hit_close_does_not_serve_pipelined_tail() {
        let (addr, _dir, _counter) = embed_cache_server("close");
        fn send(addr: std::net::SocketAddr, req: &[u8]) -> Vec<u8> {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(req).unwrap();
            let mut resp = Vec::new();
            let _ = s.read_to_end(&mut resp);
            resp
        }

        let warm = send(
            addr,
            b"GET /c.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        );
        assert!(
            String::from_utf8_lossy(&warm).contains("X-Cache: MISS"),
            "warm-up must populate the cache"
        );

        let pipelined = send(
            addr,
            b"GET /c.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\nGET /c.php HTTP/1.1\r\nHost: x\r\n\r\n",
        );
        let text = String::from_utf8_lossy(&pipelined);
        assert!(text.contains("X-Cache: HIT"), "second request must hit: {text}");
        assert_eq!(
            text.matches("HTTP/1.1 200 OK").count(),
            1,
            "a pipelined request was served after close: {text}"
        );
    }
}

/// Differential tests for the request-path optimizations.
///
/// The optimized helpers below replaced allocating implementations. These
/// tests keep the ORIGINAL implementations verbatim as the reference and
/// assert that the optimized ones agree on a matrix of inputs — including
/// the malformed shapes the originals were written to reject.
#[cfg(test)]
mod request_path_equivalence {
    use super::*;

    // ---- Reference implementations (the originals, kept verbatim) ----

    fn ref_extract_path_head(head: &[u8]) -> String {
        let text = String::from_utf8_lossy(head);
        let mut lines = text.split("\r\n");
        if let Some(rl) = lines.next() {
            let mut parts = rl.split_whitespace();
            let _m = parts.next();
            if let Some(t) = parts.next() { return t.to_string(); }
        }
        String::new()
    }

    fn ref_keep_alive_requested(head: &[u8], status: u16) -> bool {
        if status >= 400 { return false; }
        let text = String::from_utf8_lossy(head);
        let mut http11 = false;
        let mut ka = false;
        let mut close = false;
        if let Some(rl) = text.split("\r\n").next() {
            http11 = rl.trim_end().to_ascii_lowercase().ends_with(" http/1.1");
        }
        for line in text.split("\r\n") {
            let low = line.to_ascii_lowercase();
            if low.starts_with("connection:") {
                if low.contains("keep-alive") { ka = true; }
                if low.contains("close") { close = true; }
            }
        }
        if close { return false; }
        ka || http11
    }

    fn ref_head_str_host(head: &[u8]) -> String {
        let s = std::str::from_utf8(head).unwrap_or("");
        for line in s.lines() {
            let lower = line.to_lowercase();
            if lower.starts_with("host:") {
                return line[5..].trim().to_string();
            }
        }
        String::new()
    }

    fn ref_cookie_dup_in_head(head: &[u8]) -> bool {
        let text = String::from_utf8_lossy(head);
        for line in text.split("\r\n") {
            let lower = line.to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("cookie:") {
                let _ = rest;
                if let Some(idx) = line.find(':') {
                    let val = line[idx + 1..].trim();
                    if let Ok(h) = RawHeader::from_bytes(val.as_bytes()) {
                        if let Ok(rc) = h.parse() {
                            return rc.ordered.len() != rc.canonical.len();
                        }
                    }
                }
            }
        }
        false
    }

    fn ref_request_is_head(head: &[u8]) -> bool {
        let text = String::from_utf8_lossy(head);
        text.split("\r\n")
            .next()
            .and_then(|rl| rl.split_whitespace().next())
            .map_or(false, |m| m.eq_ignore_ascii_case("HEAD"))
    }

    // ---- The matrix ----

    /// Heads covering the shapes the helpers must agree on: normal requests,
    /// odd casing, missing headers, duplicate headers, malformed separators,
    /// non-UTF-8 bytes and empty heads.
    fn corpus() -> Vec<Vec<u8>> {
        let raw: Vec<&[u8]> = vec![
            b"GET / HTTP/1.1\r\nHost: x\r\n\r\n",
            b"GET /a.php?q=1 HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: x\r\nConnection: Close\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: x\r\nconnection: keep-alive\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: x\r\nCONNECTION: Keep-Alive, Close\r\n\r\n",
            b"GET / HTTP/1.0\r\nHost: x\r\n\r\n",
            b"GET / HTTP/1.0\r\nHost: x\r\nConnection: keep-alive\r\n\r\n",
            b"HEAD / HTTP/1.1\r\nHost: x\r\n\r\n",
            b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
            b"GET / HTTP/1.1\r\nhost: lower.example\r\n\r\n",
            b"GET / HTTP/1.1\r\nHOST: upper.example\r\n\r\n",
            b"GET / HTTP/1.1\r\nHoSt: mixed.example\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost:    spaced.example   \r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: x\r\nCookie: a=1\r\nCookie: a=1\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: x\r\nCookie: a=1\r\n\r\n",
            b"GET / HTTP/1.1\r\nCookie: a=1; b=2\r\nHost: x\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: x\r\nCookie:\r\n\r\n",
            // Malformed / edge shapes the originals had to handle.
            b"GET / HTTP/1.1\r\nHost x\r\n\r\n",
            b"GET / HTTP/1.1\r\n Connection: keep-alive\r\nHost: x\r\n\r\n",
            b"GET / HTTP/1.1\r\nConnection : keep-alive\r\nHost: x\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: x\r\nX-Connection: close\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: x\r\nX-Connection: keep-alive\r\n\r\n",
            b"GET  /double-space  HTTP/1.1\r\nHost: x\r\n\r\n",
            b"GET\r\n\r\n",
            b"GET /\r\n\r\n",
            b"\r\n\r\n",
            b"",
            // Non-UTF-8 byte in the head.
            b"GET /a\xff.php HTTP/1.1\r\nHost: x\xff\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: \xc3\xa9xample\r\n\r\n",
            // Multi-byte UTF-8 where a byte-index could split a character.
            b"GET /\xe2\x82\xac HTTP/1.1\r\nHost: \xe2\x82\xac\r\n\r\n",
        ];
        raw.into_iter().map(|b| b.to_vec()).collect()
    }

    #[test]
    fn extract_path_head_matches_reference() {
        for head in corpus() {
            assert_eq!(
                extract_path_head(&head),
                ref_extract_path_head(&head),
                "extract_path_head disagreed for {:?}",
                String::from_utf8_lossy(&head)
            );
        }
    }

    #[test]
    fn keep_alive_requested_matches_reference() {
        for head in corpus() {
            for status in [200u16, 301, 400, 404, 500] {
                assert_eq!(
                    keep_alive_requested(&head, status),
                    ref_keep_alive_requested(&head, status),
                    "keep_alive_requested disagreed for {:?} (status {})",
                    String::from_utf8_lossy(&head),
                    status
                );
            }
        }
    }

    #[test]
    fn head_str_host_matches_reference() {
        for head in corpus() {
            assert_eq!(
                head_str_host(&head),
                ref_head_str_host(&head),
                "head_str_host disagreed for {:?}",
                String::from_utf8_lossy(&head)
            );
        }
    }

    #[test]
    fn cookie_dup_in_head_matches_reference() {
        for head in corpus() {
            assert_eq!(
                cookie_dup_in_head(&head),
                ref_cookie_dup_in_head(&head),
                "cookie_dup_in_head disagreed for {:?}",
                String::from_utf8_lossy(&head)
            );
        }
    }

    #[test]
    fn request_is_head_matches_reference() {
        for head in corpus() {
            assert_eq!(
                request_is_head(&head),
                ref_request_is_head(&head),
                "request_is_head disagreed for {:?}",
                String::from_utf8_lossy(&head)
            );
        }
    }

    /// `request_is_get` must agree with the original whole-head lowercase
    /// test (`head_lc.starts_with("get ")`).
    #[test]
    fn request_is_get_matches_original_lowercase_prefix() {
        for head in corpus() {
            let head_lc = std::str::from_utf8(&head).unwrap_or("").to_lowercase();
            assert_eq!(
                request_is_get(&head),
                head_lc.starts_with("get "),
                "request_is_get disagreed for {:?}",
                String::from_utf8_lossy(&head)
            );
        }
    }

    /// The single-parse refactor must produce the same `Request` as the
    /// original two-parse path, and reject the same inputs.
    #[test]
    fn request_from_parts_matches_from_bytes() {
        for head in corpus() {
            let via_bytes = Request::from_bytes(&head);
            let via_parts = match build_raw_parts(&head) {
                Ok(parts) => Request::from_parts(&parts).map(|r| (r.method, r.path, r.request_uri, r.headers)),
                Err(e) => Err(e),
            };
            match (via_bytes, via_parts) {
                (Ok(a), Ok(b)) => {
                    assert_eq!(a.method, b.0);
                    assert_eq!(a.path, b.1);
                    assert_eq!(a.request_uri, b.2);
                    assert_eq!(a.headers, b.3);
                }
                (Err(a), Err(b)) => {
                    // Same rejection, same variant.
                    assert_eq!(format!("{:?}", a), format!("{:?}", b));
                }
                (a, b) => panic!(
                    "parse disagreement for {:?}: from_bytes={:?} from_parts={:?}",
                    String::from_utf8_lossy(&head),
                    a.map(|_| "ok"),
                    b.map(|_| "ok")
                ),
            }
        }
    }

    /// Malformed heads must still be rejected by the embedded gate, and the
    /// rejection must be the same one the original (triple-parse) path gave.
    #[test]
    fn embedded_gate_rejects_the_same_heads() {
        let bad: Vec<Vec<u8>> = vec![
            b"GET / HTTP/1.1\r\nHost: x\r\nBad Header: v\r\n\r\n".to_vec(),
            b"GET / HTTP/1.1\r\nHost: x\r\nX: \x00\r\n\r\n".to_vec(),
            b"GET / HTTP/2.0\r\nHost: x\r\n\r\n".to_vec(),
            b"GET / HTTP/1.1\r\nHost: x\r\n\r\n".to_vec(),
        ];
        let cfg = ServerConfig::default();
        let srv = Server::new(cfg);
        for head in bad {
            let got = srv
                .parse_embed_head(&head)
                .map(|_| "ok".to_string())
                .map_err(|e| format!("{:?}", e));
            // The original path: split_request (validation) then version check
            // then Request::from_bytes. Reproduce it here.
            let want = match split_request(&head) {
                Err(e) => Err(format!("{:?}", e)),
                Ok(parts) => {
                    if parts.version != b"HTTP/1.1" && parts.version != b"HTTP/1.0" {
                        Err(format!("{:?}", ValidationError::InvalidHeader))
                    } else {
                        match Request::from_bytes(&head) {
                            Err(e) => Err(format!("{:?}", e)),
                            Ok(req) => {
                                if req.headers.iter().any(|(n, v)| {
                                    n.len() > srv.config.max_field_bytes
                                        || v.len() > srv.config.max_field_bytes
                                }) {
                                    Err(format!("{:?}", ValidationError::HeaderTooLarge))
                                } else {
                                    match req.validate_with(BodyMode::Embedded {
                                        max_body: srv.config.php_embed_max_body,
                                    }) {
                                        Ok(_) => Ok("ok".to_string()),                                        Err(e) => Err(format!("{:?}", e)),
                                    }
                                }
                            }
                        }
                    }
                }
            };
            assert_eq!(
                got.map_err(|e| e),
                want.map_err(|e| e),
                "embedded gate disagreed for {:?}",
                String::from_utf8_lossy(&head)
            );
        }
    }
}
