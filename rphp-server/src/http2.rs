//! Async HTTP/2 front server (h2). Opt-in via the `http2` feature (implies
//! `async-http`).
//!
//! Like `async_http`, this is a separate code path from the blocking
//! thread-pool server: one small async runtime multiplexes many concurrent
//! HTTP/2 connections, and each request stream dispatches to the same sync
//! handlers (`Server::serve_static`, the shared `Server::handle_head` gate)
//! on the blocking pool (`spawn_blocking`) so sync filesystem I/O never
//! stalls the runtime.
//!
//! Because the sync gate parses byte-level HTTP/1.1 heads, each h2 request is
//! converted back to one (`head_from_request`): method, `:path`(+query), and
//! regular header fields, with `:authority` filling the `Host` header the
//! gate requires (RFC 9113 §8.3.1). Connection-class fields (`connection`,
//! `keep-alive`, `upgrade`, `transfer-encoding`, `te`, `trailer`,
//! `proxy-connection`) and `content-length` are never forwarded: framing is
//! owned by h2, and HTTP/2 forbids connection-class fields (RFC 9113 §8.2.2).
//!
//! Body policy: request DATA frames are drained from the stream (bounded by
//! `ServerConfig::php_embed_max_body`, 413 over cap) so HTTP/2 flow control
//! stays healthy; drained bodies are not forwarded to the sync gate, so a
//! POST without an explicit `content-length` header routes exactly like its
//! GET twin (a client-supplied `content-length` is dropped with the other
//! framing headers, not silently re-applied).
//!
//! TLS + ALPN: this crate terminates no TLS (loopback plaintext parity with
//! the sync front). A TLS acceptor in front of this server must offer
//! [`ALPN_H2`] (`\x02h2` wire form) and, when the peer negotiates `h2`, hand
//! the decrypted stream to [`handle_http2_io`]; the `TcpStream` entry points
//! are the plaintext specialization of the same handler.

use std::io::{Read, Write};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use h2::server::SendResponse;
use h2::RecvStream;
use http::Request as HttpRequest;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::{extract_path_head, is_php_target, ConnIo, Server, ServerConfig, ValidationError};

/// ALPN protocol identifier for HTTP/2 over TLS (`h2`). A TLS acceptor in
/// front of this server must offer it via `set_alpn_protos(b"\x02h2")` and
/// route the negotiated stream to [`handle_http2_io`].
pub const ALPN_H2: &[u8] = b"h2";

/// Bind-free accept loop for the HTTP/2 front server. All connections share a
/// single `Server` (pool, cache, metrics, embedded slot) so this front has the
/// same shared backend state as the sync and HTTP/1.1 fronts. Connections are
/// capped at `ServerConfig::max_conns`; over-cap connections are dropped
/// immediately. The loop stops once the shared server is `drain()`-ed.
///
/// Bind per the config with `async_http::bind_async` (loopback safety parity),
/// then pass the listener here.
pub async fn serve_http2(listener: TcpListener, config: ServerConfig) -> std::io::Result<()> {
    let server = Arc::new(Server::new_async(config.clone()));
    let permits = Arc::new(Semaphore::new(config.max_conns.max(1)));
    loop {
        if server.is_draining() {
            return Ok(());
        }
        let (stream, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => continue,
        };
        // Over connection cap: drop immediately, same as the sync front.
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let server = server.clone();
        tokio::spawn(async move {
            handle_http2_with(server, stream, Some(peer.ip())).await;
            drop(permit);
        });
    }
}

/// Handle one plaintext HTTP/2 connection. Self-contained: builds its own
/// `Server` for the lifetime of the connection (prefer `serve_http2`, which
/// shares one `Server` across all connections). Completes when the client
/// closes the connection or the handshake fails; per-stream errors are
/// contained in their own spawned tasks.
pub async fn handle_http2_connection(stream: TcpStream, config: ServerConfig) {
    let peer = stream.peer_addr().ok().map(|a| a.ip());
    handle_http2_with(Arc::new(Server::new_async(config)), stream, peer).await;
}

