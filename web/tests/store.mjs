// Random operations against a model, with "crashes" at random points of the log.
import { createStore, privateFiles, PAGE } from '../state.mjs';
const mk = () => { let b = new Uint8Array(0), len = 0; return {
  getSize: () => len, truncate(n) { len = Math.min(len, n); }, flush() {}, close() {},
  read(o, { at }) { const n = Math.max(0, Math.min(o.length, len - at)); o.set(b.subarray(at, at + n)); return n; },
  write(s, { at }) { if (at + s.length > b.length) { const o = b; b = new Uint8Array((at + s.length) * 2); b.set(o); } if (at > len) b.fill(0, len, at); b.set(s, at); len = Math.max(len, at + s.length); return s.length; } }; };
const files = [mk(), mk(), mk()];
let store = createStore(privateFiles(files[0], files.slice(1)));
let cur = new Map(), saved = new Map(), savedBlob = null, commits = 0, crashes = 0;
const rnd = (n) => Math.floor(Math.random() * n), fill = () => new Uint8Array(PAGE).fill(rnd(256));
const check = (m) => { if ([...store.numbers()].length !== m.size) throw new Error('size'); for (const [n, v] of m) { const o = new Uint8Array(PAGE); store.read(store.find(n), o, 0); if (Buffer.compare(o, v)) throw new Error(`page ${n}`); } };
for (let i = 0; i < 60000; i++) {
  const n = rnd(40) + (rnd(2) ? 2 ** 31 : 0), op = rnd(100);
  if (op < 60) { const b = fill(); store.put(n, b); cur.set(n, b.slice()); }
  else if (op < 80 && cur.has(n)) { const at = rnd(4000), b = fill().subarray(0, 50); store.patch(n, b, at); const c = cur.get(n).slice(); c.set(b, at); cur.set(n, c); }
  else if (op < 85) { store.remove(n); cur.delete(n); }
  else if (op < 97) { savedBlob = new Uint8Array(rnd(20000)).fill(i); store.commit(savedBlob); saved = new Map(cur); commits++; }
  else {
    crashes++;
    if (rnd(2)) { // a commit cut off half way must not count
      const before = files.slice(1).map((f) => f.getSize());
      store.commit(new Uint8Array(500));
      const g = files.slice(1).findIndex((f, k) => f.getSize() > before[k]);
      if (g >= 0) files[g + 1].truncate(before[g] + 1 + rnd(files[g + 1].getSize() - before[g] - 1)); else { saved = new Map(cur); savedBlob = new Uint8Array(500); }
    }
    store = createStore(privateFiles(files[0], files.slice(1)));
    check(saved); if (Buffer.compare(store.blob ?? new Uint8Array(0), savedBlob ?? new Uint8Array(0))) throw new Error('blob');
    cur = new Map(saved);
  }
  if (i % 50 === 0) check(cur);
}
console.log(`store ok: ${commits} commits, ${crashes} crashes, data ${files[0].getSize() / PAGE} slots for up to 80 pages`);
