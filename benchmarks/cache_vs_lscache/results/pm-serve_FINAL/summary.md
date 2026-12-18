# rphp response cache vs OpenLiteSpeed 1.9.3 LSCache

Started: 2026-10-21T07:53:26.441782+00:00

Path: `/bench_cache.php` | keep-alive: True | client processes (concurrent phase): 4

## OLS LSCache verification (x-litespeed-cache header)

- first request: `hit`
- second request: `hit`
- OLS body byte-identical to rphp body: True

## Results

### sequential

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 500 | 500 | 0 | 2660.42 | 0.329 | 0.602 | {'hit': 500} |
| rphp-hit | 500 | 500 | 0 | 3460.51 | 0.27 | 0.403 | {'HIT': 500} |
| rphp-miss | 500 | 500 | 0 | 1978.76 | 0.479 | 0.702 | {'(none)': 500} |

- rphp-hit / ols-lscache speedup: 1.301x

### concurrent

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 6000 | 6000 | 0 | 10328.54 | 0.618 | 1.162 | {'hit': 6000} |
| rphp-hit | 6000 | 6000 | 0 | 12629.37 | 0.521 | 0.947 | {'HIT': 6000} |
| rphp-miss | 6000 | 6000 | 0 | 7357.25 | 0.992 | 1.416 | {'(none)': 6000} |

- rphp-hit / ols-lscache speedup: 1.223x

## Caveats

- Loopback client on the same host; client CPU and kernel TCP costs are in both modes.
- The client ceiling reported per phase bounds every number: a mode at the ceiling is client-limited, and a mode below it is server-limited.
- rphp-hit is an in-process memory cache; OLS LSCache is an on-disk/shm cache with a different storage path, so this measures the served-response path, not the storage medium.
- OLS LSCache is a server-side cache of the PHP response; rphp-hit is the same idea at the rphp front. Both are measured over HTTP against the same fixture.
- The OLS side needs `enableCache 1` in its `module cache` block; without it the OLS column measures an uncached server and the comparison is void.
- No soak, no memory-leak proof, no external security audit.