/// Handle one already-TLS-terminated HTTP/2 connection (the TLS acceptor's
/// ALPN selected [`ALPN_H2`]). Any async IO works — TLS socket halves,
/// in-memory streams for tests. Same standalone semantics as
/// [`handle_http2_connection`].
pub async fn handle_http2_io<S>(stream: S, config: ServerConfig)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    handle_http2_with(Arc::new(Server::new_async(config)), stream, None).await;
}

/// Handle an already-decrypted HTTP/2 connection on the caller's shared
/// `Server` (TLS termination that must not build a second worker pool).
pub(crate) async fn handle_http2_shared<S>(server: Arc<Server>, stream: S, peer: Option<IpAddr>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    handle_http2_with(server, stream, peer).await;
}

/// One connection: HTTP/2 handshake, then an accept loop that spawns one task
/// per request stream. Every failure path just drops the connection (h2 has
/// already told the peer why: bad preface, timeout, GOAWAY).
async fn handle_http2_with<S>(server: Arc<Server>, stream: S, peer: Option<IpAddr>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let config = server.config.clone();
    let mut builder = h2::server::Builder::new();
    // Field and stream budgets mirror the sync front's limits: the aggregate
    // header byte cap and the connection cap (as the per-connection stream cap).
    builder
        .max_header_list_size(config.max_aggregate_header_bytes.min(u32::MAX as usize) as u32)
        .max_concurrent_streams(config.max_conns.min(u32::MAX as usize) as u32);
    // Bounded handshake: a client that never completes the connection preface
    // cannot pin the task (parity with the sync front's SO_RCVTIMEO gate).
    let mut conn = match tokio::time::timeout(config.header_timeout, builder.handshake::<_, Bytes>(stream)).await {
        Ok(Ok(conn)) => conn,
        // Not HTTP/2, broken preface, or handshake timed out: drop quietly.
        _ => return,
    };
    while let Some(next) = conn.accept().await {
        let (request, respond) = match next {
            Ok(streams) => streams,
            // Connection-level error (or a client GOAWAY): stop accepting.
            Err(_) => break,
        };
        let server = server.clone();
        tokio::spawn(async move {
            serve_stream(server, request, respond, peer).await;
        });
    }
    // `accept()` returned None: the client closed or went away. The connection
    // drives response flushing for spawned streams while the accept loop
    // polls it; dropping it now closes the socket (in-flight streams fail
    // fast on their next write, which the tasks already tolerate).
}

