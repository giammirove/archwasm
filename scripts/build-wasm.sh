#!/bin/bash
# Usage: build-wasm.sh [cargo args, e.g. --features profile]
cd "$(dirname "$0")/.." && exec cargo build -q --release -p archwasm --target wasm32-unknown-unknown "$@"
