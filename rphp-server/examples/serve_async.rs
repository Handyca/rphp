//! Async (Tokio) front server — the 10k-connection path.
//!
//! Requires: --features async-http (and php-embed / worker-pool for PHP).
//!
//!   RPHP_BIND=127.0.0.1:8080 RPHP_MAX_CONNS=10000 \
//!   cargo run -p rphp-server --features "async-http,php-embed,worker-pool" --example serve_async
//!
//! Uses a multi-threaded Tokio runtime. The blocking-pool size is derived from
//! the hardware (4x available parallelism, clamped to 32..=128) instead of a
//! fixed 512, with 8 spare threads beyond the PHP pool capacity for non-PHP
//! blocking work. PHP admission (see `php_admission`) already caps live PHP
//! blocking dispatches at that capacity. Set `RPHP_BLOCKING_THREADS` to
//! override the derived count; an explicit value is still floored at the pool
//! capacity.

#[cfg(feature = "async-http")]
use rphp_server::{RphpConfig};
#[cfg(feature = "async-http")]
use rphp_server::async_http::serve_async;
#[cfg(feature = "async-http")]
use tokio::runtime::Builder;

/// Hardware-derived blocking-pool default: 4x CPUs, clamped to 32..=128.
fn hardware_blocking_threads() -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    cpus.saturating_mul(4).clamp(32, 128)
}

/// Effective `max_blocking_threads`.
///
/// Derived default: hardware-derived, plus 8 spare threads beyond the PHP pool
/// capacity (PHP admission keeps at most `pool_capacity` PHP dispatches live,
/// so the spare threads serve non-PHP blocking work). An explicit override is
/// honored, but never below the pool capacity. Saturating arithmetic avoids
/// overflow for pathological configured sizes.
fn effective_blocking_threads(configured: Option<usize>, pool_capacity: usize) -> usize {
    match configured {
        Some(n) => n.max(pool_capacity),
        None => hardware_blocking_threads().max(pool_capacity.saturating_add(8)),
    }
}

#[cfg(feature = "async-http")]
fn main() {
    let cfg = RphpConfig::from_env();
    // Embedded PHP is a singleton; the worker pool uses its configured size.
    let pool_capacity = if cfg.server.php_embed {
        1
    } else if cfg.server.php_worker_pool {
        cfg.server.php_worker_pool_size.max(1)
    } else {
        1
    };
    let configured = std::env::var("RPHP_BLOCKING_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    let blocking_threads = effective_blocking_threads(configured, pool_capacity);

    let rt = Builder::new_multi_thread()
        .worker_threads(std::env::var("RPHP_ASYNC_WORKERS")
            .ok().and_then(|v| v.parse().ok()).unwrap_or(4))
        .max_blocking_threads(blocking_threads)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        eprintln!("serve_async: listening on {} (max_conns={}, blocking_threads={})",
            cfg.server.bind, cfg.server.max_conns, blocking_threads);
        if let Err(e) = serve_async(cfg.server).await {
            eprintln!("serve_async: {}", e);
            std::process::exit(1);
        }
        eprintln!("serve_async: stopped");
    });
}

/// Without the feature the example cannot start. Keep the target buildable so
/// `cargo test` (which builds examples) does not require async-http.
#[cfg(not(feature = "async-http"))]
fn main() {
    eprintln!("serve_async requires --features async-http");
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_default_keeps_headroom_above_pool_capacity() {
        let threads = effective_blocking_threads(None, 1);
        assert!(
            threads >= 32,
            "derived default must keep the hardware floor: {threads}"
        );
        assert!(threads >= 9);

        // A large pool raises the derived default by exactly its +8 headroom.
        assert_eq!(effective_blocking_threads(None, 200), 208);
    }

    #[test]
    fn explicit_override_is_honored_but_floored_at_capacity() {
        assert_eq!(effective_blocking_threads(Some(2), 64), 64);
        assert_eq!(effective_blocking_threads(Some(512), 4), 512);
        assert_eq!(effective_blocking_threads(Some(0), 4), 4);
    }

    #[test]
    fn capacity_arithmetic_saturates_instead_of_overflowing() {
        assert_eq!(
            effective_blocking_threads(None, usize::MAX),
            usize::MAX,
            "+8 must saturate"
        );
        assert_eq!(
            effective_blocking_threads(Some(1), usize::MAX),
            usize::MAX
        );
    }
}
