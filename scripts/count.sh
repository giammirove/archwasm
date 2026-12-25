#!/bin/bash
# Compare core builds by instructions and cycles on the emulator's main thread, which is far
# less sensitive to other load than elapsed time. Includes about 2 s of guest boot.
# Usage: scripts/count.sh "BENCH..." A.wasm B.wasm...
set -e
cd "$(dirname "$0")/.."
node=${NODE:-build/node-dl/current/bin/node}
core=target/wasm32-unknown-unknown/release/archwasm.wasm
benches=$1; shift
dir=$(mktemp -d build/tmp/count.XXXXXX)
cp --remove-destination $core "$dir/saved"
trap 'cp --remove-destination "$dir/saved" $core; rm -rf "$dir"' EXIT
for b in $benches; do
  for v in "$@"; do
    cp --remove-destination "$v" $core
    # Pinned to the performance cores so that one set of counters sees everything.
    taskset -c 0-11 perf record -q -F 500 -e cpu_core/instructions/u,cpu_core/cycles/u -o "$dir/p" \
      "$node" web/bench.mjs --no-native "$b" > /dev/null 2>&1 || true
    read -r i c < <(perf script -i "$dir/p" -F comm,period,event 2>/dev/null |
      awk '/MainThread/ { for (k = 1; k <= NF; k++) if ($k ~ /^[0-9]+$/) p = $k; if (/instructions/) i += p; else c += p } END { printf "%.2f %.2f\n", i / 1e9, c / 1e9 }')
    printf '%-10s %-16s %8s G instructions %8s G cycles\n' "$b" "$(basename "$v" .wasm)" "$i" "$c"
  done
done