/// Handle one HTTP/2 request stream: drain the request body, dispatch the
/// reconstructed head to the sync handlers on the blocking pool, and send the
/// response on the h2 stream.
async fn serve_stream(
    server: Arc<Server>,
    request: HttpRequest<RecvStream>,
    mut respond: SendResponse<Bytes>,
    peer: Option<IpAddr>,
) {
    let config = server.config.clone();
    let method = request.method().clone();
    let head_only = method == http::Method::HEAD;
    let hsts = config.hsts && config.tls_terminated;

    let head = match head_from_request(&request) {
        Some(head) => head,
        None => {
            // No routable target (CONNECT or a missing `:path`): the shared
            // gate's parse-error answer.
            send_response_on(&mut respond, 400, Vec::new(), b"bad request".to_vec(), false, hsts);
            return;
        }
    };

    let mut body = request.into_body();

    // PHP targets run the real backend here. Before this, h2 routed a `.php`
    // target through the sync gate only, so PHP never executed over HTTP/2.
    // Admission is shared with the HTTP/1.1 front, so a burst of streams
    // cannot spawn unbounded blocking PHP work.
    if is_php_target(&extract_path_head(&head)) {
        if let Some(backend) = crate::async_http::php_backend(&server) {
            let body_bytes =
                match collect_body(&mut body, config.php_embed_max_body, config.body_timeout).await {
                    Ok(bytes) => bytes,
                    Err(BodyRead::TooLarge) => {
                        server.account(&head, 413);
                        send_response_on(
                            &mut respond, 413, Vec::new(),
                            b"payload too large".to_vec(), head_only, hsts,
                        );
                        return;
                    }
                    Err(BodyRead::Broken) => return,
                };
            let permit = match server.php_admission.acquire_execution().await {
                Ok(permit) => permit,
                Err(_) => {
                    let extra = vec![("Retry-After".to_string(), "1".to_string())];
                    server.account(&head, 503);
                    send_response_on(
                        &mut respond, 503, extra,
                        b"service unavailable".to_vec(), head_only, hsts,
                    );
                    return;
                }
            };
            let server_for_php = server.clone();
            let remote_addr = peer.map(|ip| ip.to_string()).unwrap_or_default();
            // The reconstructed head drops `content-length` (h2 owns framing),
            // so re-declare it: the PHP backends read the body length from the
            // head and would otherwise see an empty body for every upload.
            let head_for_php = if body_bytes.is_empty() {
                head.clone()
            } else {
                crate::head_with_content_length(&head, body_bytes.len())
            };
            let https = server.config.tls_terminated;
            let bytes = match tokio::task::spawn_blocking(move || {
                // Hold the admission slot until the backend returns.
                let _permit = permit;
                crate::async_http::dispatch_php_wire(
                    &server_for_php,
                    backend,
                    &head_for_php,
                    &body_bytes,
                    &remote_addr,
                    https,
                )
            })
            .await
            {
                Ok(bytes) => bytes,
                Err(_) => {
                    send_response_on(
                        &mut respond, 500, Vec::new(),
                        b"internal server error".to_vec(), head_only, hsts,
                    );
                    return;
                }
            };
            let (code, headers, resp_body) = wire_response_to_parts(&bytes);
            send_response_on(&mut respond, code, headers, resp_body, head_only, hsts);
            return;
        }
    }

    // Drain the request body off the h2 stream before dispatch so flow control
    // stays healthy and framing never reaches the sync gate. Over-cap payloads
    // answer 413 and the unread remainder is reset by h2 after the response.
    match drain_body(&mut body, config.php_embed_max_body, config.body_timeout).await {
        Ok(()) => {}
        Err(BodyRead::TooLarge) => {
            server.account(&head, 413);
            send_response_on(&mut respond, 413, Vec::new(), b"payload too large".to_vec(), false, hsts);
            return;
        }
        Err(BodyRead::Broken) => return, // stream gone: nothing to answer
    }

    // Dispatch (static file / routing gate) on the blocking pool: the sync
    // handlers do filesystem I/O and must not stall the runtime. A panicking
    // sync handler answers 500.
    let server_for_task = server.clone();
    let head_for_task = head.clone();
    let dispatched = match tokio::task::spawn_blocking(move || sync_dispatch(&server_for_task, &head_for_task)).await {
        Ok(d) => d,
        Err(_) => Dispatched::Response {
            code: 500,
            extra: Vec::new(),
            body: b"internal server error".to_vec(),
        },
    };

    match dispatched {
        // The sync static handler rendered a complete wire response; convert
        // it to an h2 response (status + fields + body).
        Dispatched::Raw(bytes) => {
            let (code, headers, body) = wire_response_to_parts(&bytes);
            send_response_on(&mut respond, code, headers, body, head_only, hsts);
        }
        Dispatched::Response { code, extra, body } => {
            // Per-response accounting, shared with the sync dispatch path.
            server.account(&head, code);
            send_response_on(&mut respond, code, extra, body, head_only, hsts);
        }
    }
}

/// Outcome of a sync dispatch on the blocking pool (mirrors `async_http`).
enum Dispatched {
    /// Pre-rendered wire bytes (static hit).
    Raw(Vec<u8>),
    /// Route/validation outcome to render.
    Response {
        code: u16,
        extra: Vec<(String, String)>,
        body: Vec<u8>,
    },
}

/// Run the existing sync dispatch handlers on the blocking pool's thread.
/// Order mirrors the sync front: static files first (the existing sync static
/// handler, invoked against an in-memory sink), then the shared validate +
/// route gate (`Server::handle_head` — healthz/readyz/metrics/404 and every
/// parse/limit error).
fn sync_dispatch(server: &Server, head: &[u8]) -> Dispatched {
    let target = extract_path_head(head);
    if !is_php_target(&target) {
        if let Some(docroot) = server.config.php_docroot.as_deref() {
            let mut mem = MemConn { peer: String::new(), output: Vec::new() };
            if server.serve_static(&mut mem, head, std::path::Path::new(docroot), false).is_some() {
                return Dispatched::Raw(std::mem::take(&mut mem.output));
            }
        }
    }
    match server.handle_head(head) {
        Ok(resp) => Dispatched::Response {
            code: resp.status,
            extra: resp.extra_headers().to_vec(),
            body: resp.body.into_bytes(),
        },
        Err(ValidationError::HeaderTooLarge) => Dispatched::Response {
            code: 431,
            extra: Vec::new(),
            body: b"Request Header Fields Too Large".to_vec(),
        },
        Err(_) => Dispatched::Response {
            code: 400,
            extra: Vec::new(),
            body: b"bad request".to_vec(),
        },
    }
}

