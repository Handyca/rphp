//! HTTP/2-capable front server (requires --features http2).

use rphp_server::{RphpConfig};
use rphp_server::http2::serve_http2;
use tokio::runtime::Runtime;

fn main() {
    let cfg = RphpConfig::from_env();

    let rt = Runtime::new().unwrap();
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind(&cfg.server.bind).await.unwrap();
        eprintln!("serve_http2: listening on {} (HTTP/2 h2c)", cfg.server.bind);
        serve_http2(listener, cfg.server).await.unwrap();
        eprintln!("serve_http2: stopped");
    });
}
