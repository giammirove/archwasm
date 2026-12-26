#!/bin/bash
# Usage: build-wasm.sh [cargo args, e.g. --features profile]
cd "$(dirname "$0")/.." || exit
# Keep the builder's directories out of the messages in the binary.
remap="target.wasm32-unknown-unknown.rustflags=['--remap-path-prefix=$HOME=/home', '--remap-path-prefix=$PWD=/src']"
exec cargo build -q --release -p archwasm --target wasm32-unknown-unknown --config "$remap" "$@"
