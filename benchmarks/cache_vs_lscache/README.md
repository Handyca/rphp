# rphp response cache vs OpenLiteSpeed 1.9.3 LSCache

This benchmark answers the question the sibling `embed_vs_lsapi` benchmark
cannot: **does rphp's response cache match or beat LiteSpeed's LSCache?**

`embed_vs_lsapi` compares rphp's embedded PHP engine against a *replay of a
captured lsphp packet*. It says nothing about the cache. This harness runs
both servers for real, against the same PHP script, and measures the cached
response path.

## The three modes

| mode | server | cache |
|---|---|---|
| `ols-lscache` | OpenLiteSpeed 1.9.3, isolated SERVERROOT, real `lsphp` over LSAPI | LSCache enabled (cache-hit path) |
| `rphp-hit` | rphp, embedded PHP | `RPHP_CACHE_ENABLED=1` (cache-hit path) |
| `rphp-miss` | rphp, embedded PHP | cache disabled (every request runs PHP) |

`rphp-miss` is the control: it is what the same server costs without a cache,
so the gap between `rphp-hit` and `rphp-miss` is the cache's own contribution.

## Prerequisites

### 1. The OLS side must have LSCache enabled

LSCache ships disabled. In `$OLS_ROOT/conf/httpd_config.conf` (where `OLS_ROOT` is your isolated OpenLiteSpeed 1.9.3 server root), the
`module cache` block must read:

```
module cache {
    ls_enabled          1
    ...
    enableCache         1     # <-- must be 1, ships as 0
    expireInSeconds     3600
    ...
}
```

The harness **verifies** this at startup by reading OLS's own
`x-litespeed-cache` response header and printing it. If the second request
does not report `hit`, the run prints a warning and the OLS column is *not* a
cache-hit number — the comparison would be void.

### 2. Start the isolated OLS instance

The pre-existing 1.9.1 install at `/usr/local/lsws` (ports 80/443/7080) is
untouched. The isolated 1.9.3 SERVERROOT listens on 127.0.0.1:18088:

```
cd "$OLS_ROOT/bin"
export OLS_PID_FILE="$OLS_ROOT/tmp/lshttpd.pid"
./litespeed
```

It auto-starts `lsphp` over the LSAPI unix socket at `tmp/lsphp.sock`.

### 3. The fixture

`bench_cache.php` in the shared docroot
(`$OLS_ROOT/Example/html/`) emits a
deterministic body and explicit public cache directives, so both caches can
store it:

```php
<?php
header('Content-Type: text/plain');
header('Cache-Control: public, max-age=300');
echo "BENCH-CACHE-BODY-V1\n";
echo str_repeat('x', 512), "\n";
```

Both servers serve the same file from the same docroot, and the harness
byte-compares every response against the first (reference) response. A
mismatch is a counted failure, never a silent pass.

### 4. Build the rphp binary

```
# From the repository root
cargo build --release -p rphp-server --features "php-embed" --example serve
```

## Running

```
python3 bench.py --seq 4000 --conc-total 16000 --rounds 3 --keep-alive --procs 4
```

| flag | meaning |
|---|---|
| `--keep-alive` | reuse one persistent connection per worker. Without it the benchmark measures the client's TCP setup cost instead of the server's request handling. |
| `--procs N` | split the concurrent phase across N client processes. A single Python process is GIL-bound and would cap the measurement *below* the servers' capacity. |
| `--path` | benchmark a different path (e.g. a static file, as a control). |
| `--skip-ceiling` | skip the client-ceiling control measurement. |

## Comparing two rphp builds (A/B)

`bench.py --serve-bin <path>` benchmarks a specific `serve` binary, so two
builds can be compared with the same harness:

```
./ab.sh /path/to/serve_BASELINE /path/to/serve_OPTIMIZED 5
```

`ab.sh` alternates between the two binaries (A, B, B, A, …) so machine
drift affects both equally, and reports the median over the iterations.
`ab_static.sh` does the same for the static path (`--path
/static_bench.txt`).

## Reading the results

**The client ceiling is the key to interpreting the numbers.** Every phase
reports the rate this client sustains against a no-work responder
(`noop_responder.rs`), measured through the *same* code path — same worker
count, same process count, same keep-alive handling. A server cannot be
measured faster than the client can ask.

- a mode **at** the ceiling is client-limited, not server-limited;
- a mode **below** the ceiling is server-limited, and the comparison between
  modes is meaningful.

The responder is a standalone Rust binary rather than a Python one on
purpose: a Python responder is slower than the servers under test and would
measure the responder instead of the client.

The cache state of every response is recorded and reported per mode
(`x-litespeed-cache` for OLS, `X-Cache` for rphp), so a mode that claims to
be a cache hit can be verified from the transcript.

