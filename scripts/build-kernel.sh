#!/bin/bash
# Usage: build-kernel.sh [config|build]   Builds linux 7.4 into build/kernel.
set -euo pipefail
P=$(cd "$(dirname "$0")/.." && pwd)
S=$P/build/kernel-dl/linux-7.4 B=${KBUILD:-$P/build/kernel} F=${FRAGMENT:-$P/kernel/wasm.config}
export LC_ALL=C KBUILD_BUILD_USER=arch KBUILD_BUILD_HOST=wasm
mk() { make -C "$S" O="$B" ARCH=x86_64 "$@"; }
config() {
    mkdir -p "$B"
    mk tinyconfig >/dev/null
    (cd "$B" && "$S/scripts/kconfig/merge_config.sh" -m -O "$B" .config "$F" >/dev/null)
    mk olddefconfig | tail -1
    echo "--- fragment lines not honoured:"
    while read -r l; do
        case $l in
            CONFIG_*=n) grep -q "^${l%=n}=" "$B/.config" && echo "still on: ${l%=n}" ;;
            CONFIG_*) grep -qxF "$l" "$B/.config" || echo "$l" ;;
            '# CONFIG_'*) c=${l#\# }; c=${c% is not set}; grep -q "^$c=" "$B/.config" && echo "still on: $c" ;;
        esac || true
    done < "$F"
}
case ${1:-all} in
    config) config ;;
    build) mk -j"$(nproc)" vmlinux ;;
    all) config; mk -j"$(nproc)" vmlinux ;;
esac
