#!/usr/bin/env bash
# A/B on the STATIC path (no PHP): measures the front end + static cache.
set -u
A="$1"; B="$2"; ROUNDS="${3:-5}"; OUT="${4:-results/ab-static}"
HERE="$(cd "$(dirname "$0")" && pwd)"; cd "$HERE"
rm -rf "$OUT"; mkdir -p "$OUT"

# The static fixture: a 533-byte file in the shared docroot, same size as
# the PHP fixture so the two paths are comparable.
DOCROOT=/var/www/vhosts/universe-reverse/ols-live/Example/html
FIXTURE="$DOCROOT/static_bench.txt"
printf '%0512d' 0 | tr '0' 'x' > "$FIXTURE"
chown nobody:nogroup "$FIXTURE" 2>/dev/null || true

cleanup() { rm -f "$FIXTURE"; }
trap cleanup EXIT

for i in $(seq 1 "$ROUNDS"); do
  echo "=== iteration $i/$ROUNDS ==="
  python3 bench.py --serve-bin "$A" --path /static_bench.txt --seq 2000 --conc-total 8000 --rounds 1 \
      --keep-alive --procs 4 --skip-ceiling --out-dir "$OUT/A_$i" 2>&1 | grep -E "^\| rphp-hit \|"
  python3 bench.py --serve-bin "$B" --path /static_bench.txt --seq 2000 --conc-total 8000 --rounds 1 \
      --keep-alive --procs 4 --skip-ceiling --out-dir "$OUT/B_$i" 2>&1 | grep -E "^\| rphp-hit \|"
done
python3 - "$OUT" << 'PY'
import json, pathlib, statistics, sys
out = pathlib.Path(sys.argv[1]); res = {}
for label in ("A", "B"):
    for d in sorted(out.glob(f"{label}_*")):
        j = json.loads((d / "result.json").read_text())
        for phase in ("sequential", "concurrent"):
            res.setdefault((label, phase), []).append(j["results"][phase]["rphp-hit"]["median_ok_req_per_s"])
print("\n=== STATIC path, rphp req/s (medians) ===")
for phase in ("sequential", "concurrent"):
    a, b = res[("A", phase)], res[("B", phase)]
    ma, mb = statistics.median(a), statistics.median(b)
    print(f"{phase:11s} A: {ma:9.2f}  B: {mb:9.2f}   B/A = {mb/ma:.4f}x   (A {min(a):.0f}-{max(a):.0f}, B {min(b):.0f}-{max(b):.0f})")
PY
