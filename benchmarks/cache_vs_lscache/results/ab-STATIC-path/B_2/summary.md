# rphp response cache vs OpenLiteSpeed 1.9.3 LSCache

Started: 2026-10-21T05:50:05.814525+00:00

Path: `/static_bench.txt` | keep-alive: True | client processes (concurrent phase): 4

## OLS LSCache verification (x-litespeed-cache header)

- first request: `None`
- second request: `None`
- OLS body byte-identical to rphp body: True

## Results

### sequential

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 2000 | 2000 | 0 | 2899.67 | 0.301 | 0.511 | {'(none)': 2000} |
| rphp-hit | 2000 | 2000 | 0 | 3264.33 | 0.264 | 0.457 | {'(none)': 2000} |
| rphp-miss | 2000 | 2000 | 0 | 2940.68 | 0.297 | 0.508 | {'(none)': 2000} |

- rphp-hit / ols-lscache speedup: 1.126x

### concurrent

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 8000 | 8000 | 0 | 12255.97 | 0.523 | 1.035 | {'(none)': 8000} |
| rphp-hit | 8000 | 8000 | 0 | 13132.08 | 0.505 | 0.991 | {'(none)': 8000} |
| rphp-miss | 8000 | 8000 | 0 | 12455.85 | 0.535 | 0.998 | {'(none)': 8000} |

- rphp-hit / ols-lscache speedup: 1.071x

## Caveats

- Loopback client on the same host; client CPU and kernel TCP costs are in both modes.
- The client ceiling reported per phase bounds every number: a mode at the ceiling is client-limited, and a mode below it is server-limited.
- rphp-hit is an in-process memory cache; OLS LSCache is an on-disk/shm cache with a different storage path, so this measures the served-response path, not the storage medium.
- OLS LSCache is a server-side cache of the PHP response; rphp-hit is the same idea at the rphp front. Both are measured over HTTP against the same fixture.
- The OLS side needs `enableCache 1` in its `module cache` block; without it the OLS column measures an uncached server and the comparison is void.
- No soak, no memory-leak proof, no external security audit.
