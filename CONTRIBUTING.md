# Contributing to `rphp`

## Prerequisites

- **Rust:** Stable toolchain (`cargo`, `clippy`).
- **PHP Embed (optional):** Required only when building/testing `--all-features` or `php-embed`. Build PHP 8.3 with `--enable-embed=static` (non-ZTS) and set `RPHP_PHP_ROOT` to its install prefix.

## Testing & Linting

```sh
# Default workspace tests
cargo test --workspace

# Full-feature tests (requires RPHP_PHP_ROOT for php-embed)
cargo test --workspace --all-features

# Clippy
cargo clippy --workspace -- -D warnings
```

- **Compare test counts:** Do not rely on a green exit code alone; compare the reported test count against previous runs to ensure tests were not accidentally dropped.
- **Process cleanup:** If you run server binaries or benchmarks manually, kill the process group so `rphp-worker` / `lsphp` children are not orphaned.

## Benchmarking

- Pin benchmarks and soak tests to your actual core budget (e.g., `taskset -c 0-3`).
- Use unique query strings for cache-miss benchmarks so responses are not served from cache.
- See [`benchmarks/cache_vs_lscache/README.md`](benchmarks/cache_vs_lscache/README.md) for harness details.

## License

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in `rphp` shall be licensed under the [Apache License, Version 2.0](LICENSE), without any additional terms or conditions.