/// Reconstruct an HTTP/1.1-style request head from an h2 request so the
/// existing byte-level sync gate (`split_request` + `Request::from_bytes`)
/// parses it unchanged. `:authority` fills `Host` unless the client sent an
/// explicit one; framing/hop-by-hop fields are dropped. `None` when there is
/// no routable target (`:path` missing — CONNECT or malformed).
fn head_from_request<T>(request: &HttpRequest<T>) -> Option<Vec<u8>> {
    crate::head_from_http_request(request)
}

/// Read and discard the request body to END_STREAM, bounded by `cap` bytes
/// (flow-control capacity is released per chunk so large uploads cannot
/// deadlock) and by `timeout` per read.

/// Collect the request body for PHP dispatch: same cap and timeout policy as
/// [`drain_body`], but the bytes are kept so `php://input` and form parsing
/// work over HTTP/2 exactly as they do over HTTP/1.1.
async fn collect_body(body: &mut RecvStream, cap: usize, timeout: Duration) -> Result<Vec<u8>, BodyRead> {
    let mut seen = 0usize;
    let mut out = Vec::new();
    loop {
        match tokio::time::timeout(timeout, body.data()).await {
            Err(_) | Ok(Some(Err(_))) => return Err(BodyRead::Broken),
            Ok(None) => return Ok(out),
            Ok(Some(Ok(chunk))) => {
                seen += chunk.len();
                if seen > cap {
                    return Err(BodyRead::TooLarge);
                }
                out.extend_from_slice(&chunk);
                let _ = body.flow_control().release_capacity(chunk.len());
            }
        }
    }
}

