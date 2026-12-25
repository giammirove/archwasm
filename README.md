# Arch Linux on WebAssembly

A web page that boots an unmodified Linux 7.4 kernel and stock Arch Linux with systemd. A PC
emulator written in Rust translates x86-64 code to WebAssembly while it runs. pacman works
without a server, and changes are kept in the browser. See [PLAN.md](PLAN.md) for the design,
speed and limits.

## Build

Needs an x86-64 Linux machine with Rust (target `wasm32-unknown-unknown`), a recent Node
(tested with v27.0.0-alpha.0.5.0; Node 22 runs out of memory booting the machine), a C toolchain, `llvm-strip`, `bsdtar`, `bwrap` and `mke2fs` 1.47.1 or later. Put these in place, after
checking their signatures:

| File | From |
|---|---|
| `build/kernel-dl/linux-7.4/` (unpacked) | kernel.org, `linux-7.4.tar.xz` |
| `build/arch-dl/archlinux-bootstrap-x86_64.tar.zst` | an Arch mirror, `iso/2026.12.01/` |
| `build/xterm/package/` (unpacked) | npm, `@xterm/xterm` 6.0.0 |

```sh
scripts/build-kernel.sh
scripts/build-rootfs.sh
scripts/build-wasm.sh
node scripts/build-site.mjs     # writes dist/ and dist-local/
node web/serve.mjs              # http://localhost:8080/
```

`dist-local/` needs no server: open its `index.html` in Chromium or Chrome.

`node web/browser-test.mjs` tests `dist/` in Chromium, and `dist-local/` with `--local`. `node web/node.mjs` runs the machine in a
terminal.

## Publish on GitHub Pages

Once, in the repository settings: Pages, Source, "GitHub Actions". Then `scripts/publish.sh`
uploads `dist/` as a release and the workflow deploys it. Publish old disk chunks along with new
ones (the default), or machines saved in browsers stop working.
