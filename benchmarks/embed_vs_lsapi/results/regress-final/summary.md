# embed vs LSAPI loopback benchmark (2026-10-21T06:03:34+00:00 -> 2026-10-21T06:03:58+00:00)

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
- serve_binary_sha256: 1e95d590a18c636e3857d425b2be23f67243dc0ad89818b7e771abc62d3bf75a

## Baseline reference

- reference sha256: c546c1dd1430bfdc41540be8386bd5eb102b7b8bf2c3e8d5ed6e2f00fb54fd04 (96 bytes)

## Aggregate (all attempted requests in denominator)

### sequential

| mode | attempted | ok | failed | failures | median ok req/s | median p50 ms | median p95 ms |
|---|---|---|---|---|---|---|---|
| lsapi | 1500 | 1500 | 0 | - | 441.77 | 2.072 | 3.288 |
| embed | 1500 | 1500 | 0 | - | 1405.62 | 0.637 | 0.989 |

- speedup (median ok req/s, embed/lsapi): 3.182

### concurrent

| mode | attempted | ok | failed | failures | median ok req/s | median p50 ms | median p95 ms |
|---|---|---|---|---|---|---|---|
| lsapi | 6000 | 6000 | 0 | - | 570.7 | 8.529 | 32.908 |
| embed | 6000 | 6000 | 0 | - | 1148.96 | 6.78 | 10.249 |

- speedup (median ok req/s, embed/lsapi): 2.013

## Process cleanup

- 1 lsapi port=44203: serve_rc=0 forced=False children_seen=1 left_after_exit=[139974] harness_terminated=[139974] still_alive=[]
- 1 embed port=43837: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- 2 embed port=34701: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- 2 lsapi port=48619: serve_rc=0 forced=False children_seen=1 left_after_exit=[142611] harness_terminated=[142611] still_alive=[]
- 3 lsapi port=43213: serve_rc=0 forced=False children_seen=1 left_after_exit=[145188] harness_terminated=[145188] still_alive=[]
- 3 embed port=40335: serve_rc=0 forced=False children_seen=0 left_after_exit=[] harness_terminated=[] still_alive=[]
- harness leftover children at end: none
- cleanup check: children_still_alive_after_cleanup must be empty for every server.

## Caveats

- LSAPI baseline replays a captured lsphp packet (fixed script, fixed docroot, fixed header shape); the embed path runs the real script per request.
- The LSAPI bridge only carries requests of the captured shape (Host length and header order); the shared request uses Host: x, Connection, Cookie last.
- Embed response headers differ from LSAPI (no X-Powered-By, expose_php=0). Only status and body bytes are asserted.
- LSAPI holds a server-side mutex across dispatch, and the embed runtime is one NTS thread: both serialize requests. Concurrency is not parallel PHP.
- Loopback client on the same host: client CPU and kernel TCP costs are included in both modes; this is not a production or network benchmark.
- No claim covers UDS overhead in isolation.
