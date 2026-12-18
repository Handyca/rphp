# rphp vs OpenLiteSpeed 1.9.3 + online baselines (updated 2026-10-27)

Two comparisons:

1. **rphp vs OpenLiteSpeed 1.9.3**, on this machine, driven by the *identical*
   client, with no configuration changed on either side. This is the
   defensible one.
2. **rphp vs published online figures** (nginx + PHP-FPM, actix, …). These are
   context, not a win claim — different hardware, different clients. The
   sourced numbers are in `ONLINE_BASELINES.md`.

---

## 1. rphp vs OpenLiteSpeed 1.9.3 — same box, same client

**Method.** 16-core Linux box, loopback. One client: 12 **processes** × 8
keep-alive connections (96 connection slots), exactly 12,000 measured requests
after exactly 6,000 warm-up requests per case. The client is multi-process because a single Python process is
GIL-bound and would cap the measurement below the servers' capacity —
measuring the client instead of the server. **Every case is driven by the
same client code.** The cases are run 3 times with the case order
**alternated** and the **median** is reported,
so machine drift hits every case equally.

**No server configuration is changed for the comparison.** The reference
server is the stock OpenLiteSpeed 1.9.3 install in
an isolated OpenLiteSpeed 1.9.3 server root with LSCache enabled (the
configuration it ships and that the earlier cache comparison used). The only
difference between the two paths is the **request**:

| path | request | effect |
|---|---|---|
| cached | `GET /bench_cache.php` (fixed URL) | served from the cache on both servers |
| PHP | `GET /bench_cache.php?c=<unique>` | a guaranteed cache MISS on both servers, so **PHP runs on every request** |

A unique URL per request is the honest way to force the PHP path: it is a
miss on any cache, and it needs no configuration change on either side. Every
phase now includes a process nonce, case, round, and phase in the query string,
so an OLS cache entry from an earlier run can never turn a later PHP request
into a hit.

### Results before the async-cache fix (2026-10-26)

| case | req/s (median) | rounds | front CPU/req |
|---|---:|---:|---:|
| `ols-cached` (OLS 1.9.3 + LSCache) | 19,437 | 16,357 / 19,437 / 19,751 | — |
| **`r-php-cached`** (blocking front, 32 primer workers) | **26,216** | 24,358 / 26,216 / 26,351 | 68 µs |
| `r-php-async-cached` (async front, same pool) | 10,286 | 9,042 / 10,286 / 10,549 | 268 µs |
| `r-php` (blocking front, PHP every request) | 18,565 | 17,501 / 18,565 / 20,503 | 132 µs |
| `r-php-async` (async front, PHP every request) | 13,677 | 13,540 / 13,677 / 13,845 | 227 µs |
| `ols` (true PHP misses) | **did not complete** | LSAPI deadlock/timeouts | — |

- **Cached path, blocking rphp / OLS = 1.35×.**
- **Cached path, async rphp / OLS = 0.53×.** The async PHP path currently
  enters admission and `spawn_blocking` before the shared backend discovers the
  cache hit; avoiding that hop is the clearest remaining async-cache
  optimization.
- No honest PHP-throughput ratio is reported. With true misses, OLS logs all 10
  configured LSAPI children busy followed by `possible dead lock`; at only 10
  concurrent requests the clients time out, and the 96-connection comparison
  likewise fails during warm-up. Both rphp fronts complete the same 96-slot
  true-miss workload with zero response failures.

### Async-cache fix: alternating binary A/B + OLS (2026-10-27)

The old async hit path unnecessarily acquired a PHP execution permit, entered
`spawn_blocking`, copied the request multiple times, parsed it a second time,
and checked the script filesystem before consulting the response cache. A
first pass removing admission/copies but retaining the filesystem thread hop
showed no consistent speed gain; varying runtime thread count also did not
help. The decisive change was a fully in-memory hit path after the full request
gate, with one shared cache-policy helper and response renderer. Misses keep
the existing bounded PHP backend and filesystem checks.

