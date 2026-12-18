//! Live HTTP/3 end-to-end: the transport is exercised with a real QUIC client,
//! not only compiled.
//!
//! Covers the regression that made every h3 request a 400 — the synthetic head
//! used bare LF while the shared gate requires CRLFCRLF.

#![cfg(feature = "http3")]

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::{Buf, Bytes};
use h3_quinn::Connection as H3Quinn;
use quinn::crypto::rustls::QuicClientConfig;
use quinn::rustls;
use quinn::rustls::pki_types::pem::PemObject;
use quinn::rustls::pki_types::CertificateDer;
use quinn::Endpoint;

const ALPN_H3: &[u8] = b"h3";

/// Returns `(leaf_cert_pem, leaf_key_pem, ca_pem)`.
///
/// rustls refuses a CA certificate used as an end entity, so the server gets a
/// leaf signed by a throwaway CA that the client trusts.
fn test_certs() -> (String, String, String) {
    use openssl::asn1::Asn1Time;
    use openssl::bn::{BigNum, MsbOption};
    use openssl::hash::MessageDigest;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use openssl::x509::extension::{BasicConstraints, ExtendedKeyUsage, SubjectAlternativeName};
    use openssl::x509::{X509NameBuilder, X509};

    fn serial() -> openssl::asn1::Asn1Integer {
        let mut bn = BigNum::new().unwrap();
        bn.rand(128, MsbOption::MAYBE_ZERO, false).unwrap();
        bn.to_asn1_integer().unwrap()
    }

    // CA
    let ca_key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
    let mut ca_name = X509NameBuilder::new().unwrap();
    ca_name.append_entry_by_text("CN", "rphp-h3-test-ca").unwrap();
    let ca_name = ca_name.build();
    let mut ca = X509::builder().unwrap();
    ca.set_version(2).unwrap();
    ca.set_serial_number(&serial()).unwrap();
    ca.set_subject_name(&ca_name).unwrap();
    ca.set_issuer_name(&ca_name).unwrap();
    ca.set_pubkey(&ca_key).unwrap();
    ca.set_not_before(&Asn1Time::days_from_now(0).unwrap()).unwrap();
    ca.set_not_after(&Asn1Time::days_from_now(1).unwrap()).unwrap();
    ca.append_extension(BasicConstraints::new().critical().ca().build().unwrap())
        .unwrap();
    ca.sign(&ca_key, MessageDigest::sha256()).unwrap();
    let ca = ca.build();

    // Leaf
    let leaf_key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
    let mut leaf_name = X509NameBuilder::new().unwrap();
    leaf_name.append_entry_by_text("CN", "localhost").unwrap();
    let leaf_name = leaf_name.build();
    let mut leaf = X509::builder().unwrap();
    leaf.set_version(2).unwrap();
    leaf.set_serial_number(&serial()).unwrap();
    leaf.set_subject_name(&leaf_name).unwrap();
    leaf.set_issuer_name(ca.subject_name()).unwrap();
    leaf.set_pubkey(&leaf_key).unwrap();
    leaf.set_not_before(&Asn1Time::days_from_now(0).unwrap()).unwrap();
    leaf.set_not_after(&Asn1Time::days_from_now(1).unwrap()).unwrap();
    leaf.append_extension(BasicConstraints::new().critical().build().unwrap())
        .unwrap();
    leaf.append_extension(
        ExtendedKeyUsage::new().server_auth().build().unwrap(),
    )
    .unwrap();
    leaf.append_extension(
        SubjectAlternativeName::new()
            .dns("localhost")
            .ip("127.0.0.1")
            .build(&leaf.x509v3_context(Some(&ca), None))
            .unwrap(),
    )
    .unwrap();
    leaf.sign(&ca_key, MessageDigest::sha256()).unwrap();
    let leaf = leaf.build();

    (
        String::from_utf8(leaf.to_pem().unwrap()).unwrap(),
        String::from_utf8(leaf_key.private_key_to_pem_pkcs8().unwrap()).unwrap(),
        String::from_utf8(ca.to_pem().unwrap()).unwrap(),
    )
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

async fn client_connection(addr: SocketAddr, ca_pem: &str) -> (Endpoint, quinn::Connection) {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(ca_pem.as_bytes()).unwrap())
        .unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN_H3.to_vec()];

    let mut endpoint = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(Arc::new(tls)).unwrap(),
    )));
    let conn = endpoint
        .connect(addr, "localhost")
        .unwrap()
        .await
        .expect("quic handshake");
    (endpoint, conn)
}

