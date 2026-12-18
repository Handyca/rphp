//! TLS termination for the async HTTP/1.1 front (feature `async-tls`).
//!
//! Terminates TLS with rustls (ring provider) and drives the same connection
//! loop as the plaintext front. The loop is generic over
//! [`async_http::Conn`](crate::async_http::Conn), so TLS connections use a
//! buffered read while plaintext connections keep the buffer-free path — only
//! the TLS instantiation pays the decrypt buffer.
//!
//! When the `http2` feature is also enabled, ALPN offers `h2` and a peer that
//! negotiates it is handed to the HTTP/2 handler sharing this listener's
//! `Server` (and therefore its worker pool, cache and admission).

use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::TlsAcceptor;

use crate::async_http::{self, Chunk, Conn};
use crate::{Server, ServerConfig};

/// ALPN identifier for HTTP/1.1 over TLS.
pub const ALPN_HTTP11: &[u8] = b"http/1.1";
/// ALPN identifier for HTTP/2 over TLS (`h2`).
#[cfg(feature = "http2")]
pub const ALPN_H2: &[u8] = crate::http2::ALPN_H2;
/// ALPN identifier for HTTP/2 over TLS (`h2`).
#[cfg(not(feature = "http2"))]
pub const ALPN_H2: &[u8] = b"h2";

/// Build a rustls acceptor from PEM certificate chain and private key.
///
/// The provider is pinned to ring explicitly, matching the QUIC path, so the
/// config never depends on rustls' process-global provider selection.
pub fn tls_acceptor(cert_pem: &str, key_pem: &str) -> std::io::Result<TlsAcceptor> {
    let fail = |msg: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg);

    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|e| fail(format!("parse cert PEM: {e}")))?;
    if certs.is_empty() {
        return Err(fail("no certificates in cert PEM".to_string()));
    }
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
        .map_err(|e| fail(format!("parse key PEM: {e}")))?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| fail(format!("tls protocol versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| fail(format!("cert/key mismatch: {e}")))?;

    #[cfg(feature = "http2")]
    {
        config.alpn_protocols = vec![ALPN_H2.to_vec(), ALPN_HTTP11.to_vec()];
    }
    #[cfg(not(feature = "http2"))]
    {
        config.alpn_protocols = vec![ALPN_HTTP11.to_vec()];
    }
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Bind and serve TLS until drained. Mirrors [`async_http::serve_async`].
pub async fn serve_async_tls(
    config: ServerConfig,
    cert_pem: &str,
    key_pem: &str,
) -> std::io::Result<()> {
    let acceptor = tls_acceptor(cert_pem, key_pem)?;
    let listener = async_http::bind_async(&config).await?;
    serve_listener_tls(listener, config, acceptor).await
}

/// Serve one pre-bound listener with TLS termination.
///
/// The PHP admission capacity is validated before accepting, exactly as the
/// plaintext front does, so an invalid worker-pool size fails at startup.
pub async fn serve_listener_tls(
    listener: TcpListener,
    config: ServerConfig,
    acceptor: TlsAcceptor,
) -> std::io::Result<()> {
    crate::php_admission::PhpAdmission::for_config(&config)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;

    let max_conns = config.max_conns.max(1);
    let handshake_timeout = config.header_timeout;
    let config = Arc::new(config);
    let server = Arc::new(Server::new_async((*config).clone()));
    let active = Arc::new(AtomicUsize::new(0));

    loop {
        if server.is_draining() {
            return Ok(());
        }
        let (stream, _peer) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => continue,
        };
        let prev = active.fetch_add(1, Ordering::SeqCst);
        if prev >= max_conns {
            active.fetch_sub(1, Ordering::SeqCst);
            drop(stream);
            continue;
        }

        let acceptor = acceptor.clone();
        let server = server.clone();
        let config = Arc::clone(&config);
        let active = Arc::clone(&active);
        tokio::spawn(async move {
            // Bounded handshake: a client that opens a socket and sends nothing
            // must not pin a task (parity with the plaintext header gate).
            match tokio::time::timeout(handshake_timeout, acceptor.accept(stream)).await {
                Ok(Ok(tls)) => {
                    #[cfg(feature = "http2")]
                    if tls.get_ref().1.alpn_protocol() == Some(ALPN_H2) {
                        // Share this listener's Server: a per-connection Server
                        // would build its own worker pool.
                        let peer = tls.get_ref().0.peer_addr().ok().map(|a| a.ip());
                        crate::http2::handle_http2_shared(server.clone(), tls, peer).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        return;
                    }
                    let _ = &config;
                    async_http::handle_connection_with(server, tls).await;
                }
                // Handshake failure/timeout: close silently, like a bad head.
                _ => {}
            }
            active.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// TLS connection over TCP.
impl Conn for tokio_rustls::server::TlsStream<TcpStream> {
    fn peer_ip(&self) -> Option<IpAddr> {
        self.get_ref().0.peer_addr().ok().map(|a| a.ip())
    }

    fn set_nodelay(&self) {
        let _ = self.get_ref().0.set_nodelay(true);
    }

    async fn read_chunk(&mut self, out: &mut Vec<u8>) -> std::io::Result<Chunk> {
        // A TLS stream cannot report socket readiness: it may have decrypted
        // bytes buffered internally. The decrypt buffer therefore lives across
        // the await, which only the TLS instantiation of the generic loop pays.
        let mut tmp = [0u8; 2048];
        match AsyncReadExt::read(self, &mut tmp).await {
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
        // Same bounded write as the plaintext path.
        let fut = async {
            self.write_all(bytes).await?;
            self.flush().await
        };
        match tokio::time::timeout(timeout, fut).await {
            Ok(r) => r,
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "write timeout",
            )),
        }
    }
}
