#!/bin/bash
# Benchmark core builds alternately and compare best times with the first one.
# Usage: scripts/ab.sh ROUNDS A.wasm B.wasm...   (NODE overrides the node binary)
set -e
cd "$(dirname "$0")/.."
node=${NODE:-build/node-dl/current/bin/node}
core=target/wasm32-unknown-unknown/release/archwasm.wasm
rounds=$1; shift
dir=$(mktemp -d build/tmp/ab.XXXXXX)
cp --remove-destination $core "$dir/saved"
trap 'cp --remove-destination "$dir/saved" $core; rm -rf "$dir"' EXIT
for ((k = 0; k < rounds; k++)); do
  n=0
  for v in "$@"; do
    cp --remove-destination "$v" $core
    timeout 60 "$node" web/bench.mjs --no-native > "$dir/$n.$k" || echo "RUN FAILED: $v round $k"
    n=$((n + 1))
  done
done
python3 -I - "$dir" "$rounds" "$@" <<'P'
import re, sys, math, statistics
d, rounds, names = sys.argv[1], int(sys.argv[2]), sys.argv[3:]
t = {}
for n in range(len(names)):
    for k in range(rounds):
        for l in open(f'{d}/{n}.{k}'):
            m = re.match(r'(\S+)\s+guest\s+([\d.]+)', l)
            if m: t.setdefault(m[1], {}).setdefault(n, []).append(float(m[2]))
print(' ' * 10, *(f'{x.split("/")[-1][:-5]:>18}' for x in names))
for b, x in t.items():
    base = min(x[0])
    print(f'{b:10}', *(f'{min(x[n]):8.3f} {100*(min(x[n])/base-1):+7.1f}%' if n in x else f'{"-":>18}' for n in range(len(names))))
for n in range(1, len(names)):
    r = [math.log(min(x[n]) / min(x[0])) for x in t.values() if n in x and 0 in x]
    print(f'{names[n]}: {100*(math.exp(statistics.mean(r))-1):+.1f}% time (geometric mean, best of {rounds})')
P
