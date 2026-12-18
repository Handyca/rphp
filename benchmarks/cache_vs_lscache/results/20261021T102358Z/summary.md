# rphp response cache vs OpenLiteSpeed 1.9.3 LSCache

Started: 2026-10-21T10:23:58.691503+00:00

Path: `/bench_cache.php` | keep-alive: True | client processes (concurrent phase): 4

## OLS LSCache verification (x-litespeed-cache header)

- first request: `miss`
- second request: `hit`
- OLS body byte-identical to rphp body: True

## Results

### sequential

Client ceiling for this phase (no-work responder): **3901.2 req/s** (1 client process(es)). No server can measure above this.

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 4000 | 4000 | 0 | 2866.76 | 0.315 | 0.524 | {'hit': 4000} |
| rphp-hit | 4000 | 4000 | 0 | 3370.46 | 0.272 | 0.436 | {'HIT': 4000} |
| rphp-miss | 4000 | 4000 | 0 | 1940.22 | 0.475 | 0.734 | {'(none)': 4000} |

- rphp-hit / ols-lscache speedup: 1.176x

### concurrent

Client ceiling for this phase (no-work responder): **15387.6 req/s** (4 client process(es)). No server can measure above this.

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 16000 | 16000 | 0 | 11196.81 | 0.58 | 1.05 | {'hit': 16000} |
| rphp-hit | 16000 | 16000 | 0 | 13578.73 | 0.491 | 0.849 | {'HIT': 16000} |
| rphp-miss | 16000 | 16000 | 0 | 7746.51 | 0.952 | 1.277 | {'(none)': 16000} |

- rphp-hit / ols-lscache speedup: 1.213x

## Caveats

- Loopback client on the same host; client CPU and kernel TCP costs are in both modes.
- The client ceiling reported per phase bounds every number: a mode at the ceiling is client-limited, and a mode below it is server-limited.
- rphp-hit is an in-process memory cache; OLS LSCache is an on-disk/shm cache with a different storage path, so this measures the served-response path, not the storage medium.
- OLS LSCache is a server-side cache of the PHP response; rphp-hit is the same idea at the rphp front. Both are measured over HTTP against the same fixture.
- The OLS side needs `enableCache 1` in its `module cache` block; without it the OLS column measures an uncached server and the comparison is void.
- No soak, no memory-leak proof, no external security audit.
