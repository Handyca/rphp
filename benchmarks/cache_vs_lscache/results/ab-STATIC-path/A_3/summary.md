# rphp response cache vs OpenLiteSpeed 1.9.3 LSCache

Started: 2026-10-21T05:50:10.726775+00:00

Path: `/static_bench.txt` | keep-alive: True | client processes (concurrent phase): 4

## OLS LSCache verification (x-litespeed-cache header)

- first request: `None`
- second request: `None`
- OLS body byte-identical to rphp body: True

## Results

### sequential

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 2000 | 2000 | 0 | 2946.3 | 0.304 | 0.499 | {'(none)': 2000} |
| rphp-hit | 2000 | 2000 | 0 | 2023.49 | 0.431 | 0.731 | {'(none)': 2000} |
| rphp-miss | 2000 | 2000 | 0 | 1855.75 | 0.486 | 0.755 | {'(none)': 2000} |

- rphp-hit / ols-lscache speedup: 0.687x

### concurrent

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 8000 | 8000 | 0 | 12951.58 | 0.51 | 0.977 | {'(none)': 8000} |
| rphp-hit | 8000 | 8000 | 0 | 7558.79 | 0.954 | 1.592 | {'(none)': 8000} |
| rphp-miss | 8000 | 8000 | 0 | 7348.35 | 0.994 | 1.614 | {'(none)': 8000} |

- rphp-hit / ols-lscache speedup: 0.584x

## Caveats

- Loopback client on the same host; client CPU and kernel TCP costs are in both modes.
- The client ceiling reported per phase bounds every number: a mode at the ceiling is client-limited, and a mode below it is server-limited.
- rphp-hit is an in-process memory cache; OLS LSCache is an on-disk/shm cache with a different storage path, so this measures the served-response path, not the storage medium.
- OLS LSCache is a server-side cache of the PHP response; rphp-hit is the same idea at the rphp front. Both are measured over HTTP against the same fixture.
- The OLS side needs `enableCache 1` in its `module cache` block; without it the OLS column measures an uncached server and the comparison is void.
- No soak, no memory-leak proof, no external security audit.
