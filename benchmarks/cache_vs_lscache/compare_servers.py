#!/usr/bin/env python3
"""Compare rphp against the reference server with the IDENTICAL client.

Every case is driven by the same multi-process, keep-alive client, so the
numbers are comparable with each other. The client is several PROCESSES
because a single Python process is GIL-bound and would cap the measurement
below the servers' capacity (measuring the client instead of the server).

Cases:
  ols-cached     the reference server with its full-page cache enabled
                (the "cached response" path).
  ols            the reference server with a unique URL per request, so
                every request runs PHP (the "PHP execution" path).
  r-php-cached   rphp (blocking examples/serve) with the response cache
                enabled and PHP behind the worker pool (the cached path).
  r-php          rphp (blocking examples/serve) with a unique URL per
                request, so every request runs PHP in a worker process
                (the PHP execution path).
  r-php-async-cached
                rphp's async front (examples/serve_async) with the response
                cache enabled and the same PHP worker pool (cached async
                path).
  r-php-async    rphp's async front (examples/serve_async) with a unique URL
                per request, so every request runs PHP (PHP execution path
                through the async front).

The async cases take the same environment as the blocking ones; the async
front additionally honours RPHP_ASYNC_WORKERS (Tokio worker threads) and
RPHP_BLOCKING_THREADS (blocking-pool size), which --async-workers and
--blocking-threads pass through only when non-zero. The OLS cases are not
affected by those options.

PHP-mode URLs contain a per-invocation nonce (time_ns + PID) plus the case,
round, and phase, so a persistent server-side cache (OLS LSCache) can never
answer a PHP request from an earlier phase, round, or benchmark run. The
cached/OLS cases keep their fixed URL and normal cache semantics. Run
`--self-test` to assert tag/URL uniqueness without touching any server.

`--warmup` and `--n` are TOTAL requests per phase, split exactly across the
procs*conns connections (the remainder goes deterministically to the first
slots). They are not per-connection or per-process counts.

Usage:
  compare_servers.py --cases ols-cached,ols,r-php-cached,r-php,r-php-async-cached,r-php-async --n 6000 --warmup 3000
"""
import argparse
import http.client
import json
import os
import socket
import subprocess
import sys
import time

RPH = "/var/www/vhosts/universe-reverse/rphp/target/release"
DOCROOT = "/var/www/vhosts/universe-reverse/ols-live/Example/html"
OLS_PORT = 18088
BLOCKING_EXAMPLE = f"{RPH}/examples/serve"
ASYNC_EXAMPLE = f"{RPH}/examples/serve_async"

# Single source of truth for the PHP-mode path. It is passed to the client
# subprocesses (so the client cannot drift from the self-test) and used by
# php_request_path() for the uniqueness assertions.
PHP_PATH_TEMPLATE = "/bench_cache.php?c={tag}-{cid}-{i}"

# The client. One process per entry; each keeps one keep-alive connection
# per entry in `counts` (one per connection slot) and issues exactly that
# many requests. The parent splits the phase total across all slots.
CLIENT = r'''
import http.client, sys, time
port, counts_csv, tag, mode, php_path_fmt = int(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5]
counts = [int(x) for x in counts_csv.split(",")]
conns = len(counts)
def run(cid):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
    c.connect()
    for i in range(counts[cid]):
        if mode == "php":
            # A unique URL per request: a guaranteed cache MISS on both
            # servers, so PHP runs every time. No server configuration is
            # changed for the comparison. The tag carries a per-run nonce,
            # the case, the round, and the phase, so a persistent server
            # cache can never serve a request from an earlier phase/round.
            path = php_path_fmt.format(tag=tag, cid=cid, i=i)
        else:
            path = "/bench_cache.php"                      # fixed: a cache hit
        c.putrequest("GET", path, skip_host=True, skip_accept_encoding=True)
        c.putheader("Host", "x")
        c.endheaders()
        r = c.getresponse()
        b = r.read()
        if r.status != 200 or not b.startswith(b"BENCH-CACHE-BODY-V1"):
            print(f"BAD status={r.status} body={b[:60]!r} mode={mode} tag={tag!r} path={path!r}", file=sys.stderr)
            sys.exit(2)
    c.close()
    return counts[cid]
import concurrent.futures as cf
t0 = time.perf_counter()
with cf.ThreadPoolExecutor(max_workers=conns) as ex:
    done = sum(ex.map(run, range(conns)))
print(f"{done} {time.perf_counter() - t0}")
'''


def cpu_seconds(pid):
    with open(f"/proc/{pid}/stat") as f:
        fields = f.read().rsplit(") ", 1)[1].split()
    hz = os.sysconf("SC_CLK_TCK")
    return int(fields[11]) / hz, int(fields[12]) / hz


