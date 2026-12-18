# rphp response cache vs OpenLiteSpeed 1.9.3 LSCache

Started: 2026-10-21T05:56:22.699945+00:00

Path: `/bench_cache.php` | keep-alive: True | client processes (concurrent phase): 4

## OLS LSCache verification (x-litespeed-cache header)

- first request: `hit`
- second request: `hit`
- OLS body byte-identical to rphp body: True

## Results

### sequential

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 2000 | 2000 | 0 | 2510.42 | 0.349 | 0.605 | {'hit': 2000} |
| rphp-hit | 2000 | 2000 | 0 | 3085.14 | 0.284 | 0.493 | {'HIT': 2000} |
| rphp-miss | 2000 | 2000 | 0 | 1847.57 | 0.491 | 0.803 | {'(none)': 2000} |

- rphp-hit / ols-lscache speedup: 1.229x

### concurrent

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 8000 | 8000 | 0 | 10693.01 | 0.61 | 1.173 | {'hit': 8000} |
| rphp-hit | 8000 | 8000 | 0 | 12522.08 | 0.532 | 0.973 | {'HIT': 8000} |
| rphp-miss | 8000 | 8000 | 0 | 7366.67 | 0.979 | 1.497 | {'(none)': 8000} |

- rphp-hit / ols-lscache speedup: 1.171x

## Caveats

- Loopback client on the same host; client CPU and kernel TCP costs are in both modes.
- The client ceiling reported per phase bounds every number: a mode at the ceiling is client-limited, and a mode below it is server-limited.
- rphp-hit is an in-process memory cache; OLS LSCache is an on-disk/shm cache with a different storage path, so this measures the served-response path, not the storage medium.
- OLS LSCache is a server-side cache of the PHP response; rphp-hit is the same idea at the rphp front. Both are measured over HTTP against the same fixture.
- The OLS side needs `enableCache 1` in its `module cache` block; without it the OLS column measures an uncached server and the comparison is void.
- No soak, no memory-leak proof, no external security audit.
