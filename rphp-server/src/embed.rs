//! Embedded PHP executor slot (opt-in).
//!
//! The HTTP side (gate, body framing, script resolution) is always compiled and
//! testable. Only the runtime itself needs the `php-embed` feature. Without it,
//! `Slot::execute` fails closed with 503, never LSAPI or 404.
//!
//! One runtime per process: the slot lives in an `Arc` shared by every `Server`
//! clone and is initialized at most once. Initialization failure is sticky (503
//! for every later embed request). A poisoned runtime (3 consecutive fatals, or
//! a failed startup/shutdown) also returns 503 and is not respawned in this
//! process. A single fatal only fails its own request (500); the next clean
//! request recovers the runtime. A script that exceeds `php_embed_timeout`
//! seconds of CPU returns 504 and also leaves the runtime usable.

use std::path::PathBuf;

/// Head-level framing facts gathered by the embedded gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Framing {
    /// Declared Content-Length (0 when absent). Already capped by the gate.
    pub content_length: usize,
    /// `HTTP/1.0` or `HTTP/1.1`.
    pub protocol: String,
}

/// One validated embedded-PHP request, ready for the executor.
#[cfg_attr(not(feature = "php-embed"), allow(dead_code))]
#[derive(Debug, Clone)]
pub(crate) struct EmbedRequest {
    pub method: String,
    /// Raw request target as received (REQUEST_URI).
    pub uri: String,
    /// Normalized URL path of the script (SCRIPT_NAME).
    pub script_name: String,
    pub query_string: String,
    /// Canonical absolute script path (inside `document_root`).
    pub script_path: PathBuf,
    /// Canonical document root.
    pub document_root: PathBuf,
    pub content_type: Option<String>,
    /// Cookie header value(s), joined with "; " when repeated.
    pub cookie_raw: Option<String>,
    /// Raw request headers, in received order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Peer IP (no port). Never taken from X-Forwarded-For.
    pub remote_addr: String,
    pub protocol: String,
    pub https: bool,
}

/// Response from the executor, before HTTP rendering.
#[cfg_attr(not(feature = "php-embed"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EmbedReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[cfg(feature = "php-embed")]
mod imp {
    use super::{EmbedReply, EmbedRequest};
    use crate::ServerConfig;
    use r_php::{shared_worker_with, RequestError, RequestInput, RuntimeConfig};
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    /// Handle to the process-wide embedded runtime. The runtime itself lives in
    /// `r_php` (one owner thread, spawned at most once per process), so every
    /// `Server` clone and every `Server` in this process shares it. There is no
    /// per-server state here, and no lock is held while PHP runs.
    #[derive(Default)]
    pub(crate) struct Slot;

    fn map_error(e: &RequestError) -> u16 {
        match e {
            RequestError::BodyTooLarge(_) => 413,
            RequestError::InvalidInput(_) => 400,
            // Fatal-class error in this request: the runtime enters recovery
            // state (it may still be revived by a later clean request).
            RequestError::Fatal => 500,
            // Script exceeded max_execution_time: per-request failure, 504.
            RequestError::Timeout => 504,
            // Per-request output/header cap: this request failed, the runtime is fine.
            RequestError::LimitExceeded => 500,
            // Poisoned, QueueFull, QueueClosed, StartupFailed, ShutdownFailed.
            _ => 503,
        }
    }

    impl Slot {
        pub(crate) fn execute(&self, cfg: &ServerConfig, req: EmbedRequest) -> Result<EmbedReply, (u16, String)> {
            let mut rc = RuntimeConfig::default();
            rc.max_body_bytes = cfg.php_embed_max_body;
            rc.max_execution_time = cfg.php_embed_timeout;
            // Startup failure is cached by r_php: every later request gets 503 too.
            let worker = shared_worker_with(rc, cfg.php_embed_queue.max(1))
                .map_err(|e| (503, format!("php runtime unavailable: {}", e)))?;
            if worker.is_poisoned() {
                return Err((503, "php runtime poisoned".to_string()));
            }

            let mut input = RequestInput::new(req.script_path, req.document_root);
            input.method = req.method;
            input.uri = req.uri;
            input.script_name = req.script_name;
            input.query_string = req.query_string;
            input.content_type = req.content_type;
            input.cookie_raw = req.cookie_raw;
            input.headers = req.headers;
            input.body = req.body;
            input.remote_addr = req.remote_addr;
            input.protocol = req.protocol;
            input.https = req.https;

            match worker.execute(input) {
                Ok(resp) => {
                    // PHP log output goes to the configured error log only (never to the client).
                    if let Some(path) = cfg.php_err_log.as_ref() {
                        if !resp.log.is_empty() {
                            if let Ok(mut f) = std::fs::OpenOptions::new()
                                .create(true).append(true).mode(0o640)
                                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path) {
                                let _ = f.write_all(&resp.log);
                            }
                        }
                    }
                    Ok(EmbedReply { status: resp.status, headers: resp.headers, body: resp.body })
                }
                Err(e) => Err((map_error(&e), e.to_string())),
            }
        }
    }
}

#[cfg(not(feature = "php-embed"))]
mod imp {
    use super::{EmbedReply, EmbedRequest};
    use crate::ServerConfig;

    /// Stub slot: this build has no embedded runtime. Every embed request is 503.
    #[derive(Default)]
    pub(crate) struct Slot;

    impl Slot {
        pub(crate) fn execute(&self, _cfg: &ServerConfig, _req: EmbedRequest) -> Result<EmbedReply, (u16, String)> {
            Err((503, "embedded php not compiled (build with --features php-embed)".to_string()))
        }
    }
}

pub(crate) use imp::Slot;

#[cfg(all(test, not(feature = "php-embed")))]
mod tests {
    use super::*;
    use crate::ServerConfig;

    #[test]
    fn stub_fails_closed_with_503() {
        let slot = Slot::default();
        let req = EmbedRequest {
            method: "GET".into(),
            uri: "/x.php".into(),
            script_name: "/x.php".into(),
            query_string: String::new(),
            script_path: PathBuf::from("/nonexistent/x.php"),
            document_root: PathBuf::from("/nonexistent"),
            content_type: None,
            cookie_raw: None,
            headers: Vec::new(),
            body: Vec::new(),
            remote_addr: "127.0.0.1".into(),
            protocol: "HTTP/1.1".into(),
            https: false,
        };
        let err = slot.execute(&ServerConfig::default(), req).unwrap_err();
        assert_eq!(err.0, 503);
    }
}
