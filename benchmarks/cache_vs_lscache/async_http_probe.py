#!/usr/bin/env python3
"""Probe the async HTTP/1.1 front (`examples/serve_async`): idle capacity + PHP load.

This is a standalone, repeatable probe for the Tokio front added by the
`async-http` feature. It does not assert that the front is finished; it
measures what the current code path actually does and fails loudly when the
code path or the build cannot support the scenario.

What it does (in order)
-----------------------
1. Starts the `serve_async` example in its own process group. The server is
   always stopped by that group: SIGTERM first, SIGKILL only to the same
   group after a grace period. No other process is ever signalled.
2. Waits for `GET /healthz` to answer, then runs a PHP preflight against the
   same fixture the other harnesses use (`bench_cache.php`, body prefix
   `BENCH-CACHE-BODY-V1`). A 404/503/empty response is a setup failure, not
   a benchmark result.
3. Opens N idle TCP connections (default 10000). By default no request is
   sent, so a fresh socket waits under `header_timeout` for its first request.
   With `--prime-idle` every held connection instead sends one `/healthz`,
   has its complete 200 response validated (status line, Content-Length or
   chunked framing, and a keep-alive-safe response), and is then left idle;
   priming is done in bounded batches (default 64 sockets) interleaved with
   opening, so 10k connections do not need 10k simultaneous in-flight
   requests/responses and no socket waits out the whole connect ramp under
   `header_timeout`.
   The probe reports how many connects succeeded/failed and samples the
   server's RSS, thread count and file-descriptor count before/after. TCP
   connect success alone does NOT prove the application accepted the
   connection (the kernel backlog can accept before the front drops it at
   `max_conns`); the probe therefore also samples a few held connections with
   one `/healthz` request and reports the server fd delta. Those checks expose
   over-cap drops instead of hiding them. Priming failures are counted and
   reported separately (`idle.prime`), not folded into connect failures or
   the post-open liveness sample.
4. Runs repeated keep-alive HTTP/1.1 requests for the PHP fixture from
   multiple *client processes* (default 8 processes x 4 connections each).
   Every request uses a unique query so the response cache cannot coalesce
   them; PHP execution is what is measured. Aggregate response latency and
   per-category failures are reported.
5. Holds the idle connections during the load phase by default (the realistic
   10k-idle-connections scenario). `--max-conns` is passed through verbatim.
   If it is not supplied, the probe uses
   `idle + procs * conns + 64` and says so.

Honest reporting / current behavior
-----------------------------------
The probe reports the wire behavior of the binary it is given; it does not
assume that keep-alive "should" work.

* PHP keep-alive (current source): `async_http` buffers the bounded request
  body, runs the existing sync handler against a per-request in-memory
  `MemConn`, and writes the captured response asynchronously. The socket stays
  in the async task. When the sync handler returns `Some(consumed)`, the served
  bytes are drained and the next request (including pipelined bytes) is served
  on the same socket. Repeated PHP requests on one connection are therefore
  expected to work. A `premature_close` is a real regression (or a stale
  binary), not an assumed limitation.
* Fresh connections vs established keep-alive: `read_head` uses `idle_timeout`
  for the first byte only after a response has already been served on that
  connection. A fresh socket waiting for its very first request is still
  bounded by `header_timeout` (default 5s). The default idle phase opens fresh
  sockets and sends no request, so silent fresh sockets may be closed at that
  timeout; the server fd delta and liveness sample report it. The probe does
  not treat TCP connect success as application retention. To hold these fresh
  requestless TCP sockets open during the ramp, pass
  `--env RPHP_TIMEOUT_MS=120000` (this also raises the header/body and idle
  timeouts) and compare the fd delta.
* Primed keep-alive (`--prime-idle`, the production-safe A/B mode): after one
  `/healthz` response has been served on a socket, the server's subsequent
  wait is bounded by `idle_timeout` (60s by default), not `header_timeout`.
  Priming therefore makes the default 5s `header_timeout` sufficient and
  avoids `RPHP_TIMEOUT_MS=120000`; the priming request itself uses the normal
  `--timeout` seconds for its send/read. Batch size is `--prime-batch`
  (default 64); lower it if a small blocking pool struggles with the
  concurrent `/healthz` batch. A socket that fails priming is
  counted as a priming failure and closed, so it is not silently treated as
  held. The mode is opt-in: the default remains raw/requestless to preserve
  historical capacity numbers. Use it when the A/B is meant to measure
  established idle keep-alive retention rather than the kernel accept backlog.
  If the configured `idle_timeout` is shorter than `--settle` plus the load
  phase, primed sockets can still be closed by the server; that is reported
  through the fd delta, the post-prime liveness sample, and (in `--json-out`)
  the priming stats.
  Priming issues N `/healthz` requests, so one-time Tokio blocking-pool
  warm-up can appear in the main-process thread/RSS delta. Read the main
  KiB/conn figure as a capacity indicator, not pure per-socket memory; the
  tree figure additionally includes worker processes and shared pages.
* `Server::new_async` (current source): the shared server is built with
  `Server::new_async`, whose sync-front thread pool starts with one worker
  because the async front dispatches on Tokio's blocking pool. Baseline
  threads should be small. If the baseline tracks `max_conns` instead (for
  example ~1030 at a large cap, or ~138 at `max_conns=132`), the binary
  predates this change; the probe reports the actual count.
* Stale binaries: if PHP requests still close after each response, or baseline
  threads scale with `max_conns` instead of staying near a handful, the
  launched binary is older than the source's per-request `MemConn` /
  `new_async` changes. Rebuild with the command below before trusting the
  numbers; the probe reports what it actually observed rather than forcing a
  pass.

A failing load or confirmed idle failure exits non-zero unless
`--allow-failures` is given. That is deliberate: the probe is a diagnostic,
not a green checkmark.

`--smoke` is a low-load run (64 idle connections, 2 client processes, 2
connections each) for CI/laptops. The full default is 10k idle + 8x4 clients.

Prerequisites (the probe fails clearly when they are missing)
-------------------------------------------------------------
* A Linux host with `/proc` (RSS/threads/fds are read from `/proc/<pid>`).
* Python 3.9+ (stdlib only; no third-party packages).
* The server binary built with the features this probe needs:

      cd /var/www/vhosts/universe-reverse/rphp
      cargo build --release -p rphp-server \\
          --features "async-http,php-embed,worker-pool" \\
          --example serve_async
      cargo build --release -p r-php --bin rphp-worker

  The probe looks for `target/release/examples/serve_async` first, then
  `target/debug/examples/serve_async`, or use `--server-bin`. A binary built
  without `php-embed`/`worker-pool` still starts, but the PHP preflight gets
  a 503 (or an empty close) and the probe exits with a build hint rather than
  reporting a fake throughput number. Point `--worker-bin` at
  `target/release/rphp-worker` for `--backend worker-pool`.
* The existing shared fixture (same as the other cache benchmarks):

      /var/www/vhosts/universe-reverse/ols-live/Example/html/bench_cache.php

  Override with `--docroot` / `--path`. The response body must start with
  `BENCH-CACHE-BODY-V1` (override with `--expect-prefix`).
* A free loopback port (default 19470). The async front refuses public binds
  unless `RPHP_ALLOW_PUBLIC` is set; this probe only uses loopback.

Usage
-----
Full run (10k idle, 8 client processes x 4 conns x 125 req, worker pool of 8):

    python3 async_http_probe.py

Re-run the full 10k benchmark against the current release binary after the
per-request `MemConn` / `Server::new_async` changes; do not reuse numbers
measured against an older binary.

Smoke run (safe on a laptop):

    python3 async_http_probe.py --smoke

Production-safe A/B with established keep-alive idle connections (normal 5s
header timeout, no RPHP_TIMEOUT_MS override):

    python3 async_http_probe.py --prime-idle --smoke
    python3 async_http_probe.py --prime-idle --timeout 5 --json-out /tmp/async-primed.json

The comparison arm should keep the default raw/requestless mode:

    python3 async_http_probe.py --json-out /tmp/async-raw.json

Embedded PHP instead of the worker pool:

    python3 async_http_probe.py --smoke --backend embed

Explicit cap / smaller run, and save machine-readable results:

    python3 async_http_probe.py --idle 2000 --procs 4 --conns 4 \\
        --requests-per-conn 50 --max-conns 4096 \\
        --json-out /tmp/async-probe.json

Show strict no-reconnect behavior (a closed connection is not retried; the
remaining requests are reported as shortfall):

    python3 async_http_probe.py --smoke --no-reconnect

Metrics reported
----------------
* idle: requested/accepted/failed connects, failure reasons, fd soft/hard
  limit, liveness sample (200/closed/timeout/bad), main and process-tree RSS
  (MiB), threads, fds, RSS delta and KiB/connection for the main process and
  for the whole process tree (the tree includes workers and counts shared
  pages once per process), fd delta. With `--prime-idle`, `idle.prime`
  reports attempted/primed/failed counts, failure reasons/examples, HTTP
  statuses, batch size, and elapsed time separately.
* load: logical requests, wire attempts, completed responses read, successful
  responses, HTTP status histogram, body mismatches, premature closes,
  protocol-close responses, timeouts, connect/other errors, shortfall,
  reconnect/retry counts, wall time, successful and response throughput, and
  per-client-process ok/response counts. Failed sends are counted in the
  failure categories, not as responses read.
* server CPU: process-tree CPU seconds, % of one core, microseconds per
  successful response (worker-pool children included when present).
* process tree note: RSS is the sum of per-process VmRSS, so shared pages are
  counted once per process; it is a capacity indicator, not PSS.

Exit codes
----------
0   probe completed with no load failures and no confirmed idle failures
    (`--allow-failures` makes a failing probe exit 0 but still prints/report
    FAIL)
1   probe completed; load failures (keep-alive closes, HTTP/body errors,
    timeouts, shortfall) or confirmed idle failures (connect errors, a
    liveness sample that was closed/timed out/non-200, or with `--prime-idle`
    any priming failure) were observed. A server-fd shortfall is reported as a
    warning/estimate, not by itself a hard failure, because the remaining
    difference can be accept backlog.
2   setup/prerequisite failure (binary/features/fixture/port/startup/PHP
    preflight), or invalid arguments
130 interrupted

Environment visibility
---------------------
The server is launched with a deliberately small environment (PATH, HOME,
TMPDIR, and the RPHP_* values this probe sets) so ambient RPHP_* variables
cannot silently change the configuration. Add extra server environment with
`--env KEY=VALUE` (repeatable); those values override the generated ones.
"""

