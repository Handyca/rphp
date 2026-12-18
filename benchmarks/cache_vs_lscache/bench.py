#!/usr/bin/env python3
"""Cache benchmark: OpenLiteSpeed 1.9.3 + LSCache vs rphp's response cache.

This is the comparison that actually answers "does rphp's cache match/beat
LSCache?", as opposed to benchmarks/embed_vs_lsapi/bench.py, which compares
rphp's embedded PHP engine against a captured lsphp packet replay.

Three modes, one identical request, one identical PHP fixture:

  ols-lscache  OLS 1.9.3 (isolated SERVERROOT, real lsphp over LSAPI) with
               LSCache enabled. Cache hit path after warmup.
  rphp-hit     rphp with RPHP_CACHE_ENABLED=1. Cache hit path after warmup.
  rphp-miss    rphp with the response cache disabled. Every request runs PHP.

Honesty rules:
- Identical request bytes and identical PHP fixture for every mode.
- The fixture body is byte-compared against the first (reference) response;
  a mismatch is a counted failure, not a silent pass.
- OLS's cache state is verified through the `x-litespeed-cache` response
  header, and rphp's through `X-Cache`: a mode that is not actually serving
  from cache is reported as such, so a "win" that is really a cache-miss win
  cannot hide.
- Warmup is excluded from the timers.
- Throughput is completed requests over WALL-CLOCK seconds of the measured
  phase, with ALL attempted requests in the denominator.
- Every phase reports the CLIENT CEILING: the rate this client sustains
  against a no-work responder, measured through the same code path. A mode at
  the ceiling is client-limited, not server-limited; the comparison is only
  meaningful between modes measured in the same phase.

Stdlib only (plus a Rust no-op responder, built on demand).
"""
import argparse
import concurrent.futures as cf
import datetime as dt
import json
import os
import pathlib
import statistics
import subprocess
import sys
import time
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parents[2]  # .../rphp
HERE = pathlib.Path(__file__).resolve().parent
UNIVERSE = pathlib.Path("/var/www/vhosts/universe-reverse")
OLS_LIVE = UNIVERSE / "ols-live"

DEFAULTS = {
    "serve_bin": ROOT / "target/release/examples/serve",
    "ols_bin": OLS_LIVE / "bin/litespeed",
    "docroot": OLS_LIVE / "Example/html",
    "fixture": "bench_cache.php",
    "results": ROOT / "benchmarks/cache_vs_lscache/results",
    "noop_port": 18999,
}

# Identical request bytes for every mode.
REQUEST_PATH = "/bench_cache.php"


# --------------------------------------------------------------------------
# HTTP client
# --------------------------------------------------------------------------

