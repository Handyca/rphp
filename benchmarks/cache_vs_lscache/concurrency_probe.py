#!/usr/bin/env python3
"""Measure rphp's actual concurrency ceiling.

Two different numbers matter and they are not the same:

  * `max_conns`  - how many connections the server ACCEPTS at once.
                  Over the cap the socket is dropped (the client sees a
                  reset), it is not queued.
  * thread pool  - how many connections are PROCESSED in parallel.
                  The accept loop hands work to a fixed-size pool; a
                  keep-alive connection pins its thread for the whole
                  connection lifetime.

This probe opens N keep-alive connections, sends one request on each, and
measures how many are served at the same time and how the extra ones behave.
"""
import socket
import statistics
import sys
import threading
import time

PORT = int(sys.argv[1]) if len(sys.argv) > 1 else 18999
REQ = b"GET /bench_cache.php HTTP/1.1\r\nHost: x\r\n\r\n"


def one(index, results, barrier):
    try:
        s = socket.create_connection(("127.0.0.1", PORT), timeout=30)
        s.settimeout(30)
        # All clients send at the same instant, so the server sees them all
        # at once. Each request carries a unique query so the response cache
        # cannot coalesce them into one PHP execution.
        req = REQ.replace(b"\r\n\r\n", b"?c=%d\r\n\r\n" % index)
        barrier.wait()
        t0 = time.perf_counter()
        s.sendall(req)
        buf = b""
        while b"\r\n\r\n" not in buf:
            d = s.recv(65536)
            if not d:
                break
            buf += d
        dt = time.perf_counter() - t0
        if buf.startswith(b"HTTP/1.1"):
            results[index] = ("ok", dt)
        elif not buf:
            # The server closed the socket without sending anything: it was
            # accepted and then dropped (over the connection cap).
            results[index] = ("closed", dt)
        else:
            results[index] = ("bad", dt)
        s.close()
    except Exception as e:
        results[index] = ("err:" + type(e).__name__, time.perf_counter())


def trial(n):
    results = [None] * n
    barrier = threading.Barrier(n + 1)
    threads = [threading.Thread(target=one, args=(i, results, barrier))
               for i in range(n)]
    for t in threads:
        t.start()
    barrier.wait()
    for t in threads:
        t.join()
    ok = [r for r in results if r and r[0] == "ok"]
    lat = [r[1] for r in ok]
    bad = [r[0] for r in results if r and r[0] != "ok"]
    print(f"  {n:4d} connections -> {len(ok):4d} answered, {len(bad):3d} failed "
          f"{sorted(set(bad))[:2] if bad else ''}")
    if lat:
        print(f"        latency: min {min(lat)*1000:6.1f} ms  "
              f"median {statistics.median(lat)*1000:6.1f} ms  "
              f"max {max(lat)*1000:6.1f} ms")
    return len(ok)


if __name__ == "__main__":
    print(f"probing 127.0.0.1:{PORT}")
    for n in (1, 4, 8, 12, 16, 32, 48, 64, 65, 80, 128):
        trial(n)
        time.sleep(0.3)

    print()
    print("=== idle keep-alive connections must not starve a new connection ===")
    print("(the blocking front gives each connection a worker thread and keeps")
    print(" it while the connection waits for its next request)")
    for idle in (0, 4, 8, 16, 32):
        idles = []
        for _ in range(idle):
            try:
                s = socket.create_connection(("127.0.0.1", PORT), timeout=30)
                s.settimeout(30)
                idles.append(s)
            except OSError:
                break
        time.sleep(0.3)  # let the server park a thread on each idle connection
        t0 = time.perf_counter()
        try:
            s = socket.create_connection(("127.0.0.1", PORT), timeout=30)
            s.settimeout(30)
            s.sendall(REQ)
            buf = b""
            while b"\r\n\r\n" not in buf:
                d = s.recv(65536)
                if not d:
                    break
                buf += d
            dt = time.perf_counter() - t0
            ok = buf.startswith(b"HTTP/1.1")
            s.close()
        except OSError as e:
            dt = time.perf_counter() - t0
            ok = False
            print(f"  {idle:3d} idle keep-alive conns -> new request failed: {e}")
        print(f"  {idle:3d} idle keep-alive conns -> new request took {dt*1000:8.1f} ms"
              f"{'' if ok else '  (NO RESPONSE)'}")
        for s in idles:
            s.close()
        time.sleep(0.3)
