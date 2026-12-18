# embed vs LSAPI loopback benchmark (2026-10-19T07:25:59+00:00 -> 2026-10-19T07:26:30+00:00)

## Machine

- platform: Linux-6.18.33.2-microsoft-standard-WSL2-x86_64-with-glibc2.43
- kernel: 6.18.33.2-microsoft-standard-WSL2
- python: 3.14.4
- cpu_model: AMD Ryzen AI 7 350 w/ Radeon 860M
- cpu_count: 16
- mem_total: MemTotal:        8031900 kB
- rustc: rustc 1.93.1 (01f6ddf75 2026-02-11) (built from a source tarball)
- cargo: cargo 1.93.1 (083ac5135 2025-12-15) (built from a source tarball)
- php_embedded_build_version: 8.3.31 cli
- serve_binary_sha256: 054f2b1f95a3e974cac751c0f063f23e19d7223d4bb2b681242298294663ddd3

## Baseline reference

- reference sha256: c546c1dd1430bfdc41540be8386bd5eb102b7b8bf2c3e8d5ed6e2f00fb54fd04 (96 bytes)

## Aggregate (all attempted requests in denominator)

### sequential

| mode | attempted | ok | failed | failures | median ok req/s | median p50 ms | median p95 ms |
|---|---|---|---|---|---|---|---|
| lsapi | 1500 | 1500 | 0 | - | 413.74 | 2.179 | 3.613 |
| embed | 1500 | 1500 | 0 | - | 1495.03 | 0.626 | 0.865 |

- speedup (median ok req/s, embed/lsapi): 3.613

### concurrent

| mode | attempted | ok | failed | failures | median ok req/s | median p50 ms | median p95 ms |
|---|---|---|---|---|---|---|---|
| lsapi | 6000 | 6000 | 0 | - | 507.32 | 15.189 | 20.021 |
| embed | 6000 | 6000 | 0 | - | 1194.48 | 6.449 | 9.909 |

- speedup (median ok req/s, embed/lsapi): 2.354

## Embed memory smoke (not a leak proof)

- requests: 10000 ok=10000 failed=0 {}
- {'stage': 'start', 'rss_kb': 8208}
- {'stage': 'after_warmup', 'rss_kb': 15888}
- {'requests_done': 1000, 'rss_kb': 16000}
- {'requests_done': 2000, 'rss_kb': 16024}
- {'requests_done': 3000, 'rss_kb': 16052}
- {'requests_done': 4000, 'rss_kb': 16072}
- {'requests_done': 5000, 'rss_kb': 16084}
- {'requests_done': 6000, 'rss_kb': 16084}
- {'requests_done': 7000, 'rss_kb': 16084}
- {'requests_done': 8000, 'rss_kb': 16084}
- {'requests_done': 9000, 'rss_kb': 16084}
- {'requests_done': 10000, 'rss_kb': 16088}
- {'stage': 'end', 'rss_kb': 16088}

## Process cleanup

- 1 lsapi port=33799: serve_rc=0 forced=False children_seen=1 left_after_exit=[] harness_terminated=[] still_alive=[]
- 1 embed port=34607: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- 2 embed port=44771: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- 2 lsapi port=50691: serve_rc=0 forced=False children_seen=1 left_after_exit=[] harness_terminated=[] still_alive=[]
- 3 lsapi port=51613: serve_rc=0 forced=False children_seen=1 left_after_exit=[] harness_terminated=[] still_alive=[]
- 3 embed port=50263: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- memory embed port=51431: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- harness leftover children at end: none

## Caveats

- LSAPI baseline replays a captured lsphp packet (fixed script, fixed docroot, fixed header shape); the embed path runs the real script per request.
- The LSAPI bridge only carries requests of the captured shape (Host length and header order); the shared request uses Host: x, Connection, Cookie last.
- Embed response headers differ from LSAPI (no X-Powered-By, expose_php=0). Only status and body bytes are asserted.
- LSAPI holds a server-side mutex across dispatch, and the embed runtime is one NTS thread: both serialize requests. Concurrency is not parallel PHP.
- Loopback client on the same host: client CPU and kernel TCP costs are included in both modes; this is not a production or network benchmark.
- No claim covers UDS overhead in isolation.