def http_get(host, port, path, timeout=10.0):
    """One GET on a fresh connection. Returns (status, body_bytes, headers)."""
    req = urllib.request.Request(
        f"http://{host}:{port}{path}",
        headers={"Host": "x", "Connection": "close"},
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, r.read(), {k.lower(): v for k, v in r.headers.items()}
    except urllib.error.HTTPError as e:
        return e.code, e.read(), {k.lower(): v for k, v in e.headers.items()}
    except Exception as e:  # noqa: BLE001
        return 0, str(e).encode(), {}


class KeepAliveClient:
    """One persistent HTTP/1.1 connection, reused across requests.

    A fresh connection per request makes the benchmark measure the client's
    TCP setup cost rather than the server's request handling, which dominates
    the concurrent phase. This client keeps the connection open (both servers
    advertise keep-alive) so the numbers reflect server throughput.
    """

    def __init__(self, host, port, path, timeout=30.0):
        self.host = host
        self.port = port
        self.path = path
        self.timeout = timeout
        self.conn = None
        self.fp = None

    def _connect(self):
        import http.client

        self.conn = http.client.HTTPConnection(self.host, self.port, timeout=self.timeout)
        self.conn.connect()
        self.fp = self.conn.sock.makefile("rb")

    def _once(self):
        self.conn.putrequest("GET", self.path, skip_host=True, skip_accept_encoding=True)
        self.conn.putheader("Host", "x")
        self.conn.endheaders()
        resp = self.conn.getresponse()
        body = resp.read()
        return resp.status, body, {k.lower(): v for k, v in resp.getheaders()}

    def get(self):
        """One GET over the persistent connection. Returns (status, body, headers)."""
        if self.conn is None:
            self._connect()
        try:
            return self._once()
        except Exception:
            # A broken persistent connection must not silently skew results:
            # reconnect once; a second failure surfaces as an error.
            self.close()
            self._connect()
            return self._once()

    def close(self):
        try:
            if self.fp is not None:
                self.fp.close()
            if self.conn is not None:
                self.conn.close()
        except Exception:  # noqa: BLE001
            pass
        self.conn = None
        self.fp = None


# --------------------------------------------------------------------------
# Phase execution
#
# A phase returns a PhaseResult: per-request timings for the successful
# responses, the failure list, and the observed cache states. In
# multi-process mode each child classifies its OWN responses (the body
# comparison happens in the child) and returns aggregates only, so no
# response body crosses a process boundary and no IPC cost lands inside the
# measured window.
# --------------------------------------------------------------------------

class PhaseResult:
    __slots__ = ("ok_times", "failures", "states", "attempted")

    def __init__(self, ok_times, failures, states, attempted):
        self.ok_times = ok_times
        self.failures = failures
        self.states = states
        self.attempted = attempted

    def merge(self, other):
        self.ok_times.extend(other.ok_times)
        self.failures.extend(other.failures)
        self.attempted += other.attempted
        for k, v in other.states.items():
            self.states[k] = self.states.get(k, 0) + v


def _classify_one(status, body, hdrs, dt_ms, ref_body):
    """Returns (ok_time_or_None, failure_or_None, state).

    `ref_body=None` means "do not compare bodies" (used by the client-ceiling
    control, whose responder serves an unrelated body by design).
    """
    if status == 200 and (ref_body is None or body == ref_body):
        state = hdrs.get("x-litespeed-cache") or hdrs.get("x-cache") or "(none)"
        return dt_ms, None, state
    return None, {"status": status, "len": len(body)}, None


def _run_client(host, port, path, n, workers, keep_alive, ref_body):
    """Run n requests in THIS process; returns a PhaseResult."""
    ok_times, failures, states = [], [], {}

    def one(_):
        t0 = time.perf_counter()
        status, body, hdrs = http_get(host, port, path)
        return status, body, hdrs, (time.perf_counter() - t0) * 1000.0

    def one_ka(client):
        t0 = time.perf_counter()
        status, body, hdrs = client.get()
        return status, body, hdrs, (time.perf_counter() - t0) * 1000.0

    raw = []
    if keep_alive:
        def worker(idx):
            client = KeepAliveClient(host, port, path)
            out = []
            try:
                share = n // workers + (1 if idx < n % workers else 0)
                for _ in range(share):
                    out.append(one_ka(client))
            finally:
                client.close()
            return out

        if workers <= 1:
            raw = worker(0)
        else:
            with cf.ThreadPoolExecutor(max_workers=workers) as ex:
                for part in ex.map(worker, range(workers)):
                    raw.extend(part)
    elif workers <= 1:
        for _ in range(n):
            raw.append(one(None))
    else:
        with cf.ThreadPoolExecutor(max_workers=workers) as ex:
            raw.extend(list(ex.map(one, range(n))))

    for status, body, hdrs, dt_ms in raw:
        ok, fail, state = _classify_one(status, body, hdrs, dt_ms, ref_body)
        if fail is None:
            ok_times.append(ok)
            states[state] = states.get(state, 0) + 1
        else:
            failures.append(fail)
    return PhaseResult(ok_times, failures, states, len(raw))


def _phase_proc(queue, host, port, path, n, workers, keep_alive, ref_body):
    """Child process body: run and classify, return aggregates only."""
    res = _run_client(host, port, path, n, workers, keep_alive, ref_body)
    queue.put((res.ok_times, res.failures, res.states, res.attempted))


def run_phase(host, port, path, n, workers, keep_alive=False, procs=1, ref_body=None):
    """Run n requests. Returns (PhaseResult, wall_seconds).

    With procs>1 the work is split across that many OS processes: a single
    Python process is bounded by the GIL, and would otherwise cap the
    measured rate below the servers' capacity (see `client_ceiling`).
    """
    if procs > 1:
        import multiprocessing as mp

        ctx = mp.get_context("fork")
        queue = ctx.Queue()
        shares = [n // procs + (1 if i < n % procs else 0) for i in range(procs)]
        workers_per_proc = max(1, workers // procs)
        total = PhaseResult([], [], {}, 0)
        t_start = time.perf_counter()
        children = []
        for share in shares:
            p = ctx.Process(
                target=_phase_proc,
                args=(queue, host, port, path, share, workers_per_proc, keep_alive, ref_body),
            )
            p.start()
            children.append(p)
        for _ in children:
            ok_times, failures, states, attempted = queue.get()
            total.merge(PhaseResult(ok_times, failures, states, attempted))
        for p in children:
            p.join()
        wall = time.perf_counter() - t_start
        return total, wall

    t_start = time.perf_counter()
    res = _run_client(host, port, path, n, workers, keep_alive, ref_body)
    wall = time.perf_counter() - t_start
    return res, wall


def summarize(res: PhaseResult, wall: float, label: str):
    """Throughput is completed requests over WALL-CLOCK seconds (not the sum
    of per-request latencies, which would misreport concurrent phases)."""
    ok = res.ok_times
    if not ok:
        return {
            "mode": label,
            "attempted": res.attempted,
            "ok": 0,
            "failed": len(res.failures),
            "wall_s": round(wall, 3),
            "median_ok_req_per_s": 0.0,
            "median_p50_ms": 0.0,
            "median_p95_ms": 0.0,
            "cache_states": res.states,
        }
    return {
        "mode": label,
        "attempted": res.attempted,
        "ok": len(ok),
        "failed": len(res.failures),
        "wall_s": round(wall, 3),
        "median_ok_req_per_s": round(len(ok) / wall, 2) if wall > 0 else 0.0,
        "median_p50_ms": round(statistics.median(ok), 3),
        "median_p95_ms": round(
            sorted(ok)[min(len(ok) - 1, int(len(ok) * 0.95))], 3
        ),
        "cache_states": res.states,
    }


# --------------------------------------------------------------------------
# Client ceiling control
# --------------------------------------------------------------------------

def _noop_binary():
    binary = HERE / "noop_responder"
    if not binary.exists():
        subprocess.run(
            ["rustc", "-O", "-o", str(binary), str(HERE / "noop_responder.rs")],
            check=True,
        )
    return binary


def client_ceiling(host, port, path, n, workers, keep_alive, procs, attempts=3):
    """The rate this client can sustain against a no-work responder.

    Every server number in this harness is bounded by this: a server cannot
    be measured faster than the client can ask. The measurement goes through
    the SAME code path as the server measurements (same worker count, same
    process count, same keep-alive handling), so the two numbers are directly
    comparable. Only the server differs: the responder does no file I/O, no
    PHP and no caching.

    The responder is a standalone Rust binary: a Python responder would be
    slower than the servers under test and would measure the responder
    instead of the client.

    The best of `attempts` runs is reported: a ceiling is an upper bound, so
    an unlucky (noisy) sample must not understate it.
    """
    import socket

    binary = _noop_binary()
    responder = subprocess.Popen(
        [str(binary), str(port)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
    )
    try:
        for _ in range(50):
            try:
                with socket.create_connection((host, port), timeout=0.2):
                    break
            except OSError:
                time.sleep(0.1)
        # Warm up, then measure with the same machinery used for the servers.
        # ref_body=None: the noop responder serves its own body, so only the
        # status code is checked here.
        run_phase(host, port, path, max(200, n // 10), workers, keep_alive=keep_alive, procs=procs)
        best = None
        for _ in range(max(1, attempts)):
            res, wall = run_phase(
                host, port, path, n, workers, keep_alive=keep_alive, procs=procs, ref_body=None
            )
            if res.ok_times and wall > 0:
                rate = round(len(res.ok_times) / wall, 1)
                best = rate if best is None else max(best, rate)
        return best
    finally:
        responder.terminate()
        try:
            responder.wait(timeout=10)
        except Exception:  # noqa: BLE001
            responder.kill()


# --------------------------------------------------------------------------
# Server lifecycle
# --------------------------------------------------------------------------

def start_rphp(cfg, port, cache_enabled):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("RPHPP_", "RPHP_"))}
    env["RPHP_BIND"] = f"127.0.0.1:{port}"
    env["RPHP_EMBED"] = "1"
    env["RPHP_DOCROOT"] = str(cfg["docroot"])
    if cache_enabled:
        env["RPHP_CACHE_ENABLED"] = "1"
        env["RPHP_CACHE_TTL"] = "300"
    p = subprocess.Popen(
        [str(cfg["serve_bin"])],
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    import socket

    for _ in range(100):
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return p
        except OSError:
            time.sleep(0.1)
    return p


def stop_rphp(p):
    try:
        p.stdin.write(b"stop\n")
        p.stdin.flush()
        p.wait(timeout=15)
    except Exception:  # noqa: BLE001
        p.kill()
        try:
            p.wait(timeout=5)
        except Exception:  # noqa: BLE001
            pass


def ols_cache_state(port, path):
    """Warm the OLS cache and report the x-litespeed-cache state."""
    st1, body, h1 = http_get("127.0.0.1", port, path)
    st2, body2, h2 = http_get("127.0.0.1", port, path)
    return h1.get("x-litespeed-cache"), h2.get("x-litespeed-cache"), body2


# --------------------------------------------------------------------------
# Main
# --------------------------------------------------------------------------

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--ols-port", type=int, default=18088)
    ap.add_argument("--rphp-port-hit", type=int, default=18190)
    ap.add_argument("--rphp-port-miss", type=int, default=18191)
    ap.add_argument("--seq", type=int, default=1000)
    ap.add_argument("--conc-workers", type=int, default=8)
    ap.add_argument("--conc-total", type=int, default=3000)
    ap.add_argument("--warmup", type=int, default=50)
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument(
        "--keep-alive",
        action="store_true",
        help="reuse one persistent connection per worker (measures server request "
        "handling instead of the client's per-request TCP setup)",
    )
    ap.add_argument(
        "--path",
        default=REQUEST_PATH,
        help="request path to benchmark (default: the PHP cache fixture)",
    )
    ap.add_argument(
        "--procs",
        type=int,
        default=4,
        help="client processes for the concurrent phase (a single Python process "
        "is GIL-bound and would cap the measurement below the servers' capacity)",
    )
    ap.add_argument(
        "--skip-ceiling",
        action="store_true",
        help="skip the client-ceiling control measurement",
    )
    ap.add_argument("--out-dir", default=None)
    ap.add_argument(
        "--serve-bin",
        default=None,
        help="rphp `serve` binary to benchmark (default: the release build in "
        "target/release/examples/serve). Used to A/B two builds against each "
        "other with the same harness.",
    )
    ap.add_argument("--skip-ols", action="store_true")
    args = ap.parse_args()

    cfg = dict(DEFAULTS)
    if args.serve_bin:
        cfg["serve_bin"] = pathlib.Path(args.serve_bin)
    out_dir = pathlib.Path(
        args.out_dir
        or (cfg["results"] / dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ"))
    )
    out_dir.mkdir(parents=True, exist_ok=True)

    path = args.path
    report = {
        "schema": "rphp-bench-cache-vs-lscache-v2",
        "started_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "path": path,
        "keep_alive": args.keep_alive,
        "client_procs": args.procs,
    }

    # --- OLS: verify LSCache is actually enabled and serving hits ---
    ols_state = None
    if not args.skip_ols:
        try:
            s1, s2, ref_body = ols_cache_state(args.ols_port, path)
            ols_state = {"first": s1, "second": s2}
            print(f"OLS LSCache state: first={s1} second={s2}")
            if s2 != "hit":
                print(
                    "WARNING: OLS is not serving from LSCache; the OLS number is "
                    "NOT a cache-hit number."
                )
        except Exception as e:  # noqa: BLE001
            print(f"ERROR: OLS probe failed: {e}", file=sys.stderr)
            return 2

    # --- rphp ---
    p_hit = start_rphp(cfg, args.rphp_port_hit, cache_enabled=True)
    p_miss = start_rphp(cfg, args.rphp_port_miss, cache_enabled=False)
    time.sleep(0.3)

    try:
        # Reference body: rphp hit-mode (first request runs PHP, then is cached).
        st, ref_body, _ = http_get("127.0.0.1", args.rphp_port_hit, path)
        if st != 200:
            print(f"ERROR: rphp reference request failed: status={st}", file=sys.stderr)
            return 2
        # Cross-check the OLS body matches the rphp body (same fixture).
        if not args.skip_ols:
            st_ols, body_ols, _ = http_get("127.0.0.1", args.ols_port, path)
            report["ols_body_matches_rphp"] = (body_ols == ref_body)

        modes = [("rphp-hit", args.rphp_port_hit), ("rphp-miss", args.rphp_port_miss)]
        if not args.skip_ols:
            modes.insert(0, ("ols-lscache", args.ols_port))

        results = {}
        for phase, workers, total in (
            ("sequential", 1, args.seq),
            ("concurrent", args.conc_workers, args.conc_total),
        ):
            procs = 1 if phase == "sequential" else args.procs
            ceiling = None
            if not args.skip_ceiling:
                ceiling = client_ceiling(
                    "127.0.0.1", cfg["noop_port"], path, max(4000, min(total, 12000)),
                    workers, args.keep_alive, procs,
                )
                print(f"client ceiling ({workers} worker(s), {procs} proc(s)): {ceiling} req/s")
            # warmup (excluded from timers)
            for name, port in modes:
                run_phase(
                    "127.0.0.1", port, path, args.warmup, workers,
                    keep_alive=args.keep_alive, procs=procs, ref_body=ref_body,
                )
            # rounds: order alternates so no mode always runs first
            agg = {name: PhaseResult([], [], {}, 0) for name, _ in modes}
            wall_total = {name: 0.0 for name, _ in modes}
            for r in range(args.rounds):
                order = modes if r % 2 == 0 else list(reversed(modes))
                # Split the total across rounds; the last round absorbs the
                # remainder so `attempted` always equals requests actually run.
                base = total // args.rounds
                n_this = base + (total - base * args.rounds if r == args.rounds - 1 else 0)
                for name, port in order:
                    res, wall = run_phase(
                        "127.0.0.1", port, path, n_this, workers,
                        keep_alive=args.keep_alive, procs=procs, ref_body=ref_body,
                    )
                    agg[name].merge(res)
                    wall_total[name] += wall
            results[phase] = {
                name: summarize(agg[name], wall_total[name], name) for name, _ in modes
            }
            results[phase]["_client_ceiling_req_s"] = ceiling
            results[phase]["_client_procs"] = procs
            print(f"\n=== {phase} ===")
            for name, _ in modes:
                s = results[phase][name]
                print(
                    f"{name:14s} attempted={s['attempted']:5d} ok={s['ok']:5d} failed={s['failed']:3d} "
                    f"req/s={s['median_ok_req_per_s']:9.2f} p50={s['median_p50_ms']:7.3f}ms "
                    f"p95={s['median_p95_ms']:7.3f}ms cache={s['cache_states']}"
                )
            if ceiling:
                print(f"  (client ceiling for this phase: {ceiling} req/s)")
            if "ols-lscache" in results[phase] and "rphp-hit" in results[phase]:
                a = results[phase]["ols-lscache"]["median_ok_req_per_s"]
                b = results[phase]["rphp-hit"]["median_ok_req_per_s"]
                if a > 0:
                    print(f"  -> rphp-hit / ols-lscache speedup: {round(b / a, 3)}x")

        report["ols_cache_state"] = ols_state
        report["results"] = results
        report["finished_utc"] = dt.datetime.now(dt.timezone.utc).isoformat()

        lines = [
            "# rphp response cache vs OpenLiteSpeed 1.9.3 LSCache",
            "",
            f"Started: {report['started_utc']}",
            "",
            f"Path: `{path}` | keep-alive: {args.keep_alive} | client processes "
            f"(concurrent phase): {args.procs}",
            "",
            "## OLS LSCache verification (x-litespeed-cache header)",
            "",
            f"- first request: `{ols_state['first'] if ols_state else 'n/a'}`",
            f"- second request: `{ols_state['second'] if ols_state else 'n/a'}`",
            f"- OLS body byte-identical to rphp body: {report.get('ols_body_matches_rphp')}",
            "",
            "## Results",
            "",
        ]
        for phase in ("sequential", "concurrent"):
            ceiling = results[phase].get("_client_ceiling_req_s")
            procs = results[phase].get("_client_procs")
            lines += [f"### {phase}", ""]
            if ceiling:
                lines += [
                    f"Client ceiling for this phase (no-work responder): **{ceiling} req/s** "
                    f"({procs} client process(es)). No server can measure above this.",
                    "",
                ]
            lines += [
                "| mode | attempted | ok | failed | req/s | p50 ms | p95 ms | cache states |",
                "|---|---|---|---|---|---|---|---|",
            ]
            for name, s in results[phase].items():
                if name.startswith("_"):
                    continue
                lines.append(
                    f"| {name} | {s['attempted']} | {s['ok']} | {s['failed']} | "
                    f"{s['median_ok_req_per_s']} | {s['median_p50_ms']} | "
                    f"{s['median_p95_ms']} | {s['cache_states']} |"
                )
            if "ols-lscache" in results[phase] and "rphp-hit" in results[phase]:
                a = results[phase]["ols-lscache"]["median_ok_req_per_s"]
                b = results[phase]["rphp-hit"]["median_ok_req_per_s"]
                if a > 0:
                    lines += ["", f"- rphp-hit / ols-lscache speedup: {round(b / a, 3)}x"]
            lines.append("")
        lines += [
            "## Caveats",
            "",
            "- Loopback client on the same host; client CPU and kernel TCP costs are in both modes.",
            "- The client ceiling reported per phase bounds every number: a mode at the ceiling is "
            "client-limited, and a mode below it is server-limited.",
            "- rphp-hit is an in-process memory cache; OLS LSCache is an on-disk/shm cache with a "
            "different storage path, so this measures the served-response path, not the storage "
            "medium.",
            "- OLS LSCache is a server-side cache of the PHP response; rphp-hit is the same idea at "
            "the rphp front. Both are measured over HTTP against the same fixture.",
            "- The OLS side needs `enableCache 1` in its `module cache` block; without it the OLS "
            "column measures an uncached server and the comparison is void.",
            "- No soak, no memory-leak proof, no external security audit.",
            "",
        ]
        (out_dir / "summary.md").write_text("\n".join(lines))
        (out_dir / "result.json").write_text(json.dumps(report, indent=2, default=str))
        print(f"\nwrote {out_dir / 'summary.md'}")
    finally:
        stop_rphp(p_hit)
        stop_rphp(p_miss)
    return 0


if __name__ == "__main__":
    sys.exit(main())
