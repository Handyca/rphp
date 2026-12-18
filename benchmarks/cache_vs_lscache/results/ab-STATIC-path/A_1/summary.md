# rphp response cache vs OpenLiteSpeed 1.9.3 LSCache

Started: 2026-10-21T05:49:47.555470+00:00

Path: `/static_bench.txt` | keep-alive: True | client processes (concurrent phase): 4

## OLS LSCache verification (x-litespeed-cache header)

- first request: `None`
- second request: `None`
- OLS body byte-identical to rphp body: True

## Results

### sequential

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 2000 | 2000 | 0 | 2745.32 | 0.309 | 0.583 | {'(none)': 2000} |
| rphp-hit | 2000 | 2000 | 0 | 1834.79 | 0.476 | 0.794 | {'(none)': 2000} |
| rphp-miss | 2000 | 2000 | 0 | 1562.99 | 0.557 | 0.992 | {'(none)': 2000} |

- rphp-hit / ols-lscache speedup: 0.668x

### concurrent

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 8000 | 8000 | 0 | 12504.07 | 0.516 | 1.006 | {'(none)': 8000} |
| rphp-hit | 8000 | 8000 | 0 | 7563.59 | 0.959 | 1.602 | {'(none)': 8000} |
| rphp-miss | 8000 | 8000 | 0 | 6867.72 | 1.014 | 1.852 | {'(none)': 8000} |

- rphp-hit / ols-lscache speedup: 0.605x

## Caveats

- Loopback client on the same host; client CPU and kernel TCP costs are in both modes.
- The client ceiling reported per phase bounds every number: a mode at the ceiling is client-limited, and a mode below it is server-limited.
- rphp-hit is an in-process memory cache; OLS LSCache is an on-disk/shm cache with a different storage path, so this measures the served-response path, not the storage medium.
- OLS LSCache is a server-side cache of the PHP response; rphp-hit is the same idea at the rphp front. Both are measured over HTTP against the same fixture.
- The OLS side needs `enableCache 1` in its `module cache` block; without it the OLS column measures an uncached server and the comparison is void.
- No soak, no memory-leak proof, no external security audit.