/// Drive one request and return `(status, body)`.
async fn request(
    send: &mut h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    method: &str,
    path: &str,
    body: Option<Bytes>,
) -> (u16, Vec<u8>) {
    let req = http::Request::builder()
        .method(method)
        .uri(format!("https://localhost{path}"))
        .body(())
        .unwrap();
    let mut stream = send.send_request(req).await.expect("send request");
    if let Some(bytes) = body {
        stream.send_data(bytes).await.expect("send data");
    }
    stream.finish().await.expect("finish");
    let resp = stream.recv_response().await.expect("response");
    let status = resp.status().as_u16();
    let mut out = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await.expect("recv data") {
        let mut buf = vec![0u8; chunk.remaining()];
        chunk.copy_to_slice(&mut buf);
        out.extend_from_slice(&buf);
    }
    (status, out)
}

/// A real HTTP/3 exchange: /healthz must answer 200, proving the reconstructed
/// head parses (the old LF-only head made every h3 request a 400).
#[test]
fn http3_serves_a_real_request() {
    let (cert_pem, key_pem, ca_pem) = test_certs();
    block_on(async {
        let endpoint = rphp_server::quic::bind_quic("127.0.0.1:0", &cert_pem, &key_pem)
            .expect("bind quic");
        let addr = endpoint.local_addr().unwrap();

        let cfg = rphp_server::ServerConfig {
            bind: "127.0.0.1:0".to_string(),
            max_conns: 16,
            ..Default::default()
        };
        tokio::spawn(async move {
            let _ = rphp_server::http3::serve_http3_with_endpoint(endpoint, cfg).await;
        });

        let (client_ep, conn) = client_connection(addr, &ca_pem).await;
        let (mut driver, mut send) = h3::client::new(H3Quinn::new(conn)).await.expect("h3 client");
        tokio::spawn(async move {
            let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
        });

        let (status, body) = request(&mut send, "GET", "/healthz", None).await;
        assert_eq!(status, 200, "h3 /healthz: {}", String::from_utf8_lossy(&body));
        assert_eq!(body, b"alive");

        let (status, _) = request(&mut send, "GET", "/definitely-missing", None).await;
        assert_eq!(status, 404, "routing must work over h3");

        client_ep.close(0u32.into(), b"done");
    });
}

/// PHP executes over HTTP/3 (GET and POST with a body), with the real peer
/// address. Skipped when the worker binary has not been built.
#[test]
#[cfg(all(feature = "http3", feature = "worker-pool", not(feature = "php-embed")))]
fn http3_serves_php_get_and_post() {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let found = [
        manifest.join("../target/debug/rphp-worker"),
        manifest.join("../target/release/rphp-worker"),
    ]
    .into_iter()
    .find(|p| p.is_file());
    let Some(worker) = found else {
        eprintln!("skipping: rphp-worker binary not built");
        return;
    };

    let dir = std::env::temp_dir().join(format!(
        "rphp-h3-php-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("echo.php"),
        b"<?php header('Content-Type: text/plain'); echo $_SERVER['REQUEST_METHOD'], '|', file_get_contents('php://input'), '|', $_SERVER['REMOTE_ADDR'];",
    )
    .unwrap();

    let (cert_pem, key_pem, ca_pem) = test_certs();
    block_on(async {
        let endpoint = rphp_server::quic::bind_quic("127.0.0.1:0", &cert_pem, &key_pem).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let cfg = rphp_server::ServerConfig {
            bind: "127.0.0.1:0".to_string(),
            max_conns: 16,
            php_worker_pool: true,
            php_worker_pool_size: 1,
            php_worker_pool_max_requests: 0,
            php_docroot: Some(dir.clone()),
            php_bin: Some(worker.clone()),
            ..Default::default()
        };
        // The pool reads the binary from this env var.
        unsafe { std::env::set_var("RPHP_WORKER_BIN", &worker) };
        tokio::spawn(async move {
            let _ = rphp_server::http3::serve_http3_with_endpoint(endpoint, cfg).await;
        });

        let (client_ep, conn) = client_connection(addr, &ca_pem).await;
        let (mut driver, mut send) = h3::client::new(H3Quinn::new(conn)).await.unwrap();
        tokio::spawn(async move {
            let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
        });

        let (status, body) = request(&mut send, "GET", "/echo.php?a=1", None).await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        assert_eq!(
            String::from_utf8_lossy(&body),
            "GET||127.0.0.1",
            "h3 GET must reach PHP with the peer address"
        );

        let (status, body) = request(
            &mut send,
            "POST",
            "/echo.php?b=2",
            Some(Bytes::from_static(b"hello-h3")),
        )
        .await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        assert_eq!(
            String::from_utf8_lossy(&body),
            "POST|hello-h3|127.0.0.1",
            "h3 POST body must reach PHP"
        );

        client_ep.close(0u32.into(), b"done");
    });
    let _ = std::fs::remove_dir_all(&dir);
}
