#!/bin/bash
# Compare the interpreter with the host CPU on instructions harvested from host binaries.
cd "$(dirname "$0")/.." && cargo build -q --release --example difftest &&
exec ./target/release/examples/difftest "${1:-60}" /usr/lib/libc.so.6 /usr/lib/libm.so.6 \
    /usr/lib/libcrypto.so.3 /usr/bin/bash /usr/lib/libstdc++.so.6 $(ls /usr/lib/libavcodec.so /usr/lib/libx264.so 2>/dev/null)
