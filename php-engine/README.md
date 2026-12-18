# `r-php` (`php-engine`)

Embedded PHP 8.3 (non-ZTS) runtime and standalone `rphp-worker` binary for `rphp`.

## Build Prerequisites

`r-php` links against a static `libphp.a` built with `--enable-embed=static` (non-ZTS).

- **Default PHP root:** `../../php-lsapi/install` (relative to `php-engine/`).
- **Custom PHP root:** set `RPHP_PHP_ROOT=/path/to/php-install` before building.
- **Server integration:** `rphp-server` enables this crate via the optional `php-embed` feature. Default `rphp-server` builds do not link PHP.

## Architecture & Safety Guarantees

- **Single dedicated NTS OS thread:** All Zend calls run on one dedicated OS thread behind a bounded queue; no PHP calls occur on HTTP worker threads.
- **FFI safety:** All Zend calls are wrapped in `zend_try`/`zend_end_try` so no `longjmp` crosses the Rust FFI boundary.
- **Timeouts:** Per-script execution timeout via `max_execution_time` (default 30s, `ZEND_INI_SYSTEM`-locked). Timeouts map to HTTP `504` and do not poison the runtime; a hard-timeout last resort terminates the process (`_exit(124)`).
- **Fatal recovery:** Fatal-class errors fail the current request (`500`) and recover on the next clean request; 3 consecutive fatals poison the runtime (`503` until recycled).
- **Isolation & uploads:** `open_basedir` confinement and `O_NOFOLLOW` log-file opening are applied per request; `multipart/form-data` uploads populate `$_FILES` (`file_uploads=1`).

## Limitations

Because `r-php` is a single non-thread-safe runtime, requests within one `r-php` instance are serialized. For multi-process PHP parallelism, use `rphp-server`'s `worker-pool` feature with the `rphp-worker` binary.
