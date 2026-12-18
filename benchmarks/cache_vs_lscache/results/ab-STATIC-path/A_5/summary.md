# rphp response cache vs OpenLiteSpeed 1.9.3 LSCache

Started: 2026-10-21T05:50:32.832016+00:00

Path: `/static_bench.txt` | keep-alive: True | client processes (concurrent phase): 4

## OLS LSCache verification (x-litespeed-cache header)

- first request: `None`
- second request: `None`
- OLS body byte-identical to rphp body: True

## Results

### sequential

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 2000 | 2000 | 0 | 2887.16 | 0.298 | 0.528 | {'(none)': 2000} |
| rphp-hit | 2000 | 2000 | 0 | 2062.88 | 0.428 | 0.696 | {'(none)': 2000} |
| rphp-miss | 2000 | 2000 | 0 | 1770.21 | 0.496 | 0.856 | {'(none)': 2000} |

- rphp-hit / ols-lscache speedup: 0.715x

### concurrent

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 8000 | 8000 | 0 | 12515.49 | 0.522 | 1.005 | {'(none)': 8000} |
| rphp-hit | 8000 | 8000 | 0 | 7669.08 | 0.957 | 1.592 | {'(none)': 8000} |
| rphp-miss | 8000 | 8000 | 0 | 7408.43 | 0.983 | 1.58 | {'(none)': 8000} |

- rphp-hit / ols-lscache speedup: 0.613x

## Caveats

- Loopback client on the same host; client CPU and kernel TCP costs are in both modes.
- The client ceiling reported per phase bounds every number: a mode at the ceiling is client-limited, and a mode below it is server-limited.
- rphp-hit is an in-process memory cache; OLS LSCache is an on-disk/shm cache with a different storage path, so this measures the served-response path, not the storage medium.
- OLS LSCache is a server-side cache of the PHP response; rphp-hit is the same idea at the rphp front. Both are measured over HTTP against the same fixture.
- The OLS side needs `enableCache 1` in its `module cache` block; without it the OLS column measures an uncached server and the comparison is void.
- No soak, no memory-leak proof, no external security audit.
