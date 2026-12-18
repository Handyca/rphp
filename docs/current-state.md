# rphp — current state

Last updated: 2026-10-30. This is the handover page: what works, what is
measured, what is deliberately not done.

## Where things live

| Path | What |
|---|---|
| `rphp-server/` | fronts (blocking, async, h2, h3, TLS), gate, cache, worker pool |
| `php-engine/` | `r-php` embed crate + `rphp-worker` binary |
| `rphp-ipc/` | binary IPC frames `[u32 LE len][payload]` (single write) |
| `benchmarks/cache_vs_lscache/` | comparison, capacity probe, soak |
| `docs/requirements.md` | who/what/why/how |
| `docs/decisions/` | ADRs |

## Working

- HTTP/1.1 async and blocking, HTTP/2, HTTP/3, TLS (rustls, ALPN `h2`).
- PHP over every transport, including uploads and a real `REMOTE_ADDR`.
- Chunked request bodies, WebSocket tunnelling (plaintext and TLS).
- Worker processes die with the server (`PR_SET_PDEATHSIG` + fork-race re-check).
- Cache: variants, private partition, stale window, coalescing, purge.
- Live HTTP/3 e2e test: `rphp-server/tests/http3_live.rs` drives a real QUIC/h3 client through `/healthz`, a 404, and PHP GET+POST with a body and `REMOTE_ADDR`.

## Measured (4-core budget, `taskset -c 0-3`)

| pool | cache hits | PHP misses |
|---:|---:|---:|
| 4 | 21,681 | 11,586 |
| 6 | 21,131 | 12,338 |
| 8 | 20,812 | 10,542 (oversubscribed) |

10,000/10,000 established connections at ~2.3 KiB RSS each.

Extended soak (4 cores, pool 4), `results/production-hardening-20261030/`:

| mode | duration | requests | failures | RSS | fds |
|---|---:|---:|---:|---:|---:|
| cache | 605 s | 9,048,959 | 4 (0.00004%) | +0.3 MiB | 12 → 12 |
| PHP | 605 s | 4,471,808 | 0 | +0.8 MiB | 12 → 12 |

The four cache failures did **not** reproduce in a following 3-minute run
(2.70M requests, 0 failures) and their cause is unidentified — treat a clean
cache soak as "not yet proven at 9M requests", not as a guarantee.

## Not done

- **Async LSAPI.** The worker pool is the production path; LSAPI dispatch exists
  only on the blocking front.
- **Multi-hour soak.** Longest is 10 minutes per mode (above); a multi-hour run
  is still outstanding.
- **External security review.**

## Next steps, in order

1. Multi-hour soak with `soak.py`, pinned to the real CPU budget (an extended
   10+10 minute run is recorded under `benchmarks/cache_vs_lscache/results/`).
2. Async LSAPI over `tokio::net::UnixStream` — only if LSAPI remains a target.
   Until then the async front answers **503** for a `.php` target when no
   embed/worker-pool backend is configured, instead of the previous accidental
   404 (the file may exist; the front simply cannot execute it).
3. Independent security review of: cache fast path, admission, h2/h3 dispatch,
   TLS handshake bounds.

## Traps learned the hard way

- **Benchmark the client first.** A 12-process Python client caps near 32k req/s;
  a "server ceiling" was really the client. Use ≥24 processes and ≥96k requests.
- **Unique URLs for cache-miss tests.** Repeated query tags let OLS serve later
  "PHP" rounds from LSCache.
- **Kill process groups.** `SIGKILL` on the server used to orphan every worker
  and poison later runs.
- **Pin to the real CPU budget.** Sizing from `nproc` when a quota is lower
  oversubscribes and *reduces* throughput.
- **Don't trust a green test run alone.** A span deletion once removed 15 tests
  while the suite still passed; compare test counts against the previous log.
