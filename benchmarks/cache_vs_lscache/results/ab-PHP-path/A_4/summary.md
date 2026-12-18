# rphp response cache vs OpenLiteSpeed 1.9.3 LSCache

Started: 2026-10-21T05:56:05.146038+00:00

Path: `/bench_cache.php` | keep-alive: True | client processes (concurrent phase): 4

## OLS LSCache verification (x-litespeed-cache header)

- first request: `hit`
- second request: `hit`
- OLS body byte-identical to rphp body: True

## Results

### sequential

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 2000 | 2000 | 0 | 2466.76 | 0.356 | 0.614 | {'hit': 2000} |
| rphp-hit | 2000 | 2000 | 0 | 2642.05 | 0.331 | 0.584 | {'HIT': 2000} |
| rphp-miss | 2000 | 2000 | 0 | 1711.46 | 0.526 | 0.863 | {'(none)': 2000} |

- rphp-hit / ols-lscache speedup: 1.071x

### concurrent

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 8000 | 8000 | 0 | 10206.93 | 0.627 | 1.21 | {'hit': 8000} |
| rphp-hit | 8000 | 8000 | 0 | 12297.12 | 0.558 | 1.012 | {'HIT': 8000} |
| rphp-miss | 8000 | 8000 | 0 | 7287.92 | 0.997 | 1.519 | {'(none)': 8000} |

- rphp-hit / ols-lscache speedup: 1.205x

## Caveats

- Loopback client on the same host; client CPU and kernel TCP costs are in both modes.
- The client ceiling reported per phase bounds every number: a mode at the ceiling is client-limited, and a mode below it is server-limited.
- rphp-hit is an in-process memory cache; OLS LSCache is an on-disk/shm cache with a different storage path, so this measures the served-response path, not the storage medium.
- OLS LSCache is a server-side cache of the PHP response; rphp-hit is the same idea at the rphp front. Both are measured over HTTP against the same fixture.
- The OLS side needs `enableCache 1` in its `module cache` block; without it the OLS column measures an uncached server and the comparison is void.
- No soak, no memory-leak proof, no external security audit.
