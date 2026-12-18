# embed vs LSAPI loopback benchmark (2026-10-19T08:08:48+00:00 -> 2026-10-19T08:09:20+00:00)

## Machine

- platform: Linux-6.18.33.2-microsoft-standard-WSL2-x86_64-with-glibc2.43
- kernel: 6.18.33.2-microsoft-standard-WSL2
- python: 3.14.4
- cpu_model: AMD Ryzen AI 7 350 w/ Radeon 860M
- cpu_count: 16
- mem_total: MemTotal:        8031904 kB
- rustc: rustc 1.93.1 (01f6ddf75 2026-02-11) (built from a source tarball)
- cargo: cargo 1.93.1 (083ac5135 2025-12-15) (built from a source tarball)
- php_embedded_build_version: 8.3.31 cli
- serve_binary_sha256: 4ec3f0b12ac9147db50cbdefd2906489bfb0c9beb3d376778b8648be3d5679a6

## Baseline reference

- reference sha256: c546c1dd1430bfdc41540be8386bd5eb102b7b8bf2c3e8d5ed6e2f00fb54fd04 (96 bytes)

## Aggregate (all attempted requests in denominator)

### sequential

| mode | attempted | ok | failed | failures | median ok req/s | median p50 ms | median p95 ms |
|---|---|---|---|---|---|---|---|
| lsapi | 1500 | 1500 | 0 | - | 316.46 | 2.713 | 4.926 |
| embed | 1500 | 1500 | 0 | - | 1346.19 | 0.682 | 1.007 |

- speedup (median ok req/s, embed/lsapi): 4.254

### concurrent

| mode | attempted | ok | failed | failures | median ok req/s | median p50 ms | median p95 ms |
|---|---|---|---|---|---|---|---|
| lsapi | 6000 | 6000 | 0 | - | 580.54 | 13.445 | 15.814 |
| embed | 6000 | 6000 | 0 | - | 1276.54 | 6.137 | 8.947 |

- speedup (median ok req/s, embed/lsapi): 2.199

## Embed memory smoke (not a leak proof)

- requests: 10000 ok=10000 failed=0 {}
- {'stage': 'start', 'rss_kb': 7996}
- {'stage': 'after_warmup', 'rss_kb': 15812}
- {'requests_done': 1000, 'rss_kb': 15940}
- {'requests_done': 2000, 'rss_kb': 15960}
- {'requests_done': 3000, 'rss_kb': 15992}
- {'requests_done': 4000, 'rss_kb': 16016}
- {'requests_done': 5000, 'rss_kb': 16024}
- {'requests_done': 6000, 'rss_kb': 16032}
- {'requests_done': 7000, 'rss_kb': 16036}
- {'requests_done': 8000, 'rss_kb': 16036}
- {'requests_done': 9000, 'rss_kb': 16036}
- {'requests_done': 10000, 'rss_kb': 16036}
- {'stage': 'end', 'rss_kb': 16036}

## Process cleanup

- 1 lsapi port=50525: serve_rc=0 forced=False children_seen=1 left_after_exit=[21499] harness_terminated=[21499] still_alive=[]
- 1 embed port=49335: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- 2 embed port=34821: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- 2 lsapi port=48163: serve_rc=0 forced=False children_seen=1 left_after_exit=[24214] harness_terminated=[24214] still_alive=[]
- 3 lsapi port=37693: serve_rc=0 forced=False children_seen=1 left_after_exit=[26840] harness_terminated=[26840] still_alive=[]
- 3 embed port=44309: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- memory embed port=33751: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- harness leftover children at end: none
- cleanup check: children_still_alive_after_cleanup must be empty for every server.

## Caveats

- LSAPI baseline replays a captured lsphp packet (fixed script, fixed docroot, fixed header shape); the embed path runs the real script per request.
- The LSAPI bridge only carries requests of the captured shape (Host length and header order); the shared request uses Host: x, Connection, Cookie last.
- Embed response headers differ from LSAPI (no X-Powered-By, expose_php=0). Only status and body bytes are asserted.
- LSAPI holds a server-side mutex across dispatch, and the embed runtime is one NTS thread: both serialize requests. Concurrency is not parallel PHP.
- Loopback client on the same host: client CPU and kernel TCP costs are included in both modes; this is not a production or network benchmark.
- No claim covers UDS overhead in isolation.
