#!/usr/bin/env python3
"""Bounded soak: steady mixed load, sampling RSS/threads/fds and failures.

Purpose is *stability*, not peak throughput: prove that a long run does not
leak file descriptors, grow RSS without bound, or start failing requests.

Usage:
  taskset -c 0-3 python3 soak.py --seconds 120 --procs 4 --conns 2 --workers 4

Pin the whole run to the CPU budget you actually have. Sizing workers from the
advertised core count when a cgroup quota is lower oversubscribes and *reduces*
PHP throughput (measured: pool 8 = 10.5k vs pool 6 = 12.3k req/s on 4 cores).

Reports a time series and fails (exit 1) on any request failure, a sustained
RSS slope above the tolerance, or an fd leak.
"""
import argparse
import http.client
import os
import signal
import socket
import subprocess
import sys
import time
from pathlib import Path

RPH = Path("/var/www/vhosts/universe-reverse/rphp/target/release")
DOCROOT = "/var/www/vhosts/universe-reverse/ols-live/Example/html"

CLIENT = r'''
import http.client, sys, time
port, seconds, conns, mode = int(sys.argv[1]), float(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
deadline = time.time() + seconds
ok = fail = 0
reasons = {}
def note(reason):
    reasons[reason] = reasons.get(reason, 0) + 1

def run(cid):
    global ok, fail
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
    c.connect()
    i = 0
    while time.time() < deadline:
        path = "/bench_cache.php" if mode == "cache" else f"/bench_cache.php?soak={cid}-{i}"
        try:
            c.request("GET", path, headers={"Host": "x"})
            r = c.getresponse()
            b = r.read()
            if r.status == 200 and b.startswith(b"BENCH-CACHE-BODY-V1"):
                ok += 1
            else:
                fail += 1
                note(f"status_{r.status}_len_{len(b)}")
        except Exception as e:
            fail += 1
            note(type(e).__name__ + ":" + str(e)[:60])
            try:
                c.close()
            except Exception:
                pass
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
            c.connect()
        i += 1
    c.close()
import concurrent.futures as cf
with cf.ThreadPoolExecutor(max_workers=conns) as ex:
    list(ex.map(run, range(conns)))
print(ok, fail)
print("REASONS", reasons)
'''


def proc_stats(pid):
    rss = threads = fds = 0
    try:
        with open(f"/proc/{pid}/status") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    rss = int(line.split()[1])
                elif line.startswith("Threads:"):
                    threads = int(line.split()[1])
        fds = len(os.listdir(f"/proc/{pid}/fd"))
    except OSError:
        return None
    return rss, threads, fds


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seconds", type=float, default=120)
    ap.add_argument("--procs", type=int, default=8)
    ap.add_argument("--conns", type=int, default=4)
    ap.add_argument("--workers", type=int, default=16)
    ap.add_argument("--mode", choices=("cache", "php"), default="cache")
    ap.add_argument("--port", type=int, default=21990)
    ap.add_argument("--sample", type=float, default=5.0)
    ap.add_argument("--max-rss-growth-kb", type=int, default=32768)
    args = ap.parse_args()

    env = {
        "PATH": "/usr/bin:/bin", "HOME": "/root",
        "RPHP_BIND": f"127.0.0.1:{args.port}",
        "RPHP_DOCROOT": DOCROOT,
        "RPHP_CACHE_ENABLED": "1" if args.mode == "cache" else "0",
        "RPHP_CACHE_TTL": "300",
        "RPHP_WORKER_POOL": "1",
        "RPHP_WORKER_POOL_SIZE": str(args.workers),
        "RPHP_WORKER_BIN": str(RPH / "rphp-worker"),
        "RPHP_OPCACHE_PRIMER": "1",
        "RPHP_MAX_CONNS": "512",
    }
    server = subprocess.Popen(
        [str(RPH / "examples/serve_async")], env=env,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    try:
        for _ in range(300):
            try:
                socket.create_connection(("127.0.0.1", args.port), timeout=0.2).close()
                break
            except OSError:
                time.sleep(0.1)
        else:
            raise SystemExit("server did not start")
        time.sleep(3.0)

        # Warm the cache / workers before the baseline sample.
        c = http.client.HTTPConnection("127.0.0.1", args.port, timeout=20)
        for _ in range(5):
            c.request("GET", "/bench_cache.php", headers={"Host": "x"})
            c.getresponse().read()
        c.close()
        time.sleep(1.0)

        base = proc_stats(server.pid)
        print(f"baseline: RSS {base[0]/1024:.1f} MiB  threads {base[1]}  fds {base[2]}")
        print(f"{'t':>6} {'RSS MiB':>9} {'thr':>5} {'fds':>5}")

        clients = [
            subprocess.Popen(
                [sys.executable, "-c", CLIENT, str(args.port), str(args.seconds),
                 str(args.conns), args.mode],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            for _ in range(args.procs)
        ]
        t0 = time.perf_counter()
        samples = []
        while any(p.poll() is None for p in clients):
            st = proc_stats(server.pid)
            if st:
                samples.append(st)
                print(f"{time.perf_counter()-t0:6.1f} {st[0]/1024:9.1f} {st[1]:5d} {st[2]:5d}",
                      flush=True)
            time.sleep(args.sample)

        ok = fail = 0
        all_reasons = {}
        for p in clients:
            out, err = p.communicate()
            if p.returncode != 0:
                print(f"client failed: {err[:400]!r}")
                fail += 1
                continue
            text = out.decode() if isinstance(out, bytes) else out
            lines = text.splitlines()
            parts = lines[0].split()
            ok += int(parts[0])
            fail += int(parts[1])
            for line in lines[1:]:
                if line.startswith("REASONS "):
                    try:
                        import ast
                        for k, v in ast.literal_eval(line[len("REASONS "):]).items():
                            all_reasons[k] = all_reasons.get(k, 0) + v
                    except Exception:
                        pass
        if all_reasons:
            print(f"failure reasons: {all_reasons}")

        wall = time.perf_counter() - t0
        end = proc_stats(server.pid)
        growth = end[0] - base[0]
        print()
        print(f"duration {wall:.1f}s   ok {ok}  fail {fail}   {ok/wall:,.0f} req/s")
        print(f"RSS {base[0]/1024:.1f} -> {end[0]/1024:.1f} MiB (growth {growth/1024:.1f} MiB)")
        print(f"threads {base[1]} -> {end[1]}   fds {base[2]} -> {end[2]}")

        problems = []
        if fail:
            problems.append(f"{fail} request failures")
        if growth > args.max_rss_growth_kb:
            problems.append(f"RSS grew {growth/1024:.1f} MiB (limit {args.max_rss_growth_kb/1024:.0f})")
        if end[2] > base[2] + 8:
            problems.append(f"fd leak ({base[2]} -> {end[2]})")
        print("RESULT:", "FAIL: " + "; ".join(problems) if problems else "OK")
        return 1 if problems else 0
    finally:
        try:
            os.killpg(os.getpgid(server.pid), signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass


if __name__ == "__main__":
    sys.exit(main())
