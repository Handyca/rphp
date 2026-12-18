# Online baselines for PHP web-server throughput and connection capacity

Collected 2026-10-22. Every figure below is tied to a URL in the table. Where a
figure could not be verified, it is listed under "What could not be verified"
instead of being guessed.

Purpose: give the local rphp measurements (16-core loopback, keep-alive,
multi-process Python client; 16 workers, primer/shared-OPcache ≈ 16k–19k req/s;
exec model ≈ 12.4k req/s; 4 workers 5.8k/7.2k; cache-hit ≈ 3.3k req/s;
`max_conns` default 64) a defensible external frame of reference.

---

## 1. Summary: what is actually comparable

Three things came out of this, in descending order of usefulness:

1. **The published per-core PHP-FPM throughput is in the same order of magnitude
   as ours, and possibly higher.** A modern harness reports PHP-FPM at
   **267,441 req/s at 4,096 connections while consuming ~62 cores** (http-arena),
   i.e. ≈ 4,300 req/s/core. Ours is ≈ 1,000–1,200 req/s/core (16k–19k on 16
   cores). Another reproducible run reports **15,305 req/s with
   `pm.max_children = 64`** on an unstated machine (FrankenPHP discussion,
   `wrk -t8 -c8`). So our cache-miss numbers are *plausible but not
   impressive*; the public numbers do not support a claim that rphp is faster
   than nginx+PHP-FPM per core. They do not contradict it either, because the
   scripts differ (see §5).

2. **The connection-capacity gap is architectural, not a tuning gap, and it is
   the one place where a published, quotable figure exists.** nginx documents
   **"10,000 inactive HTTP keep-alive connections take about 2.5M memory"**
   (≈ 250 bytes/connection). Our front is one thread per connection with a
   default cap of **64**, because `max_conns: 64` derives the thread count
   (`rphp-server/src/lib.rs:1141`, `:1257`). Rust's documented default thread
   stack is **2 MiB** (virtual). Reaching 10,000 concurrent connections with a
   thread-per-connection front is therefore a *design* change, not a config
   change: at the documented 2 MiB stack that is ~20 GiB of virtual address
   space, or ~320 MiB if stacks were cut to 32 KiB (the size used in the
   Waterloo study below).

3. **The "N PHP workers, not N connections" decoupling is standard.** In every
   published PHP stack, PHP-FPM's `pm.max_children` bounds *concurrent PHP
   requests*, while nginx/Apache/Caddy hold the idle keep-alive connections.
   `pm.max_children` is documented by php.net as "the limit on the number of
   simultaneous requests that will be served". 10,000 idle connections and 16
   busy PHP workers are therefore a normal, documented combination for
   nginx+FPM — and impossible for a front that needs a thread per connection
   unless the thread count is raised to 10,000.

**What is genuinely comparable to our loopback number:** the FrankenPHP
discussion run (loopback or LAN `wrk`, keep-alive, `pm=static`, PHP executing
per request, NTS PHP 8.4) is the closest in *shape*. It is not comparable in
*rigour*: concurrency is only 8 and the hardware is not stated. The http-arena
figure is comparable in *harness* (same client, same machine, same workload for
every framework) but its hardware is not published on the pages I could fetch.

---

## 2. Table of published figures