from __future__ import annotations

import argparse
import collections
import datetime
import errno
import http.client
import json
import os
import resource
import signal
import socket
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

# ---------------------------------------------------------------------------
# Constants and paths
# ---------------------------------------------------------------------------

SCRIPT = Path(__file__).resolve()
REPO = SCRIPT.parents[2]  # rphp/benchmarks/cache_vs_lscache -> rphp
TARGET = REPO / "target"
DEFAULT_DOCROOT = Path("/var/www/vhosts/universe-reverse/ols-live/Example/html")
DEFAULT_PATH = "/bench_cache.php"
DEFAULT_PREFIX = "BENCH-CACHE-BODY-V1"
DEFAULT_PORT = 19470
DEFAULT_PRIME_BATCH = 64

EXIT_OK = 0
EXIT_LOAD_FAIL = 1
EXIT_SETUP_FAIL = 2

BUILD_HINT = f"""\
build the serve_async example with the features this probe needs:
  cd {REPO}
  cargo build --release -p rphp-server --features "async-http,php-embed,worker-pool" --example serve_async
  cargo build --release -p r-php --bin rphp-worker
Then run this probe, or point --server-bin/--worker-bin at the built files."""

FAILURE_KEYS = (
    "body_errors",
    "premature_close",
    "server_close",
    "timeouts",
    "connect_errors",
    "other_errors",
    "internal_errors",
    "shortfall",
)


class ProbeError(Exception):
    """A setup/precondition failure (exit code 2)."""


# ---------------------------------------------------------------------------
# Small utilities
# ---------------------------------------------------------------------------


def _utc_now() -> str:
    return datetime.datetime.now(datetime.timezone.utc).isoformat()


def _fmt_mib(kb) -> str:
    return "?" if kb is None else f"{kb / 1024.0:.1f} MiB"


def _fmt_delta(kb) -> str:
    if kb is None:
        return "?"
    sign = "+" if kb >= 0 else ""
    return f"{sign}{kb / 1024.0:.1f} MiB"


def _read_log_tail(path, max_bytes: int = 8192) -> str:
    try:
        with open(path, "rb") as f:
            f.seek(0, os.SEEK_END)
            size = f.tell()
            f.seek(max(0, size - max_bytes))
            data = f.read()
        return data.decode("utf-8", "replace").strip()
    except OSError:
        return ""


def _fail_with_log(message: str, log_path) -> ProbeError:
    tail = _read_log_tail(log_path)
    if tail:
        message += "\n--- server log (tail) ---\n" + tail
    return ProbeError(message)


def _parse_extra_env(items):
    out = {}
    for item in items or []:
        if "=" not in item:
            raise ProbeError(f"--env expects KEY=VALUE, got {item!r}")
        key, value = item.split("=", 1)
        if not key:
            raise ProbeError(f"--env key is empty in {item!r}")
        out[key] = value
    return out


# ---------------------------------------------------------------------------
# Binary/fixture discovery
# ---------------------------------------------------------------------------


def _default_server_bin():
    env = os.environ.get("RPHP_ASYNC_SERVE_BIN")
    if env:
        return Path(env)
    for candidate in (
        TARGET / "release/examples/serve_async",
        TARGET / "debug/examples/serve_async",
    ):
        if candidate.is_file():
            return candidate
    return None


def _default_worker_bin():
    env = os.environ.get("RPHP_WORKER_BIN")
    if env:
        return Path(env)
    for candidate in (
        TARGET / "release/rphp-worker",
        TARGET / "debug/rphp-worker",
    ):
        if candidate.is_file():
            return candidate
    return None


def _require_executable(path: Path, label: str):
    if not path.is_file():
        raise ProbeError(f"{label} not found: {path}\n\n{BUILD_HINT}")
    if not os.access(path, os.X_OK):
        raise ProbeError(f"{label} is not executable: {path}\nchmod +x it or rebuild.\n\n{BUILD_HINT}")


def _resolve_inputs(args):
    fixture = Path(args.docroot) / args.path.lstrip("/")
    if "?" in args.path:
        raise ProbeError("--path must be a URL path without a query string; the probe adds its own")
    if not Path(args.docroot).is_dir():
        raise ProbeError(f"docroot is not a directory: {args.docroot}")
    if not fixture.is_file():
        raise ProbeError(
            f"PHP fixture not found: {fixture}\n"
            "This probe uses the same bench_cache.php fixture as the other cache "
            "benchmarks. Create it there or pass --docroot/--path."
        )

    server_bin = Path(args.server_bin) if args.server_bin else _default_server_bin()
    if server_bin is None:
        raise ProbeError(
            "serve_async binary not found (looked in target/release/examples and "
            "target/debug/examples).\n" + BUILD_HINT
        )
    server_bin = server_bin.resolve()
    _require_executable(server_bin, "serve_async binary")

    worker_bin = None
    if args.backend == "worker-pool":
        worker_bin = Path(args.worker_bin) if args.worker_bin else _default_worker_bin()
        if worker_bin is None:
            raise ProbeError(
                "--backend worker-pool needs rphp-worker, but it was not found "
                "(looked in target/release and target/debug).\n" + BUILD_HINT
            )
        worker_bin = worker_bin.resolve()
        _require_executable(worker_bin, "worker binary")

    if not (1 <= args.port <= 65535):
        raise ProbeError("--port must be in 1..65535 (port 0 cannot be discovered by this probe)")
    if args.host not in ("127.0.0.1", "localhost"):
        raise ProbeError(
            "serve_async refuses non-loopback binds unless RPHP_ALLOW_PUBLIC is set; "
            "this probe supports 127.0.0.1 or localhost. IPv6 literals are rejected "
            "because async_http::bind_async's loopback check splits the bind string "
            "on ':' and would refuse '[::1]:port'."
        )
    if args.procs < 1 or args.conns < 1:
        raise ProbeError("--procs and --conns must be >= 1")
    if args.requests_per_conn < 1:
        raise ProbeError("--requests-per-conn must be >= 1")
    if args.idle < 0:
        raise ProbeError("--idle must be >= 0")
    if args.prime_batch < 1:
        raise ProbeError("--prime-batch must be >= 1")
    if args.verify_idle < 0:
        raise ProbeError("--verify-idle must be >= 0")
    if args.warmup < 0:
        raise ProbeError("--warmup must be >= 0")
    if args.max_conns < 0:
        raise ProbeError("--max-conns must be >= 0 (0 means auto)")
    if args.worker_pool_size < 1:
        raise ProbeError("--worker-pool-size must be >= 1")
    if args.async_workers < 0 or args.blocking_threads < 0:
        raise ProbeError("--async-workers and --blocking-threads must be >= 0")
    if args.cache_ttl < 0:
        raise ProbeError("--cache-ttl must be >= 0")
    if args.timeout <= 0:
        raise ProbeError("--timeout must be > 0")
    if args.startup_timeout <= 0:
        raise ProbeError("--startup-timeout must be > 0")
    if args.load_timeout <= 0:
        raise ProbeError("--load-timeout must be > 0")
    if args.preflight_attempts < 1:
        raise ProbeError("--preflight-attempts must be >= 1")
    if args.preflight_delay < 0:
        raise ProbeError("--preflight-delay must be >= 0")
    if args.preflight_timeout <= 0:
        raise ProbeError("--preflight-timeout must be > 0")
    if args.settle < 0:
        raise ProbeError("--settle must be >= 0")
    if args.json_out:
        parent = Path(args.json_out).expanduser().parent
        if not parent.is_dir():
            raise ProbeError(f"--json-out parent directory does not exist: {parent}")

    return {
        "fixture": fixture,
        "server_bin": server_bin,
        "worker_bin": worker_bin,
        "extra_env": _parse_extra_env(args.env),
    }


# ---------------------------------------------------------------------------
# Server process lifecycle
# ---------------------------------------------------------------------------


def _check_port_free(host: str, port: int):
    family = socket.AF_INET6 if ":" in host else socket.AF_INET
    s = socket.socket(family, socket.SOCK_STREAM)
    try:
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind((host, port))
    except OSError as e:
        raise ProbeError(
            f"port {host}:{port} is not available ({e}); choose another --port"
        ) from e
    finally:
        s.close()


def _open_log(args):
    if args.log_file:
        path = Path(args.log_file).expanduser()
        try:
            handle = open(path, "wb", buffering=0)
        except OSError as e:
            raise ProbeError(f"cannot open --log-file {path}: {e}") from e
        return path, handle, False

    tmpdir = "/tmp/opencode" if Path("/tmp/opencode").is_dir() else None
    fd, name = tempfile.mkstemp(
        prefix="rphp-async-probe-", suffix=".log", dir=tmpdir
    )
    return Path(name), os.fdopen(fd, "wb", buffering=0), True


def _launch_server(server_bin: Path, env, log_handle):
    try:
        proc = subprocess.Popen(
            [str(server_bin)],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=log_handle.fileno(),
            stderr=subprocess.STDOUT,
            close_fds=True,
            start_new_session=True,
        )
    except OSError as e:
        raise ProbeError(f"failed to launch {server_bin}: {e}") from e

    # Capture the process group while the leader is definitely alive. The
    # leader can exit while worker-pool children in the same group survive,
    # so cleanup needs the captured pgid rather than a fresh getpgid().
    pgid = None
    try:
        pgid = os.getpgid(proc.pid)
    except (ProcessLookupError, PermissionError):
        pass
    return proc, pgid


def _process_group_members(pgid):
    """PIDs in `pgid` (from /proc), used to verify before/after signalling."""
    members = []
    try:
        entries = os.scandir("/proc")
    except OSError:
        return members
    with entries:
        for entry in entries:
            if not entry.name.isdigit():
                continue
            try:
                text = Path(entry.path, "stat").read_text(
                    encoding="utf-8", errors="replace"
                )
                rest = text.rsplit(")", 1)[1].split()
                if int(rest[2]) == pgid:
                    members.append(int(entry.name))
            except (OSError, IndexError, ValueError):
                continue
    return members