def rphp_env(cache, workers, primer, async_workers=0, blocking_threads=0):
    env = {
        "PATH": "/usr/bin:/bin", "HOME": "/root",
        "RPHP_DOCROOT": DOCROOT,
        "RPHP_CACHE_ENABLED": "1" if cache else "0",
        "RPHP_CACHE_TTL": "300",
        "RPHP_WORKER_POOL": "1",
        "RPHP_WORKER_POOL_SIZE": str(workers),
        "RPHP_WORKER_BIN": f"{RPH}/rphp-worker",
        "RPHP_MAX_CONNS": "512",
    }
    if primer:
        env["RPHP_OPCACHE_PRIMER"] = "1"
    # Only the async front reads these; leave them unset (the example's
    # defaults) unless explicitly requested so the blocking cases are
    # unaffected.
    if async_workers > 0:
        env["RPHP_ASYNC_WORKERS"] = str(async_workers)
    if blocking_threads > 0:
        env["RPHP_BLOCKING_THREADS"] = str(blocking_threads)
    return env


def start_rphp(port, env, binary=BLOCKING_EXAMPLE):
    env = dict(env)
    env["RPHP_BIND"] = f"127.0.0.1:{port}"
    # A new session (process group) so the whole tree can be killed: the
    # worker-pool children are NOT reaped when the parent is SIGKILLed, so
    # killing only the parent leaves orphans eating the CPU (and pollutes
    # every later measurement).
    p = subprocess.Popen([binary], env=env, stdin=subprocess.PIPE,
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
        raise RuntimeError(f"{binary} on {port} did not start")
    time.sleep(3.0)  # let the worker pool spawn and the PHP runtimes come up
    return p


def kill_tree(p):
    """Kill the server AND its process group (the worker-pool children)."""
    import signal
    try:
        os.killpg(os.getpgid(p.pid), signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        pass
    try:
        p.kill()
    except ProcessLookupError:
        pass
    try:
        p.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass


def client_tag(run_nonce, case, round_no, phase):
    """A globally unique tag for one (run, case, round, phase).

    The run nonce (time_ns + PID) makes tags unique across invocations, so
    a persistent server-side cache (OLS LSCache) can never satisfy a PHP
    request from an earlier run. Case/round/phase keep every warmup and
    measurement phase disjoint within a run.
    """
    return f"{run_nonce}-{case}-r{round_no}-{phase}"


def php_request_path(tag, cid, i):
    """The PHP-mode request path, built exactly as the client subprocess does."""
    return PHP_PATH_TEMPLATE.format(tag=tag, cid=cid, i=i)


def split_requests(total, procs, conns):
    """Split `total` requests exactly across procs*conns connection slots.

    Each slot gets floor(total/slots); the remainder is spread one-per-slot
    over the first slots. The sum is always exactly `total` (no floor loss)
    and the result is deterministic for a given (total, procs, conns).
    """
    slots = procs * conns
    if slots <= 0:
        raise ValueError(f"procs*conns must be positive, got {procs}x{conns}")
    if total < 0:
        raise ValueError(f"request total must be non-negative, got {total}")
    base, rem = divmod(total, slots)
    return [base + (1 if slot < rem else 0) for slot in range(slots)]


def self_test():
    """Prove tag/URL uniqueness and exact request splitting."""
    phases = ("warm", "measure")
    cases = ("ols", "ols-cached", "r-php", "r-php-cached",
             "r-php-async", "r-php-async-cached")
    nonce = f"{time.time_ns()}-{os.getpid()}"
    tags = [client_tag(nonce, c, r, p)
            for c in cases for r in (1, 2, 3) for p in phases]
    assert len(tags) == len(set(tags)), "tags must be unique per case/round/phase"

    # Each dimension changes the tag on its own.
    assert client_tag(nonce, "r-php", 1, "warm") != client_tag(nonce, "r-php", 1, "measure")
    assert client_tag(nonce, "r-php", 1, "warm") != client_tag(nonce, "r-php", 2, "warm")
    assert client_tag(nonce, "r-php", 1, "warm") != client_tag(nonce, "r-php-async", 1, "warm")
    assert client_tag(nonce, "r-php", 1, "warm") != client_tag(nonce + "x", "r-php", 1, "warm")

    paths = [php_request_path(t, cid, i)
             for t in tags for cid in (0, 1) for i in (0, 1, 2)]
    assert len(paths) == len(set(paths)), "PHP paths must differ across tags/connections/requests"
    assert php_request_path("tag", 0, 0) == "/bench_cache.php?c=tag-0-0"

    # Totals are exact, not multiplied by conns and not floor-divided.
    per = split_requests(6000, 12, 8)
    assert len(per) == 96 and sum(per) == 6000
    assert set(per) == {62, 63}
    assert per == split_requests(6000, 12, 8), "split must be deterministic"
    odd = split_requests(6001, 12, 8)
    assert len(odd) == 96 and sum(odd) == 6001
    assert max(odd) - min(odd) <= 1
    assert odd[0] == 63 and odd[-1] == 62, "remainder goes to the first slots"
    small = split_requests(5, 12, 8)
    assert len(small) == 96 and sum(small) == 5 and set(small) == {0, 1}
    assert sum(split_requests(3000, 12, 8)) == 3000  # default warmup
    for total, p, c in ((6000, 12, 8), (6001, 12, 8), (5, 12, 8), (97, 3, 4)):
        parts = split_requests(total, p, c)
        assert len(parts) == p * c and sum(parts) == total
        assert max(parts) - min(parts) <= 1

    # The subprocess client uses the shared template and reports its own
    # exact completed count; the cache path stays fixed.
    assert "php_path_fmt.format(tag=tag, cid=cid, i=i)" in CLIENT
    assert "counts_csv.split" in CLIENT
    assert "done = sum(ex.map(run, range(conns)))" in CLIENT
    assert 'path = "/bench_cache.php"' in CLIENT
    for field in ("{tag}", "{cid}", "{i}"):
        assert field in PHP_PATH_TEMPLATE
    print(f"self-test OK: {len(tags)} distinct phase tags, "
          f"{len(paths)} distinct PHP URLs, exact request split "
          f"(6000 over 12x8 = {sum(per)})")


def run_client(port, total, procs, conns, tag, mode, context=""):
    per_conn = split_requests(total, procs, conns)
    expected = sum(per_conn)
    ps = []
    for i in range(procs):
        counts = per_conn[i * conns:(i + 1) * conns]
        ps.append(subprocess.Popen(
            [sys.executable, "-c", CLIENT, str(port),
             ",".join(str(n) for n in counts), f"{tag}-{i}", mode,
             PHP_PATH_TEMPLATE],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE))
    t0 = time.perf_counter()
    total_done = 0
    failures = []
    for idx, p in enumerate(ps):
        out, err = p.communicate()
        if p.returncode != 0:
            failures.append((idx, p.returncode, out, err))
            continue
        try:
            total_done += int(out.split()[0])
        except (IndexError, ValueError):
            failures.append((idx, p.returncode, out, b"invalid client stdout"))
    if failures:
        # Show the subprocess's own traceback (exception type/message) plus
        # the failing process index and the phase/case where it happened.
        details = []
        for idx, rc, out, err in failures:
            text = (err.decode("utf-8", "replace").strip()
                    or out.decode("utf-8", "replace").strip()
                    or "<no stderr/stdout>")
            details.append(f"--- client process {idx}/{procs} rc={rc} ---\n{text}")
        raise RuntimeError(
            f"client failure(s) [{context or 'no context'}] "
            f"tag={tag!r} mode={mode} expected={expected}\n" + "\n".join(details))
    if total_done != expected:
        raise RuntimeError(
            f"client completed {total_done} requests, expected {expected} "
            f"[{context or 'no context'}] tag={tag!r} mode={mode}")
    return total_done / (time.perf_counter() - t0), total_done


def classify(case):
    """Map a case name to (server kind, request mode).

    Order matters: `r-php-async*` must be matched before `r-php*`, and OLS
    is matched first, so an async name is never treated as a blocking rphp
    case. Only a `-cached` suffix selects the cache-hit path.
    """
    mode = "cache" if case.endswith("-cached") else "php"
    if case.startswith("ols"):
        return "ols", mode
    if case.startswith("r-php-async"):
        return "async", mode
    if case.startswith("r-php"):
        return "blocking", mode
    raise SystemExit(f"unknown case: {case!r} "
                     f"(expected ols*, r-php*, or r-php-async*)")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--cases",
                    default="ols-cached,ols,r-php-cached,r-php,"
                            "r-php-async-cached,r-php-async")
    ap.add_argument("--warmup", type=int, default=3000,
                    help="TOTAL requests per warmup phase, split exactly "
                         "across all procs*conns connections")
    ap.add_argument("--rounds", type=int, default=3,
                    help="repetitions; the case order is ALTERNATED between "
                         "rounds so machine drift hits every case equally")
    ap.add_argument("--n", type=int, default=6000,
                    help="TOTAL requests per measurement phase, split exactly "
                         "across all procs*conns connections")
    ap.add_argument("--procs", type=int, default=12)
    ap.add_argument("--conns", type=int, default=8)
    ap.add_argument("--workers", type=int, default=16)
    ap.add_argument("--async-workers", type=int, default=0,
                    help="RPHP_ASYNC_WORKERS for the async cases; 0 leaves "
                         "the serve_async default")
    ap.add_argument("--blocking-threads", type=int, default=0,
                    help="RPHP_BLOCKING_THREADS for the async cases; 0 leaves "
                         "the serve_async derived default")
    ap.add_argument("--no-primer", action="store_true")
    ap.add_argument("--port", type=int, default=19400)
    ap.add_argument("--self-test", action="store_true",
                    help="run tag/URL uniqueness and exact-total splitting "
                         "assertions, then exit")
    args = ap.parse_args()

    if args.self_test:
        self_test()
        return
    if args.procs < 1 or args.conns < 1:
        ap.error("--procs and --conns must be >= 1")
    if args.n < 1 or args.warmup < 0:
        ap.error("--n must be >= 1 and --warmup must be >= 0")

    cases = args.cases.split(",")
    classified = {case: classify(case) for case in cases}
    # Unique for this invocation, including across repeated benchmark runs.
    run_nonce = f"{time.time_ns():x}-{os.getpid():x}"

    print(f"identical client for every case: {args.procs} processes x {args.conns} "
          f"keep-alive connections ({args.procs * args.conns} connection slots)")
    print(f"requests: {args.warmup} warmup + {args.n} measured per case/phase, "
          f"split exactly across all slots")
    print(f"rphp workers: {args.workers} ({'exec' if args.no_primer else 'primer/shared-OPcache'})")
    if any(kind == "async" for kind, _ in classified.values()):
        async_workers = args.async_workers or "default"
        blocking_threads = args.blocking_threads or "default"
        print(f"async front: RPHP_ASYNC_WORKERS={async_workers}, "
              f"RPHP_BLOCKING_THREADS={blocking_threads}")
    print(f"rounds: {args.rounds} (case order alternated; the median is reported)\n")
    print(f"{'case':20s} {'req/s (median)':>16s} {'rounds':>28s} {'front CPU/req':>16s}")
    samples = {c: [] for c in cases}
    cpus = {c: [] for c in cases}
    for rnd in range(args.rounds):
        order = cases if rnd % 2 == 0 else list(reversed(cases))
        for case in order:
            proc = None
            pid = None
            port = args.port
            kind, mode = classified[case]
            if kind == "ols":
                port = OLS_PORT
            else:
                env = rphp_env(cache=(mode == "cache"), workers=args.workers,
                               primer=not args.no_primer,
                               async_workers=args.async_workers,
                               blocking_threads=args.blocking_threads)
                binary = ASYNC_EXAMPLE if kind == "async" else BLOCKING_EXAMPLE
                proc = start_rphp(port, env, binary)
                pid = proc.pid
            try:
                round_no = rnd + 1
                warm_tag = client_tag(run_nonce, case, round_no, "warm")
                measure_tag = client_tag(run_nonce, case, round_no, "measure")
                run_client(port, args.warmup, args.procs, args.conns, warm_tag,
                           mode, context=f"case={case} round={round_no}/{args.rounds} "
                                        f"phase=warmup")
                u0 = s0 = 0.0
                if pid:
                    u0, s0 = cpu_seconds(pid)
                rate, done = run_client(port, args.n, args.procs, args.conns,
                                        measure_tag, mode,
                                        context=f"case={case} round={round_no}/{args.rounds} "
                                                f"phase=measurement")
                if pid:
                    u1, s1 = cpu_seconds(pid)
                    cpus[case].append(((u1 - u0) + (s1 - s0)) / done * 1e6)
            finally:
                if proc:
                    kill_tree(proc)
                    time.sleep(1.0)
            samples[case].append(rate)
            print(f"  round {rnd + 1}/{args.rounds}  {case:20s} {rate:10.0f} req/s", flush=True)
    print()
    results = {}
    for case in cases:
        v = sorted(samples[case])
        med = v[len(v) // 2]
        results[case] = med
        spread = " / ".join(f"{x:.0f}" for x in v)
        cpu = f"{sorted(cpus[case])[len(cpus[case]) // 2]:.0f} us" if cpus[case] else "-"
        print(f"{case:20s} {med:16.0f} {spread:>28s} {cpu:>16s}")
    print()
    if "ols" in results and "r-php" in results:
        print(f"PHP path:  rphp / ols = {results['r-php'] / results['ols']:.2f}x")
    if "ols-cached" in results and "r-php-cached" in results:
        print(f"cache path: rphp / ols = {results['r-php-cached'] / results['ols-cached']:.2f}x")
    if "ols" in results and "r-php-async" in results:
        print(f"PHP path (async):  rphp-async / ols = "
              f"{results['r-php-async'] / results['ols']:.2f}x")
    if "ols-cached" in results and "r-php-async-cached" in results:
        print(f"cache path (async): rphp-async / ols = "
              f"{results['r-php-async-cached'] / results['ols-cached']:.2f}x")


if __name__ == "__main__":
    main()