| Published figure | Source (URL) | Conditions | Comparable to our loopback measurement? |
|---|---|---|---|
| `worker_connections` default **512** per worker process | https://nginx.org/en/docs/ngx_core_module.html | Compiled default; "includes all connections (e.g. connections with proxied servers)"; docs state actual simultaneous connections "cannot exceed the current limit on the maximum number of open files" | **Partly.** It is a cap, not a measurement. Useful to show that 64 is far below even nginx's *default* per-worker cap. |
| `worker_processes` default **1**; docs recommend ≈ number of cores or `auto` | https://nginx.org/en/docs/ngx_core_module.html | Event-driven, one event loop per worker | **No.** Configuration guidance, not throughput. |
| **10,000 inactive keep-alive connections ≈ 2.5 MB** (≈250 B/conn) | https://nginx.org/en/ (feature list, "Architecture and scalability") | Idle keep-alive only; event-driven; no TLS; no request processing | **Yes for the architectural point, no as a benchmark.** It is a vendor design statement, not a reproducible run, and predates current kernels. Still the single most quotable per-connection cost figure. |
| Default per-process fd limit **1024** on modern UNIX; `worker_rlimit_nofile` should be ≥ 2× `worker_connections` | https://www.f5.com/company/blog/nginx/avoiding-top-10-nginx-configuration-mistakes | Guidance from nginx's then-maintainer (F5/nginx) | **No.** Explains *why* `worker_connections` alone is not the limit — the same OS limit applies to our front's 64-connection cap. |
| Apache event MPM `MaxRequestWorkers` default **400** (ServerLimit 16 × ThreadsPerChild 25); prefork default **256**; hard `ServerLimit` 20000 | https://httpd.apache.org/docs/current/en/mod/mpm_common.html | Threaded/hybrid MPM; excess connections are queued up to `ListenBacklog` | **No.** Apache is thread-per-connection too, so it is a useful *sibling* datapoint: a production thread-per-connection server defaults to 400 slots, not 64. |
| Rust spawned-thread default stack **2 MiB** (Tier-1 platforms) | https://doc.rust-lang.org/std/thread/ | Virtual, not resident; `Builder::stack_size` / `RUST_MIN_STACK` can lower it | **Yes, directly.** This is the per-connection cost of our front's model. Must be labelled *virtual* memory. |
| Event-driven servers ≈ **810 bytes/connection**; thread-per-connection needs `c × stack` — **1,563 MB for 50,000 connections** at 32 KiB stacks | https://cs.uwaterloo.ca/~brecht/papers/systor-2012b.pdf (Systor 2012) | Peer-reviewed measurement + model; 32 KiB "typically accessed" stack, not 2 MiB reserved | **Yes for the cost model, no for throughput.** Best independent source for "threads cost ~40× more per idle connection than events". |
| PHP-FPM `pm.max_children` default **5**; `pm = dynamic`; `start_servers = 2`, `min_spare = 1`, `max_spare = 3` | https://raw.githubusercontent.com/php/php-src/master/sapi/fpm/www.conf.in | Shipped reference config, "based on a server without much resources" | **No.** Defaults only; shows distro defaults are not a capacity statement. |
| `pm.max_children` "sets the limit on the number of **simultaneous requests**" (not connections) | https://www.php.net/manual/en/install.fpm.configuration.php | Official php.net semantics | **Yes, conceptually.** This is the decoupling that our 64-connection cap does not have. |
| FPM worker ≈ **62.2 MiB** (28.4 MiB private + 33.8 MiB shared) on an 8 GB / 8-core example | https://tideways.com/profiler/blog/an-introduction-to-php-fpm-tuning | Example measurement with `ps_mem.py`; PHP 8.3 pool | **Partly.** Same order as typical PHP worker RSS; our worker processes are one NTS PHP each, so a 16-worker pool has a comparable memory floor. |
| Sizing heuristic: `start_servers = cores × 4`, `min_spare = cores × 2`, `max_children = (RAM − OS/DB) / worker size` | https://tideways.com/profiler/blog/an-introduction-to-php-fpm-tuning | Vendor guidance (Tideways), widely copied (e.g. https://www.managedserver.eu/introduction-to-php-fpm-tuning/) | **Partly.** Explains why 16 PHP workers on 16 cores is a *deliberate* choice (≈1×cores, not 4×cores); more workers than cores helps only when PHP blocks on I/O. |
| LSWS+LSPHP is **1.4–1.5×** nginx/FPM, **3.4–4.1×** Apache/FPM, **127–197×** Apache EA4 default (CGI), on a PHP hello world | https://www.litespeedtech.com/benchmarks/php-hello-world | **Single-core** Xeon X5660 @2.80 GHz, 2 GB RAM, 10 GbE, PHP 7.1.2, OPcache on, 10,000 requests, 10 and 100 users, keep-alive and not, nginx 1.10.3 / Apache 2.4.25 | **No.** Vendor benchmark on one core with a 10 GbE client. Relative multipliers only — the page publishes no absolute req/s. A 10–16× gap on one core cannot be scaled to 16 cores. |
| OpenLiteSpeed ships `PHP_LSAPI_CHILDREN=10` and `Max Connections = 10`, which "need to match" | https://docs.openlitespeed.org/config/php/ | Official OLS docs, PHP external-app defaults | **Yes, conceptually.** lsphp parallelism = forked child processes per external app, sized by an explicit child count — the same shape as our worker pool. |
| nginx+FPM **422 req/s** vs OpenLiteSpeed+LSAPI **273 req/s** on stock WordPress | https://www.ispmanager.com/blog/-web-servers-testing | 4 cores @3.4 GHz, 4 GB RAM, default configs, Yandex.Tank, 3-min 0→600 rps ramp, WordPress, published 2022-07-11 | **No.** WordPress page cost (~2.4 ms/req) dominates; no keep-alive detail; defaults. Contradicts the LiteSpeed vendor claim, which is itself worth noting. |
| nginx+PHP-FPM `pm=static`, `pm.max_children=64`, `wrk -t8 -c8`: **15,305 / 15,190 / 14,939 / 28,465 req/s** on four trivial scripts; p50 ≈ 0.5 ms | https://github.com/php/frankenphp/discussions/1981 | PHP 8.4.14 **NTS**, OPcache on, `fastcgi_keep_conn on`, unix socket, EL10 nginx; **hardware not stated**; c=8 only | **Partly — closest in shape.** Loopback-class, keep-alive, PHP per request, NTS, one OPcache per worker. Caveats: c=8 (client may be the limit), hardware unstated, scripts trivial. |
| `pm = dynamic` → `pm = static`: **187 → 442 req/s**; adding OPcache preload: **442 → 480 req/s** | https://iain.rocks/blog/php-performance-tunning-from-204-to-480-with-a-single-config-change | 16-thread Ryzen 7 1700X, 64 GB, WordPress-like app, k6, external client; `pm.max_children=10000` (memory jumped to 20 GB) | **No.** Absolute numbers are app-bound; the *ratios* (2.4× from `static`, ~9% from preload) are the transferable part. |
| PHP-FPM **267,441 req/s** @ 4,096 conns, 6,202% CPU (≈62 cores), **3.9 GiB** | https://http-arena.com/frameworks/php-fpm/ | nginx + PHP-FPM; harness fixes client, machine and workload for all entries; **hardware not published on the page** | **Partly.** Same-harness cross-framework comparison is valid; absolute values are not portable. ⇒ ≈4,300 req/s/core, i.e. ~4× our per-core figure. |
| actix (Rust) **2,775,120 req/s** @ 4,096 conns, 6,675% CPU, **154 MiB** | https://http-arena.com/frameworks/actix/ | Same harness as the PHP-FPM row above | **Partly.** This is the only apples-to-apples Rust-vs-PHP number found: ≈**10.4×** PHP-FPM's throughput and ≈**25×** less memory (154 MiB vs 3.9 GiB). Both at 4,096 concurrent connections — note what 4,096 connections does to a 64-slot front. |
| Pingora (Rust, Tokio, multithreaded): **~70% less CPU and ~67% less memory** than Cloudflare's previous (nginx-based) proxy at the same traffic; >1 trillion req/day | https://blog.cloudflare.com/how-we-built-pingora-the-proxy-that-connects-cloudflare-to-the-internet/ | Production traffic, not a benchmark; hardware/allocation not published | **No** as a number; **yes** as corroboration that a Rust/Tokio front is expected to beat nginx on CPU per request at their scale. |

