# embed vs LSAPI loopback benchmark (2026-10-21T04:24:59+00:00 -> 2026-10-21T04:25:24+00:00)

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
- serve_binary_sha256: 2104cdd094d29ad8cc9fc8d163319a7a13584501605f16380b5d1b62cb2d66cb

## Baseline reference

- reference sha256: c546c1dd1430bfdc41540be8386bd5eb102b7b8bf2c3e8d5ed6e2f00fb54fd04 (96 bytes)

## Aggregate (all attempted requests in denominator)

### sequential

| mode | attempted | ok | failed | failures | median ok req/s | median p50 ms | median p95 ms |
|---|---|---|---|---|---|---|---|
| lsapi | 1500 | 1500 | 0 | - | 410.1 | 2.242 | 3.154 |
| embed | 1500 | 1500 | 0 | - | 1359.89 | 0.683 | 0.961 |

- speedup (median ok req/s, embed/lsapi): 3.316

### concurrent

| mode | attempted | ok | failed | failures | median ok req/s | median p50 ms | median p95 ms |
|---|---|---|---|---|---|---|---|
| lsapi | 6000 | 6000 | 0 | - | 536.89 | 9.125 | 36.462 |
| embed | 6000 | 6000 | 0 | - | 1194.88 | 6.394 | 9.697 |

- speedup (median ok req/s, embed/lsapi): 2.226

## Process cleanup

- 1 lsapi port=56019: serve_rc=0 forced=False children_seen=1 left_after_exit=[81877] harness_terminated=[81877] still_alive=[]
- 1 embed port=44419: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- 2 embed port=49193: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- 2 lsapi port=37245: serve_rc=0 forced=False children_seen=1 left_after_exit=[84517] harness_terminated=[84517] still_alive=[]
- 3 lsapi port=54903: serve_rc=0 forced=False children_seen=1 left_after_exit=[87097] harness_terminated=[87097] still_alive=[]
- 3 embed port=43397: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- harness leftover children at end: none
- cleanup check: children_still_alive_after_cleanup must be empty for every server.

## Caveats

- LSAPI baseline replays a captured lsphp packet (fixed script, fixed docroot, fixed header shape); the embed path runs the real script per request.
- The LSAPI bridge only carries requests of the captured shape (Host length and header order); the shared request uses Host: x, Connection, Cookie last.
- Embed response headers differ from LSAPI (no X-Powered-By, expose_php=0). Only status and body bytes are asserted.
- LSAPI holds a server-side mutex across dispatch, and the embed runtime is one NTS thread: both serialize requests. Concurrency is not parallel PHP.
- Loopback client on the same host: client CPU and kernel TCP costs are included in both modes; this is not a production or network benchmark.
- No claim covers UDS overhead in isolation.
