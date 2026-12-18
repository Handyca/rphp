#!/usr/bin/env python3
"""How much CPU does each server's FRONT spend per request?

rphp is one process: the front (HTTP handling + IPC to the PHP workers) and
the workers are separate processes, so the front's CPU is measurable on its
own. The reference server is a process group: `lshttpd` is the front and
`lsphp` is the PHP side.

This measures the CPU of EVERY process in each server's group, so the
front-vs-PHP split is explicit.

Usage: front_vs_ols.py [--n 4000] [--procs 12] [--conns 8]
"""
import argparse
import http.client
import os
import re
import subprocess
import sys
import threading
import time

RPH = "/var/www/vhosts/universe-reverse/rphp/target/release"
DOCROOT = "/var/www/vhosts/universe-reverse/ols-live/Example/html"
OLS_PORT = 18088

CLIENT = r'''
import http.client, sys, threading
port, n, conns, tag = int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
def w(i):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
    c.connect()
    for j in range(n // conns):
        c.putrequest("GET", f"/bench_cache.php?c={tag}-{i}-{j}",
                     skip_host=True, skip_accept_encoding=True)
        c.putheader("Host", "x")
        c.endheaders()
        r = c.getresponse()
        r.read()
        if r.status != 200:
            print(f"BAD {r.status}", file=sys.stderr); sys.exit(2)
    c.close()
ts = [threading.Thread(target=w, args=(i,)) for i in range(conns)]
for t in ts: t.start()
for t in ts: t.join()
'''


def cpu_of(pid):
    """(user_s, sys_s) for one pid."""
    try:
        f = open(f"/proc/{pid}/stat").read().rsplit(") ", 1)[1].split()
        hz = os.sysconf("SC_CLK_TCK")
        return int(f[11]) / hz, int(f[12]) / hz
    except (OSError, IndexError, ValueError):
        return None


def pids_of_group(name):
    out = subprocess.run(["pgrep", "-f", name], capture_output=True, text=True).stdout
    return [int(x) for x in out.split() if x.strip()]


def measure(label, pids, port, n, procs, conns, tag):
    before = {p: cpu_of(p) for p in pids}
    t0 = time.perf_counter()
    ps = [subprocess.Popen([sys.executable, "-c", CLIENT, str(port), str(n), str(conns), f"{tag}{i}"],
                            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
          for i in range(procs)]
    for p in ps:
        _, err = p.communicate()
        if p.returncode != 0:
            raise RuntimeError(f"client failed: {err[:200]!r}")
    wall = time.perf_counter() - t0
    after = {p: cpu_of(p) for p in pids}
    total_u = total_s = 0.0
    rows = []
    for p in pids:
        if before.get(p) is None or after.get(p) is None:
            continue
        u = after[p][0] - before[p][0]
        s = after[p][1] - before[p][1]
        total_u += u
        total_s += s
        try:
            comm = open(f"/proc/{p}/comm").read().strip()
        except OSError:
            comm = "?"
        rows.append((comm, u, s))
    print(f"  {label}: {n / wall:.0f} req/s (wall {wall:.1f}s)")
    for comm, u, s in sorted(rows, key=lambda r: -(r[1] + r[2])):
        print(f"      {comm:14s} user {u * 1e6 / n:7.1f} us/req   sys {s * 1e6 / n:7.1f} us/req")
    print(f"      {'TOTAL':14s} user {total_u * 1e6 / n:7.1f} us/req   "
          f"sys {total_s * 1e6 / n:7.1f} us/req   "
          f"=> {(total_u + total_s) * 1e6 / n:.0f} us CPU/request total")
    return (total_u + total_s) * 1e6 / n


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--n", type=int, default=4000)
    ap.add_argument("--procs", type=int, default=12)
    ap.add_argument("--conns", type=int, default=8)
    ap.add_argument("--workers", type=int, default=16)
    ap.add_argument("--port", type=int, default=19950)
    args = ap.parse_args()

    # --- the reference server ---
    ols_pids = pids_of_group("litespeed") + pids_of_group("lsphp")
    if ols_pids:
        measure("OLS 1.9.3", ols_pids, OLS_PORT, args.n, args.procs, args.conns, "o")
    else:
        print("  OLS is not running")

    # --- rphp ---
    env = {
        "PATH": "/usr/bin:/bin", "HOME": "/root",
        "RPHP_BIND": f"127.0.0.1:{args.port}",
        "RPHP_DOCROOT": DOCROOT,
        "RPHP_CACHE_ENABLED": "1", "RPHP_CACHE_TTL": "300",
        "RPHP_WORKER_POOL": "1", "RPHP_WORKER_POOL_SIZE": str(args.workers),
        "RPHP_OPCACHE_PRIMER": "1",
        "RPHP_WORKER_BIN": f"{RPH}/rphp-worker",
        "RPHP_MAX_CONNS": "512",
    }
    p = subprocess.Popen([f"{RPH}/examples/serve"], env=env, stdin=subprocess.PIPE,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                         start_new_session=True)
    try:
        import socket
        for _ in range(300):
            try:
                with socket.create_connection(("127.0.0.1", args.port), timeout=0.2):
                    break
            except OSError:
                time.sleep(0.1)
        time.sleep(3.0)
        rphp_pids = [p.pid] + pids_of_group("rphp-worker")
        measure("rphp", rphp_pids, args.port, args.n, args.procs, args.conns, "r")
    finally:
        import signal
        try:
            os.killpg(os.getpgid(p.pid), signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
        p.wait(timeout=5)


if __name__ == "__main__":
    main()
