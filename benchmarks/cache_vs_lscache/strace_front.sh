#!/usr/bin/env bash
# Profile the FRONT's syscalls on the PHP path.
#
# strace -f -c follows the worker processes too, so the summary mixes the
# front and the workers. The front is identified by its PID: the workers are
# its children.
set -u
PORT="${1:-19650}"
N="${2:-400}"
OUT="/tmp/opencode/strace_front.txt"
RPH=/var/www/vhosts/universe-reverse/rphp/target/release

env RPHP_BIND=127.0.0.1:$PORT \
    RPHP_WORKER_POOL=1 RPHP_WORKER_POOL_SIZE=8 \
    RPHP_WORKER_BIN=$RPH/rphp-worker \
    RPHP_DOCROOT=/var/www/vhosts/universe-reverse/ols-live/Example/html \
    RPHP_CACHE_ENABLED=1 RPHP_CACHE_TTL=300 RPHP_MAX_CONNS=512 \
    strace -f -c -o "$OUT" "$RPH/examples/serve" > /tmp/opencode/strace_front.log 2>&1 &
STRAYCE_PID=$!
sleep 5

# The server is the child of strace; find it.
SRV=$(pgrep -P "$STRAYCE_PID" | head -1)
echo "strace pid=$STRAYCE_PID server pid=$SRV"

python3 - "$PORT" "$N" << 'PY'
import http.client, sys, threading
P=int(sys.argv[1]); N=int(sys.argv[2])
def w(i):
    c=http.client.HTTPConnection("127.0.0.1",P,timeout=60); c.connect()
    for j in range(N//8):
        c.putrequest("GET",f"/bench_cache.php?p={i}-{j}",skip_host=True,skip_accept_encoding=True)
        c.putheader("Host","x"); c.endheaders()
        r=c.getresponse(); r.read()
    c.close()
ts=[threading.Thread(target=w,args=(i,)) for i in range(8)]
for t in ts: t.start()
for t in ts: t.join()
print(f"{N} cache-MISS requests done")
PY

# SIGTERM the server so it exits cleanly and strace writes the summary.
kill -TERM "$SRV" 2>/dev/null
for _ in $(seq 1 40); do
  [ -s "$OUT" ] && break
  sleep 0.25
done
kill -9 "$STRAYCE_PID" 2>/dev/null
echo "=== summary written to $OUT ==="
head -18 "$OUT"