def _stop_server(proc, pgid):
    """Stop only the server's own process group; never signal anything else.

    `start_new_session=True` makes the child a session/group leader. `use_group`
    is only true when the captured pgid equals the child pid (not merely some
    inherited group) and is not this probe's own group. If the leader has
    already exited but workers remain in that group, the group is still
    cleaned up, but only after /proc confirms it has members.
    """
    if proc is None:
        return

    pid = proc.pid
    use_group = (
        pgid is not None
        and pgid == pid
        and pid > 1
        and pgid != os.getpgrp()
    )

    if use_group:
        members = _process_group_members(pgid)
        if proc.poll() is not None and not members:
            return
        try:
            os.killpg(pgid, signal.SIGTERM)
        except (ProcessLookupError, PermissionError):
            pass

        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            members = _process_group_members(pgid)
            if proc.poll() is not None and not members:
                break
            time.sleep(0.05)

        if _process_group_members(pgid):
            try:
                os.killpg(pgid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
    else:
        if proc.poll() is None:
            try:
                proc.terminate()
            except (ProcessLookupError, PermissionError):
                pass
        deadline = time.monotonic() + 5.0
        while proc.poll() is None and time.monotonic() < deadline:
            time.sleep(0.05)
        if proc.poll() is None:
            try:
                proc.kill()
            except (ProcessLookupError, PermissionError):
                pass

    try:
        proc.wait(timeout=5.0)
    except subprocess.TimeoutExpired:
        pass


def _install_sigterm():
    def _handler(_signum, _frame):
        raise KeyboardInterrupt

    try:
        signal.signal(signal.SIGTERM, _handler)
    except (ValueError, OSError):
        pass


# ---------------------------------------------------------------------------
# HTTP helpers
# ---------------------------------------------------------------------------


def _http_get(host, port, path, timeout):
    """One fresh-connection GET. Returns (status, body, seconds)."""
    conn = http.client.HTTPConnection(host, port, timeout=timeout)
    started = time.perf_counter()
    try:
        conn.request(
            "GET",
            path,
            headers={"Host": "probe", "Connection": "close"},
        )
        response = conn.getresponse()
        body = response.read()
        return response.status, body, time.perf_counter() - started
    finally:
        conn.close()


def _wait_ready(proc, host, port, timeout, log_path):
    start = time.perf_counter()
    deadline = start + timeout
    last = "no response"
    while time.monotonic() < deadline:
        rc = proc.poll()
        if rc is not None:
            raise _fail_with_log(
                f"server exited during startup (rc={rc})", log_path
            )
        remaining = max(0.1, min(1.0, deadline - time.monotonic()))
        try:
            status, body, _ = _http_get(host, port, "/healthz", remaining)
            if status == 200:
                return time.perf_counter() - start
            last = f"HTTP {status} {body[:80]!r}"
        except (OSError, http.client.HTTPException) as e:
            last = f"{type(e).__name__}: {e}"
        time.sleep(0.05)
    raise _fail_with_log(
        f"server did not answer /healthz within {timeout:.1f}s (last: {last})",
        log_path,
    )


def _preflight_php(args, inputs, host, port, log_path):
    """Require one real PHP 200 + expected body before opening 10k sockets.

    A 503/empty close here is almost always a missing php-embed/worker-pool
    feature or an unavailable worker binary; retry briefly, then fail with the
    build hint instead of printing a misleading load result.
    """
    prefix = args.expect_prefix.encode()
    last = "no response"
    for attempt in range(1, args.preflight_attempts + 1):
        sep = "&" if "?" in args.path else "?"
        path = (
            f"{args.path}{sep}async_probe_preflight="
            f"{os.getpid()}-{attempt}-{time.time_ns()}"
        )
        try:
            status, body, elapsed = _http_get(
                host, port, path, timeout=args.preflight_timeout
            )
        except (OSError, http.client.HTTPException) as e:
            last = f"{type(e).__name__}: {e}"
            time.sleep(args.preflight_delay)
            continue

        if status == 200:
            if not body.startswith(prefix):
                raise ProbeError(
                    "PHP preflight returned 200 but the body did not start with "
                    f"{args.expect_prefix!r} (got {body[:120]!r}). "
                    "The fixture is not the one this probe expects; check "
                    "--docroot/--path/--expect-prefix."
                )
            return {
                "status": status,
                "body_prefix": body[:len(prefix)].decode("utf-8", "replace"),
                "attempts": attempt,
                "latency_ms": elapsed * 1000.0,
            }

        if status == 404:
            raise _fail_with_log(
                "PHP preflight returned 404 for "
                f"{path}.\nThe fixture exists at {inputs['fixture']} but the "
                "server did not route it. Check --docroot/--path; if those are "
                "correct, the binary likely has no active php-embed/worker-pool "
                "backend.\n" + BUILD_HINT,
                log_path,
            )

        last = f"HTTP {status} {body[:120]!r}"
        time.sleep(args.preflight_delay)

    hint = ""
    if "503" in last:
        hint = (
            "\nThe async front answered 503. The binary may be missing "
            "php-embed/worker-pool, or the worker pool failed to start.\n"
            + BUILD_HINT
            + "\n"
        )
    elif "closed" in last.lower() or "remote" in last.lower():
        hint = (
            "\nThe async PHP path closed a fresh connection without a "
            "response. This is the code path this probe is meant to expose; "
            "check the server log and the async_http PHP hand-off.\n"
            + BUILD_HINT
            + "\n"
        )
    raise _fail_with_log(
        f"PHP preflight failed after {args.preflight_attempts} attempts "
        f"(last: {last}).{hint}",
        log_path,
    )


# ---------------------------------------------------------------------------
# /proc sampling
# ---------------------------------------------------------------------------


def _proc_status(pid):
    """Return {rss_kb, vm_kb, threads} from /proc/<pid>/status, or Nones."""
    out = {"rss_kb": None, "vm_kb": None, "threads": None}
    try:
        text = Path(f"/proc/{pid}/status").read_text(
            encoding="utf-8", errors="replace"
        )
    except OSError:
        return out
    for line in text.splitlines():
        if line.startswith("VmRSS:"):
            out["rss_kb"] = int(line.split()[1])
        elif line.startswith("VmSize:"):
            out["vm_kb"] = int(line.split()[1])
        elif line.startswith("Threads:"):
            out["threads"] = int(line.split()[1])
    return out


def _proc_cpu_ticks(pid):
    try:
        text = Path(f"/proc/{pid}/stat").read_text(
            encoding="utf-8", errors="replace"
        )
        fields = text.rsplit(")", 1)[1].split()
        return int(fields[11]) + int(fields[12])
    except (OSError, IndexError, ValueError):
        return 0


def _proc_fds(pid):
    try:
        return len(os.listdir(f"/proc/{pid}/fd"))
    except OSError:
        return None


def _children_map():
    """pid -> ppid for every process visible in /proc."""
    parents = {}
    try:
        entries = os.scandir("/proc")
    except OSError:
        return parents
    with entries:
        for entry in entries:
            if not entry.name.isdigit():
                continue
            try:
                text = Path(entry.path, "stat").read_text(
                    encoding="utf-8", errors="replace"
                )
                rest = text.rsplit(")", 1)[1].split()
                parents[int(entry.name)] = int(rest[1])
            except (OSError, IndexError, ValueError):
                continue
    return parents


def _proc_tree(pid):
    parents = _children_map()
    children = collections.defaultdict(list)
    for child, parent in parents.items():
        children[parent].append(child)
    pids = [pid]
    seen = {pid}
    idx = 0
    while idx < len(pids):
        for child in children.get(pids[idx], ()):
            if child not in seen:
                seen.add(child)
                pids.append(child)
        idx += 1
    return pids


def _require_alive(proc, log_path, phase):
    rc = proc.poll()
    if rc is not None:
        raise _fail_with_log(
            f"server exited during {phase} (rc={rc})", log_path
        )


def _sample(pid):
    pids = _proc_tree(pid)
    rss = 0
    threads = 0
    cpu = 0
    fds = 0
    measured_fds = False
    for p in pids:
        status = _proc_status(p)
        if status["rss_kb"] is not None:
            rss += status["rss_kb"]
        if status["threads"] is not None:
            threads += status["threads"]
        cpu += _proc_cpu_ticks(p)
        nfds = _proc_fds(p)
        if nfds is not None:
            fds += nfds
            measured_fds = True
    main = _proc_status(pid)
    return {
        "pid": pid,
        "rss_kb": main["rss_kb"],
        "vm_kb": main["vm_kb"],
        "threads": main["threads"],
        "fds": _proc_fds(pid),
        "tree_rss_kb": rss,
        "tree_threads": threads,
        "tree_fds": fds if measured_fds else None,
        "tree_processes": len(pids),
        "cpu_ticks": cpu,
    }


# ---------------------------------------------------------------------------
# Idle connection phase
# ---------------------------------------------------------------------------


def _raise_fd_limit(need):
    """Try to raise RLIMIT_NOFILE soft limit to at least `need`."""
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    if hard == resource.RLIM_INFINITY:
        target = need
    else:
        target = min(need, hard)
    if soft < target:
        try:
            resource.setrlimit(resource.RLIMIT_NOFILE, (target, hard))
        except (ValueError, OSError):
            pass
    new_soft, new_hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    return {
        "soft_before": soft,
        "soft_after": new_soft,
        "hard": new_hard,
        "needed": need,
    }


def _new_prime_stats(batch):
    return {
        "requested": 0,
        "attempted": 0,
        "primed": 0,
        "failed": 0,
        "failure_reasons": {},
        "failure_examples": [],
        "http_status": {},
        "batch_size": batch,
        "elapsed_s": 0.0,
    }


def _merge_prime_stats(total, part):
    for key in ("requested", "attempted", "primed", "failed", "elapsed_s"):
        total[key] += part[key]
    for key in ("failure_reasons", "http_status"):
        for name, count in part[key].items():
            total[key][name] = total[key].get(name, 0) + count
    for example in part["failure_examples"]:
        if len(total["failure_examples"]) < 5:
            total["failure_examples"].append(example)


def _open_idle(host, port, count, timeout, log_path, proc, prime_batch=0):
    """Open idle connections, optionally priming each batch as it opens.

    Priming while opening matters for 10k under a normal 5s `header_timeout`:
    accepted-but-requestless sockets would otherwise age out during a connect
    ramp that takes longer than that timeout. Each batch is primed immediately
    after it opens, so no socket waits for the whole ramp.
    """
    live = []
    pending = []
    failure_counts = collections.Counter()
    examples = []
    aborted_early = False
    connected = 0
    connect_seconds = 0.0
    prime_stats = (
        _new_prime_stats(min(prime_batch, max(1, count))) if prime_batch else None
    )

    def prime_pending():
        nonlocal pending
        if not pending:
            return
        part, primed = _prime_idle(pending, timeout, len(pending), log_path, proc)
        _merge_prime_stats(prime_stats, part)
        live.extend(primed)
        pending = []

    try:
        for index in range(count):
            if index % 1000 == 0 and index:
                print(f"  idle: opened {index}/{count} ...", flush=True)
            if proc.poll() is not None:
                raise _fail_with_log(
                    f"server exited while opening idle connections "
                    f"({connected}/{count} open)",
                    log_path,
                )
            try:
                started = time.perf_counter()
                sock = socket.create_connection((host, port), timeout=timeout)
                connect_seconds += time.perf_counter() - started
                try:
                    sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                except OSError:
                    pass
                connected += 1
                if prime_batch:
                    pending.append(sock)
                else:
                    live.append(sock)
            except OSError as e:
                key = f"{type(e).__name__}:{e.errno}"
                failure_counts[key] += 1
                if len(examples) < 3:
                    examples.append(f"{type(e).__name__}: {e}")
                # EMFILE/ENFILE means our process cannot open more; continuing
                # would only manufacture identical failures.
                if e.errno in (errno.EMFILE, errno.ENFILE):
                    aborted_early = True
                    break
            if prime_batch and len(pending) >= prime_batch:
                prime_pending()
        if prime_batch:
            prime_pending()
    except BaseException:
        for sock in live + pending:
            try:
                sock.close()
            except OSError:
                pass
        raise

    return {
        "socks": live,
        "connected": connected,
        "connect_seconds": connect_seconds,
        "failure_counts": failure_counts,
        "failure_examples": examples,
        "aborted_early": aborted_early,
        "prime": prime_stats,
    }


def _read_head(sock, buffer=b"", limit=65536):
    """Read through the end of the response head.

    Returns `(head, rest)` where `rest` is any bytes already read past the
    blank line, or None on EOF/overflow. Keeping `rest` is what lets the
    priming reader consume a body without desynchronising the stream.
    """
    buf = buffer
    while b"\r\n\r\n" not in buf:
        chunk = sock.recv(65536)
        if not chunk:
            return None
        buf += chunk
        if len(buf) > limit:
            return None
    head, rest = buf.split(b"\r\n\r\n", 1)
    return head, rest


def _recv_head(sock, limit=65536):
    got = _read_head(sock, b"", limit)
    return None if got is None else got[0]


class _FrameError(Exception):
    """A response that cannot be framed as a complete keep-alive message."""

    def __init__(self, reason: str):
        super().__init__(reason)
        self.reason = reason


def _fill(sock, buf, limit):
    chunk = sock.recv(65536)
    if not chunk:
        raise _FrameError("closed_mid_body")
    buf.extend(chunk)
    if len(buf) > limit:
        raise _FrameError("body_too_large")


def _read_exact(sock, buf, count, limit):
    while len(buf) < count:
        _fill(sock, buf, limit)
    return bytes(buf[:count]), buf[count:]


def _read_chunked_body(sock, rest, limit):
    buf = bytearray(rest)
    body = bytearray()
    while True:
        while b"\r\n" not in buf:
            _fill(sock, buf, limit)
        line, _, remainder = bytes(buf).partition(b"\r\n")
        buf = bytearray(remainder)
        size_text = line.split(b";", 1)[0].strip()
        try:
            size = int(size_text, 16)
        except ValueError:
            raise _FrameError("bad_chunk_size")
        if size == 0:
            # Consume optional trailers up to the terminating blank line.
            while True:
                while b"\r\n" not in buf:
                    _fill(sock, buf, limit)
                trailer, _, remainder = bytes(buf).partition(b"\r\n")
                buf = bytearray(remainder)
                if not trailer:
                    return bytes(body), bytes(buf)
        while len(buf) < size + 2:
            _fill(sock, buf, limit)
        if bytes(buf[size:size + 2]) != b"\r\n":
            raise _FrameError("bad_chunk_terminator")
        body.extend(buf[:size])
        buf = buf[size + 2:]
        if len(body) > limit:
            raise _FrameError("body_too_large")


def _read_http_response(sock, timeout, initial=b"", max_body=1024 * 1024):
    """Read and validate one complete HTTP response on a kept-alive socket.

    Returns a dict with `status`, `body_len`, and `keep_alive`. Raises
    `_FrameError` for EOF, truncation, bad framing, oversized bodies, or bytes
    trailing the response (which would desynchronise the next request). The
    socket timeout is set to `timeout` for all reads.
    """
    sock.settimeout(timeout)
    got = _read_head(sock, initial)
    if got is None:
        raise _FrameError("closed_before_head")
    head, rest = got
    lines = head.split(b"\r\n")
    try:
        version, status_text = lines[0].split(b" ", 1)
        status = int(status_text.split(b" ", 1)[0])
    except (IndexError, ValueError):
        raise _FrameError("bad_status_line")

    headers = {}
    for line in lines[1:]:
        if not line or b":" not in line:
            continue
        name, _, value = line.partition(b":")
        key = name.strip().lower()
        value = value.strip()
        if key in headers:
            headers[key] += b"," + value
        else:
            headers[key] = value

    connection = headers.get(b"connection", b"").lower()
    if b"close" in connection:
        keep_alive = False
    elif version == b"HTTP/1.0":
        keep_alive = b"keep-alive" in connection
    else:
        keep_alive = True

    body_len = 0
    transfer = headers.get(b"transfer-encoding", b"").lower()
    if transfer:
        if b"chunked" not in transfer:
            raise _FrameError("unsupported_transfer_encoding")
        body, rest = _read_chunked_body(sock, rest, max_body)
        body_len = len(body)
    elif b"content-length" in headers:
        raw = headers[b"content-length"].split(b",", 1)[0].strip()
        try:
            length = int(raw)
        except ValueError:
            raise _FrameError("bad_content_length")
        if length < 0:
            raise _FrameError("bad_content_length")
        if length > max_body:
            raise _FrameError("body_too_large")
        body, rest = _read_exact(sock, bytearray(rest), length, max_body)
        body_len = len(body)
    elif 100 <= status < 200 or status in (204, 304):
        body_len = 0
    else:
        # A 200 with no Content-Length/chunked framing is close-delimited and
        # cannot be followed by another request on this socket.
        raise _FrameError("unframed_body")

    if rest:
        raise _FrameError("trailing_bytes")
    return {"status": status, "body_len": body_len, "keep_alive": keep_alive}


def _prime_idle(socks, timeout, batch, log_path, proc):
    """Send /healthz on every held socket, validate the full 200, keep it idle.

    Sends are done in batches, then each response in the batch is read to
    completion. That bounds in-flight requests and memory for 10k sockets
    without needing thousands of threads. A socket that fails priming is
    closed and excluded from the returned list; each failure is counted by
    category so it is reported separately from connect and liveness failures.
    """
    stats = {
        "requested": len(socks),
        "attempted": 0,
        "primed": 0,
        "failed": 0,
        "failure_reasons": collections.Counter(),
        "failure_examples": [],
        "http_status": collections.Counter(),
        "batch_size": batch,
        "elapsed_s": 0.0,
    }
    if not socks:
        stats["failure_reasons"] = {}
        stats["http_status"] = {}
        return stats, []
    request = (
        b"GET /healthz HTTP/1.1\r\n"
        b"Host: probe\r\n"
        b"Connection: keep-alive\r\n\r\n"
    )
    kept = []
    started = time.perf_counter()

    def record(reason, sock, example=None):
        stats["failure_reasons"][reason] += 1
        stats["failed"] += 1
        if example is not None and len(stats["failure_examples"]) < 5:
            stats["failure_examples"].append(example)
        try:
            sock.close()
        except OSError:
            pass

    for start in range(0, len(socks), batch):
        chunk = socks[start:start + batch]
        pending = []
        for sock in chunk:
            stats["attempted"] += 1
            try:
                sock.settimeout(timeout)
                sock.sendall(request)
                pending.append(sock)
            except (socket.timeout, TimeoutError) as e:
                record("send_timeout", sock, f"send: {type(e).__name__}: {e}")
            except OSError as e:
                record(f"send_{type(e).__name__}", sock, f"send: {type(e).__name__}: {e}")

        for sock in pending:
            try:
                result = _read_http_response(sock, timeout)
            except _FrameError as e:
                record(e.reason, sock, f"read: {e.reason}")
                continue
            except (socket.timeout, TimeoutError) as e:
                record("read_timeout", sock, f"read: {type(e).__name__}: {e}")
                continue
            except OSError as e:
                record(f"read_{type(e).__name__}", sock, f"read: {type(e).__name__}: {e}")
                continue

            stats["http_status"][str(result["status"])] += 1
            if result["status"] != 200:
                record(f"status_{result['status']}", sock)
            elif not result["keep_alive"]:
                record("not_keep_alive", sock)
            else:
                stats["primed"] += 1
                kept.append(sock)

        done = stats["primed"] + stats["failed"]
        if start and start % (batch * 8) == 0:
            print(
                f"  prime-idle: {done}/{len(socks)} attempted, "
                f"{stats['primed']} primed, {stats['failed']} failed ...",
                flush=True,
            )
        if proc.poll() is not None:
            raise _fail_with_log(
                f"server exited while priming held connections "
                f"({stats['primed']}/{len(socks)} primed)",
                log_path,
            )

    stats["failed"] = stats["attempted"] - stats["primed"]
    stats["elapsed_s"] = time.perf_counter() - started
    stats["failure_reasons"] = dict(sorted(stats["failure_reasons"].items()))
    stats["http_status"] = dict(sorted(stats["http_status"].items()))
    return stats, kept


def _verify_idle(socks, sample, host, port, timeout):
    """Send /healthz on evenly spaced held sockets; return counters + kept list."""
    stats = {"sampled": 0, "ok": 0, "closed": 0, "timeout": 0, "bad": 0}
    if sample <= 0 or not socks:
        return stats, socks
    sample = min(sample, len(socks))
    step = max(1, len(socks) // sample)
    chosen = socks[::step][:sample]
    bad = set()
    request = (
        b"GET /healthz HTTP/1.1\r\n"
        b"Host: probe\r\n"
        b"Connection: keep-alive\r\n\r\n"
    )
    for sock in chosen:
        stats["sampled"] += 1
        try:
            sock.settimeout(timeout)
            sock.sendall(request)
            head = _recv_head(sock)
            if head is None:
                stats["closed"] += 1
                bad.add(id(sock))
                continue
            status = 0
            try:
                status = int(head.split(b"\r\n", 1)[0].split()[1])
            except (IndexError, ValueError):
                stats["bad"] += 1
                continue
            if status == 200:
                stats["ok"] += 1
            else:
                stats["bad"] += 1
        except (socket.timeout, TimeoutError):
            stats["timeout"] += 1
            bad.add(id(sock))
        except OSError:
            stats["closed"] += 1
            bad.add(id(sock))

    kept = []
    for sock in socks:
        if id(sock) in bad:
            try:
                sock.close()
            except OSError:
                pass
        else:
            kept.append(sock)
    return stats, kept


# ---------------------------------------------------------------------------
# Load phase: child client implementation
# ---------------------------------------------------------------------------


def _new_client_stats():
    return {
        "ok": 0,
        "http_status": {},
        "body_errors": 0,
        "premature_close": 0,
        "server_close": 0,
        "timeouts": 0,
        "connect_errors": 0,
        "other_errors": 0,
        "internal_errors": 0,
        "shortfall": 0,
        "attempts": 0,
        "responses_read": 0,
        "connections_opened": 0,
        "retries": 0,
        "latency_ms_sum": 0.0,
        "latency_ms_max": 0.0,
    }


def _merge_stats(dst, src):
    for key, value in src.items():
        if key == "http_status":
            for status, count in value.items():
                dst["http_status"][status] = dst["http_status"].get(status, 0) + count
        elif key == "latency_ms_max":
            # Each connection/client reports its own maximum. Aggregating
            # those maxima by addition produced impossible values (sometimes
            # larger than the entire load phase); the global maximum is max().
            dst[key] = max(dst.get(key, 0.0), value)
        elif isinstance(value, (int, float)):
            dst[key] = dst.get(key, 0) + value


def _failure_events(stats):
    total = sum(int(stats.get(key, 0)) for key in FAILURE_KEYS)
    total += sum(int(v) for v in stats.get("http_status", {}).values())
    return total


def _close_conn(conn):
    if conn is None:
        return
    try:
        conn.close()
    except Exception:
        pass


def _new_conn(cfg):
    conn = http.client.HTTPConnection(
        cfg["host"], cfg["port"], timeout=cfg["timeout"]
    )
    conn.connect()
    if conn.sock is not None:
        try:
            conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        except OSError:
            pass
    return conn


def _client_slot(cfg, cid):
    stats = _new_client_stats()
    per_conn = cfg["per_conn"]
    reconnect = bool(cfg["reconnect"])
    prefix = cfg["prefix"].encode()
    sep = "&" if "?" in cfg["path"] else "?"
    max_retries = per_conn * 2 + 16
    i = 0
    retries = 0
    conn = None

    def fail_remaining():
        stats["shortfall"] += per_conn - i

    def recover():
        nonlocal conn, retries
        _close_conn(conn)
        conn = None
        if not reconnect:
            fail_remaining()
            return False
        retries += 1
        stats["retries"] += 1
        if retries > max_retries:
            fail_remaining()
            return False
        return True

    try:
        while i < per_conn:
            stats["attempts"] += 1
            if conn is None:
                try:
                    conn = _new_conn(cfg)
                    stats["connections_opened"] += 1
                except (OSError, http.client.HTTPException):
                    stats["connect_errors"] += 1
                    if not recover():
                        break
                    time.sleep(0.01)
                    continue

            target = (
                f"{cfg['path']}{sep}async_probe="
                f"{cfg['tag']}-{cid}-{i}-{retries}"
            )
            started = time.perf_counter()
            try:
                conn.putrequest(
                    "GET",
                    target,
                    skip_host=True,
                    skip_accept_encoding=True,
                )
                conn.putheader("Host", "probe")
                conn.putheader("Connection", "keep-alive")
                conn.endheaders()
                response = conn.getresponse()
                body = response.read()
                elapsed_ms = (time.perf_counter() - started) * 1000.0

                stats["responses_read"] += 1
                stats["latency_ms_sum"] += elapsed_ms
                if elapsed_ms > stats["latency_ms_max"]:
                    stats["latency_ms_max"] = elapsed_ms

                status = response.status
                will_close = response.will_close
                if status != 200:
                    key = str(status)
                    stats["http_status"][key] = stats["http_status"].get(key, 0) + 1
                elif not body.startswith(prefix):
                    stats["body_errors"] += 1
                else:
                    stats["ok"] += 1

                # The request was consumed either way. A protocol `close` is
                # not an HTTP error, but it is a keep-alive failure.
                i += 1
                if will_close:
                    stats["server_close"] += 1
                    _close_conn(conn)
                    conn = None
                    if not reconnect:
                        fail_remaining()
                        break
            except (
                http.client.RemoteDisconnected,
                http.client.IncompleteRead,
                BrokenPipeError,
                ConnectionResetError,
                ConnectionAbortedError,
            ):
                stats["premature_close"] += 1
                if not recover():
                    break
            except (socket.timeout, TimeoutError):
                stats["timeouts"] += 1
                if not recover():
                    break
            except (OSError, http.client.HTTPException):
                stats["other_errors"] += 1
                if not recover():
                    break
            except Exception:
                stats["internal_errors"] += 1
                if not recover():
                    break
    finally:
        _close_conn(conn)

    return stats


def _client_main(config):
    cfg = dict(config)
    stats = _new_client_stats()

    def run_one(cid):
        return _client_slot(cfg, cid)

    try:
        with ThreadPoolExecutor(max_workers=cfg["conns"]) as pool:
            futures = [pool.submit(run_one, cid) for cid in range(cfg["conns"])]
            for future in futures:
                try:
                    _merge_stats(stats, future.result())
                except Exception:
                    stats["internal_errors"] += 1
                    stats["shortfall"] += cfg["per_conn"]
    except Exception:
        stats["internal_errors"] += 1
        stats["shortfall"] += cfg["conns"] * cfg["per_conn"]

    sys.stdout.write(json.dumps({"stats": stats}, separators=(",", ":")) + "\n")
    sys.stdout.flush()
    return 0


# ---------------------------------------------------------------------------
# Load phase: parent side
# ---------------------------------------------------------------------------


def _parse_child_output(stdout_bytes):
    text = stdout_bytes.decode("utf-8", "replace")
    for line in reversed(text.splitlines()):
        line = line.strip()
        if not line:
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(obj, dict) and isinstance(obj.get("stats"), dict):
            return obj["stats"]
    return None


def _terminate_clients(children):
    """Terminate only the client PIDs this probe spawned (never a group)."""
    for child in children:
        if child.poll() is None:
            try:
                child.terminate()
            except OSError:
                pass
    deadline = time.monotonic() + 5.0
    for child in children:
        if child.poll() is not None:
            continue
        try:
            child.wait(timeout=max(0.1, deadline - time.monotonic()))
        except subprocess.TimeoutExpired:
            try:
                child.kill()
            except OSError:
                pass
        except OSError:
            pass
    for child in children:
        try:
            child.wait(timeout=1.0)
        except (subprocess.TimeoutExpired, OSError):
            pass


def _run_clients(
    host,
    port,
    path,
    prefix,
    timeout,
    reconnect,
    procs,
    conns,
    per_conn,
    tag,
    load_timeout,
):
    """Spawn multiple client processes and aggregate their JSON stats."""
    started = time.perf_counter()
    children = []
    try:
        for idx in range(procs):
            cfg = {
                "host": host,
                "port": port,
                "path": path,
                "prefix": prefix,
                "timeout": timeout,
                "reconnect": bool(reconnect),
                "conns": conns,
                "per_conn": per_conn,
                "tag": f"{tag}-{idx}",
            }
            cmd = [
                sys.executable,
                str(SCRIPT),
                "--client",
                json.dumps(cfg, separators=(",", ":")),
            ]
            env = os.environ.copy()
            env.setdefault("PYTHONUNBUFFERED", "1")
            try:
                children.append(
                    subprocess.Popen(
                        cmd,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        stdin=subprocess.DEVNULL,
                        env=env,
                    )
                )
            except OSError as e:
                raise ProbeError(
                    f"failed to start client process {idx}: {e}"
                ) from e

        total = _new_client_stats()
        per_proc = []
        timed_out = False
        try:
            for idx, child in enumerate(children):
                killed = False
                try:
                    out, err = child.communicate(timeout=load_timeout)
                except subprocess.TimeoutExpired:
                    timed_out = True
                    killed = True
                    child.terminate()
                    try:
                        out, err = child.communicate(timeout=5.0)
                    except subprocess.TimeoutExpired:
                        child.kill()
                        out, err = child.communicate()

                child_stats = _parse_child_output(out)
                if child_stats is None:
                    child_stats = _new_client_stats()
                    child_stats["internal_errors"] += 1
                    child_stats["shortfall"] += conns * per_conn
                    note = "client produced no JSON"
                else:
                    note = ""

                if killed:
                    child_stats["internal_errors"] += 1
                    child_stats["shortfall"] += conns * per_conn
                    note = (
                        (note + "; " if note else "")
                        + f"client killed after {load_timeout:.0f}s"
                    )

                _merge_stats(total, child_stats)
                per_proc.append(
                    {
                        "index": idx,
                        "pid": child.pid,
                        "returncode": child.returncode,
                        "ok": child_stats.get("ok", 0),
                        "responses_read": child_stats.get("responses_read", 0),
                        "failures": _failure_events(child_stats),
                        "stderr": err.decode("utf-8", "replace")[-400:].strip(),
                        "note": note,
                    }
                )
        except BaseException:
            _terminate_clients(children)
            raise

        wall = time.perf_counter() - started
        return {
            "wall_s": wall,
            "stats": total,
            "per_process": per_proc,
            "timed_out": timed_out,
            "logical_requests": procs * conns * per_conn,
            "procs": procs,
            "conns": conns,
            "per_conn": per_conn,
        }
    finally:
        _terminate_clients(children)


# ---------------------------------------------------------------------------
# Argument parsing / defaults
# ---------------------------------------------------------------------------


def _profile_defaults(smoke: bool):
    if smoke:
        return {
            "idle": 64,
            "verify_idle": 8,
            "procs": 2,
            "conns": 2,
            "requests_per_conn": 64,
            "warmup": 8,
            "startup_timeout": 20.0,
            "timeout": 5.0,
            "load_timeout": 60.0,
        }
    return {
        "idle": 10000,
        "verify_idle": 16,
        "procs": 8,
        "conns": 4,
        "requests_per_conn": 125,
        "warmup": 128,
        "startup_timeout": 30.0,
        "timeout": 10.0,
        "load_timeout": 180.0,
    }


def _build_parser(defaults):
    parser = argparse.ArgumentParser(
        prog=SCRIPT.name,
        description=(
            "Probe examples/serve_async: idle keep-alive capacity and repeated "
            "keep-alive PHP requests. See the module docstring for prerequisites, "
            "metrics, and current async-path behavior."
        ),
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=(
            "Examples:\n"
            "  python3 async_http_probe.py              # 10k raw idle + load\n"
            "  python3 async_http_probe.py --smoke      # low-load smoke run\n"
            "  python3 async_http_probe.py --prime-idle --smoke\n"
            "  python3 async_http_probe.py --smoke --no-reconnect\n"
            "  python3 async_http_probe.py --backend embed --smoke\n"
        ),
    )
    parser.add_argument("--smoke", action="store_true", help="low-load defaults (64 idle, 2x2 clients)")
    parser.add_argument("--server-bin", help="serve_async binary (default: target/{release,debug}/examples/serve_async, or $RPHP_ASYNC_SERVE_BIN)")
    parser.add_argument("--worker-bin", help="rphp-worker binary for --backend worker-pool (default: target/{release,debug}/rphp-worker, or $RPHP_WORKER_BIN)")
    parser.add_argument("--host", default="127.0.0.1", help="loopback bind host (default: 127.0.0.1)")
    parser.add_argument("--port", type=int, default=DEFAULT_PORT, help=f"loopback port (default: {DEFAULT_PORT})")
    parser.add_argument("--docroot", default=str(DEFAULT_DOCROOT), help="PHP docroot (default: the shared benchmark docroot)")
    parser.add_argument("--path", default=DEFAULT_PATH, help=f"fixture URL path (default: {DEFAULT_PATH})")
    parser.add_argument("--expect-prefix", default=DEFAULT_PREFIX, help=f"expected body prefix (default: {DEFAULT_PREFIX})")
    parser.add_argument("--backend", choices=("worker-pool", "embed"), default="worker-pool", help="PHP backend configuration (default: worker-pool)")
    parser.add_argument("--worker-pool-size", type=int, default=8, help="RPHP_WORKER_POOL_SIZE (default: 8)")
    parser.add_argument("--worker-max-requests", type=int, default=0, help="RPHP_WORKER_POOL_MAX_REQUESTS; 0 leaves it unset")
    parser.add_argument("--opcache-primer", action="store_true", help="set RPHP_OPCACHE_PRIMER=1 (shared OPcache fork model)")
    parser.add_argument("--cache", action="store_true", help="enable the rphp response cache (unique queries make each load request a miss)")
    parser.add_argument("--cache-ttl", type=int, default=300, help="RPHP_CACHE_TTL when --cache is set (default: 300)")

    parser.add_argument("--max-conns", type=int, default=0, help="RPHP_MAX_CONNS; 0 = idle + procs*conns + 64 (reported)")
    parser.add_argument("--async-workers", type=int, default=0, help="RPHP_ASYNC_WORKERS; 0 leaves the example default")
    parser.add_argument("--blocking-threads", type=int, default=0, help="RPHP_BLOCKING_THREADS; 0 leaves the example default")

    parser.add_argument("--idle", type=int, default=defaults["idle"], help=f"idle keep-alive connections (default: {defaults['idle']})")
    parser.add_argument("--prime-idle", action="store_true", help="establish every idle connection with one complete /healthz 200 before holding it (opt-in; default is raw/requestless)")
    parser.add_argument("--prime-batch", type=int, default=DEFAULT_PRIME_BATCH, help=f"sockets per prime-idle send/read batch (default: {DEFAULT_PRIME_BATCH})")
    parser.add_argument("--verify-idle", type=int, default=defaults["verify_idle"], help=f"idle connections sampled with /healthz (default: {defaults['verify_idle']})")
    parser.add_argument("--procs", type=int, default=defaults["procs"], help=f"client processes (default: {defaults['procs']})")
    parser.add_argument("--conns", type=int, default=defaults["conns"], help=f"keep-alive connections per client process (default: {defaults['conns']})")
    parser.add_argument("--requests-per-conn", type=int, default=defaults["requests_per_conn"], help=f"requests per connection (default: {defaults['requests_per_conn']})")
    parser.add_argument("--warmup", type=int, default=defaults["warmup"], help=f"warmup requests before the measured load (default: {defaults['warmup']})")
    parser.add_argument("--reconnect", dest="reconnect", action="store_true", default=True, help="reconnect after a premature close and count the failure (default)")
    parser.add_argument("--no-reconnect", dest="reconnect", action="store_false", help="abandon a closed connection and count the remaining requests as shortfall")
    parser.add_argument("--allow-failures", action="store_true", help="exit 0 even when the load phase reports failures (the report still says FAIL)")

    parser.add_argument("--timeout", type=float, default=defaults["timeout"], help=f"per-request socket/read timeout seconds (default: {defaults['timeout']})")
    parser.add_argument("--startup-timeout", type=float, default=defaults["startup_timeout"], help=f"healthz startup timeout seconds (default: {defaults['startup_timeout']})")
    parser.add_argument("--load-timeout", type=float, default=defaults["load_timeout"], help=f"per-client-process wall timeout seconds (default: {defaults['load_timeout']})")
    parser.add_argument("--preflight-attempts", type=int, default=5, help="PHP preflight attempts (default: 5)")
    parser.add_argument("--preflight-delay", type=float, default=0.5, help="seconds between PHP preflight attempts (default: 0.5)")
    parser.add_argument("--preflight-timeout", type=float, default=30.0, help="PHP preflight socket timeout (default: 30)")
    parser.add_argument("--settle", type=float, default=1.0, help="seconds to wait after opening idles and after warmup (default: 1.0)")

    parser.add_argument("--log-file", help="server stdout/stderr file (default: a temporary file, removed unless --keep-log)")
    parser.add_argument("--keep-log", action="store_true", help="keep the temporary server log and print its path")
    parser.add_argument("--json-out", help="write the full machine-readable report to this path")
    parser.add_argument("--env", action="append", metavar="KEY=VALUE", help="extra server environment; repeatable, overrides generated values")
    return parser


# ---------------------------------------------------------------------------
# Report formatting
# ---------------------------------------------------------------------------


def _stats_line(label, stats):
    print(
        f"  {label}: RSS {_fmt_mib(stats['rss_kb'])}  "
        f"threads {stats['threads'] if stats['threads'] is not None else '?'}  "
        f"fds {stats['fds'] if stats['fds'] is not None else '?'}  "
        f"| tree: RSS {_fmt_mib(stats['tree_rss_kb'])}  "
        f"threads {stats['tree_threads']}  procs {stats['tree_processes']}"
    )


def _print_load(label, result):
    stats = result["stats"]
    wall = result["wall_s"]
    failures = _failure_events(stats)
    ok = stats.get("ok", 0)
    wire = stats.get("responses_read", 0)
    print(
        f"{label}: {result['procs']} processes x {result['conns']} conns x "
        f"{result['per_conn']} req = {result['logical_requests']} logical requests"
    )
    print(
        f"  wall {wall:.2f}s  ok {ok}  attempts {stats.get('attempts', 0)}  "
        f"responses read {wire}  failure events {failures}  "
        f"retries {stats.get('retries', 0)}"
    )
    if wall > 0:
        print(
            f"  throughput {ok / wall:,.0f} ok req/s  "
            f"({stats.get('attempts', 0) / wall:,.0f} attempts/s, "
            f"{wire / wall:,.0f} responses/s)"
        )
    if stats.get("http_status"):
        print(f"  HTTP statuses: {dict(sorted(stats['http_status'].items()))}")
    if wire:
        print(
            f"  latency: avg {stats.get('latency_ms_sum', 0.0) / wire:.2f} ms  "
            f"max {stats.get('latency_ms_max', 0.0):.2f} ms"
        )
    if stats.get("premature_close"):
        print(
            "  premature_close: server closed a keep-alive socket without a "
            "Connection: close signal"
        )
    if stats.get("server_close"):
        print(
            "  server_close: response said Connection: close "
            "(protocol-correct, but not keep-alive)"
        )
    if stats.get("shortfall"):
        print(
            "  shortfall: logical requests not attempted "
            "(--no-reconnect, retry cap, or client timeout)"
        )
    for proc in result["per_process"]:
        if proc["note"] or proc["failures"] or proc["returncode"] not in (0, None):
            print(
                f"  client {proc['index']} pid {proc['pid']}: ok {proc['ok']} "
                f"responses {proc['responses_read']} failures {proc['failures']} "
                f"rc {proc['returncode']} {proc['note']}"
            )
            if proc["stderr"]:
                print(f"    stderr: {proc['stderr']}")


# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------


def _build_env(args, inputs, max_conns):
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": os.environ.get("HOME", "/root"),
    }
    for key in ("LD_LIBRARY_PATH", "TMPDIR", "LANG", "LC_ALL"):
        if key in os.environ:
            env[key] = os.environ[key]

    env.update(
        {
            "RPHP_BIND": f"{args.host}:{args.port}",
            "RPHP_DOCROOT": str(Path(args.docroot)),
            "RPHP_MAX_CONNS": str(max_conns),
            "RPHP_CACHE_ENABLED": "1" if args.cache else "0",
            "RPHP_CACHE_TTL": str(args.cache_ttl),
            "RPHP_EMBED": "0",
            "RPHP_WORKER_POOL": "0",
        }
    )

    if args.backend == "embed":
        env["RPHP_EMBED"] = "1"
    else:
        env["RPHP_WORKER_POOL"] = "1"
        env["RPHP_WORKER_POOL_SIZE"] = str(args.worker_pool_size)
        env["RPHP_WORKER_BIN"] = str(inputs["worker_bin"])
        if args.worker_max_requests > 0:
            env["RPHP_WORKER_POOL_MAX_REQUESTS"] = str(args.worker_max_requests)
        if args.opcache_primer:
            env["RPHP_OPCACHE_PRIMER"] = "1"

    if args.async_workers > 0:
        env["RPHP_ASYNC_WORKERS"] = str(args.async_workers)
    if args.blocking_threads > 0:
        env["RPHP_BLOCKING_THREADS"] = str(args.blocking_threads)

    env.update(inputs["extra_env"])
    return env


def _run(args):
    inputs = _resolve_inputs(args)
    _check_port_free(args.host, args.port)

    load_conns = args.procs * args.conns
    auto_max = args.idle + load_conns + 64
    max_conns = args.max_conns if args.max_conns > 0 else auto_max
    max_conns_explicit = args.max_conns > 0

    env = _build_env(args, inputs, max_conns)
    log_path, log_handle, is_temp_log = _open_log(args)

    idle_socks = []
    server = None
    server_pgid = None
    result_code = EXIT_SETUP_FAIL

    try:
        print(f"async HTTP/1.1 probe: {inputs['server_bin']}")
        print(
            f"bind {args.host}:{args.port}  backend {args.backend}"
            + (f"({args.worker_pool_size})" if args.backend == "worker-pool" else "")
            + f"  max_conns {max_conns} ({'explicit' if max_conns_explicit else 'auto: idle + load conns + 64'})"
            + f"  cache {'on' if args.cache else 'off'}"
        )
        print(
            f"fixture {inputs['fixture']}  (expect body prefix {args.expect_prefix!r})"
        )
        overridden = sorted(
            set(inputs["extra_env"])
            & {"RPHP_BIND", "RPHP_DOCROOT", "RPHP_MAX_CONNS", "RPHP_EMBED", "RPHP_WORKER_POOL"}
        )
        if overridden:
            print(
                "warning: --env overrides probe-controlled server config: "
                + ", ".join(overridden)
                + " (reported max_conns/backend may not match the server)"
            )
        print(
            f"idle target {args.idle} "
            + (
                f"primed-keep-alive (batch {args.prime_batch})"
                if args.prime_idle
                else "raw-requestless"
            )
            + f"  load {args.procs}x{args.conns}x{args.requests_per_conn} "
            f"= {load_conns * args.requests_per_conn} logical requests  "
            f"reconnect {'on' if args.reconnect else 'off'}"
        )
        if args.idle + load_conns > max_conns:
            print(
                f"warning: max_conns ({max_conns}) < idle + load conns "
                f"({args.idle + load_conns}); over-cap connections will be dropped"
            )

        server, server_pgid = _launch_server(
            inputs["server_bin"], env, log_handle
        )
        print(
            f"server pid {server.pid} (own process group {server_pgid})",
            flush=True,
        )

        ready_s = _wait_ready(server, args.host, args.port, args.startup_timeout, log_path)
        print(f"startup: /healthz 200 after {ready_s:.2f}s")

        baseline = _sample(server.pid)
        _stats_line("baseline", baseline)

        preflight = _preflight_php(args, inputs, args.host, args.port, log_path)
        print(
            f"PHP preflight: 200 + expected body after {preflight['attempts']} "
            f"attempt(s), {preflight['latency_ms']:.1f} ms"
        )

        # Warm the PHP engine/pool before the measured phases. Warmup failures
        # are reported but do not decide the exit code; the load phase does.
        warmup_result = None
        if args.warmup > 0:
            per_conn = max(1, args.warmup // max(1, load_conns))
            warmup_result = _run_clients(
                args.host,
                args.port,
                args.path,
                args.expect_prefix,
                args.timeout,
                args.reconnect,
                args.procs,
                args.conns,
                per_conn,
                f"warm-{os.getpid()}-{time.time_ns()}",
                args.load_timeout,
            )
            wstats = warmup_result["stats"]
            print(
                f"warmup: {wstats.get('ok', 0)} ok, "
                f"{_failure_events(wstats)} failure events, "
                f"responses {wstats.get('responses_read', 0)}, "
                f"wall {warmup_result['wall_s']:.2f}s"
            )
            if _failure_events(wstats):
                print(
                    "  (warmup failures are not counted in the exit code; the "
                    "measured load below will expose them)"
                )
        time.sleep(args.settle)

        fd_info = _raise_fd_limit(args.idle + 256)
        print(
            f"fd limit: soft {fd_info['soft_before']} -> {fd_info['soft_after']} "
            f"(hard {fd_info['hard']}, need {fd_info['needed']})"
        )
        if fd_info["soft_after"] < fd_info["needed"]:
            print(
                "warning: RLIMIT_NOFILE is below idle + headroom; idle opens "
                "will stop early with EMFILE (reported, not hidden)"
            )

        _require_alive(server, log_path, "warmup")
        before_idle = _sample(server.pid)
        idle_started = time.perf_counter()
        opened = _open_idle(
            args.host,
            args.port,
            args.idle,
            args.timeout,
            log_path,
            server,
            args.prime_batch if args.prime_idle else 0,
        )
        socks = opened["socks"]
        failure_counts = opened["failure_counts"]
        failure_examples = opened["failure_examples"]
        aborted = opened["aborted_early"]
        prime = opened["prime"]
        idle_socks = socks
        idle_elapsed = time.perf_counter() - idle_started
        print(
            f"idle: {opened['connected']}/{args.idle} connected in "
            f"{opened['connect_seconds']:.2f}s, "
            f"{sum(failure_counts.values())} failed"
            + ("  (stopped early on fd exhaustion)" if aborted else "")
        )
        for example in failure_examples:
            print(f"  connect failure: {example}")

        if prime is not None:
            print(
                f"  prime-idle: {prime['primed']}/{prime['attempted']} "
                f"established in {prime['elapsed_s']:.2f}s "
                f"(batch {prime['batch_size']}), {prime['failed']} failed"
            )
            if prime["failure_reasons"]:
                print(
                    "  priming failures: "
                    + ", ".join(
                        f"{reason} x{count}"
                        for reason, count in prime["failure_reasons"].items()
                    )
                    + "  (counted separately from connect/liveness failures)"
                )
            for example in prime["failure_examples"]:
                print(f"  priming failure: {example}")
            print(f"  client-held after priming: {len(idle_socks)}")

        time.sleep(args.settle)
        _require_alive(server, log_path, "idle phase")
        after_idle = _sample(server.pid)
        _stats_line("after idle", after_idle)
        held = len(idle_socks)
        tree_rss_delta = after_idle["tree_rss_kb"] - before_idle["tree_rss_kb"]
        main_rss_delta = (
            None
            if after_idle["rss_kb"] is None or before_idle["rss_kb"] is None
            else after_idle["rss_kb"] - before_idle["rss_kb"]
        )
        main_threads_delta = (
            None
            if after_idle["threads"] is None or before_idle["threads"] is None
            else after_idle["threads"] - before_idle["threads"]
        )
        fd_delta = (
            None
            if after_idle["fds"] is None or before_idle["fds"] is None
            else after_idle["fds"] - before_idle["fds"]
        )
        tree_per_conn = tree_rss_delta / held if held else None
        main_per_conn = (
            main_rss_delta / held if main_rss_delta is not None and held else None
        )
        retention_gap = (
            None if fd_delta is None or not held else held - fd_delta
        )
        retention_note = None
        if retention_gap is not None and retention_gap > 0:
            cause = (
                "max_conns/backlog or the async front's header read timeout"
                if prime is None
                else "max_conns/backlog or idle_timeout shorter than the hold"
            )
            retention_note = (
                f"server held {fd_delta} fds for {held} client-held sockets "
                f"at sample time; {retention_gap} were not retained ({cause})"
            )
        print(
            f"  delta (main): RSS {_fmt_delta(main_rss_delta)}"
            + (f"  ({main_per_conn:+.1f} KiB/conn)" if main_per_conn is not None else "")
            + (f"  threads {main_threads_delta:+d}" if main_threads_delta is not None else "")
            + (f"  fds {fd_delta:+d}" if fd_delta is not None else "")
        )
        print(
            f"  delta (tree): RSS {_fmt_delta(tree_rss_delta)}"
            + (f"  ({tree_per_conn:+.1f} KiB/conn)" if tree_per_conn is not None else "")
            + f"  threads {after_idle['tree_threads'] - before_idle['tree_threads']:+d}"
            + "  (workers/shared pages counted per process)"
        )
        if retention_note:
            print(f"  note: {retention_note}")

        liveness, idle_socks = _verify_idle(
            idle_socks,
            args.verify_idle,
            args.host,
            args.port,
            args.timeout,
        )
        if liveness["sampled"]:
            print(
                f"  idle liveness sample: {liveness['ok']}/{liveness['sampled']} "
                f"200, {liveness['closed']} closed, "
                f"{liveness['timeout']} timeout, {liveness['bad']} bad"
            )
            print(
                f"  client-held after liveness: {len(idle_socks)}"
                + (
                    f"  (server fd delta at idle sample: {fd_delta:+d})"
                    if fd_delta is not None
                    else ""
                )
                + (
                    "  (primed established keep-alive; see idle.prime)"
                    if prime is not None
                    else "  (TCP connect success does not prove app acceptance)"
                    if args.idle and len(idle_socks) < len(socks)
                    else ""
                )
            )
            if liveness["closed"] or liveness["timeout"]:
                print(
                    "  note: some held sockets were already closed/timed out; "
                    + (
                        "primed sockets are bounded by idle_timeout"
                        if prime is not None
                        else "see header_timeout/idle_timeout and --env RPHP_TIMEOUT_MS"
                    )
                )

        _require_alive(server, log_path, "idle phase")
        before_load = _sample(server.pid)
        _stats_line("before load", before_load)
        load_result = _run_clients(
            args.host,
            args.port,
            args.path,
            args.expect_prefix,
            args.timeout,
            args.reconnect,
            args.procs,
            args.conns,
            args.requests_per_conn,
            f"load-{os.getpid()}-{time.time_ns()}",
            args.load_timeout,
        )
        load_stats = load_result["stats"]
        server_rc_after_load = server.poll()
        after_load = _sample(server.pid)
        _stats_line("after load", after_load)
        if server_rc_after_load is not None:
            print(
                f"  warning: server exited during the load phase "
                f"(rc={server_rc_after_load}); load failures still count"
            )

        try:
            clk = os.sysconf("SC_CLK_TCK")
        except (AttributeError, OSError, ValueError):
            clk = 100
        cpu_ticks = max(0, after_load["cpu_ticks"] - before_load["cpu_ticks"])
        cpu_s = cpu_ticks / float(clk)
        cpu_pct = (cpu_s / load_result["wall_s"] * 100.0) if load_result["wall_s"] else 0.0
        us_per_ok = (
            cpu_s * 1_000_000.0 / load_stats["ok"] if load_stats["ok"] else None
        )

        _print_load("load", load_result)
        print(
            f"  server CPU (tree): {cpu_s:.2f} CPU-s, {cpu_pct:.0f}% of one core"
            + (f", {us_per_ok:.0f} us/ok" if us_per_ok is not None else "")
        )
        if before_load["fds"] is not None and after_load["fds"] is not None:
            load_fd_delta = after_load["fds"] - before_load["fds"]
            if load_fd_delta < 0:
                print(
                    f"  note: server fds fell {before_load['fds']} -> "
                    f"{after_load['fds']} during load "
                    f"({load_fd_delta:+d}); fresh idle sockets were closed "
                    "(e.g. first-request header_timeout)"
                )
        else:
            load_fd_delta = None
        if load_result["timed_out"]:
            print(
                f"  a client process exceeded --load-timeout {args.load_timeout:.0f}s "
                "and was terminated; its requests are shortfall"
            )

        failures = _failure_events(load_stats)
        load_ok = failures == 0
        prime_failures = prime["failed"] if prime is not None else 0
        idle_hard_failures = (
            sum(failure_counts.values())
            + prime_failures
            + liveness["closed"]
            + liveness["timeout"]
            + liveness["bad"]
        )
        idle_ok = idle_hard_failures == 0
        probe_ok = load_ok and idle_ok
        if probe_ok:
            print("result: OK (no idle/load failures)")
            result_code = EXIT_OK
        else:
            reasons = []
            if not load_ok:
                reasons.append(f"{failures} load failure events")
            if not idle_ok:
                reasons.append(
                    f"{idle_hard_failures} idle connect/priming/liveness failures"
                )
            print("result: FAIL (" + ", ".join(reasons) + "; not masked)")
            result_code = EXIT_OK if args.allow_failures else EXIT_LOAD_FAIL
            if args.allow_failures:
                print("  --allow-failures: exiting 0 despite FAIL")

        if not probe_ok:
            tail = _read_log_tail(log_path)
            if tail:
                print("--- server log (tail) ---")
                print(tail)

        # JSON report is assembled after all measurements, before cleanup.
        report = {
            "schema": "rphp-async-http-probe-v1",
            "timestamp_utc": _utc_now(),
            "profile": "smoke" if args.smoke else "full",
            "argv": sys.argv,
            "server": {
                "binary": str(inputs["server_bin"]),
                "pid": server.pid,
                "bind": f"{args.host}:{args.port}",
                "backend": args.backend,
                "worker_pool_size": (
                    args.worker_pool_size if args.backend == "worker-pool" else None
                ),
                "worker_bin": (
                    str(inputs["worker_bin"]) if inputs["worker_bin"] else None
                ),
                "max_conns": max_conns,
                "max_conns_explicit": max_conns_explicit,
                "cache": bool(args.cache),
                "async_workers": args.async_workers or None,
                "blocking_threads": args.blocking_threads or None,
                "extra_env_keys": sorted(inputs["extra_env"].keys()),
            },
            "fixture": {
                "docroot": str(Path(args.docroot)),
                "path": args.path,
                "file": str(inputs["fixture"]),
                "expect_prefix": args.expect_prefix,
            },
            "startup": {
                "healthz_seconds": ready_s,
                "baseline": baseline,
            },
            "php_preflight": preflight,
            "warmup": (
                {
                    "wall_s": warmup_result["wall_s"],
                    "logical_requests": warmup_result["logical_requests"],
                    "stats": warmup_result["stats"],
                    "failure_events": _failure_events(warmup_result["stats"]),
                }
                if warmup_result
                else None
            ),
            "idle": {
                "mode": (
                    "primed-keep-alive" if prime is not None else "raw-requestless"
                ),
                "prime": prime,
                "requested": args.idle,
                "accepted": opened["connected"],
                "held_after_prime": held,
                "connect_seconds": opened["connect_seconds"],
                "phase_seconds": idle_elapsed,
                "failed": sum(failure_counts.values()),
                "failure_reasons": dict(sorted(failure_counts.items())),
                "failure_examples": failure_examples,
                "aborted_early": aborted,
                "fd_limit": fd_info,
                "stats_before": before_idle,
                "stats_after": after_idle,
                "main_rss_delta_kb": main_rss_delta,
                "main_rss_per_conn_kb": main_per_conn,
                "tree_rss_delta_kb": tree_rss_delta,
                "tree_rss_per_conn_kb": tree_per_conn,
                "rss_delta_kb": tree_rss_delta,
                "rss_per_conn_kb": tree_per_conn,
                "main_threads_delta": main_threads_delta,
                "threads_delta": after_idle["tree_threads"] - before_idle["tree_threads"],
                "fd_delta_main": fd_delta,
                "retention_gap": retention_gap,
                "retention_note": retention_note,
                "client_held_after_liveness": len(idle_socks),
                "liveness": liveness,
                "prime_failures": prime_failures,
                "hard_failures": idle_hard_failures,
                "ok": idle_ok,
            },
            "load": {
                "procs": args.procs,
                "conns": args.conns,
                "requests_per_conn": args.requests_per_conn,
                "logical_requests": load_result["logical_requests"],
                "wall_s": load_result["wall_s"],
                "throughput_ok_rps": (
                    load_stats["ok"] / load_result["wall_s"]
                    if load_result["wall_s"]
                    else 0.0
                ),
                "throughput_attempt_rps": (
                    load_stats.get("attempts", 0) / load_result["wall_s"]
                    if load_result["wall_s"]
                    else 0.0
                ),
                "throughput_response_rps": (
                    load_stats["responses_read"] / load_result["wall_s"]
                    if load_result["wall_s"]
                    else 0.0
                ),
                "reconnect": bool(args.reconnect),
                "stats": load_stats,
                "failure_events": failures,
                "per_process": load_result["per_process"],
                "timed_out": load_result["timed_out"],
                "server_fd_delta": load_fd_delta,
                "stats_before": before_load,
                "stats_after": after_load,
                "server_exited_during_load": server_rc_after_load is not None,
                "ok": load_ok,
            },
            "cpu": {
                "clock_ticks_per_s": clk,
                "tree_cpu_s": cpu_s,
                "percent_of_one_core": cpu_pct,
                "us_per_ok": us_per_ok,
            },
            "result": "ok" if probe_ok else "fail",
            "idle_ok": idle_ok,
            "load_ok": load_ok,
        }
        if args.json_out:
            try:
                Path(args.json_out).write_text(
                    json.dumps(report, indent=2, sort_keys=True) + "\n",
                    encoding="utf-8",
                )
                print(f"json report: {args.json_out}")
            except OSError as e:
                print(f"error: could not write --json-out {args.json_out}: {e}", file=sys.stderr)
                result_code = EXIT_SETUP_FAIL

        return result_code
    finally:
        for sock in idle_socks:
            try:
                sock.close()
            except OSError:
                pass
        _stop_server(server, server_pgid)
        log_handle.close()
        if is_temp_log and not args.keep_log:
            try:
                log_path.unlink()
            except OSError:
                pass
        elif args.keep_log:
            print(f"server log: {log_path}")


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)

    # Hidden child mode: the parent passes one JSON config argument. Keeping
    # this out of the public CLI makes each client process a normal Python
    # process without shell quoting or third-party client dependencies.
    if argv and argv[0] == "--client":
        try:
            config = json.loads(argv[1])
        except (IndexError, json.JSONDecodeError) as e:
            print(f"client: bad config: {e}", file=sys.stderr)
            return 2
        return _client_main(config)

    smoke = "--smoke" in argv
    parser = _build_parser(_profile_defaults(smoke))
    args = parser.parse_args(argv)
    # `--smoke` is only a defaults switch; keep the report label accurate even
    # if the user overrode every individual value.
    args.smoke = smoke

    _install_sigterm()
    try:
        return _run(args)
    except ProbeError as e:
        print(f"error: {e}", file=sys.stderr)
        return EXIT_SETUP_FAIL
    except KeyboardInterrupt:
        print("interrupted", file=sys.stderr)
        return 130


if __name__ == "__main__":
    sys.exit(main())
