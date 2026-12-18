//! HTTP/3 server using h3 + h3-quinn (QUIC transport).
//!
//! Provides full HTTP/3 protocol support (RFC 9114) including QPACK
//! header compression, via the h3 crate. Requires the `http3` feature.

use std::sync::Arc;
use bytes::Buf;

/// Serve HTTP/3 over QUIC.
pub async fn serve_http3(
    bind: &str,
    cert_pem: &str,
    key_pem: &str,
    config: crate::ServerConfig,
) -> Result<(), String> {
    let endpoint = crate::quic::bind_quic(bind, cert_pem, key_pem)
        .map_err(|e| format!("bind: {}", e))?;
    eprintln!("http3: listening on {} (QUIC/h3)", bind);
    serve_http3_with_endpoint(endpoint, config).await
}

/// Serve on an already-bound QUIC endpoint (the caller can read
/// `local_addr()`, which is what the loopback test needs).
pub async fn serve_http3_with_endpoint(
    endpoint: quinn::Endpoint,
    config: crate::ServerConfig,
) -> Result<(), String> {
    let server = Arc::new(crate::Server::new_async(config));
    loop {
        let incoming = endpoint.accept().await;
        let Some(incoming) = incoming else { break; };
        let conn = match incoming.await {
            Ok(c) => c,
            Err(_) => continue,
        };
        let srv = server.clone();
        tokio::spawn(async move {
            let _ = handle_http3_connection(conn, srv).await;
        });
    }
    Ok(())
}

/// Handle one HTTP/3 connection.
pub async fn handle_http3_connection(
    conn: quinn::Connection,
    server: std::sync::Arc<crate::Server>,
) -> Result<(), String> {
    let peer = conn.remote_address().ip();
    let h3_conn = h3_quinn::Connection::new(conn);
    let mut h3_server = h3::server::Connection::new(h3_conn)
        .await
        .map_err(|e| format!("h3 connection: {}", e))?;

    loop {
        match h3_server.accept().await {
            Ok(Some(resolver)) => {
                let srv = server.clone();
                tokio::spawn(async move {
                    let _ = handle_h3_request(resolver, srv, peer).await;
                });
            }
            Ok(None) => break,
            Err(e) => {
                eprintln!("http3: accept error: {}", e);
                break;
            }
        }
    }
    Ok(())
}

