#!/usr/bin/env python3
"""Loopback benchmark: embedded PHP (r-php, --features php-embed) vs the LSAPI
baseline (lsphp over a Unix socket), using the SAME release `serve` binary.

Scope and honesty rules (see README.md for the full caveats):
- Each mode starts its own ephemeral loopback `serve` process (never 80 or 18088).
- Identical client code and identical request bytes for every request:
  GET /envdump.php, Host: x, Connection: close, Cookie: session=bench.
  (Host: x and header order are required by the LSAPI packet template, see README.)
- Warmup is excluded from timers. Build and startup are excluded from timers.
- Every response is classified. Success = connect ok, complete HTTP/1.x response,
  status exactly 200, body bytes exactly equal to the LSAPI reference body.
  Everything else is a counted failure. Rates use ALL attempted requests as the
  denominator; the success rate is reported next to them.
- If the LSAPI baseline is not a valid reference, no speedup is reported.
- Stop is sent on the server's stdin ("stop"). Only processes this harness started
  are touched: the serve child and lsphp children whose cmdline contains this run's
  unique socket path. Nothing is matched by name patterns and nothing uses pkill.

Stdlib only. Python 3.
"""
import argparse
import collections
import concurrent.futures as cf
import datetime as dt
import hashlib
import json
import os
import pathlib
import platform
import re
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]  # .../rphp
FORBIDDEN_PORTS = {80, 18088}
UNIVERSE = pathlib.Path("/var/www/vhosts/universe-reverse")

DEFAULTS = {
    "serve_bin": ROOT / "target/release/examples/serve",
    "lsphp_bin": UNIVERSE / "php-lsapi/install/bin/lsphp",
    "php_cli": UNIVERSE / "php-lsapi/install/bin/php",
    "docroot": UNIVERSE / "ols-live/Example/html",
    "fixture": UNIVERSE / "ols-live/req-1834.bin",
    "scratch": pathlib.Path("/tmp/opencode/bench"),
    "results": ROOT / "benchmarks/embed_vs_lsapi/results",
}

# Identical request bytes for every request in both modes.
REQUEST = (
    b"GET /envdump.php HTTP/1.1\r\n"
    b"Host: x\r\n"
    b"Connection: close\r\n"
    b"Cookie: session=bench\r\n"
    b"\r\n"
)
SANITY_LINE = b"HTTP_COOKIE=[session=bench]"
MAX_RESPONSE_BYTES = 4 * 1024 * 1024
SOCKET_TIMEOUT_S = 10.0


# ---------------------------------------------------------------- helpers

def utc_now():
    return dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds")


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 16), b""):
            h.update(chunk)
    return h.hexdigest()


def free_port():
    while True:
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        if port not in FORBIDDEN_PORTS:
            return port


def read_proc_stat(pid):
    """Fields from /proc/<pid>/stat. starttime (clock ticks since boot) identifies a process
    instance, so a reused PID is never mistaken for an owned child."""
    try:
        with open(f"/proc/{pid}/stat") as f:
            data = f.read()
    except OSError:
        return None
    rpar = data.rfind(")")
    fields = data[rpar + 2:].split()
    return {"state": fields[0], "ppid": int(fields[1]), "pgrp": int(fields[2]), "starttime": int(fields[19])}


def cmdline(pid):
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as f:
            return f.read().replace(b"\0", b" ").decode(errors="replace").strip()
    except OSError:
        return ""


def all_pids():
    return [int(p) for p in os.listdir("/proc") if p.isdigit()]


def descendants(root_pid):
    """PIDs whose ancestry leads to root_pid (snapshot; /proc scan)."""
    children = collections.defaultdict(list)
    for pid in all_pids():
        st = read_proc_stat(pid)
        if st:
            children[st["ppid"]].append(pid)
    out, stack = [], [root_pid]
    while stack:
        for child in children.get(stack.pop(), []):
            out.append(child)
            stack.append(child)
    return out


def rss_kb(pid):
    try:
        with open(f"/proc/{pid}/status") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    return int(line.split()[1])
    except OSError:
        return None
    return None


