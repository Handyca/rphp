#!/usr/bin/env python3
"""What does an IDLE connection cost each server?

Connection capacity is the decisive number for a 10 000-connection
deployment, and the per-connection COST is what decides whether a server
can hold that many. This opens N idle keep-alive connections (connected, no
request sent) and measures the server's resident memory before and after.

  rphp   one OS THREAD per connection (the blocking front): a thread has a
         2 MiB virtual stack and a resident cost of its own.
  ols    one event-driven connection per file descriptor: no thread.

Usage: idle_cost.py [--port 19450] [--ols-port 18088] [--n 6000]
"""
import argparse
import os
import socket
import subprocess
import time

RPH = "/var/www/vhosts/universe-reverse/rphp/target/release"
DOCROOT = "/var/www/vhosts/universe-reverse/ols-live/Example/html"


def rss_kb(pid):
    with open(f"/proc/{pid}/status") as f:
        for line in f:
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    return 0


def threads(pid):
    try:
        with open(f"/proc/{pid}/status") as f:
            for line in f:
                if line.startswith("Threads:"):
                    return int(line.split()[1])
    except OSError:
        pass
    return 0


def start_rphp(port):
    env = {
        "PATH": "/usr/bin:/bin", "HOME": "/root",
        "RPHP_BIND": f"127.0.0.1:{port}",
        "RPHP_DOCROOT": DOCROOT,
        "RPHP_CACHE_ENABLED": "1",
        "RPHP_WORKER_POOL": "1", "RPHP_WORKER_POOL_SIZE": "16",
        "RPHP_OPCACHE_PRIMER": "1",
        "RPHP_WORKER_BIN": f"{RPH}/rphp-worker",
        "RPHP_MAX_CONNS": "8000",
    }
    p = subprocess.Popen([f"{RPH}/examples/serve"], env=env, stdin=subprocess.PIPE,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                         start_new_session=True)
    for _ in range(300):
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                break
        except OSError:
            time.sleep(0.1)
    time.sleep(3.0)
    return p


def hold(port, n):
    socks = []
    for _ in range(n):
        try:
            s = socket.create_connection(("127.0.0.1", port), timeout=10)
            socks.append(s)
        except OSError:
            break
    return socks


def report(label, pid, before, before_thr, socks, n):
    time.sleep(1.5)
    after = rss_kb(pid)
    thr = threads(pid)
    per = (after - before) / max(1, len(socks))
    print(f"  {label:8s} {len(socks):5d} idle conns | RSS {before/1024:7.1f} -> {after/1024:7.1f} MiB "
          f"({per:6.1f} KiB/conn) | threads {before_thr:5d} -> {thr:5d}")
    for s in socks:
        try:
            s.close()
        except OSError:
            pass
    time.sleep(1.0)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=19450)
    ap.add_argument("--ols-port", type=int, default=18088)
    ap.add_argument("--n", type=int, default=6000)
    args = ap.parse_args()

    # --- OLS ---
    ols_pid = subprocess.run(["pgrep", "-f", "litespeed"], capture_output=True,
                              text=True).stdout.split()
    ols_pid = int(ols_pid[0]) if ols_pid else None
    if ols_pid:
        b, bt = rss_kb(ols_pid), threads(ols_pid)
        socks = hold(args.ols_port, args.n)
        report("ols", ols_pid, b, bt, socks, args.n)
    else:
        print("  ols: not running")

    # --- rphp ---
    p = start_rphp(args.port)
    try:
        b, bt = rss_kb(p.pid), threads(p.pid)
        socks = hold(args.port, args.n)
        report("rphp", p.pid, b, bt, socks, args.n)
    finally:
        import signal
        try:
            os.killpg(os.getpgid(p.pid), signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
        p.wait(timeout=5)


if __name__ == "__main__":
    main()