---

## 3. Per-connection cost: the key architectural comparison

The comparison to make is **cost per *idle* connection**, because a >10,000
concurrent-connection deployment is mostly idle connections.

| Model | Cost per idle connection | Source |
|---|---|---|
| Event-driven, N workers on epoll (nginx) | **≈250 bytes** (2.5 MB / 10,000) | https://nginx.org/en/ |
| Event-driven, measured/modeled | **≈810 bytes/conn** + per-process fixed cost | https://cs.uwaterloo.ca/~brecht/papers/systor-2012b.pdf |
| Thread-per-connection, 32 KiB stacks | **32 KiB** stack (their measured "typically accessed" size); 50,000 conns → 1.56 GB | same paper |
| Thread-per-connection, Rust default | **2 MiB virtual** reserved per thread | https://doc.rust-lang.org/std/thread/ |
| PHP-FPM worker (not per connection) | **≈62 MiB RSS** per worker in Tideways' example (28.4 private + 33.8 shared) | https://tideways.com/profiler/blog/an-introduction-to-php-fpm-tuning |

Three consequences, stated carefully:

1. **Virtual ≠ resident.** The 2 MiB Rust stack is address space; RSS per thread
   is normally far lower because untouched stack pages are not faulted in. Do
   not claim "rphp uses 128 MiB for 64 connections" — claim "rphp reserves
   ~2 MiB of stack per connection slot, 64 slots by default, and concurrency is
   *hard-capped* at that number". The cap, not the bytes, is the real finding.

