# 0001 — Cache hits stay valid until expiry or purge

- **Status:** accepted (2026-10-27)
- **Context:** async PHP cache-hit path

## Context

The async front's PHP cache fast path originally re-validated the request against
the filesystem on every hit: canonical docroot + `resolve_script_under`
(`symlink_metadata` per path segment, `canonicalize` on a symlink). That work ran
on the blocking pool, so every cache hit cost a PHP admission slot, a blocking
thread hop, a second head parse and several request copies. Measured cache-hit
throughput was ~8.7k req/s with 321 µs of front CPU per request.

Removing admission and copies while keeping the filesystem check measured
**neutral** (0.965× / 0.993×, within noise): the thread hop was the cost, not the
parsing.

## Decision

A cached response is authoritative **until its TTL (including the configured
stale window) expires, or the entry is purged**. Serving it does not consult the
filesystem, take an admission slot, or leave the runtime.

Deleting a script, or replacing it with a symlink that leaves the docroot, does
**not** revoke bytes already cached.

## Consequences

**Positive**

- Cache hits measured 8,692 → 24,022 req/s (2.76×) and 321 → 47 µs CPU/request.
- One shared renderer, so sync and async fronts emit identical bytes.
- Misses are unchanged: filesystem resolution, containment checks and bounded
  admission still run before any PHP executes.

**Negative / accepted**

- A deployment that removes or moves a script keeps serving the old response
  until TTL/purge. **Operators must purge the cache as part of a deploy** when
  immediate invalidation is required.
- The behaviour now differs from the embedded/worker-pool miss path, which does
  check the filesystem — by design: the check gates *execution*, not *serving*.

## Alternatives considered

| Alternative | Why rejected |
|---|---|
| Keep per-hit filesystem checks off-thread | Measured neutral; keeps the hop and the admission coupling |
| Check the filesystem on the runtime thread | Blocks the reactor on `stat`/`canonicalize` |
| Watch the filesystem and invalidate | No dependency-free portable watcher; large surface for a cache |
| Refuse to cache anything | Removes the entire benefit |

## Evidence

- `benchmarks/cache_vs_lscache/results/async-cache-20261027/alternating-ab.txt`
  (old binary SHA-256 `957b8676acfb3ce43df9c9404b917701f118b2244ff8680576392d08a4deb2df`)
- Regression tests: `php_cache_hit_bypasses_admission_but_malformed_and_miss_do_not`,
  `php_cache_hit_survives_script_changes_until_purge`,
  `php_cache_expired_beyond_stale_falls_through`,
  `cache_probe_miss_never_joins_an_in_flight_fill`,
  `php_cache_hit_does_not_hop_through_the_blocking_pool`,
  `render_php_cache_hit_matches_serve_wrapper_bytes`.
