#!/usr/bin/env python3
"""Worker-pool scaling: how much throughput does one more PHP worker buy?

This measures the CACHE-MISS path (every request runs PHP), because the
cache-hit path does not involve PHP at all and therefore cannot show what the
worker count is worth.

The client is several PROCESSES, not threads: a single Python process is
GIL-bound and caps at ~3.3k req/s, which is below the server's capacity and
would measure the client instead of the server.

Two spawn models are compared:
  exec   - N independent `rphp-worker` processes, each with its own OPcache.
  primer - ONE primer process that initialises PHP + OPcache and forks N
           children that INHERIT the shared OPcache segment. Same parallelism,
           one copy of the OPcache instead of N.

Usage: worker_scaling.py [--n 4000] [--procs 8] [--conns 4] [--models exec,primer]
"""
import argparse
import http.client
import os
import signal
import socket
import subprocess
import sys
import time

RPH = "/var/www/vhosts/universe-reverse/rphp/target/release"
DOCROOT = "/var/www/vhosts/universe-reverse/ols-live/Example/html"
WORKER = f"{RPH}/rphp-worker"

# One worker process per client, run in parallel by the parent.
CLIENT = r'''
import http.client, os, sys, time
port, n, conns, tag = int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
start = time.perf_counter()
done = 0
def run(cid):
    global done
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
    c.connect()
    for i in range(n):
        c.putrequest("GET", f"/bench_cache.php?w={tag}-{cid}-{i}", skip_host=True, skip_accept_encoding=True)
        c.putheader("Host", "x")
        c.endheaders()
        r = c.getresponse()
        b = r.read()
        if r.status != 200 or not b.startswith(b"BENCH-CACHE-BODY-V1"):
            print("BAD", r.status, file=sys.stderr); sys.exit(2)
    c.close()
import concurrent.futures as cf
with cf.ThreadPoolExecutor(max_workers=conns) as ex:
    list(ex.map(run, range(conns)))
el = time.perf_counter() - start
print(f"{done + n * conns} {el}")
'''


def start_server(port, size, model, extra=None):
    env = {
        "PATH": "/usr/bin:/bin", "HOME": "/root",
        "RPHP_BIND": f"127.0.0.1:{port}",
        "RPHP_DOCROOT": DOCROOT,
        "RPHP_CACHE_ENABLED": "1",
        "RPHP_CACHE_TTL": "300",
        "RPHP_WORKER_POOL": "1",
        "RPHP_WORKER_POOL_SIZE": str(size),
        "RPHP_WORKER_BIN": WORKER,
    }
    if model == "primer":
        env["RPHP_OPCACHE_PRIMER"] = "1"
    # Pass the connection cap through: the default (64) becomes the binding
    # limit before the workers do.
    for k in ("RPHP_MAX_CONNS", "RPHP_THREADS"):
        if k in os.environ:
            env[k] = os.environ[k]
    if extra:
        env.update(extra)
    p = subprocess.Popen([f"{RPH}/examples/serve"], env=env, stdin=subprocess.PIPE,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                         start_new_session=True)
    for _ in range(300):
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                break
        except OSError:
            time.sleep(0.1)
    else:
        kill_tree(p)
        raise RuntimeError(f"server on {port} did not start")
    # The worker pool spawns asynchronously; let the PHP runtimes come up.
    time.sleep(3.0)
    return p


def kill_tree(p):
    """Kill the server process group so PHP workers cannot pollute later runs."""
    try:
        os.killpg(os.getpgid(p.pid), signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        pass
    try:
        p.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass


def cpu_ticks(pid):
    """utime+stime of a process, in clock ticks."""
    try:
        with open(f"/proc/{pid}/stat") as f:
            fields = f.read().rsplit(")", 1)[1].split()
        return int(fields[11]) + int(fields[12])
    except (OSError, IndexError, ValueError):
        return None


def run_phase(port, total, procs, conns, tag, pid=None):
    per_proc = total // procs
    ps = [subprocess.Popen([sys.executable, "-c", CLIENT, str(port), str(per_proc),
                             str(conns), f"{tag}{i}"], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
          for i in range(procs)]
    t0 = time.perf_counter()
    cpu0 = cpu_ticks(pid) if pid else None
    total_done = 0
    for p in ps:
        out, err = p.communicate()
        if p.returncode != 0:
            raise RuntimeError(f"client failed rc={p.returncode}: {err[:400]!r}")
        total_done += int(out.split()[0])
    wall = time.perf_counter() - t0
    cpu1 = cpu_ticks(pid) if pid else None
    cpu_us = None
    if cpu0 is not None and cpu1 is not None:
        # USER_HZ is 100 on Linux.
        cpu_us = (cpu1 - cpu0) / 100.0 * 1e6 / max(1, total_done)
    return total_done / wall, cpu_us


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--n", type=int, default=4000)
    ap.add_argument("--procs", type=int, default=8)
    ap.add_argument("--conns", type=int, default=4)
    ap.add_argument("--models", default="exec,primer")
    ap.add_argument("--sizes", default="4,8,16")
    args = ap.parse_args()

    port = 19100
    print(f"cache-MISS path: {args.n} requests, {args.procs} client processes, "
          f"{args.conns} connections each\n")
    print(f"{'model':8s} {'workers':>8s} {'req/s':>10s} {'vs 4 workers':>14s} {'server CPU/req':>16s}")
    baseline = {}
    for model in args.models.split(","):
        for size in [int(s) for s in args.sizes.split(",")]:
            port += 1
            p = start_server(port, size, model)
            try:
                run_phase(port, max(400, args.n // 10), args.procs, args.conns, "warm")
                rate, cpu_us = run_phase(port, args.n, args.procs, args.conns, "m", pid=p.pid)
            finally:
                kill_tree(p)
                time.sleep(1.0)
            key = f"{model}-{size}"
            if size == 4:
                baseline[model] = rate
            rel = f"{rate / baseline[model]:.2f}x" if model in baseline else "-"
            cpu = f"{cpu_us:.0f} us" if cpu_us else "-"
            print(f"{model:8s} {size:8d} {rate:10.0f} {rel:>14s} {cpu:>16s}", flush=True)


if __name__ == "__main__":
    main()