async fn drain_body(body: &mut RecvStream, cap: usize, timeout: Duration) -> Result<(), BodyRead> {
    let mut seen = 0usize;
    loop {
        match tokio::time::timeout(timeout, body.data()).await {
            // Stuck client or reset stream: nothing answerable.
            Err(_) | Ok(Some(Err(_))) => return Err(BodyRead::Broken),
            Ok(None) => return Ok(()), // END_STREAM
            Ok(Some(Ok(chunk))) => {
                seen += chunk.len();
                if seen > cap {
                    return Err(BodyRead::TooLarge);
                }
                let _ = body.flow_control().release_capacity(chunk.len());
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyRead {
    /// Body exceeded the configured cap (413).
    TooLarge,
    /// Timeout or stream error mid-body (connection is unusable for this stream).
    Broken,
}

/// Build an `http` response for the h2 layer (body type `()`: h2 response
/// bodies always travel on the stream's `SendStream`). Semantics mirror
/// `render_response_with`: 1xx/204/304 never carry a body or content-length;
/// HEAD keeps the representation content-length but sends no body; extra
/// headers are forwarded when valid; HSTS only when TLS really terminated
/// here (or a trusted terminator is declared).
fn h2_response(
    code: u16,
    mut headers: Vec<(String, String)>,
    body_len: usize,
    hsts: bool,
) -> Option<http::Response<()>> {
    let no_body = code < 200 || code == 204 || code == 304;
    if !no_body && !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("content-length")) {
        headers.push(("content-length".to_string(), body_len.to_string()));
    }
    if hsts && !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("strict-transport-security")) {
        headers.push((
            "strict-transport-security".to_string(),
            "max-age=63072000; includeSubDomains".to_string(),
        ));
    }
    let mut builder = http::Response::builder()
        .status(http::StatusCode::from_u16(code).unwrap_or(http::StatusCode::INTERNAL_SERVER_ERROR));
    for (name, value) in headers {
        let (Ok(name), Ok(value)) = (
            http::header::HeaderName::try_from(name.as_str()),
            http::header::HeaderValue::try_from(value.as_str()),
        ) else {
            // Never send an unnameable/unsafe field; the sync gate already
            // validated its own extras, this is belt and suspenders.
            continue;
        };
        builder = builder.header(name, value);
    }
    builder.body(()).ok()
}

/// Send a complete response on one h2 request stream. All failures (client
/// reset, connection gone) are swallowed: nothing further is sendable anyway.
fn send_response_on(
    respond: &mut SendResponse<Bytes>,
    code: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    head_only: bool,
    hsts: bool,
) {
    let no_body = code < 200 || code == 204 || code == 304;
    let send_body = !head_only && !no_body && !body.is_empty();
    let Some(response) = h2_response(code, headers, body.len(), hsts) else {
        return;
    };
    match respond.send_response(response, !send_body) {
        Ok(mut send) if send_body => {
            let _ = send.send_data(Bytes::from(body), true);
        }
        Ok(_) => {}
        Err(_) => {} // stream reset or connection gone: nothing to send
    }
}

/// Split a rendered HTTP/1.1 wire response (sync static handler output) back
/// into status, header fields, and body. Connection-class fields are stripped
/// (HTTP/2 forbids them; h2 owns framing here).
fn wire_response_to_parts(bytes: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
    crate::split_rendered_response(bytes)
}

/// In-memory connection adapter so the existing sync static handler
/// (`Server::serve_static`) can run off-thread without a socket: it writes its
/// rendered response to `output` and never reads (same shape as `async_http`).
struct MemConn {
    peer: String,
    output: Vec<u8>,
}

impl Read for MemConn {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Ok(0)
    }
}

impl Write for MemConn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.output.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl ConnIo for MemConn {
    fn set_io_read_timeout(&self, _d: Option<Duration>) {}
    fn peer_ip(&self) -> String {
        self.peer.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#[tokio::test]` needs the `macros` feature (tokio-macros is not in the
    /// offline registry); build a current-thread runtime by hand instead
    /// (same shape as the `async_http` tests).
    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn test_config() -> ServerConfig {
        ServerConfig {
            header_timeout: Duration::from_millis(500),
            body_timeout: Duration::from_millis(500),
            idle_timeout: Duration::from_millis(500),
            ..ServerConfig::default()
        }
    }

    /// h2 client side: read a full response body to END_STREAM, releasing
    /// flow-control capacity per chunk.
    async fn read_body(mut body: RecvStream) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(chunk) = body.data().await {
            let chunk = chunk.unwrap();
            out.extend_from_slice(&chunk);
            let _ = body.flow_control().release_capacity(chunk.len());
        }
        out
    }

    async fn client_for(addr: std::net::SocketAddr) -> h2::client::SendRequest<Bytes> {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let (client, conn) = h2::client::handshake(tcp).await.unwrap();
        tokio::spawn(async move { let _ = conn.await; });
        client
    }

    async fn get(client: &mut h2::client::SendRequest<Bytes>, target: &str) -> (u16, Vec<u8>) {
        let req = http::Request::builder().uri(target).body(()).unwrap();
        let (resp_fut, _) = client.send_request(req, true).unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(2), resp_fut).await.unwrap().unwrap();
        let status = resp.status().as_u16();
        (status, read_body(resp.into_body()).await)
    }

    #[test]
    fn serve_http2_get_post_static_404() {
        block_on(async {
        let dir = std::env::temp_dir().join(format!("rphp-h2-static-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello.txt"), b"hello h2").unwrap();

        let cfg = ServerConfig {
            php_docroot: Some(dir.clone()),
            ..test_config()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg2 = cfg.clone();
        tokio::spawn(async move { serve_http2(listener, cfg2).await });

        let mut client = client_for(addr).await;

        // 1) GET /healthz through the shared route gate.
        let (st, body) = get(&mut client, "http://localhost/healthz").await;
        assert_eq!(st, 200);
        assert_eq!(body, b"alive".to_vec());

        // 2) POST with a body (h2 DATA frames, no content-length field):
        //    drained by the server, routed through the same gate.
        let req = http::Request::builder()
            .method("POST")
            .uri("http://localhost/healthz")
            .body(())
            .unwrap();
        let (resp_fut, mut send) = client.send_request(req, false).unwrap();
        send.send_data("hello h2".into(), true).unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(2), resp_fut).await.unwrap().unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(read_body(resp.into_body()).await, b"alive".to_vec());

        // 3) Static file dispatch through the sync handler.
        let (st, body) = get(&mut client, "http://localhost/hello.txt").await;
        assert_eq!(st, 200);
        assert_eq!(body, b"hello h2".to_vec());

        // 4) 404 route.
        let (st, body) = get(&mut client, "http://localhost/definitely-missing").await;
        assert_eq!(st, 404);
        assert_eq!(body, b"not found".to_vec());

        let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn serve_http2_post_body_over_cap_413() {
        block_on(async {
        let cfg = ServerConfig {
            php_embed_max_body: 8,
            ..test_config()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg2 = cfg.clone();
        tokio::spawn(async move { serve_http2(listener, cfg2).await });

        let mut client = client_for(addr).await;
        let req = http::Request::builder()
            .method("POST")
            .uri("http://localhost/healthz")
            .body(())
            .unwrap();
        let (resp_fut, mut send) = client.send_request(req, false).unwrap();
        send.send_data(vec![0u8; 64].into(), true).unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(2), resp_fut).await.unwrap().unwrap();
        assert_eq!(resp.status(), 413);
        });
    }

    #[test]
    fn head_from_request_reconstructs_gate_parsable_head() {
        let req = http::Request::builder()
            .method("GET")
            .uri("http://localhost:8080/index.php?x=1")
            .header("user-agent", "h2-test")
            .body(())
            .unwrap();
        let head = String::from_utf8(head_from_request(&req).unwrap()).unwrap();
        assert!(head.starts_with("GET /index.php?x=1 HTTP/1.1\r\n"));
        // `:authority` fills the Host the sync gate requires.
        assert!(head.contains("Host: localhost:8080\r\n"));
        assert!(head.contains("user-agent: h2-test\r\n"));
        assert!(head.ends_with("\r\n\r\n"));
    }

    #[test]
    fn head_from_request_drops_framing_fields_no_duplicate_host() {
        let req = http::Request::builder()
            .method("POST")
            .uri("http://example.com/healthz")
            .header("host", "example.com")
            .header("content-length", "7")
            .header("connection", "keep-alive")
            .body(())
            .unwrap();
        let head = String::from_utf8(head_from_request(&req).unwrap()).unwrap();
        let lower = head.to_lowercase();
        assert_eq!(lower.lines().filter(|l| l.starts_with("host:")).count(), 1);
        assert!(!lower.contains("content-length"));
        assert!(!lower.contains("connection"));
    }

    #[test]
    fn head_from_request_connect_has_no_routable_target() {
        let req = http::Request::builder()
            .method("CONNECT")
            .uri("example.com:443")
            .body(())
            .unwrap();
        assert!(head_from_request(&req).is_none());
    }

    #[test]
    fn sync_dispatch_routes_through_existing_gate() {
        let server = Server::new(test_config());
        let head = b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n";
        match sync_dispatch(&server, head) {
            Dispatched::Response { code, body, .. } => {
                assert_eq!(code, 200);
                assert_eq!(body, b"alive".to_vec());
            }
            Dispatched::Raw(_) => panic!("healthz must route, not serve static"),
        }
        let bad = b"NONSENSE\r\n\r\n";
        match sync_dispatch(&server, bad) {
            Dispatched::Response { code, .. } => assert_eq!(code, 400),
            Dispatched::Raw(_) => panic!("parse error must route to 400"),
        }
    }

    #[test]
    fn wire_response_to_parts_strips_connection_class() {
        let wire = render_test_wire();
        let (code, headers, body) = wire_response_to_parts(&wire);
        assert_eq!(code, 200);
        assert!(headers.iter().any(|(n, v)| n == "Content-Type" && v == "text/plain"));
        assert!(headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("content-length")));
        assert!(!headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("connection")));
        assert_eq!(body, b"static bytes".to_vec());
    }

    fn render_test_wire() -> Vec<u8> {
        let mut wire = b"HTTP/1.1 200 OK\r\n".to_vec();
        wire.extend_from_slice(b"Content-Type: text/plain\r\n");
        wire.extend_from_slice(b"Content-Length: 12\r\n");
        wire.extend_from_slice(b"Connection: close\r\n");
        wire.extend_from_slice(b"\r\n");
        wire.extend_from_slice(b"static bytes");
        wire
    }
}
