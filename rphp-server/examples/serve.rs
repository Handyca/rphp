//! Runnable front server. Configuration is environment-driven (see `RphpConfig::from_env`).
//!
//! Plain (LSAPI-free) front:
//!   RPHP_BIND=127.0.0.1:8080 cargo run -p rphp-server --example serve
//!
//! TLS front:
//!   RPHP_TLS_CERT=/path/cert.pem RPHP_TLS_KEY=/path/key.pem \
//!   RPHP_BIND=0.0.0.0:8443 cargo run -p rphp-server --example serve
//!
//! Embedded PHP (opt-in; needs the feature, otherwise startup refuses):
//!   RPHP_EMBED=1 RPHP_DOCROOT=/srv/www \
//!     cargo run -p rphp-server --features php-embed --example serve
//!
//! Worker-pool PHP (opt-in; needs the feature):
//!   RPHP_WORKER_POOL=1 RPHP_DOCROOT=/srv/www \
//!     cargo run -p rphp-server --features worker-pool --example serve
//!
//! Optional: RPHP_EMBED_MAX_BODY, RPHP_EMBED_QUEUE, RPHP_PHP_ERR_LOG,
//!           RPHP_WORKER_POOL_SIZE, RPHP_WORKER_POOL_MAX_REQUESTS,
//!           RPHP_NOFILE, RPHP_NPROC.
//!
//! Concurrency (the blocking front):
//!   RPHP_MAX_CONNS  how many connections may be open at once (default 64).
//!                   Over the cap the connection is closed with no response.
//!   RPHP_THREADS    worker threads (default: derived from RPHP_MAX_CONNS, one
//!                   per connection). A connection keeps its thread while it
//!                   waits for the next request, so a thread count below the
//!                   connection cap lets idle keep-alive connections starve
//!                   new ones. Lower it to save memory, with that caveat.
//!
//! Stop: type `stop` (or `quit`) on stdin. That runs `Server::drain()`, the same
//! path used by the library, and `run()` returns. Closing stdin does NOT stop
//! the server, so backgrounded runs are not killed by a closed pipe.

use rphp_server::{RphpConfig, Server, PHP_EMBED_COMPILED};
use rphp_server::tls::{TlsConfig, make_acceptor};
use std::io::BufRead;
use std::sync::Arc;

fn main() {
    let cfg = RphpConfig::from_env();
    let embed = cfg.server.php_embed;

    if embed && !PHP_EMBED_COMPILED {
        eprintln!(
            "rphp serve: RPHP_EMBED is set, but this binary was built WITHOUT the `php-embed` feature.\n\
             Refusing to start: embedded PHP is NOT enabled. Rebuild with `--features php-embed`,\n\
             or unset RPHP_EMBED."
        );
        std::process::exit(2);
    }
    if embed && cfg.server.php_docroot.is_none() {
        eprintln!("rphp serve: RPHP_EMBED requires RPHP_DOCROOT. Refusing to start.");
        std::process::exit(2);
    }

    // TLS setup
    let tls_cert = std::env::var("RPHP_TLS_CERT").ok();
    let tls_key = std::env::var("RPHP_TLS_KEY").ok();
    let use_tls = tls_cert.is_some() || tls_key.is_some();

    if use_tls {
        let cert = match tls_cert {
            Some(c) => std::path::PathBuf::from(c),
            None => { eprintln!("rphp serve: RPHP_TLS_CERT required for TLS"); std::process::exit(2); }
        };
        let key = match tls_key {
            Some(k) => std::path::PathBuf::from(k),
            None => { eprintln!("rphp serve: RPHP_TLS_KEY required for TLS"); std::process::exit(2); }
        };
        let acceptor = match make_acceptor(&TlsConfig { cert_pem: cert, key_pem: key }) {
            Ok(a) => Arc::new(a),
            Err(e) => { eprintln!("rphp serve: TLS acceptor failed: {}", e); std::process::exit(1); }
        };

        // TLS mode: use serve_tls
        let bind = cfg.server.bind.clone();
        eprintln!("rphp serve: listening on {} (TLS) | php_embed={} (compiled={})", bind, embed, PHP_EMBED_COMPILED);

        let stopper_handle = std::thread::spawn(move || {
            // serve_tls blocks, so we can't easily stop it. Just wait.
            std::thread::park();
        });
        let _ = stopper_handle;

        rphp_server::serve_tls(cfg.server.clone(), acceptor);
        eprintln!("rphp serve: stopped");
        return;
    }

    let srv = match Server::bind(cfg.server.clone()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("rphp serve: bind {} failed: {}", cfg.server.bind, e);
            std::process::exit(1);
        }
    };
    let addr = srv
        .listener()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.to_string())
        .unwrap_or_else(|| cfg.server.bind.clone());
    eprintln!(
        "rphp serve: listening on {} | php_embed={} (compiled={}) docroot={:?} max_body={} queue={}",
        addr,
        embed,
        PHP_EMBED_COMPILED,
        cfg.server.php_docroot,
        cfg.server.php_embed_max_body,
        cfg.server.php_embed_queue,
    );
    eprintln!("rphp serve: type `stop` on stdin to drain and exit");

    let stopper = srv.clone();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) if matches!(l.trim(), "stop" | "quit") => {
                    eprintln!("rphp serve: draining");
                    stopper.drain();
                    return;
                }
                Ok(_) => {}
                Err(_) => return,
            }
        }
    });

    srv.run();
    eprintln!("rphp serve: stopped");
}
