#!/usr/bin/env python3
"""Front vs PHP CPU split for rphp, per worker model and client concurrency.

Answers: is rphp CPU-bound or latency-bound on the PHP path?

The server is started in its own process group and the WHOLE group is
killed afterwards: the worker-pool children are not reaped when the parent
is SIGKILLed, so killing only the parent leaves orphans that eat the CPU
and poison every later measurement.

Usage: cpu_split.py [--port 20100]
"""
import argparse
import os
import signal
import socket
import subprocess
import sys
import threading
import time
import http.client

RPH = "/var/www/vhosts/universe-reverse/rphp/target/release"
DOCROOT = "/var/www/vhosts/universe-reverse/ols-live/Example/html"


def pids(name):
    out = subprocess.run(["pgrep", "-f", name], capture_output=True, text=True).stdout
    return [int(x) for x in out.split() if x.strip()]


def cpu(ps):
    tot = 0.0
    for p in ps:
        try:
            f = open(f"/proc/{p}/stat").read().rsplit(") ", 1)[1].split()
            tot += (int(f[11]) + int(f[12])) / os.sysconf("SC_CLK_TCK")
        except Exception:
            pass
    return tot


def drive(port, n, conns):
    def one(i):
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
        c.connect()
        for j in range(n // conns):
            c.putrequest("GET", f"/bench_cache.php?c={i}-{j}-{time.time()}",
                         skip_host=True, skip_accept_encoding=True)
            c.putheader("Host", "x")
            c.endheaders()
            r = c.getresponse()
            r.read()
        c.close()
    ts = [threading.Thread(target=one, args=(i,)) for i in range(conns)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()


def case(model, workers, conns, n, port):
    env = {
        "PATH": "/usr/bin:/bin", "HOME": "/root",
        "RPHP_BIND": f"127.0.0.1:{port}",
        "RPHP_DOCROOT": DOCROOT,
        "RPHP_CACHE_ENABLED": "1", "RPHP_CACHE_TTL": "300",
        "RPHP_WORKER_POOL": "1", "RPHP_WORKER_POOL_SIZE": str(workers),
        "RPHP_WORKER_BIN": f"{RPH}/rphp-worker",
        "RPHP_MAX_CONNS": "512",
    }
    if model == "primer":
        env["RPHP_OPCACHE_PRIMER"] = "1"
    p = subprocess.Popen([f"{RPH}/examples/serve"], env=env, stdin=subprocess.PIPE,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                         start_new_session=True)
    try:
        for _ in range(300):
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                    break
            except OSError:
                time.sleep(0.1)
        time.sleep(4.0)
        drive(port, max(300, n // 4), conns)      # warm up
        w = pids("target/release/rphp-worker")
        b_front, b_work = cpu([p.pid]), cpu(w)
        t0 = time.perf_counter()
        drive(port, n, conns)
        el = time.perf_counter() - t0
        w2 = pids("target/release/rphp-worker")
        a_front, a_work = cpu([p.pid]), cpu(w2)
        front = (a_front - b_front) * 1e6 / n
        php = (a_work - b_work) * 1e6 / n
        rate = n / el
        # Wall time per request at this concurrency, and the share of it that
        # is NOT spent burning CPU.
        wall_per_req = el / n * 1e6
        busy = (front + php)
        print(f"  {model:7s} workers={workers:2d} conns={conns:3d} | {rate:7.0f} req/s | "
              f"front {front:6.1f} us  php {php:6.1f} us  total {busy:6.1f} us CPU/req | "
              f"wall/req {wall_per_req:7.1f} us -> {100 * (1 - busy / wall_per_req):4.1f}% idle | "
              f"cores used {(a_front - b_front + a_work - b_work) / el:5.2f}/16 | workers alive {len(w2)}")
    finally:
        try:
            os.killpg(os.getpgid(p.pid), signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
        try:
            p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass
        # The group kill takes the workers with it; sweep any stragglers.
        time.sleep(1.0)
        for w in pids("target/release/rphp-worker"):
            try:
                os.kill(w, signal.SIGKILL)
            except ProcessLookupError:
                pass


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=20100)
    ap.add_argument("--n", type=int, default=4000)
    ap.add_argument("--workers", type=int, default=16)
    args = ap.parse_args()
    port = args.port
    for model in ("primer", "exec"):
        for conns in (8, 32, 96):
            port += 1
            case(model, args.workers, conns, args.n, port)


if __name__ == "__main__":
    main()
