//! Async HTTP/1.1 front server foundation (Tokio). Opt-in via the `async-http`
//! feature.
//!
//! This is a separate code path from the blocking thread-pool server
//! (`Server::run`): one small async runtime multiplexes many concurrent
//! connections instead of one blocking thread per connection. Parsing,
//! validation, routing, and static/PHP dispatch are delegated to the existing
//! sync handlers (`Server::handle_head`, `Server::serve_static`,
//! `Server::serve_embedded`, `Server::serve_worker_pool`, and the shared
//! `account`/`keep_alive` helpers) so both paths run the same gate. Dispatch
//! runs on the blocking pool (`spawn_blocking`) so sync I/O never stalls the
//! runtime, and the socket itself never leaves the async task.
//!
//! PHP requests are handled by buffering the validated, bounded body
//! asynchronously, then running the existing sync handler against an in-memory
//! `ConnIo` preloaded with the exact request bytes. The captured wire response
//! is written asynchronously; when the sync handler reports the connection may
//! be reused, the served bytes are drained and the next request (including
//! pipelined bytes) is served on the same socket.
//!
//! Cacheable GET hits are the exception: they are probed and rendered straight
//! from the response cache on the runtime task, with no admission, backend, or
//! filesystem hop. Cached bytes stay authoritative until TTL expiry/purge;
//! misses still use the admitted backend above, including its filesystem gate.
//!
//! I/O is async and time-bounded: `idle_timeout` bounds the wait for the first
//! byte of a subsequent request, `header_timeout` bounds partial heads, and
//! `body_timeout` bounds the whole request-body read (one absolute deadline,
//! so a slow-drip upload cannot refresh it). Accepted streams get
//! `TCP_NODELAY`.
//!
//! The Tokio runtime must have the time driver enabled (`enable_time`, or
//! `enable_all` as the example does): every I/O, body, and PHP admission
//! deadline depends on it.
//!
//! Foundation scope: HTTP/1.1 GET/HEAD/POST heads with a bounded
//! `Content-Length` body for PHP. Chunked bodies and HTTP/2 are future work.
//! WebSocket upgrades are refused 501 on this path (no tunnel wiring yet; they
//! are never dispatched to PHP).

use std::io::{Read, Write};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
#[cfg(test)]
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{
    extract_path_head, head_str_host, is_php_target, is_websocket_upgrade, keep_alive_requested,
    reason_phrase, render_response_with, request_declares_body, request_is_head, status_text,
    ConnIo, Server, ServerConfig, ValidationError,
};
use crate::php_admission::PhpTicket;

/// Bind and run the async HTTP/1.1 front server until drained (or forever).
/// Mirrors `Server::bind` + `Server::run` semantics: the loopback-only bind
/// policy applies unless `allow_public`, and the accept loop stops once the
/// shared server is `drain()`-ed. Connections are capped at
/// `ServerConfig::max_conns`; over-cap connections are dropped immediately.
pub async fn serve_async(config: ServerConfig) -> std::io::Result<()> {
    let listener = bind_async(&config).await?;
    serve_listener(listener, config).await
}

/// Bind per the config (loopback safety parity with `Server::bind`), returning
/// the listener so callers can learn the resolved port (`:0` binds).
pub async fn bind_async(config: &ServerConfig) -> std::io::Result<TcpListener> {
    if !config.allow_public {
        let ip = config.bind.split(':').next().unwrap_or("");
        if ip != "127.0.0.1" && ip != "localhost" && ip != "::1" {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refusing non-loopback bind (set allow_public)",
            ));
        }
    }
    TcpListener::bind(&config.bind).await
}

