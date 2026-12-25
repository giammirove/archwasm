#!/bin/bash
# Compare core builds on the fast processor cores, best of ROUNDS alternating runs.
# Usage: bench/compare.sh ROUNDS A.wasm B.wasm...   (CMD overrides what the guest runs)
cd "$(dirname "$0")/.."
node=${NODE:-build/node-dl/current/bin/node} rounds=$1 cores=$(cat /sys/devices/cpu_core/cpus 2>/dev/null || echo 0-3); shift
dir=$(mktemp -d build/tmp/cmp.XXXXXX); trap 'rm -rf "$dir"' EXIT
all=("$@")
for ((k = 0; k < rounds; k++)); do
  for ((j = 0; j < $#; j++)); do
    n=$((k % 2 ? $# - 1 - j : j)) # every other round backwards: the laptop slows down as it warms up
    CORE=${all[n]} timeout 250 taskset -c "$cores" "$node" bench/run.mjs "${CMD:-bash /bench/all.sh}" > "$dir/$n.$k"
  done
done
python3 -I - "$dir" "$rounds" "$@" <<'P'
import sys, re
d, r, names = sys.argv[1], int(sys.argv[2]), sys.argv[3:]
t = {}
for n in range(len(names)):
    for k in range(r):
        for m in re.finditer(r'^(?:RES )?([\w+-]+) ([\d.]+)\r?$', open(f'{d}/{n}.{k}').read(), re.M):
            t.setdefault(m[1], {}).setdefault(n, []).append(float(m[2]))
print(' ' * 15, *(f'{x.split("/")[-1][:-5]:>19}' for x in names))
for b, x in t.items():
    v = [min(x.get(n, [float("nan")])) for n in range(len(names))]
    print(f'{b:15}', *(f'{a:11.6g} {100 * (a / v[0] - 1):+6.1f}%' for a in v))
P