**Explicitly approved cache policy:** async cached responses remain valid until
expiry/purge, including the existing configured stale window. Deleting a script
or replacing it with a symlink does not revoke bytes already cached; purge on
deployment when immediate invalidation is required. After purge/expiry, the
unchanged miss path still enforces 404/403 and document-root containment.

Same exact-count client: 12 processes × 8 connections, 6,000 warmup and 12,000
measured requests, three alternating rounds. Old and new binaries both used
32 primer workers and default runtime settings. Each case was primed
sequentially and required a confirmed cache HIT before the burst. These are
new same-session measurements, not ratios against the older table:

| case | median req/s | rounds (execution order) | front CPU/request |
|---|---:|---:|---:|
| async before | 8,692 | 10,023 / 8,692 / 8,211 | 321 µs |
| **async in-memory hits** | **24,022** | **24,022 / 24,346 / 23,030** | **47 µs** |
| OLS 1.9.3 LSCache | 18,946 | 18,946 / 23,448 / 14,462 | — |

**New / old = 2.76×; new / OLS median = 1.27×.**

**Client-ceiling correction (2026-10-27).** The rates above were measured with
12 client processes. Re-running the *same* server at the same 96 connections
with 24 client processes raised cache-hit throughput from **32.2k to 52.3k
req/s**, so the absolute 24k figures are **client-limited** and understate the
server. The before/after and rphp/OLS *ratios* remain comparable because every
case used the identical client, but no absolute rate here should be read as a
server maximum. Future runs must use at least 24 client processes and >=96k
measured requests per phase.

The PHP-miss path, by contrast, is genuinely server-bound: 16.3k / 15.9k /
16.2k req/s at 12x8, 24x4 and 24x8 client shapes, at ~210-216 µs front CPU per
request. That is the remaining real bottleneck, not the cache-hit path.

### PHP-miss investigation (2026-10-27)

Three candidate causes were measured and rejected:

| change | result |
|---|---|
| Non-blocking read/write fast paths + reusable response buffer | 0.965x / 0.993x, within noise |
| Reuse the gate's parsed request; drop the bodyless MemConn copy | 0.973x, within noise |
| Async worker dispatch instead of `spawn_blocking` | not implemented: sharing the pool socket with the sync front needs a per-request `fcntl` mode switch (2 syscalls), trading a futex pair for a futex pair |

What the measurements *do* show:

- Front CPU splits 65 us user / 156 us system per miss, versus 15/25 for a
  cache hit. The cost is kernel work and handoffs, not parsing.
- The whole process tree uses only **~4 of 16 cores** at ~9.7k req/s, so the
  box is not CPU-saturated.
- A single worker serves one request in **1.07 ms** (primer) / 1.93 ms (exec),
  and embedded PHP in 1.78 ms. With 32 workers the ideal ceiling is
  ~32 / 1.07 ms = ~30k req/s, but measured throughput is ~9.7k: the workers
  spend most of their 3.3 ms slot waiting, not computing.

So the miss path is **latency/contention-bound in the worker round trip**, not
bound by front-end parsing, copying, or thread-pool admission. The earlier
claim that the IPC framing was JSON was also wrong: `rphp-ipc` is already a
binary `[u32 len][payload]` frame written in a single syscall. Closing this gap
needs worker-side work (request batching or a persistent-connection protocol),
which is a design change, not a micro-optimization.

Kept from this pass: the parsed-request reuse. It measured neutral but strictly
removes duplicate work and adds no retained state. Front CPU/request dropped
about 85%. OLS varied substantially across rounds, so this supports the local
fixture result rather than a general deployment win. No client-ceiling control
was run for this A/B. The saved old binary SHA-256 was
`957b8676acfb3ce43df9c9404b917701f118b2244ff8680576392d08a4deb2df`.
Raw A/B output and the final capacity report are retained in
`results/async-cache-20261027/`.

