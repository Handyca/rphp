# embed vs LSAPI loopback benchmark (2026-10-21T03:23:35+00:00 -> 2026-10-21T03:24:06+00:00)

## Machine

- platform: Linux-6.18.33.2-microsoft-standard-WSL2-x86_64-with-glibc2.43
- kernel: 6.18.33.2-microsoft-standard-WSL2
- python: 3.14.4
- cpu_model: AMD Ryzen AI 7 350 w/ Radeon 860M
- cpu_count: 16
- mem_total: MemTotal:        8031896 kB
- rustc: rustc 1.93.1 (01f6ddf75 2026-02-11) (built from a source tarball)
- cargo: cargo 1.93.1 (083ac5135 2025-12-15) (built from a source tarball)
- php_embedded_build_version: 8.3.31 cli
- serve_binary_sha256: d04b8d292705ccebefdda0def86c7ceae20324c272d19950428d34dad1259af9

## Baseline reference

- reference sha256: c546c1dd1430bfdc41540be8386bd5eb102b7b8bf2c3e8d5ed6e2f00fb54fd04 (96 bytes)

## Aggregate (all attempted requests in denominator)

### sequential

| mode | attempted | ok | failed | failures | median ok req/s | median p50 ms | median p95 ms |
|---|---|---|---|---|---|---|---|
| lsapi | 1500 | 1500 | 0 | - | 489.78 | 1.935 | 2.654 |
| embed | 1500 | 1500 | 0 | - | 861.04 | 0.904 | 1.846 |

- speedup (median ok req/s, embed/lsapi): 1.758

### concurrent

| mode | attempted | ok | failed | failures | median ok req/s | median p50 ms | median p95 ms |
|---|---|---|---|---|---|---|---|
| lsapi | 6000 | 6000 | 0 | - | 584.79 | 8.317 | 30.356 |
| embed | 6000 | 6000 | 0 | - | 1181.08 | 6.609 | 9.89 |

- speedup (median ok req/s, embed/lsapi): 2.02

## Embed memory smoke (not a leak proof)

- requests: 10000 ok=10000 failed=0 {}
- {'stage': 'start', 'rss_kb': 8200}
- {'stage': 'after_warmup', 'rss_kb': 15944}
- {'requests_done': 1000, 'rss_kb': 16068}
- {'requests_done': 2000, 'rss_kb': 16096}
- {'requests_done': 3000, 'rss_kb': 16120}
- {'requests_done': 4000, 'rss_kb': 16144}
- {'requests_done': 5000, 'rss_kb': 16148}
- {'requests_done': 6000, 'rss_kb': 16148}
- {'requests_done': 7000, 'rss_kb': 16148}
- {'requests_done': 8000, 'rss_kb': 16152}
- {'requests_done': 9000, 'rss_kb': 16152}
- {'requests_done': 10000, 'rss_kb': 16156}
- {'stage': 'end', 'rss_kb': 16156}

## Process cleanup

- 1 lsapi port=44035: serve_rc=0 forced=False children_seen=1 left_after_exit=[38847] harness_terminated=[38847] still_alive=[]
- 1 embed port=54959: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- 2 embed port=41453: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- 2 lsapi port=52631: serve_rc=0 forced=False children_seen=1 left_after_exit=[41484] harness_terminated=[41484] still_alive=[]
- 3 lsapi port=37953: serve_rc=0 forced=False children_seen=1 left_after_exit=[44061] harness_terminated=[44061] still_alive=[]
- 3 embed port=40019: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- memory embed port=45313: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- harness leftover children at end: none
- cleanup check: children_still_alive_after_cleanup must be empty for every server.

## Caveats

- LSAPI baseline replays a captured lsphp packet (fixed script, fixed docroot, fixed header shape); the embed path runs the real script per request.
- The LSAPI bridge only carries requests of the captured shape (Host length and header order); the shared request uses Host: x, Connection, Cookie last.
- Embed response headers differ from LSAPI (no X-Powered-By, expose_php=0). Only status and body bytes are asserted.
- LSAPI holds a server-side mutex across dispatch, and the embed runtime is one NTS thread: both serialize requests. Concurrency is not parallel PHP.
- Loopback client on the same host: client CPU and kernel TCP costs are included in both modes; this is not a production or network benchmark.
- No claim covers UDS overhead in isolation.
