# rphp response cache vs OpenLiteSpeed 1.9.3 LSCache

Started: 2026-10-21T06:00:35.991367+00:00

Path: `/bench_cache.php` | keep-alive: True | client processes (concurrent phase): 4

## OLS LSCache verification (x-litespeed-cache header)

- first request: `hit`
- second request: `hit`
- OLS body byte-identical to rphp body: True

## Results

### sequential

Client ceiling for this phase (no-work responder): **4131.5 req/s** (1 client process(es)). No server can measure above this.

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 4000 | 4000 | 0 | 2760.48 | 0.32 | 0.549 | {'hit': 4000} |
| rphp-hit | 4000 | 4000 | 0 | 3020.13 | 0.288 | 0.511 | {'HIT': 4000} |
| rphp-miss | 4000 | 4000 | 0 | 1905.14 | 0.486 | 0.736 | {'(none)': 4000} |

- rphp-hit / ols-lscache speedup: 1.094x

### concurrent

Client ceiling for this phase (no-work responder): **14880.0 req/s** (4 client process(es)). No server can measure above this.

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 16000 | 16000 | 0 | 10908.03 | 0.609 | 1.076 | {'hit': 16000} |
| rphp-hit | 16000 | 16000 | 0 | 12761.66 | 0.504 | 0.94 | {'HIT': 16000} |
| rphp-miss | 16000 | 16000 | 0 | 7404.39 | 0.969 | 1.498 | {'(none)': 16000} |

- rphp-hit / ols-lscache speedup: 1.17x

## Caveats

- Loopback client on the same host; client CPU and kernel TCP costs are in both modes.
- The client ceiling reported per phase bounds every number: a mode at the ceiling is client-limited, and a mode below it is server-limited.
- rphp-hit is an in-process memory cache; OLS LSCache is an on-disk/shm cache with a different storage path, so this measures the served-response path, not the storage medium.
- OLS LSCache is a server-side cache of the PHP response; rphp-hit is the same idea at the rphp front. Both are measured over HTTP against the same fixture.
- The OLS side needs `enableCache 1` in its `module cache` block; without it the OLS column measures an uncached server and the comparison is void.
- No soak, no memory-leak proof, no external security audit.
