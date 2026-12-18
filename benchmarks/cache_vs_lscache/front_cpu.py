#!/usr/bin/env python3
"""Isolate the FRONT's own CPU cost per request, on the worker-pool backend.

The front's process CPU is measured in three phases against the SAME server:

  hit      a fixed URL, so every request is a cache HIT: the front does the
           lookup and returns. No IPC, no PHP.
  miss     a unique URL per request: the front additionally encodes the IPC
           request, writes it to the worker, decodes the reply and stores it.
  static   a static file: no PHP at all, no cache.

The difference between `hit` and `static` is the cache machinery; the
difference between `miss` and `hit` is the IPC + worker coordination.

Usage: front_cpu.py [--port 19300] [--workers 16] [--n 3000]
"""
import argparse
import http.client
import os
import socket
import subprocess
import sys
import threading
import time

RPH = "/var/www/vhosts/universe-reverse/rphp/target/release"
DOCROOT = "/var/www/vhosts/universe-reverse/ols-live/Example/html"


def cpu_seconds(pid):
    """(user, system) seconds."""
    with open(f"/proc/{pid}/stat") as f:
        fields = f.read().rsplit(") ", 1)[1].split()
    hz = os.sysconf("SC_CLK_TCK")
    return int(fields[11]) / hz, int(fields[12]) / hz


def start(port, workers):
    env = {
        "PATH": "/usr/bin:/bin", "HOME": "/root",
        "RPHP_BIND": f"127.0.0.1:{port}",
        "RPHP_DOCROOT": DOCROOT,
        "RPHP_CACHE_ENABLED": "1", "RPHP_CACHE_TTL": "300",
        "RPHP_WORKER_POOL": "1", "RPHP_WORKER_POOL_SIZE": str(workers),
        "RPHP_WORKER_BIN": f"{RPH}/rphp-worker",
        "RPHP_MAX_CONNS": "512",
    }
    # The front's worker-thread count can be forced independently of the
    # connection cap, to separate "queue contention" from "PHP capacity".
    for k in ("RPHP_THREADS",):
        if k in os.environ:
            env[k] = os.environ[k]
    for k in ("RPHP_LEGACY_STATIC",):
        if k in os.environ:
            env[k] = os.environ[k]
    p = subprocess.Popen([f"{RPH}/examples/serve"], env=env, stdin=subprocess.PIPE,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                         start_new_session=True)
    for _ in range(300):
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                started = True
                break
        except OSError:
            time.sleep(0.1)
    if not started:
        p.kill()
        raise RuntimeError(f"server on {port} did not start")
    time.sleep(3.0)
    return p


def drive(port, n, conns, path_fn):
    def worker(idx):
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
        c.connect()
        for i in range(n // conns):
            c.putrequest("GET", path_fn(idx, i), skip_host=True, skip_accept_encoding=True)
            c.putheader("Host", "x")
            c.endheaders()
            r = c.getresponse()
            r.read()
            if r.status != 200:
                raise RuntimeError(f"status {r.status}")
        c.close()

    t0 = time.perf_counter()
    ts = [threading.Thread(target=worker, args=(i,)) for i in range(conns)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()
    return time.perf_counter() - t0


def phase(pid, port, n, conns, label, path_fn):
    drive(port, max(200, n // 10), conns, path_fn)  # warmup
    u0, s0 = cpu_seconds(pid)
    t0 = time.perf_counter()
    drive(port, n, conns, path_fn)
    wall = time.perf_counter() - t0
    u1, s1 = cpu_seconds(pid)
    done = n
    us = (u1 - u0) / done * 1e6
    ss = (s1 - s0) / done * 1e6
    print(f"  {label:22s} {done / wall:8.0f} req/s   front CPU/req "
          f"{us + ss:7.1f} us  (user {us:6.1f} + sys {ss:6.1f})")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=19300)
    ap.add_argument("--workers", type=int, default=16)
    ap.add_argument("--n", type=int, default=4000)
    ap.add_argument("--conns", type=int, default=16)
    args = ap.parse_args()

    p = start(args.port, args.workers)
    try:
        print(f"worker pool: {args.workers} workers, {args.conns} connections, "
              f"{args.n} requests per phase")
        phase(p.pid, args.port, args.n, args.conns, "static file",
              lambda a, b: "/index.html")
        phase(p.pid, args.port, args.n, args.conns, "cache HIT (fixed url)",
              lambda a, b: "/bench_cache.php")
        phase(p.pid, args.port, args.n, args.conns, "cache MISS (unique url)",
              lambda a, b: f"/bench_cache.php?u={a}-{b}")
    finally:
        import signal
        try:
            os.killpg(os.getpgid(p.pid), signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
        p.wait(timeout=5)


if __name__ == "__main__":
    main()