async fn handle_h3_request(
    resolver: h3::server::RequestResolver<h3_quinn::Connection, bytes::Bytes>,
    server: std::sync::Arc<crate::Server>,
    peer: std::net::IpAddr,
) -> Result<(), String> {
    let (request, mut stream) = resolver
        .resolve_request()
        .await
        .map_err(|e| format!("resolve request: {}", e))?;

    let method = request.method().clone();
    let head_only = method == http::Method::HEAD;

    // Read the request body, bounded by the same cap the HTTP/1.1 and h2
    // fronts apply so an upload cannot pin unbounded memory.
    let cap = server.config.php_embed_max_body;
    let mut body = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await.map_err(|e| format!("body read: {}", e))? {
        if body.len() + chunk.remaining() > cap {
            let response = http::Response::builder()
                .status(413)
                .header("content-type", "text/plain")
                .header("content-length", "17")
                .body(())
                .unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.send_data(bytes::Bytes::from_static(b"payload too large")).await;
            let _ = stream.finish().await;
            return Ok(());
        }
        let mut buf = vec![0u8; chunk.remaining()];
        chunk.copy_to_slice(&mut buf);
        body.extend_from_slice(&buf);
    }

    // Reconstruct a gate-parsable head (`:authority` fills Host; framing
    // fields are dropped because the transport owns framing).
    let head = match crate::head_from_http_request(&request) {
        Some(head) => head,
        None => {
            let response = http::Response::builder()
                .status(400)
                .header("content-type", "text/plain")
                .header("content-length", "11")
                .body(())
                .unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.send_data(bytes::Bytes::from_static(b"bad request")).await;
            let _ = stream.finish().await;
            return Ok(());
        }
    };

    // PHP targets run the real backend; everything else uses the shared gate.
    let (status, extra, resp_body) = if crate::is_php_target(&crate::extract_path_head(&head)) {
        let backend = crate::async_http::php_backend(&server);
        match backend {
            Some(backend) => {
                let permit = match server.php_admission.acquire_execution().await {
                    Ok(permit) => permit,
                    Err(_) => {
                        let response = http::Response::builder()
                            .status(503)
                            .header("content-type", "text/plain")
                            .header("retry-after", "1")
                            .header("content-length", "19")
                            .body(())
                            .unwrap();
                        let _ = stream.send_response(response).await;
                        let _ = stream.send_data(bytes::Bytes::from_static(b"service unavailable")).await;
                        let _ = stream.finish().await;
                        return Ok(());
                    }
                };
                // The head built above carries no content-length (the transport
                // owns framing); the PHP backends read the body length from it.
                let php_head = if body.is_empty() {
                    head.clone()
                } else {
                    crate::head_with_content_length(&head, body.len())
                };
                let server_for_php = server.clone();
                let remote_addr = peer.to_string();
                let https = server.config.tls_terminated;
                let bytes = match tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    crate::async_http::dispatch_php_wire(
                        &server_for_php, backend, &php_head, &body, &remote_addr, https,
                    )
                })
                .await
                {
                    Ok(bytes) => bytes,
                    Err(_) => Vec::new(),
                };
                if bytes.is_empty() {
                    (500u16, Vec::new(), b"internal server error".to_vec())
                } else {
                    crate::split_rendered_response(&bytes)
                }
            }
            None => {
                let server_clone = server.clone();
                let head_bytes = head.clone();
                tokio::task::spawn_blocking(move || match server_clone.handle_head(&head_bytes) {
                    Ok(resp) => (resp.status, resp.extra_headers().to_vec(), resp.body.clone().into_bytes()),
                    Err(_) => (400u16, Vec::new(), b"bad request".to_vec()),
                })
                .await
                .unwrap_or((500, Vec::new(), b"internal error".to_vec()))
            }
        }
    } else {
        let server_clone = server.clone();
        let head_bytes = head.clone();
        tokio::task::spawn_blocking(move || match server_clone.handle_head(&head_bytes) {
            Ok(resp) => (resp.status, resp.extra_headers().to_vec(), resp.body.clone().into_bytes()),
            Err(_) => (400u16, Vec::new(), b"bad request".to_vec()),
        })
        .await
        .unwrap_or((500, Vec::new(), b"internal error".to_vec()))
    };

    // Send response
    let mut response = http::Response::builder()
        .status(status)
        .header("content-type", "text/plain")
        .header("content-length", resp_body.len().to_string())
        .body(())
        .unwrap();

    for (k, v) in &extra {
        if k.to_lowercase() != "content-length" && k.to_lowercase() != "connection" {
            if let (Ok(name), Ok(val)) = (
                http::HeaderName::from_bytes(k.as_bytes()),
                http::HeaderValue::from_str(v),
            ) {
                response.headers_mut().insert(name, val);
            }
        }
    }

    stream
        .send_response(response)
        .await
        .map_err(|e| format!("send response: {}", e))?;

    if !head_only {
        stream
            .send_data(bytes::Bytes::from(resp_body))
            .await
            .map_err(|e| format!("send data: {}", e))?;
    }
    stream
        .finish()
        .await
        .map_err(|e| format!("finish: {}", e))?;

    Ok(())
}

// --- Tests ---

#[cfg(test)]
mod tests {
    // HTTP/3 framing tests are in the separate http3_framing module
    // (or re-exported from here). For now, just verify compilation.
    #[test]
    fn http3_module_compiles() {
        // Basic sanity check
        assert!(true);
    }
}
