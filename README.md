# Arch Linux on WebAssembly

> **The goal of this project is to check what Claude can do mostly unsupervised while I eat the
> Christmas lunch with my family** (25 December 2026).

A web page that boots an unmodified Linux 7.4 kernel and stock Arch Linux with systemd. A PC
emulator written in Rust translates x86-64 code to WebAssembly while it runs. pacman works
without a server of its own, and the running machine is saved in the browser: close the page, and
the next visit goes on where you stopped. It is tested in Chromium. It also runs on a phone,
slowly.

Known limits: one CPU, a text terminal only, no HTTPS from inside the machine (use `http://`, which
the page upgrades), and no connections to sites that do not allow web pages. Root has no password.

## Compared with unkernel

[unkernel](https://github.com/pithings/unkernel) also runs Linux in a web page, but compiles the
kernel itself to WebAssembly and emulates only the programs. It is well ahead on speed and
features. This project runs the official x86-64 Arch packages on an unmodified kernel.

| | unkernel | This project |
|---|---|---|
| Kernel | Linux 7.x ported to WebAssembly | unmodified Linux 7.4, emulated |
| Programs | ARM (aarch64); x86-64 through a second emulator | x86-64 |
| Distributions | Alpine, Debian; boots Ubuntu with systemd | Arch Linux with systemd |
| Starting processes | about native speed | about 20 times slower than native |
| Computation | "well behind native" | about 14 times slower than native on average |
| Internet | any TCP connection, through a proxy server | HTTP to sites that allow web pages (CORS), no proxy |
| CPUs | several | one |
| Display | desktop apps, graphics, sound | one text terminal |
| Browsers | Chrome, Edge, Firefox, Safari | Chromium |

The unkernel column is from its README on 25 December 2026, not from tests of our own. Ours was
measured on one laptop, whose speed varied between runs.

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
