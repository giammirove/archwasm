#!/usr/bin/env node
// Measure a core build once, save the numbers, and compare it with builds measured earlier.
// Usage: node bench/record.mjs [--programs] [--again] NEW.wasm [OLD.wasm...]
//   --programs  also time the ordinary programs of all.sh; --again  add samples to saved ones
// KERNEL=vmlinux measures with another kernel, saved separately.
// Results are in build/bench-results.json, by content of the build and of the benchmark.
import { readFileSync, writeFileSync, existsSync, renameSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
const root = fileURLToPath(new URL('..', import.meta.url)), file = `${root}build/bench-results.json`;
const args = process.argv.slice(2), flag = (f) => args.includes(f) && !!args.splice(args.indexOf(f), 1);
const programs = flag('--programs'), again = flag('--again');
const read = (f) => { try { return readFileSync(f, 'utf8').trim(); } catch { return ''; } };
const cores = read('/sys/devices/cpu_core/cpus') || '0-3';
const hash = (...files) => { const h = createHash('sha256'); for (const f of files) h.update(readFileSync(f)); return h.digest('hex').slice(0, 16); };
const at = (f) => root + f, kernel = process.env.KERNEL ?? at('build/kernel/vmlinux');
const suites = {
  kernel: { runs: 3, key: hash(kernel, at('bench/kernel.c'), at('bench/cycles.mjs')), script: ['bench/cycles.mjs'],
    line: /^(\S+)\s+(\d+) cycles.* (\d+) ns$/gm, take: (m) => [[`${m[1]} ns`, +m[3]], [`${m[1]} cycles`, +m[2]]] },
  programs: { runs: 1, key: hash(kernel, at('build/bench-mount/all.sh'), at('bench/run.mjs')), script: ['bench/run.mjs', 'bash /bench/all.sh'],
    line: /^RES (\S+) ([\d.]+)\r?$/gm, take: (m) => [[`${m[1]} s`, +m[2]]] },
};
const all = existsSync(file) ? JSON.parse(readFileSync(file)) : {};
const median = (v) => { const s = [...v].sort((a, b) => a - b), k = s.length >> 1; return s.length % 2 ? s[k] : (s[k - 1] + s[k]) / 2; };
// Fixed work outside our machine: tells a slow laptop from a slow build.
const loop = 'let b=1e9;for(let r=0;r<7;r++){const s=performance.now();let x=1;for(let i=0;i<2e8;i++)x=Math.imul(x,1103515245)+i|0;b=Math.min(b,performance.now()-s+(x===7))}console.log(b)';
const pinned = (a, env = {}) => spawnSync('taskset', ['-c', cores, process.execPath, ...a], { cwd: root, encoding: 'utf8', timeout: 400e3, env: { ...process.env, ...env } });

// The best time ever seen is what an undisturbed laptop does.
const reference = () => { const t = +pinned(['-e', loop]).stdout; all.reference = Math.min(all.reference ?? t, t); return t; };

function results(wasm, name) {
  const suite = suites[name], id = `${hash(wasm)}/${name}/${suite.key}`, saved = all[id];
  if (saved && !again) return saved;
  const r = saved ?? { name: wasm.split('/').pop(), samples: {} };
  const found = [];
  let retries = 4;
  for (let k = 0; k < suite.runs; k++) {
    const before = reference();
    const p = pinned(suite.script, { CORE: wasm }), hits = [...p.stdout.matchAll(suite.line)];
    if (p.status !== 0 || !hits.length) throw new Error(`${wasm}: ${name} failed\n${p.stdout.slice(-500)}${p.stderr.slice(-1500)}`);
    const worst = Math.max(before, reference());
    if (worst > all.reference * 1.1) {
      console.error(`${name}: laptop busy or hot (reference ${worst.toFixed(0)} ms, normally ${all.reference.toFixed(0)}); run not used`);
      if (!retries--) throw new Error('too much disturbance, nothing saved');
      spawnSync('sleep', ['30']); k--; continue;
    }
    found.push(['reference ms', worst]);
    for (const m of hits) found.push(...suite.take(m));
  }
  for (const [k, v] of found) (r.samples[k] ??= []).push(v);
  r.when = new Date().toISOString();
  all[id] = r;
  writeFileSync(`${file}.new`, JSON.stringify(all, null, 1)); renameSync(`${file}.new`, file);
  return r;
}
const show = (x) => x >= 100 ? Math.round(x).toString() : x.toFixed(x < 10 ? 3 : 1);
for (const name of programs ? ['kernel', 'programs'] : ['kernel']) {
  const r = args.map((w) => results(w, name)), [now, ...old] = r;
  console.log(`\n${name.padEnd(22)}${r.map((x) => x.name.replace('.wasm', '').padStart(24)).join('')}`);
  for (const k of Object.keys(now.samples)) {
    const cell = (x) => { const v = x.samples[k]; return v ? `${show(median(v))} (${show(Math.min(...v))}-${show(Math.max(...v))})` : '-'; };
    const change = old.map((o) => o.samples[k] ? ` ${(100 * (median(now.samples[k]) / median(o.samples[k]) - 1)).toFixed(0).padStart(5)}%` : '');
    console.log(`${k.padEnd(22)}${r.map((x) => cell(x).padStart(24)).join('')}${change.join('')}`);
  }
}
