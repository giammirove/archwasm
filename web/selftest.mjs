// Compare compiled code with the interpreter: node web/selftest.mjs FILE [ROUNDS]
import { readFileSync } from 'node:fs';
import { regionLoader } from './machine.mjs';
const core = readFileSync(process.env.CORE ?? new URL('../target/wasm32-unknown-unknown/release/archwasm.wasm', import.meta.url));
const list = readFileSync(process.argv[2]);
let ex, count = 0;
const host = new Proxy({
  log: (p, n) => { if (count++ < 60) console.log(new TextDecoder().decode(new Uint8Array(ex.memory.buffer, p, n)).slice(0, 420)); },
  ...regionLoader(() => ex),
}, { get: (t, k) => t[k] ?? (() => 0) });
ex = new WebAssembly.Instance(new WebAssembly.Module(core), { host }).exports;
for (const [looped, name] of ['straight-line', 'looped'].entries()) {
  const p = ex.alloc(list.length);
  new Uint8Array(ex.memory.buffer, p, list.length).set(list);
  const bad = ex.selftest(p, list.length, +(process.argv[3] ?? 30), looped);
  console.log(`failing sequences (${name}): ${bad}`);
  if (bad) process.exitCode = 1;
}
