#!/usr/bin/env python3
"""Measure server-side CPU per request (not client-side latency).

Drives a fixed number of keep-alive requests at a rphp server and reads the
server process's CPU time (utime+stime) from /proc. The delta divided by the
request count is the server's own cost per request, which is what an
optimization can actually reduce.
"""
import argparse
import http.client
import os
import subprocess
import sys
import time


def cpu_time(pid):
    with open(f"/proc/{pid}/stat") as f:
        fields = f.read().rsplit(") ", 1)[1].split()
    # utime, stime are fields 14 and 15 (1-based) after comm
    utime = int(fields[11])
    stime = int(fields[12])
    return (utime + stime) / os.sysconf("SC_CLK_TCK")


def start(binary, port, cache):
    env = {
        "RPHP_BIND": f"127.0.0.1:{port}",
        "RPHP_EMBED": "1",
        "RPHP_DOCROOT": "/var/www/vhosts/universe-reverse/ols-live/Example/html",
        "RPHP_CACHE_ENABLED": "1" if cache else "0",
        "RPHP_CACHE_TTL": "300",
        "PATH": "/usr/bin:/bin",
        "HOME": "/root",
    }
    p = subprocess.Popen([binary], env=env, stdin=subprocess.PIPE,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    import socket
    for _ in range(100):
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return p
        except OSError:
            time.sleep(0.1)
    raise RuntimeError("server did not start")


def drive(port, path, n, workers):
    def worker(_):
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        c.connect()
        share = n // workers + (1 if _ < n % workers else 0)
        for _ in range(share):
            c.putrequest("GET", path, skip_host=True, skip_accept_encoding=True)
            c.putheader("Host", "x")
            c.endheaders()
            r = c.getresponse()
            r.read()
        c.close()

    import concurrent.futures as cf
    with cf.ThreadPoolExecutor(max_workers=workers) as ex:
        list(ex.map(worker, range(workers)))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--serve-bin", required=True)
    ap.add_argument("--port", type=int, default=18500)
    ap.add_argument("--path", default="/bench_cache.php")
    ap.add_argument("--n", type=int, default=20000)
    ap.add_argument("--workers", type=int, default=4)
    ap.add_argument("--cache", action="store_true")
    args = ap.parse_args()

    p = start(args.serve_bin, args.port, args.cache)
    try:
        drive(args.port, args.path, 2000, args.workers)  # warmup
        time.sleep(0.5)
        pid = p.pid
        c0 = cpu_time(pid)
        t0 = time.perf_counter()
        drive(args.port, args.path, args.n, args.workers)
        wall = time.perf_counter() - t0
        c1 = cpu_time(pid)
        cpu = c1 - c0
        print(f"path={args.path} cache={args.cache} n={args.n}")
        print(f"  server CPU : {cpu * 1000:.1f} ms  ->  {cpu / args.n * 1e6:.1f} us/request")
        print(f"  wall       : {wall * 1000:.1f} ms  ->  {args.n / wall:.0f} req/s")
    finally:
        try:
            p.stdin.write(b"stop\n")
            p.stdin.flush()
            p.wait(timeout=15)
        except Exception:
            p.kill()


if __name__ == "__main__":
    sys.exit(main())
