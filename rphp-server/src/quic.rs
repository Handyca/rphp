//! QUIC transport foundation (quinn). Opt-in via the `quic` feature (implies
//! `async-http`).
//!
//! This is the transport layer HTTP/3 runs on. HTTP/3 framing itself is
//! deferred (the `h3` crate is not available offline): the endpoint accepts
//! QUIC connections and echoes every bidirectional stream byte-for-byte, so
//! the transport, TLS, ALPN, and connection-cap plumbing are exercised
//! end-to-end. When h3 framing lands, [`handle_quic_connection`] becomes the
//! h3 connection driver and the per-stream echo loop is replaced by it;
//! nothing else changes.
//!
//! Unlike the TCP fronts (where TLS terminates upstream), QUIC mandates TLS
//! 1.3, so this module terminates TLS itself: the certificate chain and key
//! load from PEM (single cert chain; PKCS#8, PKCS#1, or SEC1 key sections;
//! rustls ring provider). ALPN offers `h3` ([`ALPN_H3`]) so HTTP/3 clients
//! can negotiate when framing arrives; the echo layer is protocol-agnostic
//! and serves any negotiated (or absent) ALPN.
//!
//! Like the other fronts, this is a separate code path from the blocking
//! thread-pool server: one small async runtime multiplexes many concurrent
//! QUIC connections.
//!
//! Capacity: live connections are capped at `max_connections` in
//! [`accept_quic`] — handshakes arriving over cap are refused immediately
//! (parity with the sync front's over-cap drop and the HTTP/2 front's
//! try-acquire/drop). A bounded idle timeout closes connections whose peer
//! goes dark (parity with the sync front's socket timeouts).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use quinn::crypto::rustls::QuicServerConfig;
use quinn::rustls::pki_types::pem::PemObject;
use quinn::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use quinn::{Endpoint, IdleTimeout, VarInt};

/// ALPN protocol identifier offered for HTTP/3 over QUIC (`h3`). HTTP/3
/// framing is deferred; the echo layer accepts any ALPN the peer picks.
pub const ALPN_H3: &[u8] = b"h3";

/// Default connection cap for [`serve_quic`] / [`accept_quic`].
pub const DEFAULT_MAX_QUIC_CONNECTIONS: usize = 64;

/// Idle timeout advertised to peers: a connection with no traffic for this
/// long is closed, so a vanished peer cannot pin endpoint state forever.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Echo loop read chunk size (64 KiB, roughly one QUIC RTT's worth).
const ECHO_CHUNK: usize = 64 * 1024;

/// Load a certificate chain from PEM (`-----BEGIN CERTIFICATE-----` sections).
fn load_certs(cert_pem: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|e| format!("quic: parse cert PEM: {e}"))?;
    if certs.is_empty() {
        return Err("quic: no certificates in cert PEM".into());
    }
    Ok(certs)
}

/// Load one private key from PEM (PKCS#8 `PRIVATE KEY`, PKCS#1
/// `RSA PRIVATE KEY`, or SEC1 `EC PRIVATE KEY` sections).
fn load_key(key_pem: &str) -> Result<PrivateKeyDer<'static>, String> {
    PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).map_err(|e| format!("quic: parse key PEM: {e}"))
}

/// Build the rustls server config: TLS 1.3 via the ring provider, `h3` ALPN,
/// no client authentication. The provider is pinned to ring explicitly so the
/// config does not depend on rustls' process-default provider selection.
fn rustls_server_config(cert_pem: &str, key_pem: &str) -> Result<Arc<quinn::rustls::ServerConfig>, String> {
    let certs = load_certs(cert_pem)?;
    let key = load_key(key_pem)?;
    let provider = Arc::new(quinn::rustls::crypto::ring::default_provider());
    let mut tls = quinn::rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("quic: tls protocol versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("quic: cert/key mismatch: {e}"))?;
    tls.alpn_protocols = vec![ALPN_H3.to_vec()];
    Ok(Arc::new(tls))
}

/// Bind a QUIC endpoint with TLS certs/key loaded from PEM. Returns the bound
/// endpoint so callers (and tests) can read `local_addr()`; drive it with
/// [`accept_quic`], or use [`serve_quic`] for bind + accept loop in one call.
pub fn bind_quic(bind: &str, cert_pem: &str, key_pem: &str) -> Result<Endpoint, String> {
    let addr: SocketAddr = bind
        .parse()
        .map_err(|e| format!("quic: parse bind '{bind}': {e}"))?;
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(
        QuicServerConfig::try_from(rustls_server_config(cert_pem, key_pem)?)
            .map_err(|e| format!("quic: tls quic config: {e}"))?,
    ));
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(IdleTimeout::from(VarInt::from_u32(
        IDLE_TIMEOUT.as_millis().min(u32::MAX as u128) as u32,
    ))));
    server_config.transport_config(Arc::new(transport));
    Endpoint::server(server_config, addr).map_err(|e| format!("quic: bind {addr}: {e}"))
}

