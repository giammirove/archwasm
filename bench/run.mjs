#!/usr/bin/env node
// Run /bench/all.sh (or the given command) in our machine and print its output.
// Usage: node bench/run.mjs [--profile] [COMMAND]
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { createMachine } from '../web/machine.mjs';
import { openDisk } from '../web/disk.mjs';
import { fileBase } from '../web/node-disk.mjs';
const root = fileURLToPath(new URL('..', import.meta.url));
const args = process.argv.slice(2), profile = args[0] === '--profile' && args.shift();
let out = '', shown = 0;
const m = await createMachine({
  core: readFileSync(process.env.CORE ?? `${root}target/wasm32-unknown-unknown/release/archwasm.wasm`),
  kernel: readFileSync(process.env.KERNEL ?? `${root}build/kernel/vmlinux`),
  append: 'quiet init=/bin/bash', ramMb: 1024, disk: openDisk(fileBase(`${root}build/bench.ext4`)),
  onConsole: (b) => { out += Buffer.from(b).toString('latin1'); },
});
m.run().then(() => { console.error(`guest stopped\n${out.slice(-3000)}`); process.exit(1); });
const wait = async (re) => { while (!re.test(out)) await new Promise((r) => setTimeout(r, 20)); };
await wait(/root@\w+ \S+# $/);
m.input(Buffer.from('stty -echo; bind "set enable-bracketed-paste off"; PS1=; mount -t proc proc /proc; mount -t tmpfs tmpfs /tmp; cd /tmp; echo RE""ADY\n'));
await wait(/READY/); out = '';
const before = { ...m.stats() };
m.input(Buffer.from(`${args[0] ?? 'bash /bench/all.sh'}; echo FINI""SHED\n`));
while (!/FINISHED/.test(out)) { await new Promise((r) => setTimeout(r, 200)); const n = out.lastIndexOf('\n') + 1; process.stdout.write(out.slice(shown, n)); shown = n; }
if (profile) { console.log(Object.entries(m.stats()).map(([k, v]) => `${k}=${Math.round(v - (before[k] ?? 0))}`).join(' ')); console.log(m.fallbacks().slice().sort((a, b) => b[1] - a[1]).slice(0, 25).map(([k, v]) => `${k}:${v}`).join(' ')); m.logEntries?.(); }
process.exit(0);