Fifteen new regression tests cover admission and blocking-pool bypass, request
validation, auth/private partitions, variants, query/host isolation, 304/stale,
purge/expiry and filesystem fallback, pipelining, HSTS, renderer byte parity,
and actual EOF after explicit close or HTTP/1.0. The final all-feature workspace
run passed **264 tests**, and the all-target release build had zero warnings.
An earlier run hit an unrelated one-second QUIC certificate-validity race;
the final run was clean. The connection future is 1,504 bytes. A cache-enabled
10k established-connection probe retained 10,000/10,000, passed 16/16 liveness
checks, and completed 4,000 unique-query PHP requests with zero failures. Main
RSS grew 22.8 MiB (2.3 KiB/connection, including blocking-pool warmup).

### A note on how easy it is to get these numbers wrong

Several earlier figures were invalid. The harness review found three independent
ways to get a plausible but wrong result:

- The worker pool's children are **not** reaped when the server is
  `SIGKILL`ed — `WorkerPool::drop` runs `shutdown()`, but a signal-kill
  never runs `Drop`. The harness killed only the parent, so every measurement
  left N worker processes behind, eating CPU. The load average reached
  **83.66** and the numbers degraded monotonically across rounds.
- The reference server's `lsphp` children need a long warm-up: **17 ms per
  request cold, 0.77 ms warm**. Measuring it without a warm-up measures
  PHP's first-request compile.
- PHP query tags used to repeat across rounds and process invocations. OLS
  correctly changed the first request from `miss` to `hit`; later rounds called
  those cache hits "PHP" and produced the former ~21k req/s result.
- `--n 6000` was split only across processes, then sent independently on every
  connection, so it actually generated 48,000 requests. Request counts are now
  split exactly across all process × connection slots, including remainders.
- Restarting OLS can leave an orphaned `lsphp` parent and children holding the
  old Unix socket. The comparison checks/removes that stale isolated pool before
  treating a run as valid.

These harness defects are fixed or explicitly detected by
`compare_servers.py --self-test`. **Treat every older OLS PHP ratio in this
document as void.**

---

## 2. The online baselines

Full table with sources in `ONLINE_BASELINES.md`. The three most useful:

