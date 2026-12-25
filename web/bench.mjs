#!/usr/bin/env node
// Run the same shell commands in the wasm guest and natively, and compare wall times.
// Usage: node web/bench.mjs [--profile] [--no-native] [--no-jit] [NAME...]
import { readFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { createMachine } from './machine.mjs';
import { openDisk } from './disk.mjs';
import { fileBase } from './node-disk.mjs';

const root = fileURLToPath(new URL('..', import.meta.url));
const args = process.argv.slice(2);
const flag = (f) => args.includes(f);
const all = JSON.parse(readFileSync(`${root}web/benchmarks.json`));
const names = args.filter((a) => !a.startsWith('--'));
const list = Object.entries(all).filter(([k]) => !names.length || names.includes(k));

let out = '';
let notify = () => {};
const t0 = performance.now();
const m = await createMachine({
  core: readFileSync(`${root}target/wasm32-unknown-unknown/release/archwasm.wasm`),
  kernel: readFileSync(`${root}build/kernel/vmlinux`),
  append: 'quiet init=/bin/bash',
  ramMb: 1024,
  jit: !flag('--no-jit'),
  disk: openDisk(fileBase(`${root}build/arch.ext4`)),
  onConsole: (b) => { out += Buffer.from(b).toString('latin1'); notify(); },
});
m.run().then(() => { console.error('guest stopped\n' + out.slice(-3000)); process.exit(1); });
const waitFor = (re) => new Promise((res) => {
  notify = () => { const r = re.exec(out); if (r) { notify = () => {}; res(r); } };
  notify();
});
const send = (s) => m.input(Buffer.from(s));

await waitFor(/root@\w+ \S+# $/);
console.log(`boot to shell: ${((performance.now() - t0) / 1000).toFixed(2)} s`);
send('stty -echo; bind "set enable-bracketed-paste off"; PS1=; mount -t proc proc /proc; mount -t tmpfs tmpfs /tmp; cd /tmp; export LC_ALL=C; echo RE""ADY\n');
await waitFor(/READY/);
const wrap = (c) => `TIMEFORMAT='@@%R %U %S'; time { ${c}; } 2>&1`;
const sum = {};
for (const [name, cmd] of list) {
  out = '';
  if (flag('--profile')) { const e = console.error; console.error = () => {}; m.logEntries(); console.error = e; }
  const before = { ...m.stats(), f: new Map(m.fallbacks()) };
  send(`${wrap(cmd)}; echo DO""NE\n`);
  await waitFor(/DONE/);
  const g = /@@(\S+) (\S+) (\S+)/.exec(out);
  const result = (s) => s.replace(/@@.*/s, '').replace(/\r/g, '').trim();
  let line = `${name.padEnd(12)} guest ${g[1].padStart(8)} s (user ${g[2]} sys ${g[3]})`;
  if (!flag('--no-native')) {
    const n = spawnSync('bash', ['-c', `export LC_ALL=C; cd $(mktemp -d); ${wrap(cmd)}`], { encoding: 'latin1' });
    const h = /@@(\S+)/.exec(n.stderr + n.stdout);
    sum[name] = g[1] / h[1];
    line += `   native ${h[1].padStart(7)} s   ${(g[1] / h[1]).toFixed(1)}x`;
    const [a, b] = [result(out), result(n.stdout)];
    line += a === b ? '   output identical' : `   OUTPUT DIFFERS: ${JSON.stringify(a.slice(0, 200))} vs ${JSON.stringify(b.slice(0, 200))}`;
  }
  console.log(line);
  if (flag('--profile')) {
    const s = m.stats();
    m.logEntries();
    console.log('   ', Object.entries(s).map(([k, v]) => `${k}=${Math.round(v - before[k])}`).join(' '));
    console.log('    fallbacks:', m.fallbacks().map(([k, v]) => [k, v - (before.f.get(k) ?? 0)])
      .filter((e) => e[1] > 1000).sort((a, b) => b[1] - a[1]).slice(0, 14).map(([k, v]) => `${k}:${(v / 1e6).toFixed(2)}M`).join(' '));
  }
}
const v = Object.values(sum);
if (v.length) console.log(`geometric mean slowdown: ${Math.exp(v.reduce((a, x) => a + Math.log(x), 0) / v.length).toFixed(2)}x`);
process.exit(0);
