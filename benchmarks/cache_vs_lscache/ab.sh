#!/usr/bin/env bash
# Alternating A/B: run the same harness against two rphp binaries, in turn,
# so machine drift affects both equally.
set -u
A="$1"; B="$2"; ROUNDS="${3:-5}"; OUT="${4:-results/ab}"
HERE="$(cd "$(dirname "$0")" && pwd)"
cd "$HERE"

echo "A = $A"
echo "B = $B"
rm -rf "$OUT"; mkdir -p "$OUT"

for i in $(seq 1 "$ROUNDS"); do
  echo "=== iteration $i/$ROUNDS ==="
  python3 bench.py --serve-bin "$A" --seq 2000 --conc-total 8000 --rounds 1 \
      --keep-alive --procs 4 --skip-ceiling --out-dir "$OUT/A_$i" \
      2>&1 | grep -E "^\| (ols-lscache|rphp-hit|rphp-miss) \|"
  python3 bench.py --serve-bin "$B" --seq 2000 --conc-total 8000 --rounds 1 \
      --keep-alive --procs 4 --skip-ceiling --out-dir "$OUT/B_$i" \
      2>&1 | grep -E "^\| (ols-lscache|rphp-hit|rphp-miss) \|"
done

python3 - "$OUT" << 'PY'
import json, pathlib, statistics, sys
out = pathlib.Path(sys.argv[1])
res = {}
for label in ("A", "B"):
    for d in sorted(out.glob(f"{label}_*")):
        j = json.loads((d / "result.json").read_text())
        for phase in ("sequential", "concurrent"):
            s = j["results"][phase]["rphp-hit"]
            res.setdefault((label, phase), []).append(s["median_ok_req_per_s"])
print("\n=== rphp-hit req/s, medians over iterations ===")
for phase in ("sequential", "concurrent"):
    a = res[("A", phase)]; b = res[("B", phase)]
    ma, mb = statistics.median(a), statistics.median(b)
    print(f"{phase:11s} A: {ma:9.2f}  B: {mb:9.2f}   B/A = {mb/ma:.4f}x   (A range {min(a):.0f}-{max(a):.0f}, B range {min(b):.0f}-{max(b):.0f})")
PY