/// Bind a QUIC endpoint at `bind` and run the accept loop until the endpoint
/// closes, capping live connections at [`DEFAULT_MAX_QUIC_CONNECTIONS`].
/// Blocks the caller's task forever on success (like the other fronts' serve
/// loops); errors on bind or TLS failure.
pub async fn serve_quic(bind: &str, cert_pem: &str, key_pem: &str) -> Result<(), String> {
    let endpoint = bind_quic(bind, cert_pem, key_pem)?;
    accept_quic(endpoint, DEFAULT_MAX_QUIC_CONNECTIONS).await
}

/// QUIC accept loop: accepts connections on `endpoint` and spawns one
/// [`handle_quic_connection`] task per established connection. Live
/// connections are capped at `max_connections`; handshakes arriving over cap
/// are refused immediately (QUIC clients treat refusal as a hard failure and
/// back off). Returns Ok when the endpoint is closed (all `Endpoint` handles
/// dropped or `close()` called) — the loop itself never fails otherwise.
pub async fn accept_quic(endpoint: Endpoint, max_connections: usize) -> Result<(), String> {
    let permits = Arc::new(tokio::sync::Semaphore::new(max_connections.max(1)));
    loop {
        let incoming = match endpoint.accept().await {
            Some(incoming) => incoming,
            None => return Ok(()), // endpoint closed
        };
        // Over connection cap: refuse the handshake immediately (parity with
        // the sync front's over-cap drop). Held for the connection lifetime.
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        tokio::spawn(async move {
            match incoming.await {
                Ok(conn) => handle_quic_connection(conn).await,
                // Failed handshake: permit released, endpoint unaffected.
                Err(_) => {}
            }
            drop(permit);
        });
    }
}

/// Handle one established QUIC connection: accept bidirectional streams and
/// echo each one back byte-for-byte until the peer closes its send side
/// (then finish the reply); unidirectional streams are drained and discarded
/// so the peer's flow control stays healthy (no echo target exists).
/// Each stream runs in its own task, so one slow stream never blocks the
/// others or the accept loop. Returns when the connection is closed.
pub async fn handle_quic_connection(conn: quinn::Connection) {
    // Detached drain for unidirectional streams.
    let drain = conn.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; ECHO_CHUNK];
        while let Ok(mut recv) = drain.accept_uni().await {
            // Read to end, discard: uni streams have no echo target.
            while let Ok(Some(_)) = recv.read(&mut buf).await {}
        }
    });

    // Bidirectional streams: one echo task per stream.
    loop {
        match conn.accept_bi().await {
            Ok((send, recv)) => {
                tokio::spawn(echo_stream(send, recv));
            }
            // Connection closed (clean or otherwise): done.
            Err(_) => return,
        }
    }
}