def percentile(sorted_vals, p):
    if not sorted_vals:
        return None
    k = max(0, min(len(sorted_vals) - 1, int(-(-p * len(sorted_vals) // 1)) - 1))
    return sorted_vals[k]


# ---------------------------------------------------------------- client

class Outcome:
    __slots__ = ("latency_ms", "status", "body", "error")

    def __init__(self, latency_ms, status, body, error):
        self.latency_ms = latency_ms
        self.status = status
        self.body = body
        self.error = error


def http_once(port):
    """One request on a fresh connection. Identical code path for every mode."""
    t0 = time.perf_counter()
    raw = b""
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=SOCKET_TIMEOUT_S) as s:
            s.sendall(REQUEST)
            chunks, total = [], 0
            while True:
                b = s.recv(65536)
                if not b:
                    break
                chunks.append(b)
                total += len(b)
                if total > MAX_RESPONSE_BYTES:
                    return Outcome((time.perf_counter() - t0) * 1000, None, None, "oversize")
            raw = b"".join(chunks)
    except socket.timeout:
        return Outcome((time.perf_counter() - t0) * 1000, None, None, "timeout")
    except ConnectionRefusedError:
        return Outcome((time.perf_counter() - t0) * 1000, None, None, "connect_refused")
    except OSError as e:
        return Outcome((time.perf_counter() - t0) * 1000, None, None, f"io:{type(e).__name__}")
    latency = (time.perf_counter() - t0) * 1000
    sep = raw.find(b"\r\n\r\n")
    if sep < 0:
        return Outcome(latency, None, None, "protocol:no_header_end")
    head = raw[:sep].decode("latin-1")
    m = re.match(r"HTTP/1\.[01] (\d{3})(?: |$)", head)
    if not m:
        return Outcome(latency, None, None, "protocol:status_line")
    status = int(m.group(1))
    body = raw[sep + 4:]
    cl = re.search(r"(?im)^content-length:\s*(\d+)\s*$", head)
    if cl and int(cl.group(1)) != len(body):
        return Outcome(latency, status, body, "protocol:content_length_mismatch")
    return Outcome(latency, status, body, None)


def classify(outcome, reference):
    """Returns (ok: bool, failure_kind or None)."""
    if outcome.error:
        return False, outcome.error
    if outcome.status != 200:
        return False, f"status:{outcome.status}"
    if reference is None or outcome.body != reference:
        return False, "body_mismatch"
    return True, None


# ---------------------------------------------------------------- server lifecycle

class Server:
    def __init__(self, mode, proc, port, sock_marker, run_dir):
        self.mode = mode
        self.proc = proc
        self.port = port
        self.sock_marker = sock_marker
        self.run_dir = run_dir
        self.stop_record = None


def wait_ready(port, proc, timeout_s=20.0):
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"serve exited early rc={proc.returncode}")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=1.0) as s:
                s.settimeout(2.0)
                s.sendall(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                if s.recv(64).startswith(b"HTTP/1.1 200"):
                    return
        except OSError:
            pass
        time.sleep(0.05)
    raise RuntimeError(f"server on {port} not ready within {timeout_s}s")


def start_server(mode, cfg, run_dir):
    port = free_port()
    sock = run_dir / f"lsphp-{mode}-{port}.sock"
    env = {k: v for k, v in os.environ.items() if not k.startswith(("RPHPP_", "RPHP_"))}
    env["RPHP_BIND"] = f"127.0.0.1:{port}"
    if mode == "lsapi":
        env.update(
            RPHP_PHP_BIN=str(cfg["lsphp_bin"]),
            RPHP_PHP_SOCK=str(sock),
            RPHP_DOCROOT=str(cfg["docroot"]),
            RPHP_PHP_FIXTURE=str(cfg["fixture"]),
            RPHP_PHP_ERR_LOG=str(run_dir / f"lsphp-{port}.err"),
        )
    elif mode == "embed":
        env.update(RPHP_EMBED="1", RPHP_DOCROOT=str(cfg["docroot"]))
    else:
        raise ValueError(mode)
    out = open(run_dir / f"serve-{mode}-{port}.stdout", "wb")
    err = open(run_dir / f"serve-{mode}-{port}.stderr", "wb")
    proc = subprocess.Popen(
        [str(cfg["serve_bin"])],
        stdin=subprocess.PIPE, stdout=out, stderr=err, env=env, cwd=str(run_dir),
    )
    out.close()
    err.close()
    srv = Server(mode, proc, port, str(sock), run_dir)
    try:
        wait_ready(port, proc)
    except Exception:
        stop_server(srv)
        raise
    return srv


def stop_server(srv):
    """Stop via stdin. Harness-owned processes only: children of this serve process,
    identified by (pid, starttime) from a snapshot taken before stop. cmdline is NOT used
    for ownership because lsphp rewrites its process title."""
    snapshot = []
    for pid in descendants(srv.proc.pid):
        st = read_proc_stat(pid)
        if st:
            snapshot.append({"pid": pid, "starttime": st["starttime"], "pgrp": st["pgrp"], "cmdline": cmdline(pid)[:160]})
    record = {
        "mode": srv.mode,
        "port": srv.port,
        "serve_pid": srv.proc.pid,
        "children_seen_before_stop": len(snapshot),
        "children_seen": snapshot,
    }
    try:
        if srv.proc.poll() is None:
            srv.proc.stdin.write(b"stop\n")
            srv.proc.stdin.flush()
    except (BrokenPipeError, OSError):
        pass
    try:
        srv.proc.stdin.close()
    except OSError:
        pass
    try:
        record["serve_rc"] = srv.proc.wait(timeout=20)
        record["serve_forced_kill"] = False
    except subprocess.TimeoutExpired:
        srv.proc.kill()
        record["serve_rc"] = srv.proc.wait()
        record["serve_forced_kill"] = True

    def same_instance(entry):
        st = read_proc_stat(entry["pid"])
        return st is not None and st["starttime"] == entry["starttime"]

    time.sleep(0.2)
    owned_left = [e for e in snapshot if same_instance(e)]
    terminated = []
    for e in owned_left:
        try:
            if e["pgrp"] == e["pid"]:
                os.killpg(e["pid"], signal.SIGTERM)  # its own group (lsphp uses process_group(0))
            else:
                os.kill(e["pid"], signal.SIGTERM)
            terminated.append(e["pid"])
        except ProcessLookupError:
            pass
    deadline = time.time() + 3
    while time.time() < deadline and any(same_instance(e) for e in owned_left):
        time.sleep(0.05)
    for e in owned_left:
        if same_instance(e):
            try:
                os.kill(e["pid"], signal.SIGKILL)
            except ProcessLookupError:
                pass
    record["children_left_after_serve_exit"] = [e["pid"] for e in owned_left]
    record["children_terminated_by_harness"] = terminated
    record["children_still_alive_after_cleanup"] = [e["pid"] for e in owned_left if same_instance(e)]
    srv.stop_record = record
    return record


# ---------------------------------------------------------------- phases

def run_warmup(port, n, reference):
    fails = collections.Counter()
    last_body = None
    for _ in range(n):
        o = http_once(port)
        ok, kind = classify(o, reference)
        if not ok:
            fails[kind] += 1
        elif last_body is None:
            last_body = o.body
    return {"requests": n, "failures": dict(fails), "failure_total": sum(fails.values())}


def run_sequential(port, n, reference, sample_rss_pid=None, rss_every=0, rss_samples=None, fail_samples=None):
    lat, fails = [], collections.Counter()
    ok = 0
    t0 = time.perf_counter()
    for i in range(1, n + 1):
        o = http_once(port)
        lat.append(o.latency_ms)
        good, kind = classify(o, reference)
        if good:
            ok += 1
        else:
            fails[kind] += 1
            if fail_samples is not None and len(fail_samples) < 50:
                fail_samples.append({"index": i, "kind": kind, "status": o.status, "error": o.error})
        if rss_every and sample_rss_pid and i % rss_every == 0:
            rss_samples.append({"requests_done": i, "rss_kb": rss_kb(sample_rss_pid)})
    wall = time.perf_counter() - t0
    return summarize(n, ok, fails, lat, time_wall=wall)


def run_concurrent(port, total, workers, reference):
    lat, fails = [], collections.Counter()
    ok = 0
    t0 = time.perf_counter()
    with cf.ThreadPoolExecutor(max_workers=workers) as ex:
        for o in ex.map(lambda _: http_once(port), range(total)):
            lat.append(o.latency_ms)
            good, kind = classify(o, reference)
            if good:
                ok += 1
            else:
                fails[kind] += 1
    wall = time.perf_counter() - t0
    res = summarize(total, ok, fails, lat, time_wall=wall)
    res["workers"] = workers
    return res


def summarize(attempted, ok, fails, lat_ms, time_wall):
    s = sorted(lat_ms)
    return {
        "attempted": attempted,
        "ok": ok,
        "failed": attempted - ok,
        "success_rate": round(ok / attempted, 6) if attempted else None,
        "failures_by_kind": dict(fails),
        "wall_s": round(time_wall, 6),
        "ok_req_per_s": round(ok / time_wall, 2) if time_wall > 0 else None,
        "attempted_req_per_s": round(attempted / time_wall, 2) if time_wall > 0 else None,
        "latency_ms_all_attempts": {
            "p50": round(percentile(s, 0.50), 3) if s else None,
            "p95": round(percentile(s, 0.95), 3) if s else None,
            "p99": round(percentile(s, 0.99), 3) if s else None,
            "mean": round(statistics.fmean(s), 3) if s else None,
            "max": round(s[-1], 3) if s else None,
        },
    }


# ---------------------------------------------------------------- machine + run

def machine_info(cfg):
    cpu = ""
    try:
        with open("/proc/cpuinfo") as f:
            for line in f:
                if line.startswith("model name"):
                    cpu = line.split(":", 1)[1].strip()
                    break
    except OSError:
        pass
    mem = ""
    try:
        with open("/proc/meminfo") as f:
            mem = f.readline().strip()
    except OSError:
        pass

    def cmd_out(args):
        try:
            return subprocess.run(args, capture_output=True, text=True, timeout=10).stdout.strip()
        except (OSError, subprocess.SubprocessError) as e:
            return f"unavailable: {type(e).__name__}"

    php_ver = cmd_out([str(cfg["php_cli"]), "-n", "-r", "echo PHP_VERSION, ' ', PHP_SAPI;"])
    return {
        "platform": platform.platform(),
        "kernel": platform.release(),
        "python": platform.python_version(),
        "cpu_model": cpu,
        "cpu_count": os.cpu_count(),
        "mem_total": mem,
        "rustc": cmd_out(["rustc", "--version"]),
        "cargo": cmd_out(["cargo", "--version"]),
        "php_embedded_build_version": php_ver,
        "serve_binary_sha256": sha256(cfg["serve_bin"]),
    }


def unhandled_children():
    return descendants(os.getpid())


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--warmup", type=int, default=50)
    ap.add_argument("--seq", type=int, default=500)
    ap.add_argument("--conc-workers", type=int, default=8)
    ap.add_argument("--conc-total", type=int, default=2000)
    ap.add_argument("--mem-requests", type=int, default=10000)
    ap.add_argument("--mem-sample-every", type=int, default=1000)
    ap.add_argument("--skip-mem", action="store_true")
    ap.add_argument("--serve-bin", default=str(DEFAULTS["serve_bin"]))
    ap.add_argument("--out-dir", default=None, help="default: results/<UTC timestamp>")
    args = ap.parse_args()

    cfg = dict(DEFAULTS)
    cfg["serve_bin"] = pathlib.Path(args.serve_bin)
    for key in ("serve_bin", "lsphp_bin", "php_cli", "docroot", "fixture"):
        if not pathlib.Path(cfg[key]).exists():
            sys.exit(f"missing {key}: {cfg[key]}")

    stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out_dir = pathlib.Path(args.out_dir) if args.out_dir else cfg["results"] / stamp
    run_dir = cfg["scratch"] / f"run-{stamp}"
    out_dir.mkdir(parents=True, exist_ok=True)
    run_dir.mkdir(parents=True, exist_ok=True)
    started = utc_now()

    result = {
        "schema": "rphp-bench-embed-vs-lsapi-v1",
        "started_utc": started,
        "machine": machine_info(cfg),
        "config": {
            "serve_bin": str(cfg["serve_bin"]),
            "lsphp_bin": str(cfg["lsphp_bin"]),
            "docroot": str(cfg["docroot"]),
            "fixture": str(cfg["fixture"]),
            "fixture_sha256": sha256(cfg["fixture"]),
            "envdump_sha256": sha256(pathlib.Path(cfg["docroot"]) / "envdump.php"),
            "request_bytes": REQUEST.decode(),
            "rounds": args.rounds,
            "warmup_requests": args.warmup,
            "sequential_requests": args.seq,
            "concurrent_workers": args.conc_workers,
            "concurrent_total": args.conc_total,
            "run_dir": str(run_dir),
            "out_dir": str(out_dir),
            "forbidden_ports_never_used": sorted(FORBIDDEN_PORTS),
        },
        "rounds": [],
        "cleanup": [],
        "caveats": [
            "LSAPI baseline replays a captured lsphp packet (fixed script, fixed docroot, fixed header shape); the embed path runs the real script per request.",
            "The LSAPI bridge only carries requests of the captured shape (Host length and header order); the shared request uses Host: x, Connection, Cookie last.",
            "Embed response headers differ from LSAPI (no X-Powered-By, expose_php=0). Only status and body bytes are asserted.",
            "LSAPI holds a server-side mutex across dispatch, and the embed runtime is one NTS thread: both serialize requests. Concurrency is not parallel PHP.",
            "Loopback client on the same host: client CPU and kernel TCP costs are included in both modes; this is not a production or network benchmark.",
            "No claim covers UDS overhead in isolation.",
        ],
    }

    reference = None
    reference_meta = None
    for r in range(args.rounds):
        order = ["lsapi", "embed"] if r % 2 == 0 else ["embed", "lsapi"]
        round_rec = {"round": r + 1, "order": order, "modes": {}}
        for mode in order:
            srv = start_server(mode, cfg, run_dir)
            phase = {"port": srv.port}
            try:
                if mode == "lsapi" and reference is None:
                    # Establish the baseline reference from the first valid LSAPI response.
                    first = http_once(srv.port)
                    if first.error or first.status != 200:
                        raise RuntimeError(f"LSAPI baseline failed: status={first.status} error={first.error}")
                    if SANITY_LINE not in first.body:
                        raise RuntimeError("LSAPI baseline body lacks the expected cookie line")
                    reference = first.body
                    reference_meta = {
                        "reference_sha256": hashlib.sha256(reference).hexdigest(),
                        "reference_len": len(reference),
                        "reference_text": reference.decode(errors="replace"),
                    }
                phase["warmup"] = run_warmup(srv.port, args.warmup, reference)
                phase["sequential"] = run_sequential(srv.port, args.seq, reference)
                phase["concurrent"] = run_concurrent(srv.port, args.conc_total, args.conc_workers, reference)
            finally:
                cleanup = stop_server(srv)
                result["cleanup"].append({"round": r + 1, **cleanup})
            round_rec["modes"][mode] = phase
        result["rounds"].append(round_rec)
        print(f"[round {r + 1}] done", file=sys.stderr, flush=True)

    if not args.skip_mem:
        srv = start_server("embed", cfg, run_dir)
        mem = {"port": srv.port, "requested": args.mem_requests, "sample_every": args.mem_sample_every}
        try:
            samples = [{"stage": "start", "rss_kb": rss_kb(srv.proc.pid)}]
            warm = run_warmup(srv.port, args.warmup, reference)
            samples.append({"stage": "after_warmup", "rss_kb": rss_kb(srv.proc.pid)})
            mem["warmup"] = warm
            fail_samples = []
            run = run_sequential(
                srv.port, args.mem_requests, reference,
                sample_rss_pid=srv.proc.pid, rss_every=args.mem_sample_every,
                rss_samples=samples, fail_samples=fail_samples,
            )
            samples.append({"stage": "end", "rss_kb": rss_kb(srv.proc.pid)})
            mem["run"] = run
            mem["failure_samples"] = fail_samples
            mem["rss_samples"] = samples
        finally:
            result["cleanup"].append({"round": "memory", **stop_server(srv)})
        result["memory_run"] = mem

    result["baseline"] = reference_meta
    # Aggregate: valid speedup only when both modes returned exactly the reference bytes.
    def agg(mode, phase):
        rows = [r["modes"][mode][phase] for r in result["rounds"] if mode in r["modes"]]
        if not rows:
            return None
        return {
            "rounds": len(rows),
            "attempted": sum(x["attempted"] for x in rows),
            "ok": sum(x["ok"] for x in rows),
            "failed": sum(x["failed"] for x in rows),
            "failures_by_kind": dict(sum((collections.Counter(x["failures_by_kind"]) for x in rows), collections.Counter())),
            "median_ok_req_per_s": statistics.median(x["ok_req_per_s"] for x in rows if x["ok_req_per_s"] is not None),
            "median_p50_ms": statistics.median(x["latency_ms_all_attempts"]["p50"] for x in rows),
            "median_p95_ms": statistics.median(x["latency_ms_all_attempts"]["p95"] for x in rows),
        }

    aggregate = {}
    for phase in ("sequential", "concurrent"):
        aggregate[phase] = {m: agg(m, phase) for m in ("lsapi", "embed")}
        lsapi_fail = aggregate[phase]["lsapi"]["failed"] if aggregate[phase]["lsapi"] else None
        embed_fail = aggregate[phase]["embed"]["failed"] if aggregate[phase]["embed"] else None
        valid = reference is not None and lsapi_fail == 0 and embed_fail == 0
        comp = {"valid_comparison": valid}
        if valid:
            comp["speedup_median_ok_rps_embed_over_lsapi"] = round(
                aggregate[phase]["embed"]["median_ok_req_per_s"] / aggregate[phase]["lsapi"]["median_ok_req_per_s"], 3
            )
        else:
            comp["reason_invalid"] = (
                "reference missing" if reference is None else
                f"failures: lsapi={lsapi_fail} embed={embed_fail}; no speedup claimed"
            )
        aggregate[phase]["comparison"] = comp
    result["aggregate"] = aggregate
    result["leftover_children_of_harness"] = [
        {"pid": p, "cmdline": cmdline(p)[:160]} for p in unhandled_children()
    ]
    result["finished_utc"] = utc_now()

    out_json = out_dir / "result.json"
    out_json.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
    summary = render_summary(result, out_dir)
    (out_dir / "summary.md").write_text(summary)
    latest = pathlib.Path("/tmp/opencode/bench/latest-summary.md")
    latest.parent.mkdir(parents=True, exist_ok=True)
    latest.write_text(summary + f"\n\nFull JSON: {out_json}\n")
    print(summary)
    print(f"\nJSON: {out_json}")
    print(f"Summary: {out_dir / 'summary.md'}")
    print(f"Run scratch dir (serve stdout/stderr, lsphp logs): {run_dir}")
    return 0


def render_summary(res, out_dir):
    lines = [f"# embed vs LSAPI loopback benchmark ({res['started_utc']} -> {res['finished_utc']})", ""]
    lines += ["## Machine", ""]
    for k, v in res["machine"].items():
        lines.append(f"- {k}: {v}")
    lines += ["", "## Baseline reference", ""]
    if res.get("baseline"):
        lines.append(f"- reference sha256: {res['baseline']['reference_sha256']} ({res['baseline']['reference_len']} bytes)")
    else:
        lines.append("- none: baseline did not produce a valid reference")
    lines += ["", "## Aggregate (all attempted requests in denominator)", ""]
    for phase in ("sequential", "concurrent"):
        lines.append(f"### {phase}")
        lines.append("")
        lines.append("| mode | attempted | ok | failed | failures | median ok req/s | median p50 ms | median p95 ms |")
        lines.append("|---|---|---|---|---|---|---|---|")
        for mode in ("lsapi", "embed"):
            a = res["aggregate"][phase][mode]
            if a is None:
                continue
            lines.append(
                f"| {mode} | {a['attempted']} | {a['ok']} | {a['failed']} | {a['failures_by_kind'] or '-'} | "
                f"{a['median_ok_req_per_s']} | {a['median_p50_ms']} | {a['median_p95_ms']} |"
            )
        c = res["aggregate"][phase]["comparison"]
        lines.append("")
        if c["valid_comparison"]:
            lines.append(f"- speedup (median ok req/s, embed/lsapi): {c['speedup_median_ok_rps_embed_over_lsapi']}")
        else:
            lines.append(f"- NO SPEEDUP CLAIM: {c['reason_invalid']}")
        lines.append("")
    if res.get("memory_run"):
        m = res["memory_run"]
        lines += ["## Embed memory smoke (not a leak proof)", ""]
        r = m.get("run", {})
        lines.append(f"- requests: {r.get('attempted')} ok={r.get('ok')} failed={r.get('failed')} {r.get('failures_by_kind')}")
        for s in m.get("rss_samples", []):
            lines.append(f"- {s}")
        lines.append("")
    lines += ["## Process cleanup", ""]
    for c in res["cleanup"]:
        lines.append(
            f"- {c.get('round')} {c['mode']} port={c['port']}: serve_rc={c['serve_rc']} forced={c['serve_forced_kill']} "
            f"children_seen={c['children_seen_before_stop']} left_after_exit={c['children_left_after_serve_exit']} "
            f"harness_terminated={c['children_terminated_by_harness']} still_alive={c['children_still_alive_after_cleanup']}"
        )
    lines.append(f"- harness leftover children at end: {res['leftover_children_of_harness'] or 'none'}")
    lines.append("- cleanup check: children_still_alive_after_cleanup must be empty for every server.")
    lines += ["", "## Caveats", ""]
    for c in res["caveats"]:
        lines.append(f"- {c}")
    return "\n".join(lines) + "\n"


def selftest():
    """Offline checks of the success gate and parsers (no servers, no PHP)."""
    ref = b"HTTP_COOKIE=[session=bench]\n"
    cases = [
        (Outcome(1.0, 200, ref, None), ref, (True, None)),
        (Outcome(1.0, 200, ref + b"x", None), ref, (False, "body_mismatch")),
        (Outcome(1.0, 404, ref, None), ref, (False, "status:404")),
        (Outcome(1.0, 200, ref, None), None, (False, "body_mismatch")),
        (Outcome(1.0, None, None, "timeout"), ref, (False, "timeout")),
        (Outcome(1.0, 500, b"", None), ref, (False, "status:500")),
    ]
    for o, r, want in cases:
        got = classify(o, r)
        assert got == want, (got, want)
    # percentile: nearest-rank
    vals = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
    assert percentile(vals, 0.5) == 5 and percentile(vals, 0.95) == 10 and percentile(vals, 0.99) == 10
    assert percentile([], 0.5) is None
    # summarize keeps all attempts in the denominator
    sm = summarize(10, 7, collections.Counter(timeout=3), [1.0] * 10, 2.0)
    assert sm["attempted"] == 10 and sm["ok"] == 7 and sm["failed"] == 3 and sm["success_rate"] == 0.7
    print("selftest ok:", len(cases), "classification cases, percentile, summarize denominator")
    return 0


if __name__ == "__main__":
    if "--selftest" in sys.argv:
        sys.exit(selftest())
    sys.exit(main())