2. **The cap is the comparability problem, not the RAM.** nginx's documented
   default is 512 connections *per worker* and production deployments set
   1024–65535 with `worker_rlimit_nofile` raised; Apache's event MPM defaults to
   400 simultaneous workers. A default of **64** is one to two orders of
   magnitude below the documented defaults of every other server here, and any
   throughput comparison at c=8/16/64 says nothing about behaviour at 10,000.
   Our own concurrency probe stopping at 64 is therefore a *configuration*
   ceiling, not a measured scalability limit — and it should be reported that
   way.

3. **Decoupling is what buys 10,000 connections.** In nginx+FPM, 10,000 idle
   keep-alive connections cost ~2.5 MB at the front and consume **zero** FPM
   workers; only in-flight PHP requests occupy `pm.max_children` slots
   (php.net: "the limit on the number of simultaneous requests"). Our front
   spends one thread *and* one front-side connection slot per idle client even
   when that client will not send a request for 60 seconds.

---

## 4. PHP execution parallelism: sizing guidance from published sources

**Processes, not threads.** PHP-FPM's parallelism is entirely process-based
(`pm = static|dynamic|ondemand`, `pm.max_children` child *processes*); php.net
documents `pm.max_children` as the simultaneous-request limit. NTS is the
normal build: one interpreter context per process. ZTS exists so a *host*
program can run requests in threads in one process (php.net requires ZTS for
pthreads/parallel; the PocketMine docs summarise it as "NTS … there may only be
one interpreter context in a process", ZTS being for threaded servers, "typically
… Windows, where fork(2) is not available"). Sources:
https://www.php.net/manual/en/install.fpm.configuration.php,
https://www.php.net/manual/en/pthreads.requirements.php,
https://axolotl-pm.org/docs/developers/threading-in-php-wtf.

Implication for us: "one NTS PHP process per worker, serial within a worker" is
exactly the mainstream model. The 16-worker primer result (16k–19k req/s) is
therefore *not* paying a unusual penalty relative to FPM; it is the same shape
as `pm = static, pm.max_children = 16`.

**Sizing.** The most-cited formula (Tideways, echoed by managedserver.eu) is
`max_children = (RAM − OS/DB) / measured worker size`, with `start_servers =
cores × 4` and `min_spare = cores × 2`. Note the tension: the heuristic starts
4×cores children, but the same article says a busy site should use `pm = static`
sized to memory. Practical advice is consistent that **more children than cores
only helps when PHP blocks on I/O**; for a CPU-bound trivial script, workers ≈
cores is the ceiling, which is what our 16-worker/16-core ≈1,000 req/s/core
result shows.

**`static` vs `dynamic` matters, and is measurable.** Iain Cambridge's
before/after (`dynamic` → `static`) is **187 → 442 req/s** (2.4×) on the same
app and hardware, with average latency 265 ms → 112 ms. That is the strongest
published evidence that a pre-spawned, always-resident worker pool (our model)
is the right choice, and it is the closest published analogue to our
exec-vs-primer reasoning. It also shows the cost: `pm.max_children=10000` used
20 GB of RAM.

**OPcache shared memory.** php.net describes `opcache.memory_consumption`
(default **128** MB) as "the size of the shared memory storage used by
OPcache", with `opcache.file_cache` as a second-level cache used "when SHM
memory is full, at server restart or SHM reset". LiteSpeed's LSAPI page states
that forking PHP processes "allows secure opcode cache use even in shared
hosting" — i.e. forked children sharing one OPcache segment is a known,
intentional design. Sources:
https://www.php.net/manual/en/opcache.configuration.php,
https://www.litespeedtech.com/open-source/litespeed-sapi/php.

What that does **not** give us: any published measurement of
primer/shared-OPcache vs one-OPcache-per-worker throughput. Our 19k vs 12.4k
(+53%) has **no public analogue I could find**. The nearest published proxy is
Iain's preload on/off (+9%) — a different mechanism (preloading more code into
an already-shared segment), and on a different workload. Cite it as "opcode
cache warmth is worth single-digit-to-low-double-digit percent in public
measurements", not as support for +53%.

