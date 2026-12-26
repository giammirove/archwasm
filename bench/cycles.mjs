#!/usr/bin/env node
// Processor cycles and instructions per kernel operation on the main thread, which unlike times do not depend on
// the clock speed. Needs perf. Usage: [KERNEL=vmlinux] CORE=core.wasm node bench/cycles.mjs [NAME...]
// /bench/kernel is linked with musl, as in the comparison with unkernel: starting a static glibc
// program costs 136,000 more instructions, for sorting its exception tables.
import { readFileSync } from 'node:fs';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { createMachine } from '../web/machine.mjs';
import { openDisk } from '../web/disk.mjs';
import { fileBase } from '../web/node-disk.mjs';
const root = fileURLToPath(new URL('..', import.meta.url));
const ops = { getppid: 1e6, read64: 1e6, 'open+close': 1e5, 'page-fault': 102400, 'pipe-pingpong': 25000, 'fork+wait': 2500, 'fork+exec+wait': 1000 };
const more = { getppid: 20, read64: 20, 'open+close': 10, 'page-fault': 10, 'pipe-pingpong': 5, 'fork+wait': 2, 'fork+exec+wait': 1 };
const names = process.argv.length > 2 ? process.argv.slice(2) : Object.keys(ops);
let out = '';
const m = await createMachine({
  core: readFileSync(process.env.CORE ?? `${root}target/wasm32-unknown-unknown/release/archwasm.wasm`),
  kernel: readFileSync(process.env.KERNEL ?? `${root}build/kernel/vmlinux`),
  append: 'quiet init=/bin/bash', ramMb: 1024, disk: openDisk(fileBase(`${root}build/bench.ext4`)),
  onConsole: (b) => { out += Buffer.from(b).toString('latin1'); },
});
m.run().then(() => { console.error(`guest stopped\n${out.slice(-3000)}`); process.exit(1); });
const wait = async (re) => { while (!re.test(out)) await new Promise((r) => setTimeout(r, 10)); };
await wait(/root@\w+ \S+# $/);
const run = async (cmd) => { out = ''; m.input(Buffer.from(`${cmd}; echo FINI""SHED\n`)); await wait(/FINISHED/); };
await run('stty -echo; bind "set enable-bracketed-paste off"; PS1=; mount -t proc proc /proc; cd /');
for (const n of names) {
  for (let k = 0; k < 3; k++) await run(`/bench/kernel ${n}`); // let the browser optimise the code
  const p = spawn('perf', ['stat', '-x,', '-e', 'cpu_core/cycles/u,cpu_core/instructions/u,cpu_core/L1-icache-load-misses/u', '-t', String(process.pid)], { stdio: ['ignore', 'ignore', 'pipe'] });
  let e = ''; p.stderr.on('data', (d) => e += d);
  await new Promise((r) => setTimeout(r, 300));
  await run(`/bench/kernel ${n} ${more[n]}`);
  const ns = /([\d]+)\s*$/m.exec(out.split('FINISHED')[0].trim())?.[1];
  p.kill('SIGINT'); await new Promise((r) => p.on('close', r));
  const [c, i, l] = e.trim().split('\n').map((x) => parseFloat(x) / ops[n] / more[n]);
  console.log(`${n.padEnd(15)} ${String(Math.round(c)).padStart(9)} cycles ${String(Math.round(i)).padStart(9)} instructions ${l.toFixed(1).padStart(8)} icache misses ${ns.padStart(9)} ns`);
}
process.exit(0);
