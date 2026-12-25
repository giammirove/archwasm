// The IndexedDB backend with a tiny cache, against a minimal in-memory IndexedDB.
import { readFileSync, writeFileSync } from 'node:fs';
writeFileSync(new URL('../../build/tmp/state-small.mjs', import.meta.url), readFileSync(new URL('../state.mjs', import.meta.url), 'utf8').replace('KEEP = 32768', 'KEEP = 100'));
const { createStore, databaseFiles, PAGE } = await import('../../build/tmp/state-small.mjs');
const cmp = (a, b) => { const A = [].concat(a), B = [].concat(b); if (typeof a !== typeof b) return typeof a === 'string' ? -1 : 1; for (let i = 0; i < A.length; i++) if (A[i] !== B[i]) return A[i] < B[i] ? -1 : 1; return 0; };
globalThis.IDBKeyRange = { bound: (lo, hi) => ({ lo, hi }) };
const mem = new Map();
const db = { close() {}, transaction() {
  const t = { }; let open = 0;
  const req = (f) => { const q = {}; open++; setTimeout(() => { q.result = f(); q.onsuccess?.({ target: q }); if (!--open) setTimeout(() => open || t.oncomplete?.()); }, Math.random() * 2); return q; };
  const inside = (r) => [...mem].map(([k, v]) => [JSON.parse(k), v]).filter(([k]) => Array.isArray(k) && cmp(k, r.lo) >= 0 && cmp(k, r.hi) <= 0).sort((a, b) => cmp(a[0], b[0]));
  t.objectStore = () => ({ transaction: t, get: (k) => req(() => mem.get(JSON.stringify(k))), put: (v, k) => { v = structuredClone(v); return req(() => mem.set(JSON.stringify(k), v)); },
    getAll: (r) => req(() => inside(r).map((e) => structuredClone(e[1]))), getAllKeys: (r) => req(() => inside(r).map((e) => e[0])), delete: (r) => req(() => { for (const [k] of inside(r)) mem.delete(JSON.stringify(k)); }) });
  return t; } };
const open = async () => createStore(await databaseFiles(db, (e) => { throw e; }));
const rnd = (n) => Math.floor(Math.random() * n), fill = () => new Uint8Array(PAGE).fill(rnd(256));
let store = await open(), cur = new Map(), saved = new Map(), pending = null, crashes = 0;
const wait = async (s) => { for (let k = 0; !store.ready(s, 1); k++) { if (k > 1000) throw new Error('never ready'); await new Promise((r) => setTimeout(r, 1)); } };
for (let i = 0; i < 30000; i++) {
  const n = rnd(600), op = rnd(1000);
  if (op < 450) { const b = fill(); store.put(n, b); cur.set(n, b); }
  else if (op < 960 && cur.has(n)) {
    await wait(store.find(n)); // nothing may happen between this and the use below
    if (op < 700) { const at = rnd(4000), b = fill().subarray(0, 50), c = cur.get(n).slice(); store.patch(n, b, at); c.set(b, at); cur.set(n, c); }
    else { const o = new Uint8Array(PAGE); store.read(store.find(n), o, 0); if (Buffer.compare(o, cur.get(n))) throw new Error(`page ${n} at ${i}`); }
  } else if (op < 965) { store.remove(n); cur.delete(n); }
  else if (op < 985) { await pending; const s = new Map(cur); pending = store.commit(new Uint8Array(100).fill(i)).then(() => { saved = s; }); }
  else if (op < 990) { store.settle(); await pending; await new Promise((r) => setTimeout(r, 20)); store = await open(); cur = new Map(saved); crashes++; if ([...store.numbers()].length !== saved.size) throw new Error('size'); }
}
console.log(`database store ok, ${crashes} reopenings`); process.exit(0);