| published figure | source | comparable to ours? |
|---|---|---|
| nginx + PHP-FPM, `pm=static max_children=64`, PHP 8.4 NTS, keep-alive, unix socket: **15 305 req/s** | [frankenphp discussion 1981](https://github.com/php/frankenphp/discussions/1981) | closest in *shape*; `wrk -t8 -c8`, hardware unstated |
| php-fpm **267 441 req/s** @ 4096 conns / ~62 cores vs actix **2 775 120 req/s** / 154 MiB | [http-arena php-fpm](https://http-arena.com/frameworks/php-fpm/), [actix](https://http-arena.com/frameworks/actix/) | same harness, so the ~10× throughput and ~25× memory ratios are apples-to-apples; the machine spec is unpublished |
| nginx: **"10 000 inactive HTTP keep-alive connections take about 2.5M memory"** (~250 B/conn) | nginx docs (see `ONLINE_BASELINES.md`) | **the most important one for our 10 000-connection target** |

**Where rphp lands.** The current measured PHP paths are 18,565 req/s for the
blocking front and 13,677 req/s for the async front on this 16-core host with
32 primer workers. The published PHP-FPM figures are 15 305 req/s on an unstated
machine, and 4 300 req/s/core in the 62-core harness. So our per-core PHP
throughput is **plausible but not impressive** — the public numbers do not
support a claim that rphp beats nginx+PHP-FPM per core, and they do not
contradict it either (different scripts, different clients, and the
`http-arena` numbers are for a trivial script).

**The published architecture lesson we have not yet applied.** In every
published PHP stack, the *front* holds the idle keep-alive connections and
PHP-FPM's `pm.max_children` bounds concurrent **requests** — php.net defines
`pm.max_children` as "the limit on the number of simultaneous requests that
will be served". So 10 000 idle connections with 16 busy PHP workers is a
normal, documented combination for nginx+FPM. It is **impossible for a
front that needs one thread per connection**.

---

## 3. The decisive gap: connection capacity (measured, not cited)

Connections are the other half of the comparison. Established HTTP keep-alive
probes on the same host produced:

| server | established / requested | liveness | incremental RSS | configured idle timeout |
|---|---:|---:|---:|---:|
| **OpenLiteSpeed 1.9.3** | **10,000 / 10,000** | 16/16 | **86.5 MiB tree delta (8.9 KiB/conn)** | 5s |
| **rphp async** | **10,000 / 10,000** | 16/16 | **20.6 MiB tree/main delta (2.1 KiB/conn)** | 60s |

OLS reached its configured `maxConnections 10000`; rphp used an auto cap of
10,096. The OLS measurement sums its event-process tree RSS; the rphp tree
delta matched the main-process delta because the PHP workers were already
warm. RSS is not PSS, but within each run the before/after delta is direct.

The older blocking-front result remains useful as an architecture contrast:
it accepted 6,000 sockets, but its fixed thread pool still has a starvation
cliff:

rphp *accepts* 6 000 idle connections too — the cap is not what stops it.
What stops it is the **thread count**, and that has a cliff:

```
   100 idle conns -> new request served: True in     44.3 ms
  1000 idle conns -> new request served: True in      0.7 ms
  1024 idle conns -> new request served: True in   3929.5 ms   <- the cliff
  2000 idle conns -> new request served: True in   3958.5 ms
```

**At exactly 1 024 idle connections a new request takes 3.9 seconds instead
of 0.7 ms.** The blocking front gives every connection a worker thread and
keeps it while the connection waits for its next request, so 1 024 idle
connections occupy the whole server. 1 024 is where `resolved_threads()`
clamps (`max_conns.clamp(8, 1024)`).

This is the trap flagged earlier in this session: raising `RPHP_MAX_CONNS`
above 1 024 silently restores the starvation. It is fixed at the default cap
(64 threads for 64 connections) and reappears at the clamp.

**So the honest summary of the 10,000-connection target:** both async/event
fronts retain 10k established sockets, but rphp used about one quarter of the
incremental RSS in these runs. rphp's blocking front still has a
thread-per-connection starvation ceiling. On PHP misses the current OLS
reference configuration fails under concurrency, so only the cache-hit rate is
a valid numeric head-to-head.

### Async HTTP/1.1 front verification (2026-10-26)

This is a capacity check of the Tokio front, not an OLS comparison. The release
`serve_async` binary was rebuilt with `async-http,php-embed,worker-pool`. The
probe now has two explicit idle modes: raw/requestless sockets and
`--prime-idle`, which completes one `/healthz` response on every socket before
holding it. The latter proves established HTTP keep-alive capacity while using
the normal 5s first-header and 60s keep-alive-idle timeouts; it does not weaken
slowloris protection just to keep the benchmark alive.

The original memory pass reduced the connection future from roughly 7 KiB to
**1,128 bytes** (now **1,504 bytes** with the cache-hit path) by
moving 2 KiB/4 KiB read scratch arrays off await-crossing state, copying only
the scalar connection config, making the peer string lazy, and trimming only
abnormally large retained request buffers.

| measurement | before | optimized + bounded admission |
|---|---:|---:|
| established keep-alive requested / retained | 10 000 / 10 000 | **10 000 / 10 000** |
| connect / prime / sampled-liveness failures | not measured / — / 0 | **0 / 0 / 0** (16/16 live) |
| main RSS growth per held connection | **8.4 KiB** | **1.8–2.1 KiB** |
| representative main RSS after 10k established idle | 91.3 MiB (raw sockets) | **29.8 MiB** (32-worker primer) |
| PHP load while all 10k remain held | 4 000 / 4 000 | **4 000 / 4 000** |
| failures / reconnects | 0 / 0 | **0 / 0** |
| representative PHP throughput | 12 620 req/s (historical run) | **6 451 req/s** (32 workers, primer, only 32 load connections) |

The throughput rows are capacity-smoke observations, not an A/B performance
claim: the historical and current runs used different worker/admission builds,
and the historical 12,620 req/s result has not been reproduced. The repeatable
post-admission worker sweep below is the sizing evidence.

The process tree contains the server, primer, and PHP workers; summed RSS counts
shared pages once per process and is not PSS. This establishes that the current
build holds 10k established HTTP keep-alive connections while serving PHP on
this host. It is not a soak, TLS, external-network, or 10k-simultaneous-PHP
test. Use `benchmarks/cache_vs_lscache/async_http_probe.py --prime-idle` to
reproduce it.

#### Async PHP admission and worker sizing

The async front now has two shared FIFO bounds: at most N PHP request bodies
are buffered and at most N blocking PHP dispatches run (N is 1 for embedded PHP
or the configured pool size). One `RPHP_PHP_ADMIT_TIMEOUT_MS` deadline covers a
body request's body-slot and execution-slot waits; expiry returns 503 with
`Retry-After: 1`. A body read also has one total deadline, so slow uploads cannot
hold every body permit indefinitely. The admission ticket is owned by the
blocking closure, so disconnecting a client cannot release capacity while PHP
is still running.

Primer-mode sweep on this 16-core host: 16 client processes × 8 keep-alive
connections, 12,800 cache-miss PHP requests per run, three rounds with the
worker order reversed in round two. All 268,800 requests succeeded:

| PHP workers | median req/s | three-round range |
|---:|---:|---:|
| 4 | 5,787 | 5,205–5,901 |
| 8 | 8,984 | 8,703–9,039 |
| 12 | 10,292 | 9,860–10,907 |
| 16 | 11,004 | 10,617–11,197 |
| 20 | 11,650 | 10,999–11,717 |
| 24 | 11,502 | 11,339–11,604 |
| 32 | 12,170 | 11,404–12,342 |

The probe originally summed each client connection's maximum latency, producing
impossible aggregate maxima. After fixing the aggregation to use `max()`, the
three finalists were repeated for three rounds with the same 128-connection
load:

| workers | median req/s | range | average latency | max latency | tree CPU/request |
|---:|---:|---:|---:|---:|---:|
| 16 | 10,490 | 10,455–11,008 | 8.91 ms | 29.97 ms | 490 µs |
| **20** | **10,730** | **10,110–10,776** | **8.62 ms** | **36.08 ms** | **477 µs** |
| **32** | **12,899** | **11,745–14,661** | **6.64 ms** | **27.89 ms** | **393 µs** |

**Recommendation:** use **32 primer workers for peak throughput on this exact
fixture/load**, where it was the fastest measured configuration. Use **16–20**
as the lower-memory knee: most of the scaling gain is already present there,
and the best count will move with script CPU/I/O behavior and offered
concurrency. The 10k capacity run intentionally used only 32 active load
connections and reached 6,451 req/s; it is a connection-capacity check, not a
substitute for the 128-connection sizing sweep. Keep the explicit 64-worker
maximum: even the peak measured setting is half that limit, so a segmented idle
mask would add implementation risk without evidence of value.

A separate overload run used 1,024 simultaneous requests to a 100ms PHP script,
8 workers, and a 200ms admission deadline. It returned 90 successful responses
and 934 intentional 503 responses; the main process added only 8 threads during
load. This is the expected bounded-overload behavior: queue briefly, then shed
work, rather than creating one blocking waiter per connection.

---

## 4. What is still weak on the front's side

The pre-fix identical-client run measured **132 µs of front CPU/request** for
blocking PHP and **68 µs** for blocking cache hits, versus **227 µs** and **268
µs** respectively on the async front. The async cache inversion is especially
clear: a cache hit costs more front CPU than an async PHP miss because it still
passes through admission, blocking-task scheduling, and the synchronous backend
path before discovering the hit. Moving cache lookup/rendering ahead of that
hop was the highest-confidence improvement and is now implemented above. The
remaining miss-path work (PHP IPC, backend validation/copies, coalescing/store)
still runs off-thread and is not eliminated by the cache-hit fix.

The known contributors, in the order they should be attacked:

1. The **IPC round-trip** to the worker process (write frame, read frame,
   decode). Saturated worker dispatch now parks on a condition variable rather
   than polling every millisecond, with one wake per freed slot rather than a
   broadcast herd. The remaining async PHP cost still needs profiler evidence.
2. The **cache store** on every miss (a clone of the headers and body, plus
   the cache's own locks).
3. The remaining **futex contention** on the shared locks (the cache, the
   metrics — the metrics one is already lock-free).

## 5. Caveats

- Loopback, single host, one configuration. No soak test, no memory-leak
  proof, no external audit.
- The reference server is OpenLiteSpeed 1.9.3 with the benchmark's existing
  10-child `lsphp` configuration and LSCache enabled. A different LSAPI setup
  could avoid the observed deadlock; this result describes this instance, not
  every OLS deployment.
- The client is a Python multi-process harness. All completed cases use the
  same exact request count and concurrency, but no separate client-ceiling run
  accompanies this particular comparison.
- The online figures come from different hardware and different clients.
  They are context, not a head-to-head.


---

## Production-hardening pass (2026-10-27)

### Transport and lifecycle fixes

| Defect | Fix | Evidence |
|---|---|---|
| PHP never executed over HTTP/2 | h2 PHP targets now run the real backend, with shared admission and cache | live `curl --http2-prior-knowledge`: `GET -> GET\|\|/echo.php?a=1`, `POST -> POST\|hello-h2\|/echo.php?b=2` |
| PHP never executed over HTTP/3, and every h3 request was 400 | h3 rebuilt its synthetic head with CRLF (it used bare LF, which the gate rejects) and now dispatches PHP with `Content-Length` for uploads | compiles under `http3`; head builder shared with h2 |
| HTTP/2 and HTTP/3 eagerly built the blocking front's thread pool | both now use `Server::new_async` | build/test |
| `SIGKILL` left every PHP worker (and its OPcache) orphaned | `PR_SET_PDEATHSIG` + `getppid` fork-race re-check on the exec worker and every forked primer child | measured: 4/4 exec workers and 5/5 primer processes die with the server, 0 survivors |

### Bounded soak (`soak.py`)

| mode | duration | requests | failures | rate | RSS | fds |
|---|---:|---:|---:|---:|---:|---:|
| cache | 95 s | 2,316,333 | **0** | 24,378 req/s | 8.8 → 9.0 MiB (+0.1) | 24 → 24 |
| PHP miss | 65 s | 847,558 | **0** | 13,037 req/s | 8.8 → 10.7 MiB (+1.9) | 24 → 24 |

Both runs are flat after warm-up: no RSS slope and no descriptor growth. This is
a bounded stability check, not a multi-hour soak.

### Remaining blocker: TLS on the async front

Not implemented. The async hot path waits on `TcpStream::readable()` and reads
with `try_read`, holding no buffer across an await — that is what produced the
1.8–2.3 KiB idle cost. A TLS stream cannot do `readable()` and needs a decrypt
buffer held across the await, so supporting TLS means reintroducing per-connection
buffered read state. That is a deliberate design trade, not a patch, and it should
be decided before code rather than after.


### 4-core budget measurements (2026-10-30)

The host advertises 16 CPUs, but the *test budget* is 4 cores. The whole run
(server, PHP workers and client) was pinned with `taskset -c 0-3`; the client
therefore competes for the same four cores and these numbers understate a server
that owns the cores.

| pool | cache hits | PHP miss | front CPU/req (hit / miss) |
|---:|---:|---:|---|
| 2 | 18,549 | 7,485 | 28 / 140 µs |
| 3 | 20,748 | 9,115 | 25 / 110 µs |
| 4 | **21,681** | 11,586 | 28 / 88 µs |
| 6 | 21,131 | **12,338** | 27 / 82 µs |
| 8 | 20,812 | 10,542 | 30 / 92 µs |

Guidance for a 4-core deployment: **pool 4–6**. Six workers is the PHP-miss
knee; eight oversubscribes and *lowers* throughput (12,338 → 10,542). Cache-hit
throughput is flat from 4 workers up, so cache-heavy deployments should stay at
4. Never size the pool by the advertised CPU count when a cgroup quota is lower.

Reproduce with:

    taskset -c 0-3 python3 compare_servers.py --cases r-php-async-cached,r-php-async \
        --workers 4 --n 4000 --warmup 400 --procs 4 --conns 2 --rounds 1