**LSAPI.** OpenLiteSpeed's external-app defaults are `PHP_LSAPI_CHILDREN=10`
and `Max Connections = 10`, with the docs stating the two "need to match"
(https://docs.openlitespeed.org/config/php/). So lsphp parallelism is a fixed
count of forked children per external app — structurally the same as our worker
pool, and the same as `pm = static`. Published lsphp-vs-FPM throughput is
*contradictory*: LiteSpeed's own hello-world page claims LSWS is 1.4–1.5×
nginx/FPM (single-core, vendor-run, no absolute numbers), while an independent
default-config WordPress test found nginx+FPM at 422 req/s vs OLS+LSAPI at
273 req/s. Do not cite either as settled.

---

## 5. Head-to-head Rust vs nginx/Apache/PHP-FPM: what exists

- **http-arena** is the only harness I found that runs Rust and PHP-FPM under
  identical conditions and publishes both: PHP-FPM 267,441 req/s / 3.9 GiB vs
  actix 2,775,120 req/s / 154 MiB at 4,096 connections
  (https://http-arena.com/frameworks/php-fpm/,
  https://http-arena.com/frameworks/actix/). The ratio (~10× throughput, ~25×
  memory) is legitimate *within that harness*; the absolute values are not
  portable because the machine spec is not on the page.
- **Pingora** gives a production, not benchmark, comparison: ~70% less CPU and
  ~67% less memory than Cloudflare's previous nginx-based proxy at equal
  traffic (https://blog.cloudflare.com/how-we-built-pingora-the-proxy-that-connects-cloudflare-to-the-internet/).
- **No** published head-to-head of a Rust server *executing PHP* vs
  nginx+PHP-FPM was found. Our benchmark appears to be in a genuinely thin
  space — that is a claim we can make, but only as "we found none", not as
  "none exists".

Do not use these as evidence that *rphp* is 10× faster than PHP-FPM. They
compare a static/JSON Rust handler against a PHP handler; the 10× is mostly the
cost of running PHP at all, which both rphp and FPM must pay.

---

## 6. Caveats that must accompany any citation of these numbers

1. **LiteSpeed's benchmark is single-core.** Xeon X5660, 2 GB RAM, 10 GbE,
   PHP 7.1.2, 10,000 requests, 10–100 users. Multipliers from a one-core server
   do not scale to 16 cores, and the vendor publishes no absolute req/s.
2. **http-arena publishes no hardware on the pages fetched** (only a link labelled
   "The machine"; `/machine/` returns 404). Use its *ratios*, never its absolute
   req/s, in any external-facing claim.
3. **FrankenPHP's 15k figure is c=8.** With 8 client connections, a 15k req/s
   result implies ~0.53 ms per request round-trip; the client or the loopback
   path may bound it. The same thread contains a 28,465 req/s result for a
   different script, which shows how sensitive these numbers are to the fixture.
4. **The nginx 2.5 MB/10k figure is a design claim**, not a reproducible
   benchmark, and is old. It is still the official number.
5. **Most PHP "req/s" numbers are application-bound.** The independent
   WordPress tests (422 rps; 273 rps; 187→442 rps) measure WordPress, not the
   server. Only the hello-world-class runs are comparable to our fixture.
6. **Loopback single-host numbers are not deployable numbers.** They exclude
   NIC, TLS, and real RTT; they inflate small-request throughput and they make
   the client compete for the same cores as the server. Every public number
   above that used a separate client machine (LiteSpeed, Iain, ispmanager) is
   *structurally* more conservative than our loopback run, even where the
   hardware is weaker.
7. **`max_conns = 64` makes our published concurrency result a config ceiling.**
   Any comparison at >64 concurrent connections requires raising the cap first,
   and the thread cost then dominates (see §3).

---

## 7. What could not be found or verified (do not over-claim)

- **No published measurement of shared/preforked OPcache vs one-OPcache-per-worker
  throughput.** Our primer-vs-exec gap (≈+53%) has no external reference point.
  The nearest public data point is OPcache preload on/off (+9%).
- **No published benchmark of PHP-FPM with >10,000 concurrent *connections*.**
  Published PHP capacity numbers are `pm.max_children` (concurrent requests),
  typically ≤ 100. Connection-scale numbers exist only for nginx/Apache/actix.
- **No per-connection memory measurement for Caddy, hyper, axum, salvo or
  tokio with a stated methodology.** Caddy has no documented global
  connection cap (only per-upstream `max_connections` /
  `unhealthy_connection_count` in `reverse_proxy` and caddy-l4); it is bounded
  by the Go runtime and the fd limit. Any "Caddy costs X per connection" claim
  would be invention.
- **TechEmpower Round 22/23 numbers were not extracted.** The results site is
  JS-rendered and I could not read a citable static table of PHP `plaintext`
  RPS. No TechEmpower figure is quoted here.
- **nginx's shipped-default `worker_connections` on distros (768 Debian/Ubuntu,
  1024 RHEL) is from a secondary blog**, not from distro packaging docs; treat
  as unverified. Only the compiled default (512) and the "nginx.conf we
  distribute … increases it to 1024" statement from F5 are sourced.
- **OpenLiteSpeed's `LSAPI_MAX_IDLE` / `LSAPI_MAX_REQS` semantics and any
  opcache-sharing statement** were not found in the OLS docs page fetched; only
  `PHP_LSAPI_CHILDREN` and `Max Connections` are documented there.
- **No head-to-head Rust-vs-PHP-execution benchmark** (as opposed to
  Rust-vs-static-PHP) was found at all.

---

## 8. Suggested framing for our own write-up

- Cache-miss (16k–19k req/s, 16 workers, primer): present as "≈1,000–1,200
  req/s/core on a trivial script, in the same band as published nginx+PHP-FPM
  runs (15.3k req/s at 64 static workers; ≈4.3k req/s/core in a 62-core
  harness)". Do not claim a win.
- Cache-hit (3.3k req/s): this is *below* the cache-miss PHP path on the same
  box, which is counter-intuitive and must be explained (front CPU cost of
  ~80 µs/req dominates when PHP is removed). No public number compares
  directly; nginx FastCGI-cache figures are an order of magnitude higher and
  are not comparable without the same measurement method.
- Concurrency: report 64 as "the configured cap was reached", and separately
  quantify what raising it costs (2 MiB virtual stack per slot, versus nginx's
  ≈250 B/connection), citing the two primary URLs.
