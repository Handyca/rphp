#!/usr/bin/env python3
"""Compare the PHP backends on the CACHE-MISS path (real PHP execution).

Every request uses a DISTINCT URL, so the response cache never serves a hit:
the measurement is PHP execution throughput, which is what differs between
the backends.

  embedded      one NTS thread: PHP executions serialize.
  worker pool   N independent PHP processes: executions run in parallel.

The cache is ENABLED (that is the production configuration) but each request
uses a unique query string, so each one is a cache miss.
"""
import argparse
import http.client
import os
import socket
import subprocess
import time

RPH = "/var/www/vhosts/universe-reverse/rphp/target/release"
DOCROOT = "/var/www/vhosts/universe-reverse/ols-live/Example/html"


def start(port, env_extra):
    env = {
        "PATH": "/usr/bin:/bin", "HOME": "/root",
        "RPHP_BIND": f"127.0.0.1:{port}",
        "RPHP_DOCROOT": DOCROOT,
        "RPHP_CACHE_ENABLED": "1",
        "RPHP_CACHE_TTL": "300",
    }
    env.update(env_extra)
    p = subprocess.Popen([f"{RPH}/examples/serve"], env=env, stdin=subprocess.PIPE,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(300):
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                break
        except OSError:
            time.sleep(0.1)
    else:
        raise RuntimeError(f"server on {port} did not start")
    # The worker pool spawns its workers asynchronously; let them come up
    # before the first request, or the first connections race the spawn.
    time.sleep(2.0)
    return p


def drive(port, n, workers, tag):
    """n requests, each with a unique query string (so each is a cache miss)."""
    bad = []

    def worker(idx):
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
        c.connect()
        share = n // workers + (1 if idx < n % workers else 0)
        for i in range(share):
            path = f"/bench_cache.php?n={tag}-{idx}-{i}"
            c.putrequest("GET", path, skip_host=True, skip_accept_encoding=True)
            c.putheader("Host", "x")
            c.endheaders()
            r = c.getresponse()
            body = r.read()
            if r.status != 200 or not body.startswith(b"BENCH-CACHE-BODY-V1"):
                bad.append((idx, i, r.status, body[:80]))
        c.close()

    import concurrent.futures as cf
    t0 = time.perf_counter()
    with cf.ThreadPoolExecutor(max_workers=workers) as ex:
        list(ex.map(worker, range(workers)))
    if bad:
        print(f"  !! {len(bad)} non-200 responses, first: {bad[0]}", flush=True)
    return time.perf_counter() - t0


def measure(label, port, n, workers, tag):
    # Warm up: the worker pool spawns its workers lazily and the PHP runtime
    # in each worker needs a moment to come up.
    drive(port, 40, workers, f"warm{tag}")
    t = drive(port, n, workers, tag)
    print(f"{label:38s} {n / t:8.0f} req/s   ({n} reqs, {workers} conns)", flush=True)
    return n / t


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--n", type=int, default=4000)
    ap.add_argument("--workers", type=int, default=8)
    args = ap.parse_args()

    p = start(18800, {"RPHP_EMBED": "1"})
    try:
        measure("embedded PHP (1 NTS thread)", 18800, args.n, args.workers, "e")
    finally:
        p.kill()

    for size in (4, 8, 16):
        p = start(18801, {
            "RPHP_WORKER_POOL": "1",
            "RPHP_WORKER_POOL_SIZE": str(size),
            "RPHP_WORKER_BIN": f"{RPH}/rphp-worker",
        })
        try:
            measure(f"worker pool ({size} processes)", 18801, args.n, args.workers, f"w{size}")
        finally:
            p.kill()


if __name__ == "__main__":
    main()
