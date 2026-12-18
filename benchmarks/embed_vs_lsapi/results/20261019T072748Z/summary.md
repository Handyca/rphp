# embed vs LSAPI loopback benchmark (2026-10-19T07:27:48+00:00 -> 2026-10-19T07:28:19+00:00)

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
| lsapi | 1500 | 1500 | 0 | - | 449.76 | 2.072 | 3.009 |
| embed | 1500 | 1500 | 0 | - | 1439.66 | 0.634 | 0.932 |

- speedup (median ok req/s, embed/lsapi): 3.201

### concurrent

| mode | attempted | ok | failed | failures | median ok req/s | median p50 ms | median p95 ms |
|---|---|---|---|---|---|---|---|
| lsapi | 6000 | 6000 | 0 | - | 553.36 | 13.888 | 17.302 |
| embed | 6000 | 6000 | 0 | - | 1238.53 | 6.219 | 9.494 |

- speedup (median ok req/s, embed/lsapi): 2.238

## Embed memory smoke (not a leak proof)

- requests: 10000 ok=10000 failed=0 {}
- {'stage': 'start', 'rss_kb': 8096}
- {'stage': 'after_warmup', 'rss_kb': 15868}
- {'requests_done': 1000, 'rss_kb': 15988}
- {'requests_done': 2000, 'rss_kb': 16012}
- {'requests_done': 3000, 'rss_kb': 16044}
- {'requests_done': 4000, 'rss_kb': 16064}
- {'requests_done': 5000, 'rss_kb': 16064}
- {'requests_done': 6000, 'rss_kb': 16072}
- {'requests_done': 7000, 'rss_kb': 16072}
- {'requests_done': 8000, 'rss_kb': 16072}
- {'requests_done': 9000, 'rss_kb': 16072}
- {'requests_done': 10000, 'rss_kb': 16076}
- {'stage': 'end', 'rss_kb': 16076}

## Process cleanup

- 1 lsapi port=48813: serve_rc=0 forced=False children_seen=1 left_after_exit=[482510] harness_terminated=[482510] still_alive=[]
- 1 embed port=46177: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- 2 embed port=39287: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- 2 lsapi port=49829: serve_rc=0 forced=False children_seen=1 left_after_exit=[485230] harness_terminated=[485230] still_alive=[]
- 3 lsapi port=46717: serve_rc=0 forced=False children_seen=1 left_after_exit=[487863] harness_terminated=[487863] still_alive=[]
- 3 embed port=46903: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- memory embed port=49155: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- harness leftover children at end: none
- cleanup check: children_still_alive_after_cleanup must be empty for every server.

## Caveats

- LSAPI baseline replays a captured lsphp packet (fixed script, fixed docroot, fixed header shape); the embed path runs the real script per request.
- The LSAPI bridge only carries requests of the captured shape (Host length and header order); the shared request uses Host: x, Connection, Cookie last.
- Embed response headers differ from LSAPI (no X-Powered-By, expose_php=0). Only status and body bytes are asserted.
- LSAPI holds a server-side mutex across dispatch, and the embed runtime is one NTS thread: both serialize requests. Concurrency is not parallel PHP.
- Loopback client on the same host: client CPU and kernel TCP costs are included in both modes; this is not a production or network benchmark.
- No claim covers UDS overhead in isolation.
