//! HTTP/3-capable front server (requires --features http3).

use rphp_server::{RphpConfig};
use rphp_server::http3::serve_http3;
use tokio::runtime::Runtime;

fn main() {
    let cfg = RphpConfig::from_env();

    // Need TLS cert
    let cert = std::env::var("RPHP_TLS_CERT").expect("RPHP_TLS_CERT required");
    let key = std::env::var("RPHP_TLS_KEY").expect("RPHP_TLS_KEY required");

    let rt = Runtime::new().unwrap();
    rt.block_on(async {
        let server_config = cfg.server.clone();
        let bind = server_config.bind.clone();
        let cert_pem = std::fs::read_to_string(&cert).unwrap();
        let key_pem = std::fs::read_to_string(&key).unwrap();
        serve_http3(&bind, &cert_pem, &key_pem, server_config).await.unwrap();
    });
}
