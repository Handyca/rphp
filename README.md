# rphp

A Rust HTTP server for PHP workloads with an async front end (HTTP/1.1, TLS, HTTP/2, HTTP/3, WebSocket), bounded PHP worker-pool execution, optional in-process embedded PHP, LSAPI support, and an in-memory response cache.

> **Status:** Pre-production / experimental. Single-host benchmarks and integration tests (including live HTTP/3) pass; a multi-hour soak test, root-cause analysis of a 4-in-9M cache-soak error, and an independent security audit are still pending.

## Why `rphp`?

Traditional thread-per-connection servers tie up OS threads on idle keep-alive sockets. `rphp` decouples **open connections** from **PHP executions**:

1. **Async task per connection (Tokio):** Idle keep-alive sockets cost ~1.8–2.3 KiB RSS each (`10,000 / 10,000` connections verified).
2. **Fixed PHP worker processes (`rphp-worker`):** Non-thread-safe PHP runs in isolated OS processes (`PR_SET_PDEATHSIG` + `getppid` fork-race guard) without ZTS.
3. **Bounded admission:** Request bodies and PHP executions are bounded independently (`503` + `Retry-After: 1` on queue deadline).
4. **Pre-admission cache:** Cacheable bodyless PHP `GET` hits are served in-memory on the async task without taking a PHP slot or blocking-pool hop.

## Architecture

```text
client ──TLS(rustls)──┐
                      ├─ async task per connection (Tokio)
client ──plaintext────┘        │
                               ├─ 1. read + validate head (shared gate, all transports)
                               ├─ 2. PHP target?
                               │     ├─ cacheable bodyless GET → probe cache
                               │     │     ├─ HIT  → render in-memory, no admission
                               │     │     └─ MISS → admission
                               │     └─ admission → body slot → read body (one deadline)
                               │            → execution slot → dispatch
                               ├─ 3. dispatch: spawn_blocking → PHP backend
                               │     ├─ worker pool: binary IPC over socketpair
                               │     ├─ embedded: single NTS thread, bounded queue
                               │     └─ LSAPI: upstream socket (blocking front)
                               └─ 4. write response, drain, next request
```

## Workspace Crates & Features

| Crate | Role |
| --- | --- |
| [`rphp-server/`](rphp-server/) | HTTP/1.1 (blocking & async), TLS, HTTP/2, HTTP/3, WebSocket, gate, cache, admission, worker pool |
| [`php-engine/`](php-engine/) | `r-php` embedded PHP 8.3 NTS runtime + `rphp-worker` binary ([crate README](php-engine/README.md)) |
| [`rphp-ipc/`](rphp-ipc/) | Length-prefixed binary IPC frames (`[u32 LE len][payload]`) |
| [`rphp-lsapi/`](rphp-lsapi/) | LSAPI wire framing helpers |
| [`rphp-supervisor/`](rphp-supervisor/) | Process supervision helpers |
| [`rphp-cookie/`](rphp-cookie/) | Cookie parser |

**Optional `rphp-server` features** (`default = []`): `async-http`, `async-tls`, `http2`, `quic`, `http3`, `worker-pool`, `php-embed`, `compression`, `rewrites`.

## Quick Start

```sh
# Default workspace build & tests (no PHP embed installation required)
cargo test --workspace
cargo build --workspace

# Full-feature build & tests (requires static libphp.a; set RPHP_PHP_ROOT if not at ../../php-lsapi/install)
export RPHP_PHP_ROOT=/path/to/php-install
cargo test --workspace --all-features
cargo build --workspace --all-features

# Run examples
cargo run -p rphp-server --example serve
cargo run -p rphp-server --features async-http --example serve_async
cargo run -p rphp-server --features http2 --example serve_http2
cargo run -p rphp-server --features http3 --example serve_http3
```

### Key Environment Variables

| Variable | Purpose |
| --- | --- |
| `RPHP_BIND` | Listen address |
| `RPHP_DOCROOT` | Document root for static & PHP files |
| `RPHP_MAX_CONNS` | Maximum concurrent open connections |
| `RPHP_WORKER_POOL` / `RPHP_WORKER_POOL_SIZE` | Enable worker pool (`1`) and set pool size (`1..=64`) |
| `RPHP_WORKER_BIN` / `RPHP_OPCACHE_PRIMER` | Path to `rphp-worker` and shared-OPcache prefork mode |
| `RPHP_PHP_ADMIT_TIMEOUT_MS` | Queue wait deadline before `503` + `Retry-After: 1` (default `5000`) |
| `RPHP_EMBED` / `RPHP_PHP_ROOT` | Enable in-process embed (`1`) and point to PHP install |
| `RPHP_CACHE_ENABLED` / `_TTL` / `_MAX_BYTES` | Response cache controls |

## Measured Performance (Single-Host)

Pinned to 4 cores (`taskset -c 0-3`), server + workers + client sharing the budget:

| Pool size | Cache hits/s | PHP misses/s |
| ---: | ---: | ---: |
| 4 | **21,681** | 11,586 |
| 6 | 21,131 | **12,338** |
| 8 | 20,812 | 10,542 *(oversubscribed)* |

- **10,000 / 10,000** established keep-alive connections retained at ~1.8–2.3 KiB RSS/conn.
- **Cache fast path:** `24,022 req/s` vs `18,900 req/s` for OpenLiteSpeed LSCache in an alternating 3-round run ([`benchmarks/cache_vs_lscache/COMPARE.md`](benchmarks/cache_vs_lscache/COMPARE.md)).

## Known Limitations

- **Async LSAPI:** Not implemented (the async front returns `503` for `.php` when only LSAPI is configured; `worker-pool` is the production path).
- **Soak & security:** Longest soak is 10 minutes per mode (0 failures in PHP mode; 4/9.05M failures in cache mode, cause unidentified). Multi-hour soak and external security review are still needed.

## Documentation

- [Requirements & Architecture](docs/requirements.md)
- [Current State & Roadmap](docs/current-state.md)
- [ADR 0001 — Cache Hit Validity](docs/decisions/0001-cache-hit-validity.md)
- [PHP Engine (`r-php`)](php-engine/README.md)
- [Benchmarks (`cache_vs_lscache`)](benchmarks/cache_vs_lscache/README.md)
- [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md)

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
