#!/usr/bin/env python3
"""Does the worker pool actually run PHP in parallel?

Each request asks PHP to sleep for a fixed time. If the pool is parallel, N
concurrent requests take ~one sleep; if it is serialized, they take N sleeps.

    sleep_ms=200, 4 concurrent requests:
      parallel    -> ~200 ms total
      serialized  -> ~800 ms total
"""
import http.client
import subprocess
import sys
import threading
import time

RPH = "/var/www/vhosts/universe-reverse/rphp/target/release"
DOCROOT = "/var/www/vhosts/universe-reverse/ols-live/Example/html"
PORT = 18900


def start(env_extra):
    env = {
        "PATH": "/usr/bin:/bin", "HOME": "/root",
        "RPHP_BIND": f"127.0.0.1:{PORT}",
        "RPHP_DOCROOT": DOCROOT,
        "RPHP_CACHE_ENABLED": "0",
    }
    env.update(env_extra)
    p = subprocess.Popen([f"{RPH}/examples/serve"], env=env, stdin=subprocess.PIPE,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    import socket
    for _ in range(300):
        try:
            with socket.create_connection(("127.0.0.1", PORT), timeout=0.2):
                break
        except OSError:
            time.sleep(0.1)
    time.sleep(2.0)
    return p


def timed_parallel(n, sleep_ms):
    """n requests issued at once; returns wall seconds."""
    results = [0.0] * n

    def worker(i):
        c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=120)
        c.connect()
        t0 = time.perf_counter()
        c.putrequest("GET", f"/sleep.php?ms={sleep_ms}&n={i}", skip_host=True, skip_accept_encoding=True)
        c.putheader("Host", "x")
        c.endheaders()
        r = c.getresponse()
        r.read()
        results[i] = time.perf_counter() - t0
        c.close()

    t0 = time.perf_counter()
    ts = [threading.Thread(target=worker, args=(i,)) for i in range(n)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()
    return time.perf_counter() - t0, max(results)


def main():
    sleep_ms = 200
    n = 4
    print(f"each request sleeps {sleep_ms} ms in PHP; {n} requests at once\n")
    for label, env in (
        ("embedded PHP (1 NTS thread)", {"RPHP_EMBED": "1"}),
        ("worker pool (4 processes)", {
            "RPHP_WORKER_POOL": "1",
            "RPHP_WORKER_POOL_SIZE": "4",
            "RPHP_WORKER_BIN": f"{RPH}/rphp-worker",
        }),
        ("worker pool (8 processes)", {
            "RPHP_WORKER_POOL": "1",
            "RPHP_WORKER_POOL_SIZE": "8",
            "RPHP_WORKER_BIN": f"{RPH}/rphp-worker",
        }),
    ):
        p = start(env)
        try:
            timed_parallel(n, sleep_ms)  # warmup
            wall, slowest = timed_parallel(n, sleep_ms)
            ideal = sleep_ms / 1000.0
            print(f"{label:32s} wall {wall * 1000:7.0f} ms  "
                  f"(serialized would be ~{ideal * n * 1000:.0f} ms, "
                  f"parallel ~{ideal * 1000:.0f} ms)  slowest {slowest * 1000:.0f} ms")
        finally:
            p.kill()


if __name__ == "__main__":
    main()
