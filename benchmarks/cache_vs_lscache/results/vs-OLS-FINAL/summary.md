# rphp response cache vs OpenLiteSpeed 1.9.3 LSCache

Started: 2026-10-21T07:12:20.485832+00:00

Path: `/bench_cache.php` | keep-alive: True | client processes (concurrent phase): 4

## OLS LSCache verification (x-litespeed-cache header)

- first request: `hit`
- second request: `hit`
- OLS body byte-identical to rphp body: True

## Results

### sequential

Client ceiling for this phase (no-work responder): **6607.9 req/s** (1 client process(es)). No server can measure above this.

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 4000 | 4000 | 0 | 4275.39 | 0.207 | 0.284 | {'hit': 4000} |
| rphp-hit | 4000 | 4000 | 0 | 5439.27 | 0.172 | 0.233 | {'HIT': 4000} |
| rphp-miss | 4000 | 4000 | 0 | 3076.85 | 0.309 | 0.403 | {'(none)': 4000} |

- rphp-hit / ols-lscache speedup: 1.272x

### concurrent

Client ceiling for this phase (no-work responder): **20402.1 req/s** (4 client process(es)). No server can measure above this.

| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |
|---|---|---|---|---|---|---|---|
| ols-lscache | 16000 | 16000 | 0 | 14236.55 | 0.481 | 0.698 | {'hit': 16000} |
| rphp-hit | 16000 | 16000 | 0 | 16901.74 | 0.413 | 0.619 | {'HIT': 16000} |
| rphp-miss | 16000 | 16000 | 0 | 10461.17 | 0.711 | 0.865 | {'(none)': 16000} |

- rphp-hit / ols-lscache speedup: 1.187x

## Caveats

- Loopback client on the same host; client CPU and kernel TCP costs are in both modes.
- The client ceiling reported per phase bounds every number: a mode at the ceiling is client-limited, and a mode below it is server-limited.
- rphp-hit is an in-process memory cache; OLS LSCache is an on-disk/shm cache with a different storage path, so this measures the served-response path, not the storage medium.
- OLS LSCache is a server-side cache of the PHP response; rphp-hit is the same idea at the rphp front. Both are measured over HTTP against the same fixture.
- The OLS side needs `enableCache 1` in its `module cache` block; without it the OLS column measures an uncached server and the comparison is void.
- No soak, no memory-leak proof, no external security audit.
