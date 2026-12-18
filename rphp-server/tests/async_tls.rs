//! End-to-end TLS termination for the async front.
//!
//! Uses the long-lived self-signed test certificate in `tests/data/tls/`, which
//! carries `SAN=DNS:localhost,IP:127.0.0.1` so the client can verify it.

#![cfg(feature = "async-tls")]

use std::sync::Arc;

use rphp_server::async_tls::{serve_listener_tls, tls_acceptor};
use rphp_server::ServerConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::TlsConnector;

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

const CERT: &[u8] = include_bytes!("data/tls/cert.pem");
const CA: &[u8] = include_bytes!("data/tls/ca.pem");
const KEY: &[u8] = include_bytes!("data/tls/key.pem");

fn config() -> ServerConfig {
    ServerConfig {
        bind: "127.0.0.1:0".to_string(),
        max_conns: 32,
        ..ServerConfig::default()
    }
}

/// A plain TLS connection must complete a real handshake, serve a request, and
/// keep the connection reusable.
#[test]
fn tls_serves_healthz_and_keeps_alive() {
    block_on(async {
    let cert_pem = std::str::from_utf8(CERT).unwrap();
    let key_pem = std::str::from_utf8(KEY).unwrap();
    let acceptor = tls_acceptor(cert_pem, key_pem).expect("acceptor");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let cfg = config();
    tokio::spawn(async move {
        let _ = serve_listener_tls(listener, cfg, acceptor).await;
    });

    let mut roots = rustls::RootCertStore::empty();
    let cas: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(CA)
        .collect::<Result<_, _>>()
        .unwrap();
    for ca in cas {
        roots.add(ca).unwrap();
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let client_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_cfg));

    let tcp = TcpStream::connect(addr).await.unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let mut tls = connector.connect(name, tcp).await.expect("handshake");

    tls.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tls.read(&mut buf).await.unwrap();
    let head = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(head.to_lowercase().contains("connection: keep-alive"), "{head}");
    assert!(head.contains("alive"), "{head}");

    // Reuse the same TLS connection: the loop must keep serving.
    tls.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let n = tls.read(&mut buf).await.unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(head.starts_with("HTTP/1.1 200"), "second request: {head}");
    });
}

/// A client that opens a TCP connection and sends no ClientHello must not hold
/// a task forever: the handshake is bounded by `header_timeout`.
#[test]
fn stalled_handshake_is_bounded() {
    block_on(async {
    let acceptor = tls_acceptor(
        std::str::from_utf8(CERT).unwrap(),
        std::str::from_utf8(KEY).unwrap(),
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut cfg = config();
    cfg.header_timeout = std::time::Duration::from_millis(150);

    tokio::spawn(async move {
        let _ = serve_listener_tls(listener, cfg, acceptor).await;
    });

    let mut sock = TcpStream::connect(addr).await.unwrap();
    // Say nothing. The server closes once the handshake deadline passes.
    let mut buf = [0u8; 1];
    let closed = tokio::time::timeout(std::time::Duration::from_secs(3), sock.read(&mut buf))
        .await
        .expect("server must give up on the handshake")
        .unwrap_or(0);
    assert_eq!(closed, 0, "expected EOF after the handshake deadline");
    });
}

/// Bad PEM must be rejected at startup, not at the first connection.
#[test]
fn malformed_pem_is_rejected() {
    assert!(tls_acceptor("not a cert", "not a key").is_err());
    let cert = std::str::from_utf8(CERT).unwrap();
    assert!(tls_acceptor(cert, "not a key").is_err());
}
