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
kernel itself to WebAssembly and emulates only the programs. It is well ahead on features and on
everything that keeps the kernel busy; this project was faster at most computation in our tests. It
runs the official x86-64 Arch packages on an unmodified kernel.

| | unkernel | This project |
|---|---|---|
| Kernel | Linux 7.x ported to WebAssembly | unmodified Linux 7.4, emulated |
| Programs | ARM (aarch64); x86-64 through a second emulator | x86-64 |
| Distributions | Alpine, Debian; boots Ubuntu with systemd | Arch Linux with systemd |
| Internet | any TCP connection, through a proxy server | HTTP to sites that allow web pages (CORS), no proxy |
| CPUs | several | one |
| Display | desktop apps, graphics, sound | one text terminal |
| Browsers | Chrome, Edge, Firefox, Safari | Chromium |

The unkernel column is from its README on 25 December 2026.

### Speed

Measured on one laptop on 26 December 2026, ours and unkernel in Node. Lower is better.

| | native Linux | unkernel | This project |
|---|---|---|---|
| System call (`getppid`) | 51 ns | 39 ns | 49 ns |
| Read of 64 bytes | 71 ns | 68 ns | 72 ns |
| Pipe round trip | 3.3 µs | 3.2 µs | 5.2 µs |
| Open and close a file | 0.53 µs | 0.76 µs | 1.6 µs |
| Fork and wait | 32 µs | 17 µs | 39 µs |
| Fork, run a program and wait | 76 µs | 59 µs | 133 µs |
| `sha256sum` of 200 MB | 0.11 s | 0.86 s | 0.91 s |
| `awk` floating point loop | 0.10 s | 3.1 s | 0.73 s |
| `bash` loop | 0.24 s | 7.3 s | 2.0 s |
| `gzip` and `gzip -d` | 0.16 s | 2.5 s | 0.81 s |
| `xz` | 0.06 s | 0.39 s | 0.32 s |
| `seq`, `sort` and `md5sum` | 0.01 s | 0.32 s | 0.17 s |

Over 12 programs, this project takes 3 to 11 times as long as native Linux, 6 times on average. The comparison is
not exact. unkernel was built from commit 0e61fec (also Linux 7.4) and runs ARM programs from Alpine, so not the same
binaries; its programs were timed in one started machine, ours in four or more. The numbers are after a few seconds of
warm-up.

## Build

```sh
make            # download, compile and build the site into dist/ and dist-local/
make serve      # http://localhost:8080/
make run        # or: run the machine in this terminal
make test       # unit tests, and both versions of the site in Chromium
```

`dist-local/` needs no server: open its `index.html` in Chromium or Chrome. `make help` lists the other targets.

This needs an x86-64 Linux machine with about 12 GB of free disk space, and:

- Rust with the target `wasm32-unknown-unknown`
- a recent Node, tested with v27.0.0-alpha.0.5.0 (Node 22 runs out of memory booting the machine); `make NODE=/path/to/node`
  picks another one
- what a Linux kernel build needs (a C toolchain, `flex`, `bison`, `bc`), `llvm-strip`, `bsdtar`, `bwrap`, `debugfs` and
  `mke2fs` 1.47.1 or later, and `curl`

Linux 7.4, the Arch bootstrap image of 1 December 2026 and xterm.js 6.0.0 are downloaded from their official sites and
checked against checksums in the `Makefile`.

## Publish on GitHub Pages

Once, in the repository settings: Pages, Source, "GitHub Actions". From then on, a push to `main` that changes the site
has GitHub build everything, test it in Chromium and deploy it; Actions, "Build and deploy site", "Run workflow" does so
by hand. Disk chunks of earlier images are carried over from the live site, because machines saved in browsers need them.

`make publish` instead uploads the `dist/` built on your machine as a release, for the other workflow to deploy.

## Licence

Copyright (c) 2026 Gianmaria Rovelli. The code in this repository is free software under the
[GNU General Public License, version 2](LICENSE) (GPL-2.0-only), like Linux. `kernel/unkernel-like.config` is adapted from
[unkernel](https://github.com/pithings/unkernel) (GPL-2.0-or-later). The built site also contains Linux, Arch Linux packages
and xterm.js under their own licences, see [scripts/NOTICE.txt](scripts/NOTICE.txt).