/// Echo one bidirectional stream: read chunks and write them back until the
/// peer's send side ends, then finish the reply stream. Any stream I/O error
/// just ends the task — QUIC streams are independent, so the connection and
/// other streams are unaffected (the peer sees a stream reset).
async fn echo_stream(mut send: quinn::SendStream, mut recv: quinn::RecvStream) {
    let mut buf = vec![0u8; ECHO_CHUNK];
    loop {
        match recv.read(&mut buf).await {
            Ok(Some(n)) => {
                if send.write_all(&buf[..n]).await.is_err() {
                    return;
                }
            }
            // Peer finished sending: complete the echo side cleanly.
            Ok(None) => {
                let _ = send.finish();
                return;
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quinn::crypto::rustls::QuicClientConfig;

    /// `#[tokio::test]` needs the `macros` feature (tokio-macros is not in the
    /// offline registry); build a current-thread runtime by hand instead
    /// (same shape as the `http2` / `async_http` tests).
    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    /// Generate a throwaway self-signed test certificate (P-256) with
    /// SANs `localhost` + `127.0.0.1` and serverAuth EKU, as PEM strings.
    /// The openssl crate is a non-optional dependency of this crate, so no
    /// extra tooling (or rcgen, which is not in the offline registry) is
    /// needed; the cert is regenerated per test so it is always time-valid.
    fn test_certs() -> (String, String) {
        use openssl::asn1::Asn1Time;
        use openssl::ec::{EcGroup, EcKey};
        use openssl::hash::MessageDigest;
        use openssl::nid::Nid;
        use openssl::pkey::PKey;
        use openssl::x509::extension::{
            ExtendedKeyUsage, KeyUsage, SubjectAlternativeName,
        };
        use openssl::x509::{X509, X509Name};

        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        let key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();

        let mut name = X509Name::builder().unwrap();
        name.append_entry_by_nid(Nid::COMMONNAME, "rphp-quic-test").unwrap();
        let name = name.build();

        let mut cert = X509::builder().unwrap();
        cert.set_version(2).unwrap();
        cert.set_subject_name(&name).unwrap();
        cert.set_issuer_name(&name).unwrap();
        cert.set_pubkey(&key).unwrap();
        cert.set_not_before(&Asn1Time::days_from_now(0).unwrap()).unwrap();
        cert.set_not_after(&Asn1Time::days_from_now(7).unwrap()).unwrap();
        cert.append_extension(KeyUsage::new().digital_signature().build().unwrap()).unwrap();
        cert.append_extension(ExtendedKeyUsage::new().server_auth().build().unwrap()).unwrap();
        cert.append_extension(
            SubjectAlternativeName::new()
                .dns("localhost")
                .ip("127.0.0.1")
                .build(&cert.x509v3_context(None, None))
                .unwrap(),
        )
        .unwrap();
        cert.sign(&key, MessageDigest::sha256()).unwrap();
        let cert = cert.build();
        (
            String::from_utf8(cert.to_pem().unwrap()).unwrap(),
            String::from_utf8(key.private_key_to_pem_pkcs8().unwrap()).unwrap(),
        )
    }

    /// Client side for the loopback tests: fresh endpoint whose rustls config
    /// trusts exactly the self-signed test cert (added as its own root), with
    /// matching `h3` ALPN. Not connected yet.
    fn client_endpoint(root_pem: &str) -> Endpoint {
        let mut roots = quinn::rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(root_pem.as_bytes()).unwrap())
            .unwrap();
        let provider = Arc::new(quinn::rustls::crypto::ring::default_provider());
        let mut tls = quinn::rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![ALPN_H3.to_vec()];
        let mut endpoint = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(Arc::new(tls)).unwrap(),
        )));
        endpoint
    }

    /// Connected client (fresh endpoint + TLS handshake against `server_addr`).
    async fn client_for(server_addr: SocketAddr, root_pem: &str) -> (Endpoint, quinn::Connection) {
        let endpoint = client_endpoint(root_pem);
        let connect = endpoint.connect(server_addr, "localhost").unwrap();
        let conn = tokio::time::timeout(Duration::from_secs(5), connect).await.unwrap().unwrap();
        (endpoint, conn)
    }

    #[test]
    fn pem_load_roundtrip() {
        let (cert_pem, key_pem) = test_certs();
        let certs = load_certs(&cert_pem).unwrap();
        assert_eq!(certs.len(), 1);
        // EC key generated as PKCS#8; must parse and match the cert.
        let _key = load_key(&key_pem).unwrap();
        // Garbage PEMs fail closed.
        assert!(load_certs("not a pem").is_err());
        assert!(load_key("not a pem").is_err());
        assert!(load_key(&cert_pem).is_err()); // cert is not a key section
    }

    /// End-to-end QUIC connection echo over loopback: the accept loop
    /// completes the TLS handshake, the client opens a bidirectional stream,
    /// sends bytes, and receives exactly those bytes back until the server
    /// finishes the echo side (FIN).
    #[test]
    fn quic_connection_echo() {
        block_on(async {
            let (cert_pem, key_pem) = test_certs();
            let endpoint = bind_quic("127.0.0.1:0", &cert_pem, &key_pem).unwrap();
            let server_addr = endpoint.local_addr().unwrap();
            tokio::spawn(accept_quic(endpoint, DEFAULT_MAX_QUIC_CONNECTIONS));

            let (_client_ep, conn) = client_for(server_addr, &cert_pem).await;
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"hello quic").await.unwrap();
            send.finish().unwrap();
            let echoed = tokio::time::timeout(Duration::from_secs(5), recv.read_to_end(1024 * 1024))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(echoed, b"hello quic");
            conn.close(0u32.into(), b"done");
        });
    }

    /// The connection cap is enforced at handshake time: with one live
    /// connection filling a cap of 1, the second handshake is refused (hard
    /// failure for the client), while the first connection keeps working.
    #[test]
    fn quic_over_cap_refused() {
        block_on(async {
            let (cert_pem, key_pem) = test_certs();
            let endpoint = bind_quic("127.0.0.1:0", &cert_pem, &key_pem).unwrap();
            let server_addr = endpoint.local_addr().unwrap();
            tokio::spawn(accept_quic(endpoint, 1));

            let (_client_ep1, conn1) = client_for(server_addr, &cert_pem).await;
            // The cap is already held (permit acquired during handshake 1).

            // Over cap: the handshake is refused outright (CONNECTION_REFUSED).
            let client_ep2 = client_endpoint(&cert_pem);
            let attempt = client_ep2.connect(server_addr, "localhost").unwrap();
            let result = tokio::time::timeout(Duration::from_secs(5), attempt).await;
            match result {
                Ok(Ok(_)) => panic!("over-cap handshake must not succeed"),
                // Refusal is a hard client-side failure (CONNECTION_REFUSED).
                Ok(Err(_)) => {}
                Err(_) => panic!("over-cap handshake not refused within 5s"),
            }

            // The first (admitted) connection still echoes.
            let (mut send, mut recv) = conn1.open_bi().await.unwrap();
            send.write_all(b"still here").await.unwrap();
            send.finish().unwrap();
            let echoed = tokio::time::timeout(Duration::from_secs(5), recv.read_to_end(1024 * 1024))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(echoed, b"still here");
            conn1.close(0u32.into(), b"done");
        });
    }
}
