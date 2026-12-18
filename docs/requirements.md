# rphp — requirements

Status: living document. Every number here is measured on one 16-core host and
reproducible with the harnesses in `benchmarks/`. Where a claim is not
backed by a measurement, it says so.

---

## 1. Who this is for

**Primary:** an operator running PHP applications who needs **many concurrent
connections** on **modest CPU**, and who is willing to run a Rust front end
instead of nginx + PHP-FPM, Apache, or OpenLiteSpeed.

Concretely, the person this was built for:

- serves PHP (a handful of long-lived apps, not a shared host with thousands of
  tenants);
- has a connection-heavy workload — keep-alive API clients, mobile clients
  holding idle sockets, SSE/WebSocket-adjacent traffic — where the number of
  *open* connections is much larger than the number of *executing* requests;
- cares about memory per idle connection, because the bill and the OOM killer
  both scale with it;
- wants bounded behaviour under overload instead of a collapse.

**Secondary:** someone integrating PHP into a Rust service (the engine and the
worker protocol are reusable crates: `r-php`, `rphp-ipc`, `rphp-lsapi`,
`rphp-cookie`, `rphp-supervisor`).

**Not for:** shared hosting with per-tenant isolation, PHP-FPM drop-in
replacement (`fastcgi_pass` is not implemented), or anyone who needs the
extension surface of a ZTS build.

---

## 2. What it is

A Rust HTTP server with four ways to execute PHP, one response cache, and four
transports:

| Piece | State |
|---|---|
| Blocking front (thread pool, HTTP/1.1) | working, 1,024-thread cliff |
| Async front (Tokio, HTTP/1.1) | working, 10k connections verified |
| Async front + TLS (`async-tls`) | working, rustls/ring, ALPN `h2` |
| HTTP/2 (`http2`) | working, executes PHP |
| HTTP/3 (`http3`) | working, verified live (GET, 404, PHP GET/POST) |
| PHP via worker processes (`worker-pool`) | production path |
| PHP embedded in-process (`php-embed`) | single serialized NTS runtime |
| PHP via LSAPI | blocking front only |
| Response cache | variants, private partition, stale window, coalescing |

**What it is not:** a PHP runtime. PHP itself is unmodified upstream PHP (8.3.31
here), either embedded as a library or run as supervised worker processes.

---

## 3. Why it exists

### The problem

A PHP front end that gives every connection a thread has a hard ceiling. On this
host the blocking front accepted 6,000 idle connections, but at exactly **1,024**
idle connections a new request took **3.9 seconds** instead of 0.7 ms — the
thread pool had been consumed by sockets that were not doing anything. Raising
`max_conns` did not help; it moved the cliff.

Meanwhile the *actual* PHP concurrency needed is small: a pool of 4–6 workers
saturates four cores. The mismatch is the point: **connections and executions
are different resources and must be bounded separately.**

### The design consequence

1. An async task owns each socket for its whole life (cheap to park).
2. PHP executes in a fixed set of OS processes.
3. Admission bounds *bodies* and *executions* independently, so uploads cannot
   eat execution slots and executions cannot multiply with connections.
4. The cache is consulted before admission, because a cache hit executes nothing.

### Why Rust

- No GC pauses in the front.
- The front is small (~1.5 KiB of future state per idle connection) and the
  memory is predictable.
- Process-per-worker keeps PHP's non-thread-safe model intact, with no ZTS.

---

## 4. How it works

```
client ──TLS(rustls)──┐
                      ├─ async task per connection (Tokio)
client ──plaintext────┘        │
                               ├─ 1. read + validate head (one gate, all transports)
                               ├─ 2. PHP target?
                               │     ├─ cacheable bodyless GET → probe cache
                               │     │     ├─ HIT  → render in-memory, no admission
                               │     │     └─ MISS → admission
                               │     └─ admission → body slot → read body (one deadline)
                               │            → execution slot → dispatch
                               ├─ 3. dispatch: spawn_blocking → PHP backend
                               │     ├─ worker pool: binary IPC over socketpair
                               │     ├─ embedded: single NTS thread, bounded queue
                               │     └─ LSAPI: upstream socket
                               └─ 4. write response, drain, next request
```

**Resource bounds**

| Resource | Bound | Default |
|---|---|---|
| Open connections | `max_conns` | 64 (10,096 in the capacity probe) |
| Buffered request bodies | body slots = pool size | — |
| Concurrent PHP executions | execution slots = pool size | 4 |
| PHP worker processes | 1..=64 (u64 idle mask) | 4 |
| Queue wait | `php_admit_timeout` | 5 s |
| Body upload | `body_timeout` (one total deadline) | 30 s |
| Head | `header_timeout` / `idle_timeout` | 5 s / 60 s |

Overload behaviour is explicit: queue briefly, then `503` + `Retry-After: 1`.

**Cache validity (approved policy).** Cached bytes stay authoritative until TTL
expiry (including the stale window) or an explicit purge — even if the script is
deleted or replaced. Deployments that need immediate invalidation must purge.
See `docs/decisions/0001-cache-hit-validity.md`.

**Failure semantics**

| Situation | Answer |
|---|---|
| Queue deadline | `503` + `Retry-After: 1`, close |
| PHP execution timeout | `504` |
| Worker crash / decode error | `502` |
| Malformed head | `400` / `413` / `431`, close |
| Backend unreachable (WebSocket) | `502` before the `101` |

---

## 5. Measured behaviour (4-core budget)

Pinned with `taskset -c 0-3`; server, workers and client share those cores.

| pool | cache hits | PHP misses | front CPU/req (hit/miss) |
|---:|---:|---:|---|
| 2 | 18,549 | 7,485 | 28 / 140 µs |
| 3 | 20,748 | 9,115 | 25 / 110 µs |
| 4 | **21,681** | 11,586 | 28 / 88 µs |
| 6 | 21,131 | **12,338** | 27 / 82 µs |
| 8 | 20,812 | 10,542 | 30 / 92 µs |

- **Sizing rule: pool 4–6 on four cores.** Eight oversubscribes and *lowers* PHP
  throughput. Never size from the advertised core count when a quota is lower.
- **10,000 / 10,000** established keep-alive connections retained, 16/16
  liveness checks, ~2.3 KiB RSS per connection.
- Bounded soak: cache 2.32M requests / 0 failures / +0.1 MiB RSS; PHP 848k / 0
  failures / +1.9 MiB (pool warm-up). No fd growth.

## 6. Known limits

- PHP miss throughput is worker-round-trip bound (~1.07 ms per request on a
  primed worker), not front-end bound. Front-end micro-optimizations measured
  neutral.
- Client-side ceilings: a 12-process Python client caps near 32k req/s; 24
  processes reach 52k for cache hits. Absolute numbers are only comparable
  within one client shape.
- Async LSAPI is not implemented; the async front answers 503 for `.php` when
  only LSAPI is configured (it cannot drive that backend).
- No multi-hour soak, no external security audit.
