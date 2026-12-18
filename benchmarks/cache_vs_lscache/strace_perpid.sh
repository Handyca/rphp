#!/usr/bin/env bash
# Per-process syscall counts for the FRONT on the PHP path.
#
# `strace -f` reports the TID of each thread, not the TGID, so the front's
# worker threads appear as separate "processes" in the log. This snapshots
# the front's thread list while it is alive, then attributes every logged
# syscall to the front or to a worker.
set -u
PORT="${1:-19800}"
N="${2:-200}"
OUT="/tmp/opencode/st_lines.txt"
RPH=/var/www/vhosts/universe-reverse/rphp/target/release

env RPHP_BIND=127.0.0.1:$PORT \
    RPHP_WORKER_POOL=1 RPHP_WORKER_POOL_SIZE=4 \
    RPHP_WORKER_BIN=$RPH/rphp-worker \
    RPHP_DOCROOT=/var/www/vhosts/universe-reverse/ols-live/Example/html \
    RPHP_CACHE_ENABLED=1 RPHP_CACHE_TTL=300 RPHP_MAX_CONNS=64 \
    strace -f -o "$OUT" "$RPH/examples/serve" > /tmp/opencode/st_lines.log 2>&1 &
STRAYCE_PID=$!
sleep 5
SRV=$(pgrep -P "$STRAYCE_PID" | head -1)
echo "front pid=$SRV"

python3 - "$PORT" "$N" << 'PY'
import http.client, sys, threading
P=int(sys.argv[1]); N=int(sys.argv[2])
def w(i):
    c=http.client.HTTPConnection("127.0.0.1",P,timeout=60); c.connect()
    for j in range(N//4):
        c.putrequest("GET",f"/bench_cache.php?p={i}-{j}",skip_host=True,skip_accept_encoding=True)
        c.putheader("Host","x"); c.endheaders()
        r=c.getresponse(); r.read()
    c.close()
ts=[threading.Thread(target=w,args=(i,)) for i in range(4)]
for t in ts: t.start()
for t in ts: t.join()
print(f"{N} cache-MISS requests done")
PY

# Snapshot the front's THREAD ids while it is alive: strace logs the TID.
FRONT_TIDS="/tmp/opencode/front_tids.txt"
ls "/proc/$SRV/task" > "$FRONT_TIDS" 2>/dev/null
echo "front threads: $(wc -l < "$FRONT_TIDS")"

kill -TERM "$SRV" 2>/dev/null
for _ in $(seq 1 60); do
  kill -0 "$STRAYCE_PID" 2>/dev/null || break
  sleep 0.5
done
kill -9 "$STRAYCE_PID" 2>/dev/null

python3 - "$OUT" "$FRONT_TIDS" "$N" << 'PY'
import collections, re, sys
path, tids_path, n = sys.argv[1], sys.argv[2], int(sys.argv[3])
front_tids = {int(x) for x in open(tids_path) if x.strip()}
counts = collections.Counter()
worker_counts = collections.Counter()
for line in open(path, errors="replace"):
    m = re.match(r"^(\d+)\s+(\w+)\(", line)
    if not m:
        continue
    tid, call = int(m.group(1)), m.group(2)
    (counts if tid in front_tids else worker_counts)[call] += 1
total = sum(counts.values())
print(f"\nFRONT syscalls: {total} total over {n} requests -> {total/n:.2f} per request")
print(f"  (workers: {sum(worker_counts.values())} syscalls)\n")
for call, c in counts.most_common(16):
    print(f"  {c:7d}  {c/n:7.2f}/req  {call}")
PY