## Caveats

- Loopback client on the same host; client CPU and kernel TCP costs are in
  every mode.
- rphp's cache is in-process memory; OLS LSCache stores entries on disk/shm.
  This measures the served-response path, not the storage medium.
- No soak test, no memory-leak proof, no external security audit.
- The numbers are single-host, single-configuration. They do not establish
  production readiness.

## Concurrency ceiling (`concurrency_probe.py`)

`concurrency_probe.py` measures how many connections the server serves at
once, and — more importantly — whether *idle* keep-alive connections starve
new ones.

```
python3 concurrency_probe.py 18999
```

It reports two different things, because the server has two different limits:

| limit | what it means | default |
|---|---|---|
| `RPHP_MAX_CONNS` | connections open at the same time; over the cap the socket is closed with **no HTTP response** | 64 |
| `RPHP_THREADS` | connections **processed** in parallel; a keep-alive connection keeps its thread while it waits for the next request | derived from `RPHP_MAX_CONNS` |

The second limit is why the thread count has to cover the connection cap. With
fewer threads than the cap, idle keep-alive connections occupy the server and
a new client waits for the idle read timeout:

```
 8 idle keep-alive conns -> new request took  5048.9 ms   (8 threads, before the fix)
 8 idle keep-alive conns -> new request took     0.7 ms   (threads cover the cap)
```

## Worker-pool scaling (`worker_scaling.py`)

How much throughput does one more PHP worker buy? Measures the **cache-miss**
path (every request runs PHP), because the cache-hit path does not involve
PHP at all.

```
python3 worker_scaling.py --n 4000 --procs 8 --conns 4
```

| model | workers | req/s |
|---|---|---|
| exec | 4 / 8 / 16 | 5777 / 9084 / 12412 |
| primer | 4 / 8 / 16 | 7224 / 12110 / 16282 |

- **exec** — N independent `rphp-worker` processes, each with its own OPcache.
- **primer** — ONE primer process that initialises PHP + OPcache and forks N
  children that inherit the shared OPcache segment. Same parallelism, one
  copy of the OPcache instead of N, and **~25-30 % faster** in practice.

The client is several **processes**, not threads: a single Python process is
GIL-bound and caps at ~3.3k req/s, below the server's capacity, which would
measure the client instead of the server.

`RPHP_MAX_CONNS` is passed through from the environment — the default (64)
becomes the binding limit before the workers do.

## The front's own cost (`front_cpu.py`)

Measures the **front process's** CPU per request (from `/proc/<pid>/stat`),
split into user and system time, over three phases against the same server:
a static file, a cache HIT, and a cache MISS (PHP through the worker pool).

```
python3 front_cpu.py --workers 16 --n 8000 --conns 16
```

It answers "is the front the bottleneck, or is it the backend?" — at these
concurrency levels the answer is the backend.

## PHP backend scaling (`backends.py`, `parallel_check.py`)

The cache comparison above measures the **cache-hit** path, where PHP is not
involved at all. Two further harnesses measure the **cache-miss** path, where
PHP actually runs.

### `parallel_check.py` — does the backend run PHP in parallel?

Each request asks PHP to sleep for a fixed time, and several requests are
issued at once. If the backend is parallel, N concurrent requests take about
one sleep; if it is serialized, they take N sleeps. The measurement is
independent of client throughput, so it is not subject to the client ceiling.

```
python3 parallel_check.py
```

```
each request sleeps 200 ms in PHP; 4 requests at once

embedded PHP (1 NTS thread)      wall     809 ms  (serialized would be ~800 ms)
worker pool (4 processes)        wall     217 ms  (parallel ~200 ms)
worker pool (8 processes)        wall     205 ms  (parallel ~200 ms)
```

The embedded engine is one NTS thread, so PHP executions serialize by
construction — 809 ms for four 200 ms sleeps. The worker pool runs N
independent PHP processes, so the same four requests take ~205 ms. The
worker pool's dispatch used to be serialized by a mutex held across the whole
PHP execution, and it used to answer `502` whenever every worker was busy;
both are fixed (see `../../docs/current-state.md`).

### `backends.py` — cache-miss throughput per backend

Every request uses a **distinct query string**, so the response cache never
serves a hit and the measurement is PHP execution throughput.

```
python3 backends.py --n 3000 --workers 8
```

This harness is **client-limited**: the Python client is GIL-bound in a
single process, so all backends converge on the same ceiling (~2.7k req/s)
and the numbers do **not** rank the backends. Use `parallel_check.py` for
that; use `bench.py --procs N` when a client-ceiling-free rate is needed.

