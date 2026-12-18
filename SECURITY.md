# Security Policy

> **Pre-production notice:** `rphp` has not yet undergone an independent external security audit. Do not deploy it on untrusted public networks without your own review.

## Documented Security Boundaries

- **Cache-hit validity ([ADR 0001](docs/decisions/0001-cache-hit-validity.md)):** Cached bodyless PHP `GET` responses remain authoritative until TTL/stale-window expiry or explicit purge, even if the underlying script is deleted or modified. Operators must purge the cache on deploy when immediate invalidation is required.
- **Filesystem & log isolation:** PHP misses pass docroot containment checks, `open_basedir` confinement, and `O_NOFOLLOW` log-file opening.
- **Resource bounds:** Header, body, and PHP admission deadlines are bounded; `max_execution_time` is `ZEND_INI_SYSTEM`-locked.
- **UDS peercred:** Unix domain socket `peercred` checks currently fail closed (`TODO` in `rphp-server`).

## Reporting a Vulnerability

Please report security issues privately using **GitHub Security Advisories** (or private maintainer contact) rather than opening a public issue.