/// Serve one pre-bound listener. All connections share a single `Server`
/// (pool, cache, metrics, embedded slot) so async serving has the same shared
/// backend state as the sync front.
///
/// The configured PHP admission capacity is validated here, before the accept
/// loop starts: an invalid worker-pool size (>64) is an `InvalidInput` startup
/// error, never a half-working server that accepts requests it cannot bound.
pub async fn serve_listener(listener: TcpListener, config: ServerConfig) -> std::io::Result<()> {
    crate::php_admission::PhpAdmission::for_config(&config)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let max_conns = config.max_conns.max(1);
    let server = Arc::new(Server::new_async(config));
    let active = Arc::new(AtomicUsize::new(0));
    loop {
        if server.is_draining() {
            return Ok(());
        }
        let (stream, _peer) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => continue,
        };
        // Over connection cap: drop immediately, same as the sync front.
        // Atomic admission counter (cheaper than Tokio Semaphore for this
        // simple acquire/release pattern).
        let prev = active.fetch_add(1, Ordering::SeqCst);
        if prev >= max_conns {
            active.fetch_sub(1, Ordering::SeqCst);
            drop(stream);
            continue;
        }
        let server = server.clone();
        let active = active.clone();
        tokio::spawn(async move {
            handle_connection_with(server, stream).await;
            active.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// Handle one connection. Compatibility wrapper: on an invalid PHP admission
/// configuration the connection is closed without serving anything (the error
/// is logged, not panicked). Prefer [`try_handle_connection`] when the caller
/// wants the startup error, and `serve_async`/`serve_listener` for real
/// multi-connection serving.
///
/// Self-contained: builds its own `Server` for the lifetime of the connection.
/// The admission bound is therefore per invocation, not shared. Production and
/// multi-connection users must use `serve_async`/`serve_listener`, which build
/// one `Server` (and one admission) shared by every accepted connection.
pub async fn handle_connection(stream: TcpStream, config: ServerConfig) {
    if let Err(e) = try_handle_connection(stream, config).await {
        eprintln!("handle_connection: {e}");
    }
}

/// Fallible standalone connection handler.
///
/// Validates the configured PHP admission capacity *before* constructing a
/// `Server` or serving any byte, so an invalid worker-pool size (>64 or 0) is
/// reported as `InvalidInput` instead of being masked by a fallback. The
/// stream is dropped (closed) on an error.
///
/// Each invocation owns its own `Server` and admission resources. To bound PHP
/// bodies/executions across many connections, use `serve_async` /
/// `serve_listener`, which share one admission for the whole listener.
pub async fn try_handle_connection(
    stream: TcpStream,
    config: ServerConfig,
) -> std::io::Result<()> {
    crate::php_admission::PhpAdmission::for_config(&config)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    handle_connection_with(Arc::new(Server::new_async(config)), stream).await;
    Ok(())
}

/// What the connection loop should do after one request.
enum ConnectionAfter {
    /// Response written and the request consumed: serve the next request.
    Continue,
    /// Response written (or unrecoverable): close the socket.
    Close,
}

/// The scalar configuration a connection loop actually needs, copied out of
/// `ServerConfig` once per connection instead of deep-cloning the whole config
/// (Strings, PathBufs, vhost and rewrite vectors) into every connection and
/// request future.
#[derive(Clone, Copy)]
struct ConnConfig {
    max_head_bytes: usize,
    header_timeout: Duration,
    idle_timeout: Duration,
    body_timeout: Duration,
    hsts: bool,
    tls_terminated: bool,
}

impl ConnConfig {
    fn from_server(server: &Server) -> Self {
        let c = &server.config;
        Self {
            max_head_bytes: c.max_aggregate_header_bytes,
            header_timeout: c.header_timeout,
            idle_timeout: c.idle_timeout,
            body_timeout: c.body_timeout,
            hsts: c.hsts,
            tls_terminated: c.tls_terminated,
        }
    }

    /// HTTPS-only HSTS, exactly as the shared response renderer expects it.
    fn hsts(&self) -> bool {
        self.hsts && self.tls_terminated
    }
}

pub(crate) async fn handle_connection_with<C: Conn>(server: Arc<Server>, mut stream: C) {
    // Responses are small and latency-sensitive; disable Nagle on every
    // accepted async stream (the sync front sets this on its listener).
    stream.set_nodelay();
    let cfg = ConnConfig::from_server(&server);
    // The peer address is kept as a copyable `IpAddr`; the string form (for
    // REMOTE_ADDR) is built only when a PHP request is actually dispatched.
    let peer = stream.peer_ip();
    let mut buf: Vec<u8> = Vec::new();
    // After the first request, an idle socket waits `idle_timeout` for its
    // first byte (keep-alive idle), while a partially received head is bounded
    // by `header_timeout` (sync front: SO_RCVTIMEO + header gate).
    let mut served_any = false;
    loop {
        // Read until a complete head is buffered, or cap/timeout/EOF. A
        // pipelined request already buffered from the previous read is served
        // without touching the socket.
        let end = match read_head(
            &mut stream,
            &mut buf,
            cfg.max_head_bytes,
            cfg.idle_timeout,
            cfg.header_timeout,
            served_any,
        )
        .await
        {
            HeadRead::Complete(end) => end,
            HeadRead::TooLarge => {
                let raw: &[u8] = b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = write_bounded(&mut stream, raw, cfg.idle_timeout).await;
                return;
            }
            HeadRead::Closed | HeadRead::Timeout => return,
        };
        served_any = true;
        let head = buf[..end].to_vec();

        // WebSocket upgrades are refused 501 on the async foundation path (no
        // tunnel wiring yet) and never dispatched to PHP or static serving.
        if is_websocket_upgrade(&head) {
            if let Some(backend) = server.config.ws_backend.clone() {
                serve_websocket(&mut stream, &head, &buf[end..], &backend, cfg).await;
                return;
            }
            let bytes = render_response_with(
                501,
                reason_phrase(501),
                b"not implemented",
                &[],
                false,
                false,
                false,
            );
            let _ = write_bounded(&mut stream, &bytes, cfg.idle_timeout).await;
            return;
        }

        // PHP targets: the body is buffered here (async, bounded), then the
        // existing sync handler runs on the blocking pool against an in-memory
        // connection. The TcpStream stays owned by this task.
        let target = extract_path_head(&head);
        if is_php_target(&target) {
            // PHP needs a backend this front can drive. Falling through to the
            // static/gate dispatch answered 404 for a `.php` target, which is
            // wrong: the file may exist, the front simply cannot execute it
            // (e.g. only the LSAPI backend is configured, which the blocking
            // front drives). Fail closed and say so.
            if php_backend(&server).is_none() {
                let bytes = rejection(&server, &head, 503, cfg.hsts());
                let _ = write_bounded(&mut stream, &bytes, cfg.idle_timeout).await;
                return;
            }
            if let Some(backend) = php_backend(&server) {
                match serve_php_async(
                    server.clone(),
                    &mut stream,
                    &mut buf,
                    end,
                    head,
                    backend,
                    peer,
                    cfg,
                )
                .await
                {
                    ConnectionAfter::Continue => continue,
                    ConnectionAfter::Close => return,
                }
            }
        }

        // Dispatch (static file / routing gate) on the blocking pool: the sync
        // handlers do filesystem I/O and must not stall the runtime.
        let dispatched = dispatch(server.clone(), head.clone()).await;
        match dispatched {
            Dispatched::Raw(mut bytes) => {
                // The sync static handler rendered `Connection` from the
                // request, but actual persistence is decided here. Only a
                // request without a body can be followed by another request on
                // this socket; rewrite the captured header so the wire response
                // never advertises a reuse the async loop will not honor.
                let keep_alive =
                    keep_alive_requested(&head, 200) && !request_declares_body(&head);
                rewrite_connection_header(&mut bytes, keep_alive);
                if write_bounded(&mut stream, &bytes, cfg.idle_timeout).await.is_err() {
                    return;
                }
                if !keep_alive {
                    return;
                }
                // Consume the served request; the next iteration serves any
                // buffered pipelined request.
                buf.drain(..end);
                trim_buffer(&mut buf);
            }
            Dispatched::Response { code, extra, body } => {
                // Per-response accounting, shared with the sync dispatch path.
                server.account(&head, code);
                // Keep-alive only when the client asked for it and the request
                // declares no body (body bytes would be parsed as the next
                // request).
                let keep_alive = keep_alive_requested(&head, code) && !request_declares_body(&head);
                let bytes = render_response_with(
                    code,
                    reason_phrase(code),
                    &body,
                    &extra,
                    cfg.hsts(),
                    keep_alive,
                    request_is_head(&head),
                );
                if write_bounded(&mut stream, &bytes, cfg.idle_timeout)
                    .await
                    .is_err()
                {
                    return;
                }
                if !keep_alive {
                    return;
                }
                // Consume the served request; the next iteration serves any
                // buffered pipelined request.
                buf.drain(..end);
                trim_buffer(&mut buf);
            }
        }
    }
}


/// Tunnel an upgraded connection to the configured WebSocket backend.
///
/// The backend is connected *before* the 101 so a dead backend answers `502`
/// instead of switching protocols on a socket that immediately dies. Bytes the
/// client already pipelined past the head are forwarded first. The tunnel then
/// runs until either side closes.
///
/// Generic over [`Conn`] plus `AsyncRead`/`AsyncWrite`, so the same code serves
/// plaintext and TLS connections.
async fn serve_websocket<C>(
    stream: &mut C,
    head: &[u8],
    pending: &[u8],
    backend: &str,
    cfg: ConnConfig,
) -> ConnectionAfter
where
    C: Conn,
{
    let key = match crate::websocket::validate_handshake(head) {
        Ok(key) => key,
        Err(426) => {
            let extra = [("Sec-WebSocket-Version".to_string(), "13".to_string())];
            let bytes = render_response_with(
                426, reason_phrase(426), status_text(426).as_bytes(), &extra,
                cfg.hsts(), false, false,
            );
            let _ = write_bounded(stream, &bytes, cfg.idle_timeout).await;
            return ConnectionAfter::Close;
        }
        Err(code) => {
            let bytes = render_response_with(
                code, reason_phrase(code), status_text(code).as_bytes(), &[],
                cfg.hsts(), false, false,
            );
            let _ = write_bounded(stream, &bytes, cfg.idle_timeout).await;
            return ConnectionAfter::Close;
        }
    };

    // Connect first: a dead backend must not produce a 101.
    let mut upstream = match tokio::net::TcpStream::connect(backend).await {
        Ok(s) => s,
        Err(_) => {
            let bytes = render_response_with(
                502, reason_phrase(502), status_text(502).as_bytes(), &[],
                cfg.hsts(), false, false,
            );
            let _ = write_bounded(stream, &bytes, cfg.idle_timeout).await;
            return ConnectionAfter::Close;
        }
    };
    let _ = upstream.set_nodelay(true);

    let accept = crate::websocket::compute_accept_key(&key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        accept
    );
    if write_bounded(stream, resp.as_bytes(), cfg.idle_timeout).await.is_err() {
        return ConnectionAfter::Close;
    }
    if !pending.is_empty()
        && write_all_bounded(&mut upstream, pending, cfg.idle_timeout).await.is_err()
    {
        return ConnectionAfter::Close;
    }

    // Bidirectional until either side closes. Neither direction is bounded by
    // `idle_timeout`: a WebSocket is legitimately idle between frames.
    let _ = tokio::io::copy_bidirectional(stream, &mut upstream).await;
    ConnectionAfter::Close
}

/// Rewrite a `Transfer-Encoding: chunked` request into an equivalent
/// `Content-Length` request.
///
/// The sync gate rejects any `Transfer-Encoding` outright (it was the safe
/// choice while chunked framing was unimplemented). Decoding here — before the
/// gate — keeps that gate unchanged for every other caller while letting the
/// async front accept chunked uploads. The body is bounded by `max` and by one
/// total deadline, and any bytes after the terminating chunk stay buffered for
/// the next pipelined request.
///
/// Returns the head to parse; `*end` is updated to its length and `buf` is
/// rewritten as `new_head ++ decoded_body ++ leftover`.
async fn decode_chunked_body<C: Conn>(
    stream: &mut C,
    buf: &mut Vec<u8>,
    end: &mut usize,
    max: usize,
    timeout: Duration,
) -> Result<Vec<u8>, BodyRead> {
    let head = buf[..*end].to_vec();

    // Locate a `transfer-encoding` header containing the `chunked` token.
    let mut te_line: Option<(usize, usize)> = None; // (start of line, end incl CRLF)
    {
        let text = &head[..];
        let mut pos = 0usize;
        while let Some(i) = find_crlf(text, pos) {
            let line = &text[pos..i];
            if let Some(colon) = line.iter().position(|b| *b == b':') {
                let name = &line[..colon];
                if name.eq_ignore_ascii_case(b"transfer-encoding") {
                    let value = &line[colon + 1..];
                    if value
                        .split(|b| *b == b',')
                        .any(|tok| tok.trim_ascii().eq_ignore_ascii_case(b"chunked"))
                    {
                        te_line = Some((pos, i + 2));
                        break;
                    }
                }
            }
            pos = i + 2;
        }
    }
    let Some((te_start, te_end)) = te_line else {
        return Ok(head);
    };

    // Decode chunks. `pos` tracks the first unconsumed byte in `buf`.
    let deadline = tokio::time::Instant::now() + timeout;
    let mut pos = *end;
    let mut body: Vec<u8> = Vec::new();
    loop {
        let line_end = loop {
            if let Some(i) = find_crlf(buf, pos) {
                break i;
            }
            read_more(stream, buf, deadline).await?;
        };
        let line = &buf[pos..line_end];
        let size_field = line.split(|b| *b == b';').next().unwrap_or(b"");
        let size_text = std::str::from_utf8(size_field).map_err(|_| BodyRead::Closed)?;
        let size = usize::from_str_radix(size_text.trim(), 16).map_err(|_| BodyRead::Closed)?;
        pos = line_end + 2;

        if size == 0 {
            // Consume optional trailers up to the blank line.
            loop {
                let le = loop {
                    if let Some(i) = find_crlf(buf, pos) {
                        break i;
                    }
                    read_more(stream, buf, deadline).await?;
                };
                let empty = le == pos;
                pos = le + 2;
                if empty {
                    break;
                }
            }
            break;
        }
        if body.len() + size > max {
            return Err(BodyRead::TooLarge);
        }
        while buf.len() < pos + size + 2 {
            read_more(stream, buf, deadline).await?;
        }
        body.extend_from_slice(&buf[pos..pos + size]);
        if &buf[pos + size..pos + size + 2] != b"\r\n" {
            return Err(BodyRead::Closed);
        }
        pos += size + 2;
    }

    // Rebuild: head without the TE line, with an explicit Content-Length.
    let mut new_head = Vec::with_capacity(head.len());
    new_head.extend_from_slice(&head[..te_start]);
    new_head.extend_from_slice(&head[te_end..]);
    // Insert before the terminating CRLFCRLF.
    let term = new_head
        .windows(4)
        .rposition(|w| w == b"\r\n\r\n")
        .ok_or(BodyRead::Closed)?;
    // `term` is the first byte of the terminating CRLFCRLF, so the head
    // content stops there: re-add the header's own CRLF and the blank line.
    new_head.truncate(term);
    new_head.extend_from_slice(format!("\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes());

    let leftover = buf[pos..].to_vec();
    buf.clear();
    buf.extend_from_slice(&new_head);
    buf.extend_from_slice(&body);
    buf.extend_from_slice(&leftover);
    *end = new_head.len();
    Ok(new_head)
}

/// Read at least one more byte into `buf`, bounded by `deadline`.
async fn read_more<C: Conn>(
    stream: &mut C,
    buf: &mut Vec<u8>,
    deadline: tokio::time::Instant,
) -> Result<(), BodyRead> {
    loop {
        match tokio::time::timeout_at(deadline, stream.read_chunk(buf)).await {
            Err(_) => return Err(BodyRead::Timeout),
            Ok(Err(_)) => return Err(BodyRead::Closed),
            Ok(Ok(Chunk::Data)) => return Ok(()),
            Ok(Ok(Chunk::WouldBlock)) => continue,
            Ok(Ok(Chunk::Eof)) => return Err(BodyRead::Closed),
        }
    }
}

/// Find the next CRLF at or after `from`.
fn find_crlf(buf: &[u8], from: usize) -> Option<usize> {
    if from >= buf.len() {
        return None;
    }
    buf[from..]
        .windows(2)
        .position(|w| w == b"\r\n")
        .map(|i| from + i)
}

/// PHP backend selected by configuration, mirroring the sync front's order:
/// embedded owns every `.php` target when enabled, otherwise the worker pool
/// (only when compiled).
#[derive(Clone, Copy)]
pub(crate) enum PhpBackend {
    Embed,
    #[cfg(feature = "worker-pool")]
    WorkerPool,
}

/// The head gate's result, in owned form.
///
/// The async front must run the gate before it knows the body length, but the
/// backend used to run it again inside `spawn_blocking`. Carrying the parsed
/// fields across the dispatch removes that second parse (and its per-header
/// allocations) from every PHP request. `raw_cookie` is deliberately absent:
/// the gate produces `None` for it, and no PHP backend reads it.
struct ParsedPhp {
    method: String,
    path: String,
    request_uri: String,
    headers: Vec<(String, String)>,
    protocol: String,
    content_length: usize,
}

pub(crate) fn php_backend(server: &Server) -> Option<PhpBackend> {
    if server.config.php_embed {
        return Some(PhpBackend::Embed);
    }
    #[cfg(feature = "worker-pool")]
    if server.config.php_worker_pool {
        return Some(PhpBackend::WorkerPool);
    }
    None
}

/// Serve one PHP request without ever handing the socket to the sync handler.
///
/// 1. Run the head gate on this task (pure CPU) to learn the bounded body
///    length. A gate failure is dispatched with no body bytes so the existing
///    sync handler renders its canonical rejection (400/413/417/431).
/// 2. A request with a body reserves a body slot *before* reading it; the slot
///    bounds buffered bodies to N without pinning execution slots. A timeout
///    answers 503 + `Retry-After: 1` and closes (the body was not read).
/// 3. Buffer exactly the declared body asynchronously under one total
///    `body_timeout` deadline (a slow drip cannot extend it). Timeout -> 408,
///    EOF/error -> 400, both close.
/// 4. Upgrade the body slot to a combined ticket by acquiring an execution slot
///    (bounded by `php_admit_timeout`; timeout -> 503 + close). A zero-body
///    request acquires only the execution slot, skipping the body resource.
/// 5. Run the sync handler on the blocking pool against a memory `ConnIo`
///    preloaded with the full request bytes and capture its response + consumed
///    count. The ticket moves into the blocking closure, so cancellation cannot
///    release capacity before the backend has finished.
/// 6. Write the response asynchronously; on `Some(consumed)` drain the served
///    request and continue with any pipelined bytes.
async fn serve_php_async<C: Conn>(
    server: Arc<Server>,
    stream: &mut C,
    buf: &mut Vec<u8>,
    end: usize,
    head: Vec<u8>,
    backend: PhpBackend,
    peer: Option<IpAddr>,
    cfg: ConnConfig,
) -> ConnectionAfter {
    // Chunked uploads are decoded here, before the gate (which rejects any
    // Transfer-Encoding). The rewritten head carries an explicit length, so the
    // rest of the PHP path is unchanged.
    let mut end = end;
    let mut head = head;
    match decode_chunked_body(
        stream,
        buf,
        &mut end,
        server.config.php_embed_max_body,
        cfg.body_timeout,
    )
    .await
    {
        Ok(new_head) => head = new_head,
        Err(BodyRead::TooLarge) => {
            let bytes = rejection(&server, &head, 413, cfg.hsts());
            let _ = write_bounded(stream, &bytes, cfg.idle_timeout).await;
            return ConnectionAfter::Close;
        }
        Err(BodyRead::Timeout) => {
            let bytes = rejection(&server, &head, 408, cfg.hsts());
            let _ = write_bounded(stream, &bytes, cfg.idle_timeout).await;
            return ConnectionAfter::Close;
        }
        Err(BodyRead::Closed) => {
            let bytes = rejection(&server, &head, 400, cfg.hsts());
            let _ = write_bounded(stream, &bytes, cfg.idle_timeout).await;
            return ConnectionAfter::Close;
        }
    }

    let parsed = match server.parse_embed_head(&head) {
        Ok((req, framing)) => ParsedPhp {
            method: req.method,
            path: req.path,
            request_uri: req.request_uri,
            headers: req.headers,
            protocol: framing.protocol,
            content_length: framing.content_length,
        },
        Err(_) => {
            // No body is consumed on a rejected head; the sync handler writes
            // the status this request would have received and closes. No PHP
            // execution happens, so no execution slot is needed. The textual
            // REMOTE_ADDR is only built for an actual backend dispatch.
            let remote = peer.map(|ip| ip.to_string()).unwrap_or_default();
            let (response, _) = dispatch_php(
                server, backend, &head, end, head.clone(), &remote, cfg, None, None,
            )
            .await;
            let _ = write_bounded(stream, &response, cfg.idle_timeout).await;
            return ConnectionAfter::Close;
        }
    };
    let content_length = parsed.content_length;

    // Read-only cache probe on the runtime thread: a cacheable, bodyless GET
    // that hits needs neither admission, the PHP backend, nor any filesystem
    // work. Cached bytes are authoritative until their TTL (plus stale window)
    // expires or the entry is purged, so the hit is rendered directly here via
    // the same renderer the backend paths use.
    if content_length == 0 && server.config.cache_enabled {
        let host = head_str_host(&head);
        if let Some((key, hit)) =
            server.php_cache_probe(&head, &parsed.headers, &host, &parsed.request_uri)
        {
            let keep_alive = keep_alive_requested(&head, 200);
            let response = server.render_php_cache_hit(
                &head,
                &key,
                &parsed.headers,
                hit,
                keep_alive,
                request_is_head(&head),
                false,
            );
            // A close must actually close: returning `Some(end)` here made the
            // loop serve a pipelined tail after an advertised close (and after
            // HTTP/1.0 requests without keep-alive).
            return write_php_result(
                stream,
                buf,
                response,
                keep_alive.then_some(end),
                cfg,
            )
            .await;
        }
    }

    let ticket = if content_length > 0 {
        // Reserve body capacity before the first body byte: at most N bodies
        // are buffered process-wide (N * max-body bytes), regardless of how
        // many connections are uploading.
        let body_ticket = match server.php_admission.acquire_body().await {
            Ok(t) => t,
            Err(_) => return reject_admission(&server, stream, &head, cfg).await,
        };

        let need = end + content_length;
        match read_body_async(stream, buf, need, cfg.body_timeout).await {
            Ok(()) => {}
            Err(BodyRead::Timeout) => {
                let bytes = rejection(&server, &head, 408, cfg.hsts());
                let _ = write_bounded(stream, &bytes, cfg.idle_timeout).await;
                return ConnectionAfter::Close;
            }
            Err(BodyRead::Closed) => {
                let bytes = rejection(&server, &head, 400, cfg.hsts());
                let _ = write_bounded(stream, &bytes, cfg.idle_timeout).await;
                return ConnectionAfter::Close;
            }
            // The declared length was already capped by the gate, so a
            // too-large result cannot occur here; answer 413 if it ever does.
            Err(BodyRead::TooLarge) => {
                let bytes = rejection(&server, &head, 413, cfg.hsts());
                let _ = write_bounded(stream, &bytes, cfg.idle_timeout).await;
                return ConnectionAfter::Close;
            }
        }

        // The body is complete: acquire execution capacity while still holding
        // the body slot. On timeout the ticket drops both (the body buffer is
        // discarded when this connection closes).
        match body_ticket.into_execution().await {
            Ok(t) => t,
            Err(_) => return reject_admission(&server, stream, &head, cfg).await,
        }
    } else {
        // GET/HEAD/zero-length body: never waits for upload capacity.
        match server.php_admission.acquire_execution().await {
            Ok(t) => t,
            Err(_) => return reject_admission(&server, stream, &head, cfg).await,
        }
    };

    // Only the exact served request bytes go to the sync handler: pipelined
    // bytes stay in `buf` for this connection's next iteration. The textual
    // REMOTE_ADDR is built here, after a cache hit has already returned.
    let request = buf[..end + content_length].to_vec();
    let remote = peer.map(|ip| ip.to_string()).unwrap_or_default();
    let (response, consumed) = dispatch_php(
        server,
        backend,
        &head,
        end,
        request,
        &remote,
        cfg,
        Some(ticket),
        Some(parsed),
    )
    .await;

    write_php_result(stream, buf, response, consumed, cfg).await
}


/// Run one PHP request on the blocking pool and return the rendered wire
/// response bytes.
///
/// HTTP/2 and HTTP/3 are not HTTP/1.1 sockets: they cannot hand a `TcpStream`
/// to the sync handlers. This runs the same backend (and therefore the same
/// validation, cache, admission-free body handling and framing) against an
/// in-memory peer and returns the bytes, which the transport splits back into
/// status/headers/body.
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) fn dispatch_php_wire(
    server: &Server,
    backend: PhpBackend,
    head: &[u8],
    body: &[u8],
    remote: &str,
    https: bool,
) -> Vec<u8> {
    let mut request = Vec::with_capacity(head.len() + body.len());
    request.extend_from_slice(head);
    request.extend_from_slice(body);
    let end = head.len();
    let mut io = MemConn::with_input(remote.to_string(), request.clone());
    let mut buf = request;
    match backend {
        PhpBackend::Embed => {
            server.serve_embedded(&mut io, &mut buf, end, head, https, remote);
        }
        #[cfg(feature = "worker-pool")]
        PhpBackend::WorkerPool => {
            server.serve_worker_pool(&mut io, &mut buf, end, head, https, remote);
        }
    }
    std::mem::take(&mut io.output)
}

/// Write a PHP response and decide whether the connection survives. `consumed`
/// is `None` when the sync side said close; otherwise the served request is
/// drained and any already-buffered pipelined request is served next.
async fn write_php_result<C: Conn>(
    stream: &mut C,
    buf: &mut Vec<u8>,
    response: Vec<u8>,
    consumed: Option<usize>,
    cfg: ConnConfig,
) -> ConnectionAfter {
    if write_bounded(stream, &response, cfg.idle_timeout).await.is_err() {
        return ConnectionAfter::Close;
    }
    match consumed {
        Some(n) if n <= buf.len() => {
            buf.drain(..n);
            trim_buffer(buf);
            ConnectionAfter::Continue
        }
        // The sync handler said close, or reported an impossible count.
        _ => ConnectionAfter::Close,
    }
}

/// Run the PHP backend on the blocking pool with a memory `ConnIo`.
///
/// The admission ticket is moved into the blocking closure, so the body and
/// execution slots stay held until the backend returns. Dropping this future
/// (disconnect, cancellation) cannot release them early.
async fn dispatch_php(
    server: Arc<Server>,
    backend: PhpBackend,
    head: &[u8],
    end: usize,
    request: Vec<u8>,
    remote: &str,
    cfg: ConnConfig,
    ticket: Option<PhpTicket>,
    parsed: Option<ParsedPhp>,
) -> (Vec<u8>, Option<usize>) {
    let head = head.to_vec();
    let remote = remote.to_string();
    let https = cfg.tls_terminated;
    let hsts = cfg.hsts();
    match tokio::task::spawn_blocking(move || {
        let _ticket = ticket;
        run_php_backend(&server, backend, request, end, &head, https, &remote, parsed)
    })
    .await
    {
        Ok(v) => v,
        Err(_) => (
            render_response_with(
                500,
                reason_phrase(500),
                b"internal server error",
                &[],
                hsts,
                false,
                false,
            ),
            None,
        ),
    }
}

/// Blocking-side PHP dispatch: the sync handler writes into `MemConn` and
/// reads (nothing, in practice) from its preloaded input, so no socket is ever
/// involved.
fn run_php_backend(
    server: &Server,
    backend: PhpBackend,
    request: Vec<u8>,
    end: usize,
    head: &[u8],
    https: bool,
    remote: &str,
    parsed: Option<ParsedPhp>,
) -> (Vec<u8>, Option<usize>) {
    // A bodyless request never reads the in-memory peer: `read_body` is
    // skipped when Content-Length is 0, so preloading a copy of the request
    // would be dead weight on the hot GET path. Requests with a body keep the
    // preloaded bytes so `php://input` stays byte-exact.
    let has_body = parsed
        .as_ref()
        .map(|p| p.content_length > 0)
        .unwrap_or(true);
    let mut io = if has_body {
        MemConn::with_input(remote.to_string(), request.clone())
    } else {
        MemConn::empty(remote.to_string())
    };
    let mut buf = request;

    // Reuse the head gate the async front already ran. `parsed` is `None` only
    // when that gate rejected the head: fall back to the parsing entry points so
    // the canonical rejection (and its metric) is produced exactly once.
    let (req, framing) = match parsed {
        Some(p) => (
            Some(crate::Request {
                method: p.method,
                path: p.path,
                request_uri: p.request_uri,
                headers: p.headers,
                raw_cookie: None,
            }),
            Some(crate::embed::Framing {
                content_length: p.content_length,
                protocol: p.protocol,
            }),
        ),
        None => (None, None),
    };

    let consumed = match (backend, req.as_ref(), framing.as_ref()) {
        (PhpBackend::Embed, Some(req), Some(framing)) => server.serve_embedded_parsed(
            &mut io, &mut buf, end, head, req, framing, https, remote,
        ),
        (PhpBackend::Embed, _, _) => {
            server.serve_embedded(&mut io, &mut buf, end, head, https, remote)
        }
        #[cfg(feature = "worker-pool")]
        (PhpBackend::WorkerPool, Some(req), Some(framing)) => server.serve_worker_pool_parsed(
            &mut io, &mut buf, end, head, req, framing, https, remote,
        ),
        #[cfg(feature = "worker-pool")]
        (PhpBackend::WorkerPool, _, _) => {
            server.serve_worker_pool(&mut io, &mut buf, end, head, https, remote)
        }
    };
    (std::mem::take(&mut io.output), consumed)
}

/// Close-after rejection for a body read failure. Mirrors `embed_reject`:
/// per-response accounting plus the canonical status text, never keep-alive.
fn rejection(server: &Server, head: &[u8], code: u16, hsts: bool) -> Vec<u8> {
    server.account(head, code);
    render_response_with(
        code,
        reason_phrase(code),
        status_text(code).as_bytes(),
        &[],
        hsts,
        false,
        request_is_head(head),
    )
}

/// Answer 503 when the PHP queue deadline expires (body slot before reading,
/// or execution slot after the body).
///
/// `Retry-After: 1` tells the client to back off briefly, and the connection
/// always closes: on a body-slot timeout the declared body may not have been
/// read, so reusing the socket would parse its bytes as a new request. Status
/// >= 400 already means no keep-alive; this path keeps that policy without
/// touching `keep_alive_requested`.
async fn reject_admission<C: Conn>(
    server: &Server,
    stream: &mut C,
    head: &[u8],
    cfg: ConnConfig,
) -> ConnectionAfter {
    server.account(head, 503);
    let extra = [("Retry-After".to_string(), "1".to_string())];
    let bytes = render_response_with(
        503,
        reason_phrase(503),
        status_text(503).as_bytes(),
        &extra,
        cfg.hsts(),
        false,
        request_is_head(head),
    );
    let _ = write_bounded(stream, &bytes, cfg.idle_timeout).await;
    ConnectionAfter::Close
}

/// Outcome of a sync dispatch on the blocking pool.
enum Dispatched {
    /// Pre-rendered wire bytes (static hit); the connection may stay open.
    Raw(Vec<u8>),
    /// Route/validation outcome to render (with keep-alive negotiation).
    Response {
        code: u16,
        extra: Vec<(String, String)>,
        body: Vec<u8>,
    },
}

/// Run the existing sync dispatch handlers on the blocking pool's thread.
///
/// Order mirrors the sync front: static files first (the existing sync static
/// handler, invoked against an in-memory sink), then the shared validate +
/// route gate (`Server::handle_head` — healthz/readyz/metrics/404 and every
/// parse/limit error). The PHP dispatch decision encoded in the routed
/// response (`lsapi_pairs`/`lsapi_env`) is produced by the same handler.
fn sync_dispatch(server: &Server, head: &[u8]) -> Dispatched {
    let target = extract_path_head(head);
    if !is_php_target(&target) {
        // Same resolution as the sync front: vhost-aware (Host header),
        // falling back to the canonical default docroot.
        if let Some(docroot) = server.resolve_docroot(head) {
            let mut mem = MemConn::empty(String::new());
            if server
                .serve_static(&mut mem, head, std::path::Path::new(&docroot), false)
                .is_some()
            {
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

/// Dispatch off the async thread. A panicking sync handler answers 500 (the
/// connection closes right after; nothing is half-written).
async fn dispatch(server: Arc<Server>, head: Vec<u8>) -> Dispatched {
    match tokio::task::spawn_blocking(move || sync_dispatch(&server, &head)).await {
        Ok(d) => d,
        Err(_) => Dispatched::Response {
            code: 500,
            extra: Vec::new(),
            body: b"internal server error".to_vec(),
        },
    }
}

/// Result of reading a request head from the socket.
enum HeadRead {
    /// Byte offset just past the `\r\n\r\n` terminator in `buf`.
    Complete(usize),
    /// EOF or socket error before a complete head arrived.
    Closed,
    /// `header_timeout` elapsed mid-head (or `idle_timeout` waiting for a
    /// subsequent request's first byte).
    Timeout,
    /// Head exceeded `max_aggregate_header_bytes` (431 + close, sync parity).
    TooLarge,
}

#[derive(Debug)]
enum BodyRead {
    Timeout,
    Closed,
    /// Declared/chunked body exceeded the configured cap (413).
    TooLarge,
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// Read chunk sizes, unchanged from the buffered-read implementation.
const HEAD_READ_CHUNK: usize = 2048;


/// One client connection: plaintext TCP, or TLS layered over TCP.
///
/// Reads are expressed as "wait for data, then append to `out`". The plaintext
/// implementation waits on `readable()` and takes its stack scratch buffer
/// *after* the await, so that buffer stays out of the connection future — that
/// is what keeps an idle connection at ~1.5 KiB. A TLS stream cannot report
/// readiness and must hold a decrypt buffer across the await; because this
/// trait is monomorphised, only the TLS instantiation pays that memory.
pub(crate) trait Conn: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {
    fn peer_ip(&self) -> Option<IpAddr>;
    fn set_nodelay(&self);
    /// Wait for data and append it to `out`. `WouldBlock` means "retry within
    /// the caller's deadline"; `Eof` means the peer closed.
    async fn read_chunk(&mut self, out: &mut Vec<u8>) -> std::io::Result<Chunk>;
    /// Write + flush bounded by `timeout` (sync parity: `SO_SNDTIMEO`).
    async fn write_bounded(&mut self, bytes: &[u8], timeout: Duration) -> std::io::Result<()>;
}

/// Outcome of one `Conn::read_chunk` call.
pub(crate) enum Chunk {
    Data,
    WouldBlock,
    Eof,
}

impl Conn for TcpStream {
    fn peer_ip(&self) -> Option<IpAddr> {
        self.peer_addr().ok().map(|a| a.ip())
    }

    fn set_nodelay(&self) {
        let _ = TcpStream::set_nodelay(self, true);
    }

    async fn read_chunk(&mut self, out: &mut Vec<u8>) -> std::io::Result<Chunk> {
        // Wait with no buffer held, then read on the call stack: the array is
        // created after the await so it never enters the future's state.
        self.readable().await?;
        let mut tmp = [0u8; HEAD_READ_CHUNK];
        match self.try_read(&mut tmp) {
            Ok(0) => Ok(Chunk::Eof),
            Ok(n) => {
                out.extend_from_slice(&tmp[..n]);
                Ok(Chunk::Data)
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(Chunk::WouldBlock),
            Err(e) => Err(e),
        }
    }

    async fn write_bounded(&mut self, bytes: &[u8], timeout: Duration) -> std::io::Result<()> {
        write_all_bounded(self, bytes, timeout).await
    }
}

/// Shared bounded write. Generic over the writer so the plaintext and TLS
/// connections use identical timeout and error mapping.
async fn write_all_bounded<W>(
    writer: &mut W,
    bytes: &[u8],
    timeout: Duration,
) -> std::io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin + ?Sized,
{
    let fut = async {
        writer.write_all(bytes).await?;
        writer.flush().await
    };
    match tokio::time::timeout(timeout, fut).await {
        Ok(r) => r,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "write timeout",
        )),
    }
}

/// Async head reader. A complete head already buffered (from pipelining) wins
/// immediately, regardless of the size cap. While the buffer is empty after a
/// previous request, the first byte is bounded by `idle_timeout`; once any
/// head byte is buffered, `header_timeout` bounds the remaining reads (sync
/// front: keep-alive idle vs. partial-head timeout).
///
/// The wait (`readable`) is what is time-bounded; the bytes are then taken with
/// a stack scratch buffer, so an idle connection holds no read buffer at all.
/// A spurious `WouldBlock` after readiness is retried within the same bound.
async fn read_head<C: Conn>(
    stream: &mut C,
    buf: &mut Vec<u8>,
    max: usize,
    idle_timeout: Duration,
    header_timeout: Duration,
    after_first_response: bool,
) -> HeadRead {
    if let Some(end) = find_head_end(buf) {
        return HeadRead::Complete(end);
    }
    loop {
        if buf.len() >= max {
            return HeadRead::TooLarge;
        }
        let timeout = if buf.is_empty() && after_first_response {
            idle_timeout
        } else {
            header_timeout
        };
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match tokio::time::timeout_at(deadline, stream.read_chunk(buf)).await {
                Err(_) => return HeadRead::Timeout,
                Ok(Err(_)) => return HeadRead::Closed,
                Ok(Ok(Chunk::Data)) => break,
                Ok(Ok(Chunk::WouldBlock)) => continue,
                Ok(Ok(Chunk::Eof)) => return HeadRead::Closed,
            }
        }
        if let Some(end) = find_head_end(buf) {
            return HeadRead::Complete(end);
        }
        if buf.len() >= max {
            return HeadRead::TooLarge;
        }
    }
}

/// Read the declared request body asynchronously under one total deadline.
///
/// `timeout` bounds the whole body read, not each `readable` wait: a client
/// dripping one byte per interval cannot extend its body slot indefinitely.
/// Buffered pipelined bytes count toward `need`; bytes beyond it are left for
/// the next request (the 4096-byte read chunk may over-read into a pipelined
/// request, as before).
async fn read_body_async<C: Conn>(
    stream: &mut C,
    buf: &mut Vec<u8>,
    need: usize,
    timeout: Duration,
) -> Result<(), BodyRead> {
    let deadline = tokio::time::Instant::now() + timeout;
    while buf.len() < need {
        loop {
            match tokio::time::timeout_at(deadline, stream.read_chunk(buf)).await {
                Err(_) => return Err(BodyRead::Timeout),
                Ok(Err(_)) => return Err(BodyRead::Closed),
                Ok(Ok(Chunk::Data)) => break,
                Ok(Ok(Chunk::WouldBlock)) => continue,
                Ok(Ok(Chunk::Eof)) => return Err(BodyRead::Closed),
            }
        }
    }
    Ok(())
}

/// Spare capacity above which the request buffer is trimmed after a drain.
/// Normal heads (and small bodies) stay well below this, so steady-state
/// keep-alive traffic never reallocates.
const BUF_TRIM_THRESHOLD: usize = 16 * 1024;

/// Give back the capacity a one-off large body left behind, after its request
/// was drained. Pipelined bytes are preserved; a modest head's worth of
/// headroom is kept so the next request does not immediately reallocate. The
/// ≥4× slack check keeps a large pipelined backlog from thrashing.
fn trim_buffer(buf: &mut Vec<u8>) {
    if buf.capacity() <= BUF_TRIM_THRESHOLD {
        return;
    }
    if buf.capacity() <= buf.len().saturating_mul(4) {
        return;
    }
    buf.shrink_to(buf.len().saturating_add(HEAD_READ_CHUNK));
}

/// Replace the captured response's `Connection` header with the truth for this
/// async connection. The header is server-owned and always present in
/// responses rendered by `render_response_with`; the rewrite is defensive and
/// byte-preserving for every other line (including the body).
fn rewrite_connection_header(resp: &mut Vec<u8>, keep_alive: bool) {
    let Some(end) = find_head_end(resp) else {
        return;
    };
    let want: &[u8] = if keep_alive {
        b"Connection: keep-alive\r\n"
    } else {
        b"Connection: close\r\n"
    };
    let mut out = Vec::with_capacity(resp.len());
    let mut start = 0usize;
    while start < end {
        let line_end = resp[start..end]
            .windows(2)
            .position(|w| w == b"\r\n")
            .map(|i| start + i + 2)
            .unwrap_or(end);
        let line = &resp[start..line_end];
        if line.len() >= 11 && line[..11].eq_ignore_ascii_case(b"connection:") {
            out.extend_from_slice(want);
        } else {
            out.extend_from_slice(line);
        }
        start = line_end;
    }
    out.extend_from_slice(&resp[end..]);
    *resp = out;
}

/// Write + flush bounded by `idle_timeout` (sync parity: `SO_SNDTIMEO`).
async fn write_bounded<C: Conn>(
    stream: &mut C,
    bytes: &[u8],
    timeout: Duration,
) -> std::io::Result<()> {
    stream.write_bounded(bytes, timeout).await
}

/// In-memory connection adapter for the existing sync handlers.
///
/// `input` is the preloaded request stream (read cursor advances through it),
/// `output` captures the rendered wire response. The static path selects only
/// one of the two: it writes into `output` and never reads.
struct MemConn {
    peer: String,
    input: Vec<u8>,
    cursor: usize,
    output: Vec<u8>,
}

impl MemConn {
    fn empty(peer: String) -> Self {
        Self {
            peer,
            input: Vec::new(),
            cursor: 0,
            output: Vec::new(),
        }
    }

    fn with_input(peer: String, input: Vec<u8>) -> Self {
        Self {
            peer,
            input,
            cursor: 0,
            output: Vec::new(),
        }
    }
}

impl Read for MemConn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = self.input.len().saturating_sub(self.cursor);
        let n = remaining.min(buf.len());
        buf[..n].copy_from_slice(&self.input[self.cursor..self.cursor + n]);
        self.cursor += n;
        Ok(n)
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
    /// offline registry); build a current-thread runtime by hand instead.
    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    /// Like `block_on`, but with a single blocking thread: used to prove a
    /// path never calls `spawn_blocking`.
    fn block_on_with_one_blocking_thread<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(f)
    }

    /// Sends the blocker's release signal on drop, so a panic in a test body
    /// cannot leave the shared blocking pool wedged while the runtime tears
    /// down.
    struct ReleaseBlockingThread(Option<std::sync::mpsc::Sender<()>>);

    impl ReleaseBlockingThread {
        fn release(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    impl Drop for ReleaseBlockingThread {
        fn drop(&mut self) {
            self.release();
        }
    }

    fn test_config() -> ServerConfig {
        ServerConfig {
            header_timeout: Duration::from_millis(500),
            body_timeout: Duration::from_millis(500),
            idle_timeout: Duration::from_millis(500),
            ..ServerConfig::default()
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::path::PathBuf::from("/tmp/opencode").join(format!(
            "rphp-async-{}-{}-{}",
            name,
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn status_of(head: &str) -> u16 {
        head.lines()
            .next()
            .unwrap_or("")
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    }

    fn content_length_of(head: &str) -> usize {
        head.lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().to_string())
            })
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }

    /// Persistent test client: keeps leftover bytes between responses so
    /// pipelined responses are matched to their requests.
    struct TestClient {
        stream: TcpStream,
        buf: Vec<u8>,
    }

    impl TestClient {
        async fn connect(addr: std::net::SocketAddr) -> Self {
            let stream = TcpStream::connect(addr).await.unwrap();
            let _ = stream.set_nodelay(true);
            Self {
                stream,
                buf: Vec::new(),
            }
        }

        async fn send(&mut self, bytes: &[u8]) {
            self.stream.write_all(bytes).await.unwrap();
        }

        /// Read exactly one Content-Length-framed response (15s bound so a
        /// regression fails the test instead of hanging; embedded PHP startup
        /// can take seconds on its first request).
        async fn response(&mut self) -> (String, Vec<u8>) {
            let mut tmp = [0u8; 2048];
            let bound = Duration::from_secs(15);
            let end = loop {
                if let Some(end) = find_head_end(&self.buf) {
                    break end;
                }
                match tokio::time::timeout(bound, self.stream.read(&mut tmp)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => {
                        let head = String::from_utf8_lossy(&self.buf).into_owned();
                        self.buf.clear();
                        return (head, Vec::new());
                    }
                    Ok(Ok(n)) => self.buf.extend_from_slice(&tmp[..n]),
                }
            };
            let head = String::from_utf8_lossy(&self.buf[..end]).into_owned();
            let cl = content_length_of(&head);
            while self.buf.len() < end + cl {
                match tokio::time::timeout(bound, self.stream.read(&mut tmp)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(n)) => self.buf.extend_from_slice(&tmp[..n]),
                }
            }
            let avail = self.buf.len().saturating_sub(end).min(cl);
            let body = self.buf[end..end + avail].to_vec();
            self.buf.drain(..end + avail);
            (head, body)
        }

        /// True when the peer actually closed: EOF or a socket error. A read
        /// timeout is NOT close evidence (it used to be treated as true, which
        /// hid servers that kept the socket open).
        async fn closed_within(&mut self, bound: Duration) -> bool {
            let mut b = [0u8; 1];
            match tokio::time::timeout(bound, self.stream.read(&mut b)).await {
                Ok(Ok(0)) | Ok(Err(_)) => true,
                Ok(Ok(_)) => false,
                Err(_) => false,
            }
        }

        async fn closed(&mut self) -> bool {
            self.closed_within(Duration::from_secs(2)).await
        }
    }

    /// Read exactly one response (status + bounded body) from the socket,
    /// leaving a keep-alive connection usable for the next request. Every read
    /// is time-bounded so a regression fails the test instead of hanging it.
    async fn read_one_response(stream: &mut TcpStream) -> (u16, Vec<u8>) {
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 2048];
        let bound = Duration::from_secs(2);
        loop {
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                let status: u16 = head
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let cl: usize = head
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("content-length:")
                            .map(|v| v.trim().to_string())
                    })
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let mut body = buf[end + 4..].to_vec();
                while body.len() < cl {
                    match tokio::time::timeout(bound, stream.read(&mut tmp)).await {
                        Ok(Ok(0)) | Err(_) => break,
                        Ok(Ok(n)) => body.extend_from_slice(&tmp[..n]),
                        Ok(Err(_)) => break,
                    }
                }
                body.truncate(cl.min(body.len()));
                return (status, body);
            }
            match tokio::time::timeout(bound, stream.read(&mut tmp)).await {
                Ok(Ok(0)) | Err(_) => {
                    let status: u16 = String::from_utf8_lossy(&buf)
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    return (status, Vec::new());
                }
                Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                Ok(Err(_)) => return (0, Vec::new()),
            }
        }
    }

    async fn spawn_server(cfg: ServerConfig) -> std::net::SocketAddr {
        let listener = bind_async(&cfg).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { serve_listener(listener, cfg).await });
        addr
    }

    /// Serve a caller-built shared `Server` on one listener. Needed by tests
    /// that occupy admission slots or inject a worker pool before traffic.
    async fn spawn_server_with(server: Arc<Server>, cfg: &ServerConfig) -> std::net::SocketAddr {
        let listener = bind_async(cfg).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler_server = server.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let shared = handler_server.clone();
                tokio::spawn(async move {
                    handle_connection_with(shared, stream).await;
                });
            }
        });
        addr
    }

    async fn spawn_shared_server(cfg: ServerConfig) -> (std::net::SocketAddr, Arc<Server>) {
        let server = Arc::new(Server::new_async(cfg.clone()));
        let addr = spawn_server_with(server.clone(), &cfg).await;
        (addr, server)
    }

    /// Wait (bounded) until a condition the server reaches asynchronously is
    /// true. Returns false on timeout instead of hanging the test.
    async fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
        for _ in 0..400 {
            if cond() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    }

    #[test]
    fn serve_listener_healthz_keepalive_404_and_400() {
        block_on(async {
            let addr = spawn_server(test_config()).await;

            // 1) Keep-alive: two requests on one connection (200s stay open for
            //    HTTP/1.1), exercising the shared parse + route gate twice.
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            let (st, body) = read_one_response(&mut s).await;
            assert_eq!(st, 200);
            assert_eq!(body, b"alive".to_vec());
            s.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            let (st, body) = read_one_response(&mut s).await;
            assert_eq!(st, 200);
            assert_eq!(body, b"alive".to_vec());
            drop(s);

            // 2) 404 route: answered, then the server closes (status >= 400 is
            //    never keep-alive, same policy as the sync front).
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(b"GET /definitely-missing HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            let (st, body) = read_one_response(&mut s).await;
            assert_eq!(st, 404);
            assert_eq!(body, b"not found".to_vec());
            drop(s);

            // 3) Malformed request line -> 400, then the server closes.
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(b"NONSENSE\r\n\r\n").await.unwrap();
            let (st, _) = read_one_response(&mut s).await;
            assert_eq!(st, 400);
            // Server closed after the 400: a further read hits EOF.
            let mut sink = [0u8; 1];
            let closed = matches!(
                tokio::time::timeout(Duration::from_secs(2), s.read(&mut sink)).await,
                Ok(Ok(0)) | Ok(Err(_)) | Err(_)
            );
            assert!(closed);
        });
    }

    #[test]
    fn serve_listener_static_file_dispatch() {
        block_on(async {
            let dir = temp_dir("static");
            std::fs::write(dir.join("hello.txt"), b"hello async").unwrap();

            let cfg = ServerConfig {
                php_docroot: Some(dir.clone()),
                ..test_config()
            };
            let addr = spawn_server(cfg).await;

            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            let (st, body) = read_one_response(&mut s).await;
            assert_eq!(st, 200);
            assert_eq!(body, b"hello async".to_vec());

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn static_keep_alive_reuses_connection() {
        block_on(async {
            let dir = temp_dir("static-ka");
            std::fs::write(dir.join("one.txt"), b"one").unwrap();
            std::fs::write(dir.join("two.txt"), b"two").unwrap();

            let cfg = ServerConfig {
                php_docroot: Some(dir.clone()),
                ..test_config()
            };
            let addr = spawn_server(cfg).await;

            let mut c = TestClient::connect(addr).await;
            c.send(b"GET /one.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await;
            let (h1, b1) = c.response().await;
            assert_eq!(status_of(&h1), 200, "{h1}");
            assert_eq!(b1, b"one");
            assert!(
                h1.contains("Connection: keep-alive\r\n"),
                "static keep-alive response must advertise reuse: {h1}"
            );

            // Second request on the SAME socket: the connection was not closed
            // after the first static response.
            c.send(b"GET /two.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await;
            let (h2, b2) = c.response().await;
            assert_eq!(status_of(&h2), 200, "{h2}");
            assert_eq!(b2, b"two");
            assert!(
                h2.contains("Connection: close\r\n"),
                "explicit close must be advertised: {h2}"
            );
            assert!(c.closed().await, "server must close after Connection: close");

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn static_pipelined_requests_are_served_from_buffer() {
        block_on(async {
            let dir = temp_dir("static-pipeline");
            std::fs::write(dir.join("a.txt"), b"aaa").unwrap();
            std::fs::write(dir.join("b.txt"), b"bbb").unwrap();

            let cfg = ServerConfig {
                php_docroot: Some(dir.clone()),
                ..test_config()
            };
            let addr = spawn_server(cfg).await;

            let mut c = TestClient::connect(addr).await;
            // Both heads in one write: the second must come from the retained
            // buffer, not a new socket read.
            c.send(
                b"GET /a.txt HTTP/1.1\r\nHost: localhost\r\n\r\n\
                  GET /b.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await;
            let (h1, b1) = c.response().await;
            assert_eq!(status_of(&h1), 200, "{h1}");
            assert_eq!(b1, b"aaa");
            assert!(h1.contains("Connection: keep-alive\r\n"), "{h1}");

            let (h2, b2) = c.response().await;
            assert_eq!(status_of(&h2), 200, "{h2}");
            assert_eq!(b2, b"bbb");
            assert!(h2.contains("Connection: close\r\n"), "{h2}");
            assert!(c.closed().await);

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn static_request_with_body_is_not_kept_alive() {
        block_on(async {
            let dir = temp_dir("static-body");
            std::fs::write(dir.join("a.txt"), b"payload").unwrap();

            let cfg = ServerConfig {
                php_docroot: Some(dir.clone()),
                ..test_config()
            };
            let addr = spawn_server(cfg).await;

            let mut c = TestClient::connect(addr).await;
            c.send(b"GET /a.txt HTTP/1.1\r\nHost: localhost\r\nContent-Length: 3\r\n\r\nabc")
                .await;
            let (h, b) = c.response().await;
            assert_eq!(status_of(&h), 200, "{h}");
            assert_eq!(b, b"payload");
            assert!(
                h.contains("Connection: close\r\n"),
                "a request body cannot be followed by another request: {h}"
            );
            assert!(c.closed().await);

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn static_dispatch_resolves_vhost_docroot_like_the_sync_front() {
        let dir = temp_dir("static-vhost");
        std::fs::write(dir.join("v.txt"), b"vhost-body").unwrap();

        // No default docroot at all: only the Host-matched vhost can serve.
        let cfg = ServerConfig {
            php_docroot: None,
            vhosts: vec![("vhost.test".to_string(), dir.clone())],
            ..test_config()
        };
        let server = Server::new_async(cfg);
        match sync_dispatch(
            &server,
            b"GET /v.txt HTTP/1.1\r\nHost: vhost.test\r\n\r\n",
        ) {
            Dispatched::Raw(bytes) => {
                assert!(
                    bytes.ends_with(b"vhost-body"),
                    "expected vhost static body, got: {:?}",
                    String::from_utf8_lossy(&bytes)
                );
            }
            Dispatched::Response { code, .. } => {
                panic!("vhost static file must be served, got {code}")
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The async front must not inherit the sync front's eager thread pool:
    /// `Server::new` with `max_conns = 10_000` spawns 1024 idle OS threads.
    /// This test fails (by more than an order of magnitude) if that regresses;
    /// the loose bound tolerates unrelated threads from tests running in
    /// parallel in the same process.
    #[test]
    #[cfg(target_os = "linux")]
    fn async_server_avoids_sync_thread_pool_explosion() {
        fn task_count() -> usize {
            std::fs::read_dir("/proc/self/task")
                .map(|d| d.count())
                .unwrap_or(0)
        }

        let cfg = ServerConfig {
            max_conns: 10_000,
            ..test_config()
        };
        assert_eq!(
            cfg.resolved_threads(),
            1024,
            "the test must exercise the clamped thread-pool size"
        );
        let before = task_count();
        let server = Server::new_async(cfg);
        let after = task_count();
        assert_eq!(
            server.config.threads, 0,
            "the configured thread count must be preserved for handlers"
        );
        assert_eq!(server.config.max_conns, 10_000);
        assert!(
            after <= before + 100,
            "async Server construction spawned {} OS threads (sync pool would be 1024)",
            after.saturating_sub(before)
        );
    }

    #[test]
    fn handle_connection_standalone_serves_one_client() {
        block_on(async {
            let listener = bind_async(&test_config()).await.unwrap();
            let addr = listener.local_addr().unwrap();

            let mut client = TcpStream::connect(addr).await.unwrap();
            client
                .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();

            let (accepted, _) = listener.accept().await.unwrap();
            let task = tokio::spawn(handle_connection(accepted, test_config()));

            let (st, body) = read_one_response(&mut client).await;
            assert_eq!(st, 200);
            assert_eq!(body, b"alive".to_vec());

            // Drop the client and let the handler observe EOF.
            drop(client);
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        });
    }

    #[test]
    #[cfg(feature = "worker-pool")]
    fn standalone_handlers_reject_invalid_admission_before_serving() {
        block_on(async {
            let listener = bind_async(&test_config()).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let cfg = ServerConfig {
                php_worker_pool: true,
                php_worker_pool_size: crate::worker_pool::IDLE_MASK_BITS + 1,
                ..test_config()
            };

            // Fallible entry point: reports the startup error and closes.
            let mut client = TcpStream::connect(addr).await.unwrap();
            let (server_stream, _) = listener.accept().await.unwrap();
            let err = try_handle_connection(server_stream, cfg.clone())
                .await
                .expect_err("65 workers must be rejected");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{err}");
            assert!(err.to_string().contains("64"), "{err}");
            let mut one = [0u8; 1];
            assert!(
                matches!(
                    tokio::time::timeout(Duration::from_secs(2), client.read(&mut one)).await,
                    Ok(Ok(0)) | Ok(Err(_))
                ),
                "invalid config must close the standalone connection"
            );

            // Compatibility wrapper: returns without serving/panicking.
            let mut compat_client = TcpStream::connect(addr).await.unwrap();
            let (server_stream, _) = listener.accept().await.unwrap();
            handle_connection(server_stream, cfg).await;
            assert!(
                matches!(
                    tokio::time::timeout(Duration::from_secs(2), compat_client.read(&mut one)).await,
                    Ok(Ok(0)) | Ok(Err(_))
                ),
                "handle_connection must close instead of serving an invalid config"
            );
        });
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

    // --- PHP body handling (no real PHP runtime required for the rejection
    // --- and framing cases below: they are decided before execution).

    fn php_config(dir: &std::path::Path, cfg: ServerConfig) -> ServerConfig {
        ServerConfig {
            php_embed: true,
            php_docroot: Some(dir.to_path_buf()),
            ..cfg
        }
    }

    #[test]
    fn php_incomplete_body_closes_with_400() {
        block_on(async {
            let dir = temp_dir("php-eof");
            std::fs::write(dir.join("x.php"), b"<?php").unwrap();
            let addr = spawn_server(php_config(&dir, test_config())).await;

            let mut c = TestClient::connect(addr).await;
            c.send(b"POST /x.php HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nab")
                .await;
            // EOF before the declared body arrives.
            c.stream.shutdown().await.unwrap();
            let (h, b) = c.response().await;
            assert_eq!(status_of(&h), 400, "{h}");
            assert!(h.contains("Connection: close\r\n"), "{h}");
            assert_eq!(b, b"bad request");
            assert!(c.closed().await);

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn php_body_timeout_closes_with_408() {
        block_on(async {
            let dir = temp_dir("php-timeout");
            std::fs::write(dir.join("x.php"), b"<?php").unwrap();
            let mut cfg = php_config(&dir, test_config());
            cfg.body_timeout = Duration::from_millis(100);
            let addr = spawn_server(cfg).await;

            let mut c = TestClient::connect(addr).await;
            // Two of the five declared bytes, then silence.
            c.send(b"POST /x.php HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nab")
                .await;
            let (h, b) = c.response().await;
            assert_eq!(status_of(&h), 408, "{h}");
            assert!(h.contains("Connection: close\r\n"), "{h}");
            assert_eq!(b, b"request timeout");
            assert!(c.closed().await);

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn php_oversized_declared_body_is_413_before_read() {
        block_on(async {
            let dir = temp_dir("php-413");
            std::fs::write(dir.join("x.php"), b"<?php").unwrap();
            let mut cfg = php_config(&dir, test_config());
            cfg.php_embed_max_body = 4;
            let addr = spawn_server(cfg).await;

            let mut c = TestClient::connect(addr).await;
            // The head gate rejects the declared length without waiting for
            // the (never sent) body.
            c.send(b"POST /x.php HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\n")
                .await;
            let (h, b) = c.response().await;
            assert_eq!(status_of(&h), 413, "{h}");
            assert!(h.contains("Connection: close\r\n"), "{h}");
            assert_eq!(b, b"payload too large");
            assert!(c.closed().await);

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn php_invalid_content_length_is_400() {
        block_on(async {
            let dir = temp_dir("php-bad-cl");
            std::fs::write(dir.join("x.php"), b"<?php").unwrap();
            let addr = spawn_server(php_config(&dir, test_config())).await;

            let mut c = TestClient::connect(addr).await;
            c.send(b"POST /x.php HTTP/1.1\r\nHost: localhost\r\nContent-Length: nope\r\n\r\n")
                .await;
            let (h, _) = c.response().await;
            assert_eq!(status_of(&h), 400, "{h}");
            assert!(h.contains("Connection: close\r\n"), "{h}");
            assert!(c.closed().await);

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// Queue deadline expiry is a bounded 503, not a hang or a 502: the
    /// response carries `Retry-After: 1` and closes the connection.
    #[test]
    fn php_admit_timeout_maps_to_503_with_retry_after() {
        block_on(async {
            let dir = temp_dir("php-admit-503");
            std::fs::write(dir.join("x.php"), b"<?php echo 'ok';").unwrap();
            let cfg = ServerConfig {
                php_admit_timeout: Duration::from_millis(80),
                ..php_config(&dir, test_config())
            };
            let (addr, server) = spawn_shared_server(cfg).await;

            // Occupy the only execution slot: the GET below cannot dispatch and
            // must hit its queue deadline.
            let _held = server
                .php_admission
                .acquire_execution()
                .await
                .expect("free slot");

            let mut c = TestClient::connect(addr).await;
            let start = std::time::Instant::now();
            c.send(b"GET /x.php HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await;
            let (h, b) = c.response().await;
            let waited = start.elapsed();

            assert_eq!(status_of(&h), 503, "{h}");
            let lower = h.to_ascii_lowercase();
            assert!(
                lower.contains("retry-after: 1\r\n"),
                "admission rejection must tell the client to retry: {h}"
            );
            assert!(lower.contains("connection: close\r\n"), "{h}");
            assert_eq!(b, b"service unavailable");
            assert!(
                waited >= Duration::from_millis(60),
                "503 arrived before the queue deadline: {waited:?}"
            );
            assert!(
                waited < Duration::from_secs(3),
                "queue deadline was not bounded: {waited:?}"
            );
            assert!(c.closed().await);

            drop(_held);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A body slot is reserved before the body is read: while one slow upload
    /// holds the only slot, a second POST is rejected at the queue deadline
    /// without its body ever being buffered (capacity 1 => bounded memory),
    /// and the first upload still completes after the rejection.
    #[test]
    fn php_body_slot_bounds_concurrent_uploads() {
        block_on(async {
            let dir = temp_dir("php-body-slot");
            std::fs::write(dir.join("x.php"), b"<?php echo 'ok';").unwrap();
            let cfg = ServerConfig {
                php_admit_timeout: Duration::from_millis(80),
                body_timeout: Duration::from_secs(2),
                ..php_config(&dir, test_config())
            };
            let (addr, server) = spawn_shared_server(cfg).await;

            // First upload: declared 10 bytes, only 3 sent.
            let mut first = TestClient::connect(addr).await;
            first
                .send(
                    b"POST /x.php HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\nabc",
                )
                .await;
            assert!(
                wait_until(|| {
                    server.php_admission.idle_body_slots() == 0
                        && server.php_admission.idle_execution_slots() == 1
                })
                .await,
                "first upload must hold the only body slot before any body is complete"
            );

            // Second upload: the head declares a body but no body byte is sent.
            // It must be rejected by the body-slot deadline, proving the gate
            // runs before the body read (otherwise this would wait body_timeout
            // and answer 408).
            let mut second = TestClient::connect(addr).await;
            let start = std::time::Instant::now();
            second
                .send(
                    b"POST /x.php HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\n",
                )
                .await;
            let (h2, _) = second.response().await;
            let waited = start.elapsed();
            assert_eq!(status_of(&h2), 503, "{h2}");
            assert!(
                h2.to_ascii_lowercase().contains("retry-after: 1\r\n"),
                "{h2}"
            );
            assert!(
                waited < Duration::from_secs(1),
                "second upload must be rejected by admission, not by body_timeout: {waited:?}"
            );
            assert!(second.closed().await);

            // The first request was never dispatched while its body was
            // incomplete; finishing the body lets it proceed.
            first.send(b"defghij").await;
            let (h1, _) = first.response().await;
            let expected = if cfg!(feature = "php-embed") { 200 } else { 503 };
            assert_eq!(status_of(&h1), expected, "{h1}");
            assert!(
                wait_until(|| server.php_admission.idle_body_slots() == 1).await,
                "completing the upload must release the body slot"
            );

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A worker pool larger than the pool's own max-64 limit is a startup
    /// error (`InvalidInput`) before the accept loop, not a running server with
    /// unbounded/aliased capacity.
    #[test]
    #[cfg(feature = "worker-pool")]
    fn oversized_worker_pool_fails_async_startup() {
        block_on(async {
            let cfg = ServerConfig {
                php_worker_pool: true,
                php_worker_pool_size: crate::worker_pool::IDLE_MASK_BITS + 1,
                ..test_config()
            };
            let err = serve_async(cfg)
                .await
                .expect_err("65 workers must fail startup before accepting");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{err}");
            assert!(err.to_string().contains("64"), "{err}");
        });
    }

    /// Real embedded-PHP round trip: a POST body is buffered and delivered to
    /// PHP, the response is keep-alive, and a second PHP request reuses the
    /// same socket. Gated on `php-embed` because without the runtime every
    /// embed request fails closed with 503 (no successful response to reuse).
    #[test]
    #[cfg(feature = "php-embed")]
    fn php_post_body_then_keep_alive_second_request() {
        block_on(async {
            let dir = temp_dir("php-embed-ka");
            std::fs::write(
                dir.join("echo.php"),
                b"<?php\nheader('Content-Type: text/plain');\n\
                  echo $_SERVER['REQUEST_METHOD'], '|', file_get_contents('php://input'), '|', $_SERVER['REQUEST_URI'], '|', $_SERVER['REMOTE_ADDR'];\n",
            )
            .unwrap();

            let mut cfg = php_config(&dir, test_config());
            cfg.body_timeout = Duration::from_secs(5);
            let addr = spawn_server(cfg).await;

            let mut c = TestClient::connect(addr).await;
            // POST and the follow-up GET arrive in one write: the async body
            // prefetch must stop exactly at the declared length, and the
            // pipelined GET bytes must survive for the next iteration.
            c.send(
                b"POST /echo.php HTTP/1.1\r\nHost: localhost\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nhello\
                  GET /echo.php?x=1 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await;
            let (h1, b1) = c.response().await;
            assert_eq!(status_of(&h1), 200, "{h1}");
            assert_eq!(
                b1,
                b"POST|hello|/echo.php|127.0.0.1",
                "PHP must receive the buffered body exactly once and the real peer address"
            );
            assert!(
                h1.contains("Connection: keep-alive\r\n"),
                "successful PHP response on HTTP/1.1 must be reusable: {h1}"
            );

            // Same socket, no reconnect: proves the async loop drained exactly
            // the POST head+body and kept the connection (the GET was already
            // buffered behind the body).
            let (h2, b2) = c.response().await;
            assert_eq!(status_of(&h2), 200, "{h2}");
            assert_eq!(b2, b"GET||/echo.php?x=1|127.0.0.1");
            assert!(h2.contains("Connection: close\r\n"), "{h2}");
            assert!(c.closed().await);

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// Locate the built `rphp-worker` binary (same workspace target dir and
    /// candidate order as the `worker_pool` tests: debug first, release
    /// fallback). Gated with its test so default builds carry no dead helper.
    #[cfg(all(feature = "worker-pool", not(feature = "php-embed")))]
    fn worker_bin() -> Option<std::path::PathBuf> {
        let mut candidates = Vec::new();
        if let Ok(dir) = std::env::var("CARGO_TARGET_DIR") {
            let dir = std::path::PathBuf::from(dir);
            candidates.push(dir.join("debug").join("rphp-worker"));
            candidates.push(dir.join("release").join("rphp-worker"));
        }
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        candidates.push(manifest.join("../target/debug/rphp-worker"));
        candidates.push(manifest.join("../target/release/rphp-worker"));
        candidates.into_iter().find(|p| p.is_file())
    }

    /// Real worker-pool backend on the async listener: a POST body followed by
    /// a second PHP GET reuses the same HTTP socket, with exact bodies,
    /// truthful `Connection` framing, and the real peer IP as REMOTE_ADDR.
    ///
    /// The built worker is injected into the shared `worker_pool` slot instead
    /// of setting `RPHP_WORKER_BIN`: that variable is process-global, mutating
    /// it would race other tests (and `set_var` is unsafe in edition 2024).
    /// Everything after pool construction — gate, body buffering, dispatch,
    /// keep-alive drain — is the production path. Skips only when the binary
    /// was never built (same policy as the worker_pool tests).
    #[test]
    #[cfg(all(feature = "worker-pool", not(feature = "php-embed")))]
    fn worker_pool_post_body_then_keep_alive_get_on_same_socket() {
        block_on(async {
            let Some(bin) = worker_bin() else {
                eprintln!("skipping: rphp-worker binary not built");
                return;
            };
            let dir = temp_dir("worker-pool-ka");
            std::fs::write(
                dir.join("echo.php"),
                b"<?php\nheader('Content-Type: text/plain');\n\
                  echo $_SERVER['REQUEST_METHOD'], '|', file_get_contents('php://input'), '|', $_SERVER['REQUEST_URI'], '|', $_SERVER['REMOTE_ADDR'];\n",
            )
            .unwrap();

            let cfg = ServerConfig {
                php_worker_pool: true,
                php_worker_pool_size: 1,
                php_worker_pool_max_requests: 0,
                php_worker_pool_timeout: 30,
                php_docroot: Some(dir.clone()),
                body_timeout: Duration::from_secs(10),
                ..test_config()
            };
            let server = Arc::new(Server::new_async(cfg.clone()));
            let pool = crate::worker_pool::WorkerPool::new(
                crate::worker_pool::WorkerPoolConfig {
                    size: 1,
                    worker_bin: bin.to_string_lossy().to_string(),
                    docroot: dir.to_string_lossy().to_string(),
                    max_requests: 0,
                    request_timeout: 30,
                    ini_overrides: String::new(),
                    open_basedir: None,
                    primer: false,
                },
            )
            .expect("worker pool starts");
            {
                let mut slot = server
                    .worker_pool
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                *slot = Some(Arc::new(pool));
            }

            // One real listener accept, then the production per-connection
            // handler with the injected shared Server (this keeps the test
            // independent of the module-level accept loop).
            let listener = bind_async(&cfg).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handler_server = server.clone();
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                handle_connection_with(handler_server, stream).await;
            });

            let mut c = TestClient::connect(addr).await;
            c.send(
                b"POST /echo.php HTTP/1.1\r\nHost: localhost\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nhello",
            )
            .await;
            let (h1, b1) = c.response().await;
            assert_eq!(status_of(&h1), 200, "{h1}");
            assert_eq!(
                b1,
                b"POST|hello|/echo.php|127.0.0.1",
                "worker PHP must receive the buffered body and the real peer IP"
            );
            assert!(
                h1.contains("Connection: keep-alive\r\n"),
                "successful PHP response on HTTP/1.1 must be reusable: {h1}"
            );

            c.send(b"GET /echo.php?x=1 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await;
            let (h2, b2) = c.response().await;
            assert_eq!(status_of(&h2), 200, "{h2}");
            assert_eq!(b2, b"GET||/echo.php?x=1|127.0.0.1");
            assert!(
                h2.contains("Connection: close\r\n"),
                "explicit close must be advertised: {h2}"
            );
            assert!(c.closed().await);

            drop(server);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// Concurrent slow PHP requests against a pool of size 1 must queue, not
    /// fail: admission caps live blocking dispatches at the pool capacity, the
    /// worker pool serves them one at a time, and every request still answers
    /// 200 (no 502/503). The serialized wall time proves the queue is real.
    #[test]
    #[cfg(all(feature = "worker-pool", not(feature = "php-embed")))]
    fn worker_pool_concurrent_slow_requests_queue_without_502() {
        block_on(async {
            let Some(bin) = worker_bin() else {
                eprintln!("skipping: rphp-worker binary not built");
                return;
            };
            let dir = temp_dir("worker-pool-queue");
            std::fs::write(
                dir.join("slow.php"),
                b"<?php\nusleep(200000);\nheader('Content-Type: text/plain');\necho 'ok';\n",
            )
            .unwrap();

            let cfg = ServerConfig {
                php_worker_pool: true,
                php_worker_pool_size: 1,
                php_worker_pool_max_requests: 0,
                php_worker_pool_timeout: 30,
                php_admit_timeout: Duration::from_secs(10),
                php_docroot: Some(dir.clone()),
                body_timeout: Duration::from_secs(10),
                ..test_config()
            };
            let server = Arc::new(Server::new_async(cfg.clone()));
            let pool = crate::worker_pool::WorkerPool::new(
                crate::worker_pool::WorkerPoolConfig {
                    size: 1,
                    worker_bin: bin.to_string_lossy().to_string(),
                    docroot: dir.to_string_lossy().to_string(),
                    max_requests: 0,
                    request_timeout: 30,
                    ini_overrides: String::new(),
                    open_basedir: None,
                    primer: false,
                },
            )
            .expect("worker pool starts");
            {
                let mut slot = server
                    .worker_pool
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                *slot = Some(Arc::new(pool));
            }
            let addr = spawn_server_with(server.clone(), &cfg).await;

            async fn slow_get(addr: std::net::SocketAddr) -> (String, Vec<u8>) {
                let mut c = TestClient::connect(addr).await;
                c.send(b"GET /slow.php HTTP/1.1\r\nHost: localhost\r\n\r\n")
                    .await;
                c.response().await
            }

            let start = std::time::Instant::now();
            let mut handles = Vec::new();
            for _ in 0..4 {
                handles.push(tokio::spawn(async move { slow_get(addr).await }));
            }
            let mut responses = Vec::new();
            for handle in handles {
                responses.push(handle.await.expect("slow request task"));
            }
            let elapsed = start.elapsed();

            for (i, (head, body)) in responses.iter().enumerate() {
                assert_eq!(
                    status_of(head),
                    200,
                    "request {i} must queue, not fail: {head}"
                );
                assert_eq!(body, b"ok", "request {i} body");
            }
            assert!(
                elapsed >= Duration::from_millis(700),
                "four 200ms jobs on one worker completed too fast to have queued: {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_secs(15),
                "queued requests took unreasonably long: {elapsed:?}"
            );

            drop(server);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    // --- Pass 1: read-path / per-connection footprint regressions.

    /// An upgraded connection is tunnelled to the configured backend and
    /// reverts to the 501 refusal when no backend is configured.
    #[test]
    fn websocket_upgrade_tunnels_bytes_to_backend() {
        block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let backend = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut chunk = [0u8; 128];
                loop {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if sock.write_all(&chunk[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });

            let mut cfg = test_config();
            cfg.ws_backend = Some(backend.to_string());
            let front = spawn_server(cfg).await;

            let mut c = TcpStream::connect(front).await.unwrap();
            c.write_all(
                b"GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                  Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            )
            .await
            .unwrap();
            let mut buf = [0u8; 512];
            let n = c.read(&mut buf).await.unwrap();
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(head.starts_with("HTTP/1.1 101"), "{head}");
            assert!(head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="), "{head}");

            // Bytes now flow to the backend and back unchanged.
            c.write_all(b"hello-ws").await.unwrap();
            let n = c.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"hello-ws");
        });
    }

    /// No configured backend still refuses the upgrade instead of tunnelling.
    #[test]
    fn websocket_without_backend_is_501() {
        block_on(async {
            let front = spawn_server(test_config()).await;
            let mut c = TcpStream::connect(front).await.unwrap();
            c.write_all(
                b"GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                  Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            )
            .await
            .unwrap();
            let mut buf = [0u8; 512];
            let n = c.read(&mut buf).await.unwrap();
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(head.starts_with("HTTP/1.1 501"), "{head}");
        });
    }

    /// Chunked uploads are decoded before the gate and reach PHP intact.
    #[test]
    #[cfg(feature = "php-embed")]
    fn php_chunked_body_reaches_php() {
        block_on(async {
            let dir = temp_dir("php-chunked-ok");
            std::fs::write(
                dir.join("echo.php"),
                b"<?php header('Content-Type: text/plain'); echo file_get_contents('php://input');",
            )
            .unwrap();
            let mut cfg = php_config(&dir, test_config());
            cfg.body_timeout = Duration::from_secs(5);
            let addr = spawn_server(cfg).await;

            let mut c = TestClient::connect(addr).await;
            // Two chunks + terminator, then a pipelined GET on the same write.
            c.send(
                b"POST /echo.php HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n\
                  5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n\
                  GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await;
            let (h1, b1) = c.response().await;
            assert_eq!(status_of(&h1), 200, "{h1}");
            assert_eq!(b1, b"hello world");

            let (h2, b2) = c.response().await;
            assert_eq!(status_of(&h2), 200, "pipelined request must still be served: {h2}");
            assert_eq!(b2, b"alive");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A chunked body over the cap is refused before it is buffered past the
    /// limit, and the connection closes.
    #[test]
    fn php_chunked_body_over_cap_is_413() {
        block_on(async {
            let dir = temp_dir("php-chunked-cap");
            std::fs::write(dir.join("x.php"), b"<?php echo 'ok';").unwrap();
            let mut cfg = php_config(&dir, test_config());
            cfg.php_embed_max_body = 8;
            let addr = spawn_server(cfg).await;

            let mut c = TestClient::connect(addr).await;
            c.send(
                b"POST /x.php HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n\
                  10\r\n0123456789abcdef\r\n0\r\n\r\n",
            )
            .await;
            let (h, _) = c.response().await;
            assert_eq!(status_of(&h), 413, "{h}");
            assert!(c.closed().await);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A malformed chunk size is a 400, never a hang or a misparse.
    #[test]
    fn php_malformed_chunk_is_400() {
        block_on(async {
            let dir = temp_dir("php-chunked-bad");
            std::fs::write(dir.join("x.php"), b"<?php echo 'ok';").unwrap();
            let addr = spawn_server(php_config(&dir, test_config())).await;

            let mut c = TestClient::connect(addr).await;
            c.send(
                b"POST /x.php HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n\
                  zz\r\noops\r\n",
            )
            .await;
            let (h, _) = c.response().await;
            assert_eq!(status_of(&h), 400, "{h}");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// Image holds an admission slot for a cached request: a hit must still be
    /// served, while a genuine miss is queued (503 under a held slot).
    #[test]
    fn php_cache_hit_bypasses_admission_but_malformed_and_miss_do_not() {
        block_on(async {
            let dir = temp_dir("cache-admission");
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ServerConfig {
                cache_enabled: true,
                ..php_config(&dir, test_config())
            };
            let (addr, server) = spawn_shared_server(cfg).await;
            server.cache.put(
                "GET:localhost:/c.php".to_string(),
                &[],
                200,
                vec![("Content-Type".into(), "text/plain".into())],
                b"cached-body".to_vec(),
            );

            // Occupy every execution slot (embed capacity is 1).
            let held = server.php_admission.acquire_execution().await.unwrap();

            let mut c = TestClient::connect(addr).await;
            c.send(b"GET /c.php HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
            let (h, b) = c.response().await;
            assert_eq!(status_of(&h), 200, "cached hit must not need admission: {h}");
            assert_eq!(b, b"cached-body");
            assert!(h.contains("X-Cache: HIT"), "{h}");

            // A miss still needs the backend, whose slot is held.
            let mut miss = TestClient::connect(addr).await;
            miss.send(b"GET /other.php HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
            let (h, _) = miss.response().await;
            assert_eq!(status_of(&h), 503, "a miss must remain admission-bounded: {h}");

            drop(held);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// Cached bytes stay authoritative until purge, even if the script vanished.
    #[test]
    fn php_cache_hit_survives_script_changes_until_purge() {
        block_on(async {
            let dir = temp_dir("cache-purge");
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ServerConfig {
                cache_enabled: true,
                ..php_config(&dir, test_config())
            };
            let (addr, server) = spawn_shared_server(cfg).await;
            server.cache.put(
                "GET:localhost:/gone.php".to_string(),
                &[],
                200,
                Vec::new(),
                b"still-here".to_vec(),
            );

            let mut c = TestClient::connect(addr).await;
            c.send(b"GET /gone.php HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
            let (h, b) = c.response().await;
            assert_eq!(status_of(&h), 200, "deleted script must still serve cached bytes: {h}");
            assert_eq!(b, b"still-here");

            server.cache.purge();

            let mut after = TestClient::connect(addr).await;
            after.send(b"GET /gone.php HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
            let (h, b) = after.response().await;
            assert_ne!(status_of(&h), 200, "after purge the miss path must run: {h}");
            assert_ne!(b, b"still-here");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// An entry past its TTL and stale window is not served.
    #[test]
    fn php_cache_expired_beyond_stale_falls_through() {
        block_on(async {
            let dir = temp_dir("cache-expiry");
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ServerConfig {
                cache_enabled: true,
                cache_ttl: 0,
                cache_stale_window: 0,
                ..php_config(&dir, test_config())
            };
            let (addr, server) = spawn_shared_server(cfg).await;
            server.cache.put(
                "GET:localhost:/x.php".to_string(),
                &[],
                200,
                Vec::new(),
                b"expired-body".to_vec(),
            );
            let held = server.php_admission.acquire_execution().await.unwrap();

            let mut c = TestClient::connect(addr).await;
            c.send(b"GET /x.php HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
            let (h, b) = c.response().await;
            assert_eq!(status_of(&h), 503, "expired entry must fall through: {h}");
            assert_ne!(b, b"expired-body");
            drop(held);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A pure probe never waits on an in-flight fill.
    #[test]
    fn cache_probe_miss_never_joins_an_in_flight_fill() {
        block_on(async {
            let dir = temp_dir("cache-probe");
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ServerConfig {
                cache_enabled: true,
                ..php_config(&dir, test_config())
            };
            let server = Server::new_async(cfg);
            let head = b"GET /c.php HTTP/1.1\r\nHost: localhost\r\n\r\n";
            let headers: Vec<(String, String)> = Vec::new();
            // Miss: no entry, and the probe must not elect a leader.
            assert!(server.php_cache_probe(head, &headers, "localhost", "/c.php").is_none());
            // The real lookup still elects the fill leader afterwards.
            let (_, hit, guard) = server.php_cache_lookup(head, &headers, "localhost", "/c.php");
            assert!(hit.is_none());
            assert!(guard.is_some(), "full lookup must own the fill slot");
            drop(guard);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A cached hit must never enter the blocking pool: the runtime is built
    /// with a single blocking thread and that thread is occupied for the whole
    /// request, so a hit that needed one could not answer in time.
    #[test]
    fn php_cache_hit_does_not_hop_through_the_blocking_pool() {
        block_on_with_one_blocking_thread(async {
            let dir = temp_dir("cache-no-hop");
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ServerConfig {
                cache_enabled: true,
                ..php_config(&dir, test_config())
            };
            let (addr, server) = spawn_shared_server(cfg).await;
            server.cache.put(
                "GET:localhost:/c.php".to_string(),
                &[],
                200,
                Vec::new(),
                b"no-hop".to_vec(),
            );

            // Occupy the only blocking thread until the guard is dropped.
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            let _guard = ReleaseBlockingThread(Some(tx));
            tokio::task::spawn_blocking(move || {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            });
            tokio::time::sleep(Duration::from_millis(50)).await;

            let started = std::time::Instant::now();
            let mut c = TestClient::connect(addr).await;
            c.send(b"GET /c.php HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
            let (h, b) = c.response().await;
            assert_eq!(status_of(&h), 200, "{h}");
            assert_eq!(b, b"no-hop");
            assert!(
                started.elapsed() < Duration::from_millis(1000),
                "hit must not wait for a blocking thread: {:?}",
                started.elapsed()
            );
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// `Connection: close` on a hit closes the socket and never serves a
    /// pipelined tail.
    #[test]
    fn php_cache_hit_explicit_close_closes_without_pipelined_tail() {
        block_on(async {
            let dir = temp_dir("cache-close");
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ServerConfig {
                cache_enabled: true,
                idle_timeout: Duration::from_secs(30),
                ..php_config(&dir, test_config())
            };
            let (addr, server) = spawn_shared_server(cfg).await;
            server.cache.put(
                "GET:localhost:/c.php".to_string(),
                &[],
                200,
                Vec::new(),
                b"first".to_vec(),
            );

            let mut c = TestClient::connect(addr).await;
            c.send(
                b"GET /c.php HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n\
                  GET /c.php HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await;
            let (h, b) = c.response().await;
            assert_eq!(status_of(&h), 200, "{h}");
            assert_eq!(b, b"first");
            assert!(
                c.closed_within(Duration::from_secs(1)).await,
                "server advertised close but kept the socket open"
            );
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// HTTP/1.0 without keep-alive closes too.
    #[test]
    fn php_cache_hit_http10_closes_without_pipelined_tail() {
        block_on(async {
            let dir = temp_dir("cache-http10");
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ServerConfig {
                cache_enabled: true,
                idle_timeout: Duration::from_secs(30),
                ..php_config(&dir, test_config())
            };
            let (addr, server) = spawn_shared_server(cfg).await;
            server.cache.put(
                "GET:localhost:/c.php".to_string(),
                &[],
                200,
                Vec::new(),
                b"ten".to_vec(),
            );

            let mut c = TestClient::connect(addr).await;
            c.send(b"GET /c.php HTTP/1.0\r\nHost: localhost\r\n\r\n").await;
            let (h, b) = c.response().await;
            assert_eq!(status_of(&h), 200, "{h}");
            assert_eq!(b, b"ten");
            assert!(
                c.closed_within(Duration::from_secs(1)).await,
                "HTTP/1.0 without keep-alive must close"
            );
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// POST and HEAD never read from the cache.
    #[test]
    fn php_cache_hit_is_limited_to_plain_get() {
        block_on(async {
            let dir = temp_dir("cache-method");
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ServerConfig {
                cache_enabled: true,
                ..php_config(&dir, test_config())
            };
            let (addr, server) = spawn_shared_server(cfg).await;
            server.cache.put(
                "GET:localhost:/c.php".to_string(),
                &[],
                200,
                Vec::new(),
                b"cached".to_vec(),
            );

            let mut c = TestClient::connect(addr).await;
            c.send(b"HEAD /c.php HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
            let (h, _) = c.response().await;
            assert!(
                !h.contains("X-Cache: HIT"),
                "HEAD must not be served from the GET cache: {h}"
            );

            let mut post = TestClient::connect(addr).await;
            post.send(b"POST /c.php HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n")
                .await;
            let (h, b) = post.response().await;
            assert!(!h.contains("X-Cache: HIT"), "POST must bypass the cache: {h}");
            assert_ne!(b, b"cached");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// The key uses the raw Host and the exact target, query included.
    #[test]
    fn php_cache_hit_keys_on_raw_host_and_exact_query() {
        block_on(async {
            let dir = temp_dir("cache-keys");
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ServerConfig {
                cache_enabled: true,
                ..php_config(&dir, test_config())
            };
            let (addr, server) = spawn_shared_server(cfg).await;
            server.cache.put(
                "GET:localhost:/c.php?a=1".to_string(),
                &[],
                200,
                Vec::new(),
                b"one".to_vec(),
            );

            let mut ok = TestClient::connect(addr).await;
            ok.send(b"GET /c.php?a=1 HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
            let (h, b) = ok.response().await;
            assert_eq!(b, b"one", "{h}");

            for (label, req) in [
                ("different query", &b"GET /c.php?a=2 HTTP/1.1\r\nHost: localhost\r\n\r\n"[..]),
                ("different host", &b"GET /c.php?a=1 HTTP/1.1\r\nHost: other\r\n\r\n"[..]),
            ] {
                let mut c = TestClient::connect(addr).await;
                c.send(req).await;
                let (h, b) = c.response().await;
                assert!(!h.contains("X-Cache: HIT"), "{label} must miss: {h}");
                assert_ne!(b, b"one", "{label} served another key's body");
            }
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// Private partitions and Vary variants are not shared across requests.
    #[test]
    fn php_cache_hit_respects_private_partition_and_vary() {
        block_on(async {
            let dir = temp_dir("cache-vary");
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ServerConfig {
                cache_enabled: true,
                ..php_config(&dir, test_config())
            };
            let (addr, server) = spawn_shared_server(cfg).await;
            server.cache.put(
                "GET:localhost:/v.php".to_string(),
                &[("accept-encoding".to_string(), "gzip".to_string())],
                200,
                vec![("Vary".to_string(), "Accept-Encoding".to_string())],
                b"gz".to_vec(),
            );

            let mut hit = TestClient::connect(addr).await;
            hit.send(
                b"GET /v.php HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: gzip\r\n\r\n",
            )
            .await;
            let (h, b) = hit.response().await;
            assert_eq!(b, b"gz", "{h}");

            let mut other = TestClient::connect(addr).await;
            other.send(
                b"GET /v.php HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: br\r\n\r\n",
            )
            .await;
            let (h, b) = other.response().await;
            assert_ne!(b, b"gz", "a different variant must not reuse the entry: {h}");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// Conditional requests still answer 304 from a cached hit.
    #[test]
    fn php_cache_hit_keeps_304_and_stale_framing() {
        block_on(async {
            let dir = temp_dir("cache-304");
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ServerConfig {
                cache_enabled: true,
                ..php_config(&dir, test_config())
            };
            let (addr, server) = spawn_shared_server(cfg).await;
            server.cache.put(
                "GET:localhost:/e.php".to_string(),
                &[],
                200,
                vec![("ETag".to_string(), "\"abc\"".to_string())],
                b"etag-body".to_vec(),
            );

            let mut c = TestClient::connect(addr).await;
            c.send(b"GET /e.php HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: \"abc\"\r\n\r\n")
                .await;
            let (h, b) = c.response().await;
            assert_eq!(status_of(&h), 304, "{h}");
            assert!(h.contains("X-Cache: HIT"), "{h}");
            assert!(b.is_empty(), "304 must carry no body");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// Pipelined hits are both served, and HSTS still applies to cached output.
    #[test]
    fn php_cache_hit_pipelining_close_and_hsts() {
        block_on(async {
            let dir = temp_dir("cache-pipeline");
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ServerConfig {
                cache_enabled: true,
                hsts: true,
                tls_terminated: true,
                idle_timeout: Duration::from_secs(30),
                ..php_config(&dir, test_config())
            };
            let (addr, server) = spawn_shared_server(cfg).await;
            server.cache.put(
                "GET:localhost:/p.php".to_string(),
                &[],
                200,
                Vec::new(),
                b"pipe".to_vec(),
            );

            let mut c = TestClient::connect(addr).await;
            c.send(
                b"GET /p.php HTTP/1.1\r\nHost: localhost\r\n\r\n\
                  GET /p.php HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await;
            for i in 0..2 {
                let (h, b) = c.response().await;
                assert_eq!(status_of(&h), 200, "pipelined hit {i}: {h}");
                assert_eq!(b, b"pipe");
                assert!(h.contains("X-Cache: HIT"), "{h}");
                assert!(
                    h.to_ascii_lowercase().contains("strict-transport-security"),
                    "HSTS missing on cached hit: {h}"
                );
            }
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// The async fast path and the sync wrapper must emit identical bytes for
    /// the same cached entry and framing flags.
    #[test]
    fn render_php_cache_hit_matches_serve_wrapper_bytes() {
        block_on(async {
            let dir = temp_dir("cache-parity");
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ServerConfig {
                cache_enabled: true,
                ..php_config(&dir, test_config())
            };
            let server = Server::new_async(cfg);
            let key = "GET:localhost:/c.php".to_string();
            let head = b"GET /c.php HTTP/1.1\r\nHost: localhost\r\n\r\n";
            server.cache.put(
                key.clone(),
                &[],
                200,
                vec![("Content-Type".to_string(), "text/plain".to_string())],
                b"parity-body".to_vec(),
            );

            for (keep_alive, head_only) in [(true, false), (false, false), (true, true)] {
                let hit_a = server.cache.get_with_meta(&key, &[]).unwrap();
                let bytes = server.render_php_cache_hit(
                    head, &key, &[], hit_a, keep_alive, head_only, false,
                );
                let hit_b = server.cache.get_with_meta(&key, &[]).unwrap();
                let mut mem = MemConn::empty(String::new());
                server.serve_php_cache_hit(
                    &mut mem, head, &key, &[], hit_b, keep_alive, head_only, false,
                );
                assert_eq!(
                    bytes, mem.output,
                    "renderer/wrapper mismatch (keep_alive={keep_alive}, head_only={head_only})"
                );
            }
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// The connection future must stay small: it is one allocation per live
    /// connection, so the read scratch buffers live in sync helpers instead.
    /// `.php` without a backend this front can drive fails closed with 503,
    /// instead of the old accidental 404 from the static/gate fallthrough.
    #[test]
    fn php_target_without_backend_is_503() {
        block_on(async {
            let addr = spawn_server(test_config()).await;
            let mut c = TestClient::connect(addr).await;
            c.send(b"GET /index.php HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
            let (h, _) = c.response().await;
            assert_eq!(status_of(&h), 503, "{h}");
        });
    }

    #[test]
    fn connection_future_stays_small() {
        block_on(async {
            let listener = bind_async(&test_config()).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let client = TcpStream::connect(addr).await.unwrap();
            let (server_stream, _) = listener.accept().await.unwrap();
            let server = Arc::new(Server::new_async(test_config()));
            let fut = handle_connection_with(server, server_stream);
            let size = std::mem::size_of_val(&fut);
            eprintln!("handle_connection_with future size: {size} bytes");
            assert!(
                size <= 4096,
                "connection future grew to {size} bytes (budget 4096)"
            );
            drop(fut);
            drop(client);
        });
    }

    /// A head split across two reads must still be assembled byte-for-byte.
    #[test]
    fn split_head_is_assembled_across_reads() {
        block_on(async {
            let dir = temp_dir("split-head");
            std::fs::write(dir.join("a.txt"), b"split").unwrap();
            let cfg = ServerConfig {
                php_docroot: Some(dir.clone()),
                ..test_config()
            };
            let addr = spawn_server(cfg).await;

            let mut c = TestClient::connect(addr).await;
            c.send(b"GET /a.txt HTTP/1.1\r\nHost: local").await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            c.send(b"host\r\n\r\n").await;

            let (h, b) = c.response().await;
            assert_eq!(status_of(&h), 200, "{h}");
            assert_eq!(b, b"split");

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// The aggregate hold cap still wins over an unbounded head: 431 + close.
    #[test]
    fn oversized_head_is_431_and_closes() {
        block_on(async {
            let cfg = ServerConfig {
                max_aggregate_header_bytes: 512,
                ..test_config()
            };
            let addr = spawn_server(cfg).await;

            let mut c = TestClient::connect(addr).await;
            let mut req = b"GET / HTTP/1.1\r\nHost: localhost\r\nX-Big: ".to_vec();
            req.extend(std::iter::repeat_n(b'a', 1024));
            // No terminator, so the cap is the only thing that can end it.
            c.send(&req).await;

            let (h, _) = c.response().await;
            assert_eq!(status_of(&h), 431, "{h}");
            assert!(h.contains("Connection: close\r\n"), "{h}");
        });
    }

    /// Fresh (request-less) sockets are bounded by `header_timeout`; an
    /// established keep-alive socket waiting for its next request is bounded by
    /// `idle_timeout`. The two must stay distinct (readable-wait path).
    #[test]
    fn fresh_header_timeout_differs_from_post_response_idle_timeout() {
        block_on(async {
            let cfg = ServerConfig {
                header_timeout: Duration::from_millis(150),
                idle_timeout: Duration::from_millis(700),
                ..test_config()
            };
            let addr = spawn_server(cfg).await;
            let mut one = [0u8; 1];

            // 1) Fresh connection, no bytes at all: header_timeout.
            let mut fresh = TcpStream::connect(addr).await.unwrap();
            let start = std::time::Instant::now();
            let res = tokio::time::timeout(Duration::from_secs(3), fresh.read(&mut one)).await;
            let fresh_elapsed = start.elapsed();
            assert!(
                matches!(res, Ok(Ok(0)) | Ok(Err(_))),
                "fresh idle connection must close, got {res:?}"
            );
            assert!(
                fresh_elapsed >= Duration::from_millis(100),
                "fresh connection closed too early: {fresh_elapsed:?}"
            );
            assert!(
                fresh_elapsed < Duration::from_millis(600),
                "fresh connection must use header_timeout, closed at {fresh_elapsed:?}"
            );

            // 2) Served connection, then idle: idle_timeout.
            let mut c = TestClient::connect(addr).await;
            c.send(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await;
            let (h, _) = c.response().await;
            assert_eq!(status_of(&h), 200, "{h}");
            let start = std::time::Instant::now();
            let res = tokio::time::timeout(Duration::from_secs(3), c.stream.read(&mut one)).await;
            let idle_elapsed = start.elapsed();
            assert!(
                matches!(res, Ok(Ok(0)) | Ok(Err(_))),
                "idle keep-alive connection must close, got {res:?}"
            );
            assert!(
                idle_elapsed >= Duration::from_millis(600),
                "post-response idle must use idle_timeout, closed at {idle_elapsed:?}"
            );
        });
    }

    /// `read_body_async` stops needing bytes at exactly `need` but keeps the
    /// over-read pipelined tail (4096-byte read chunk), across split writes.
    #[test]
    fn read_body_async_stops_at_declared_length_and_keeps_tail() {
        block_on(async {
            let listener = bind_async(&test_config()).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(addr).await.unwrap();
            let (server_stream, _) = listener.accept().await.unwrap();

            client.write_all(b"abc").await.unwrap();
            let reader = tokio::spawn(async move {
                let mut stream = server_stream;
                let mut buf: Vec<u8> = Vec::new();
                let res = read_body_async(
                    &mut stream,
                    &mut buf,
                    5,
                    Duration::from_secs(1),
                )
                .await;
                (buf, res.is_ok())
            });
            // Give the reader a chance to consume the first fragment only.
            tokio::time::sleep(Duration::from_millis(20)).await;
            client.write_all(b"deTAIL").await.unwrap();

            let (buf, ok) = reader.await.unwrap();
            assert!(ok, "body read must succeed");
            assert_eq!(
                buf, b"abcdeTAIL",
                "split body assembled exactly, pipelined tail kept"
            );
        });
    }

    /// A slow-drip body cannot keep refreshing `body_timeout`: the timeout is
    /// one absolute deadline for the whole read, not per arriving chunk.
    #[test]
    fn read_body_async_slow_drip_hits_one_total_deadline() {
        block_on(async {
            let listener = bind_async(&test_config()).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(addr).await.unwrap();
            let (server_stream, _) = listener.accept().await.unwrap();

            let reader = tokio::spawn(async move {
                let mut stream = server_stream;
                let mut buf: Vec<u8> = Vec::new();
                let start = std::time::Instant::now();
                let res = read_body_async(
                    &mut stream,
                    &mut buf,
                    10,
                    Duration::from_millis(200),
                )
                .await;
                (start.elapsed(), res, buf)
            });
            // Let the reader establish its absolute deadline.
            tokio::time::sleep(Duration::from_millis(10)).await;

            // One byte every 80ms: each wait is shorter than the timeout, so a
            // per-read deadline would never fire while the drip continues.
            for _ in 0..4 {
                if client.write_all(b"a").await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
            }

            let (elapsed, res, buf) = reader.await.unwrap();
            assert!(
                matches!(res, Err(BodyRead::Timeout)),
                "slow drip must time out, got {res:?}"
            );
            assert!(
                buf.len() <= 3 && buf.iter().all(|b| *b == b'a'),
                "only complete pre-deadline bytes may be buffered, got {:?}",
                buf
            );
            assert!(
                elapsed >= Duration::from_millis(150),
                "body deadline fired too early: {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_millis(350),
                "per-read timeout refreshed instead of using one total deadline: {elapsed:?}"
            );
        });
    }

    /// Trim after a drain keeps pipelined bytes, gives back large capacity, and
    /// leaves normal-sized buffers untouched (no per-request realloc churn).
    #[test]
    fn trim_buffer_keeps_pipelined_bytes_and_drops_large_capacity() {
        let mut buf = Vec::with_capacity(64 * 1024);
        buf.extend_from_slice(b"GET /next HTTP/1.1\r\n");
        assert!(buf.capacity() >= 64 * 1024);
        trim_buffer(&mut buf);
        assert_eq!(&buf[..], b"GET /next HTTP/1.1\r\n");
        assert!(
            buf.capacity() < BUF_TRIM_THRESHOLD,
            "large spare capacity must be released, capacity={}",
            buf.capacity()
        );

        let mut small = Vec::with_capacity(4096);
        small.extend_from_slice(b"x");
        trim_buffer(&mut small);
        assert_eq!(
            small.capacity(),
            4096,
            "normal-request buffers must not be reallocated by a trim"
        );
    }

    /// Split PHP body (delivered across writes) plus a pipelined GET behind it:
    /// PHP sees exactly the declared body and the next request survives.
    #[test]
    #[cfg(feature = "php-embed")]
    fn php_split_body_plus_pipelined_tail_served() {
        block_on(async {
            let dir = temp_dir("php-split-body");
            std::fs::write(
                dir.join("echo.php"),
                b"<?php\nheader('Content-Type: text/plain');\n\
                  echo file_get_contents('php://input'), '|', $_SERVER['REQUEST_URI'];\n",
            )
            .unwrap();

            let mut cfg = php_config(&dir, test_config());
            cfg.body_timeout = Duration::from_secs(5);
            let addr = spawn_server(cfg).await;

            let mut c = TestClient::connect(addr).await;
            // Head + the first half of a 10-byte body.
            c.send(b"POST /echo.php HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\nhello")
                .await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            // Second half of the body + a pipelined GET in the same write.
            c.send(b"worldGET /echo.php?y=2 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await;

            let (h1, b1) = c.response().await;
            assert_eq!(status_of(&h1), 200, "{h1}");
            assert_eq!(b1, b"helloworld|/echo.php");
            assert!(h1.contains("Connection: keep-alive\r\n"), "{h1}");

            let (h2, b2) = c.response().await;
            assert_eq!(status_of(&h2), 200, "{h2}");
            assert_eq!(b2, b"|/echo.php?y=2");
            assert!(h2.contains("Connection: close\r\n"), "{h2}");
            assert!(c.closed().await);

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn mem_conn_reads_preloaded_bytes_then_eof_and_captures_writes() {        let mut io = MemConn::with_input("127.0.0.1".into(), b"abc".to_vec());
        let mut out = [0u8; 2];
        assert_eq!(io.read(&mut out).unwrap(), 2);
        assert_eq!(&out, b"ab");
        let mut out = [0u8; 8];
        assert_eq!(io.read(&mut out).unwrap(), 1);
        assert_eq!(&out[..1], b"c");
        assert_eq!(io.read(&mut out).unwrap(), 0);
        io.write_all(b"response").unwrap();
        assert_eq!(io.output, b"response");
        assert_eq!(io.peer_ip(), "127.0.0.1");
    }

    #[test]
    fn rewrite_connection_header_flips_only_the_connection_line() {
        let mut resp =
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: keep-alive\r\n\r\nabc".to_vec();
        rewrite_connection_header(&mut resp, false);
        assert_eq!(
            resp,
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc".to_vec()
        );

        rewrite_connection_header(&mut resp, true);
        assert_eq!(
            resp,
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: keep-alive\r\n\r\nabc".to_vec()
        );
    }
}
