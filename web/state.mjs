// Keeps the running machine in the browser: changed disk blocks, RAM and the rest of its state.
//
// Everything is in 4 KiB pages by number: disk blocks count from 0, RAM pages from RAM. A page
// never overwrites the version that the last commit refers to, so whenever the tab goes away,
// disk, memory and processor are as of the same commit.

export const PAGE = 4096;
export const RAM = 2 ** 31;
const NONE = 0xffffffff;

/**
 * @param {object} files  where to put the pages; see `memoryFiles` for the interface
 */
export function createStore(files) {
  const { data, log } = files;
  const slots = new Map(); // page number -> slot
  let pinned = new Uint8Array(1024); // slots the last commit refers to
  let count = 0;
  let free = [], retired = [];
  const fresh = new Map(); // changes since the last commit
  let blob = null;
  for (const r of log.records) {
    for (let k = 0; k < r.entries.length; k += 2) {
      if (r.entries[k + 1] === NONE) slots.delete(r.entries[k]);
      else slots.set(r.entries[k], r.entries[k + 1]);
    }
    blob = r.blob;
  }
  const pin = (slot) => {
    if (slot >= pinned.length) {
      const old = pinned;
      pinned = new Uint8Array(Math.max(slot + 1, old.length * 2));
      pinned.set(old);
    }
    pinned[slot] = 1;
  };
  for (const s of slots.values()) { pin(s); count = Math.max(count, s + 1); }
  for (let s = count - 1; s >= 0; s--) if (!pinned[s]) free.push(s);

  const store = {
    /** What the last commit described, or null. */
    get blob() { return blob; },
    get size() { return slots.size; },
    numbers: () => slots.keys(),
    find: (nr) => slots.get(nr),
    ready: (slot, n) => data.ready(slot, n),
    set onReady(f) { data.onReady = f; },
    read: (slot, out, at) => data.read(slot, out, at),
    put(nr, b) {
      let s = slots.get(nr);
      if (s === undefined || pinned[s]) {
        if (s !== undefined) retired.push(s);
        s = free.pop() ?? count++;
        slots.set(nr, s);
        fresh.set(nr, s);
      }
      data.write(s, b, 0);
    },
    /** Change part of a page that exists. */
    patch(nr, b, at) {
      const s = slots.get(nr);
      if (!pinned[s]) return data.write(s, b, at);
      const whole = new Uint8Array(PAGE);
      data.read(s, whole, 0);
      whole.set(b, at);
      store.put(nr, whole);
    },
    remove(nr) {
      const s = slots.get(nr);
      if (s === undefined) return;
      (pinned[s] ? retired : free).push(s);
      slots.delete(nr);
      fresh.set(nr, NONE);
    },
    /**
     * Make the current pages, with `description`, what a later visit finds. Pages may change
     * again as soon as this returns. Returns a promise if the browser takes time to store it.
     */
    commit(description) {
      const all = log.size === 0 || log.size > (16 << 20);
      const entries = new Uint32Array([...(all ? slots : fresh)].flat());
      for (const s of fresh.values()) if (s !== NONE) pin(s);
      fresh.clear();
      const old = retired;
      retired = [];
      const finish = () => {
        blob = description;
        for (const s of old) { pinned[s] = 0; free.push(s); }
      };
      const record = () => (all ? log.reset(entries, description) : log.append(entries, description));
      const wait = data.flush();
      if (wait) return wait.then(record).then(finish);
      const more = record();
      return more ? more.then(finish) : finish();
    },
    /** Hand written pages to the browser without committing to them. */
    settle: () => data.settle?.(),
    close: () => files.close?.(),
  };
  return store;
}

/** Pages that last as long as the program. */
export function memoryFiles() {
  const pages = [];
  return {
    data: {
      ready: () => true,
      write(slot, b, at) { (pages[slot] ??= new Uint8Array(PAGE)).set(b, at); },
      read(slot, out, at) {
        for (let k = 0; k < out.length; slot++, at = 0) {
          const part = pages[slot].subarray(at, at + out.length - k);
          out.set(part, k);
          k += part.length;
        }
      },
      flush() {},
    },
    log: { records: [], size: 0, append() {}, reset() {} },
  };
}

/** Pages in the browser's private files; all arguments are FileSystemSyncAccessHandles. */
export function privateFiles(data, logs) {
  const MAGIC = 0x6d724157, HEAD = 20;
  const all = (n, want) => { if (n !== want) throw new Error('the browser could not access the saved machine'); };
  const checksum = (words) => {
    let h = 0x811c9dc5;
    for (const w of words) h = Math.imul(h ^ w, 0x01000193) ^ h >>> 15;
    return h >>> 0;
  };
  // Records follow each other in one of two files, each of which starts with a complete one.
  const parse = (file) => {
    const b = new Uint8Array(file.getSize());
    file.read(b, { at: 0 });
    const records = [];
    let at = 0;
    while (at + HEAD <= b.length) {
      const [magic, seq, n, len, sum] = new Uint32Array(b.slice(at, at + HEAD).buffer);
      const body = n * 4 + Math.ceil(len / 4) * 4;
      if (magic !== MAGIC || at + HEAD + body > b.length || (records.length && seq !== records.at(-1).seq + 1)) break;
      const words = new Uint32Array(b.slice(at + HEAD, at + HEAD + body).buffer);
      if (checksum(words) !== sum) break; // cut off while being written
      records.push({ seq, entries: words.subarray(0, n), blob: new Uint8Array(words.buffer, n * 4, len) });
      at += HEAD + body;
    }
    return { file, records, end: at, first: records[0]?.seq ?? 0 };
  };
  let [now, other] = logs.map(parse).sort((a, b) => b.first - a.first);
  let seq = now.records.at(-1)?.seq ?? 0;
  const write = (entries, blob) => {
    const body = new Uint8Array(entries.byteLength + Math.ceil(blob.length / 4) * 4);
    body.set(new Uint8Array(entries.buffer, entries.byteOffset, entries.byteLength));
    body.set(blob, entries.byteLength);
    const head = Uint32Array.of(MAGIC, ++seq, entries.length, blob.length, checksum(new Uint32Array(body.buffer)));
    all(now.file.write(new Uint8Array(head.buffer), { at: now.end }), HEAD);
    all(now.file.write(body, { at: now.end + HEAD }), body.length);
    now.file.flush();
    now.end += HEAD + body.length;
  };
  return {
    data: {
      ready: () => true,
      write(slot, b, at) { all(data.write(b, { at: slot * PAGE + at }), b.length); },
      read(slot, out, at) { all(data.read(out, { at: slot * PAGE + at }), out.length); },
      flush() { data.flush(); },
    },
    log: {
      records: now.records,
      get size() { return now.end; },
      append(entries, blob) {
        now.file.truncate(now.end);
        write(entries, blob);
      },
      reset(entries, blob) {
        [now, other] = [other, now];
        now.file.truncate(0);
        now.end = 0;
        write(entries, blob);
      },
    },
    close() { for (const f of [data, ...logs]) f.close(); },
  };
}

/**
 * Pages in IndexedDB, for pages that may not use files. Reads come from a cache that `ready`
 * fills. The last page to open the database owns it; earlier ones can no longer save.
 */
export async function databaseFiles(db, onError) {
  const KEEP = 32768;
  const done = (q) => new Promise((res, rej) => { q.onsuccess = () => res(q.result); q.onerror = () => rej(q.error); });
  const table = (mode, options) => db.transaction('pages', mode, options).objectStore('pages');
  const owner = crypto.getRandomValues(new Uint32Array(4)).join();
  await done(table('readwrite').put(owner, 'owner'));
  const LOG = IDBKeyRange.bound(['log', 0], ['log', Infinity]);
  const records = await done(table('readonly').getAll(LOG));
  const bytes = (r) => r.entries.byteLength + r.blob.length + 64;
  let seq = records.at(-1)?.seq ?? 0;
  const cache = new Map(), dirty = new Set(), busy = new Set(), failed = new Set();
  let lost = false, writing = Promise.resolve();
  const fail = (e) => { if (!lost) { lost = true; onError(e); } };
  const transact = (durability, f) => {
    if (lost) return Promise.resolve();
    const t = table('readwrite', { durability });
    t.get('owner').onsuccess = ({ target }) => {
      if (target.result === owner) f(t);
      else fail(new Error('the machine was opened in another tab'));
    };
    return new Promise((res) => {
      t.transaction.oncomplete = res;
      t.transaction.onabort = () => { fail(t.transaction.error); res(); };
    });
  };
  /** Drop the oldest pages, but not those from `from` to `to`, which somebody waits for. */
  const evict = (from = 0, to = 0) => {
    for (const s of cache.keys()) {
      if (cache.size <= KEEP) break;
      if (!dirty.has(s) && (s < from || s >= to)) cache.delete(s);
    }
  };
  const settle = () => {
    if (!dirty.size) return writing;
    const batch = [...dirty].map((s) => [s, cache.get(s).slice()]);
    dirty.clear();
    writing = transact('relaxed', (t) => { for (const [s, b] of batch) t.put(b, ['page', s]); }).then(() => evict());
    return writing;
  };
  const load = async (from, n) => {
    const range = IDBKeyRange.bound(['page', from], ['page', from + n - 1]);
    const t = table('readonly');
    const [keys, pages] = await Promise.all([done(t.getAllKeys(range)), done(t.getAll(range))]);
    keys.forEach(([, s], k) => { if (!cache.has(s)) cache.set(s, pages[k]); });
    for (let s = from; s < from + n; s++) if (!cache.has(s)) failed.add(s);
    evict(from, from + n);
  };
  const file = {
    onReady: () => {},
    ready(slot, n) {
      let ok = true;
      for (let s = slot; s < slot + n; s++) {
        if (cache.has(s) || failed.has(s)) continue;
        ok = false;
        // Neighbours are probably wanted as well.
        const from = s - s % 64;
        if (busy.has(from)) continue;
        busy.add(from);
        writing.then(() => load(from, 64)).catch(() => failed.add(s)).finally(() => { busy.delete(from); file.onReady(); });
      }
      return ok; // nothing may be evicted before the caller has read it
    },
    write(slot, b, at) {
      const old = cache.get(slot);
      cache.delete(slot);
      if (at === 0 && b.length === PAGE) cache.set(slot, b.slice());
      else { old.set(b, at); cache.set(slot, old); }
      failed.delete(slot);
      dirty.add(slot);
      if (dirty.size > KEEP / 4) settle();
    },
    read(slot, out, at) {
      for (let k = 0; k < out.length; slot++, at = 0) {
        const p = cache.get(slot);
        if (!p) throw new Error('part of the saved machine could not be read');
        cache.delete(slot);
        cache.set(slot, p); // now the most recent
        const part = p.subarray(at, at + out.length - k);
        out.set(part, k);
        k += part.length;
      }
    },
    flush: settle,
    settle() { if (dirty.size > KEEP / 8) settle(); },
  };
  let size = records.reduce((s, r) => s + bytes(r), 0);
  const append = (entries, blob, clear) => {
    const r = { seq: ++seq, entries, blob };
    size = (clear ? 0 : size) + bytes(r);
    return transact('strict', (t) => {
      if (clear) t.delete(LOG);
      t.put(r, ['log', r.seq]);
    });
  };
  return {
    data: file,
    log: { records, get size() { return size; }, append: (e, b) => append(e, b, false), reset: (e, b) => append(e, b, true) },
    close: () => db.close(),
  };
}

/** Pack a header object and byte arrays into one. */
export function pack(head, ...parts) {
  const h = new TextEncoder().encode(JSON.stringify({ ...head, parts: parts.map((p) => p.length) }));
  const out = new Uint8Array(4 + h.length + parts.reduce((s, p) => s + p.length, 0));
  new DataView(out.buffer).setUint32(0, h.length, true);
  out.set(h, 4);
  let at = 4 + h.length;
  for (const p of parts) { out.set(p, at); at += p.length; }
  return out;
}
export function unpack(b) {
  const n = new DataView(b.buffer, b.byteOffset).getUint32(0, true);
  const head = JSON.parse(new TextDecoder().decode(b.slice(4, 4 + n)));
  let at = 4 + n;
  return [head, ...head.parts.map((len) => b.slice(at, at += len))];
}

/**
 * Commits the running machine now and then. Changed RAM is copied while it runs, a few
 * milliseconds at a time, and only what changed meanwhile is copied with the machine stopped.
 * @param {object} o
 * @param {ReturnType<typeof createStore>} o.store
 * @param {() => object|null} o.machine  from createMachine
 * @param {(state: Uint8Array) => Uint8Array} o.describe  makes the description to commit
 */
export function createSaver({ store, machine, describe, onError = () => {} }) {
  const SOON = 2000, LATER = 30000; // after the last commit, when there is activity or not
  let last = performance.now(), due = last + SOON;
  let rounds = 0;
  let committing = null;
  let cost = 0; // of the last commit, in ms
  let waiting = []; // flushes that the next commit completes
  let timer = null;
  const copy = (until) => {
    const m = machine();
    do {
      const pages = m.takeDirty();
      for (const p of pages) {
        const b = m.page(p);
        // Pages that were never used need no space.
        if (store.find(RAM + p) !== undefined || !new BigUint64Array(b.buffer, b.byteOffset, PAGE / 8).every((w) => w === 0n)) store.put(RAM + p, b);
      }
      if (pages.length < m.DIRTY_BATCH) return true;
    } while (performance.now() < until);
    store.settle();
    return false;
  };
  const commit = () => {
    rounds = 0;
    last = performance.now();
    due = last + LATER;
    const flushes = waiting;
    waiting = [];
    const wait = store.commit(describe(machine().saveState()));
    const finish = () => {
      cost = performance.now() - last;
      flushes.forEach((f) => f());
    };
    if (!wait) return finish(), null;
    return committing = wait.catch(onError).then(() => { committing = null; finish(); });
  };
  const saver = {
    /** Something happened that is worth keeping. */
    active() { due = Math.min(due, last + SOON); },
    /** Call regularly, between stretches of guest execution. */
    step() {
      if (committing || performance.now() < due) return;
      const done = copy(performance.now() + 4);
      if (done || ++rounds > 100) { if (!done) copy(Infinity); commit(); }
    },
    /** Commit at once. Returns a promise if that takes time. */
    now() {
      if (!machine()) return null;
      if (committing) return committing.then(() => (machine() ? saver.now() : null));
      copy(Infinity);
      return commit();
    },
    /** The guest wants its disk writes to be durable: resolves after the next commit. */
    flush() {
      if (!machine()) return null;
      const at = last + Math.min(SOON, Math.max(50, cost * 5)); // not one commit after the other
      timer ??= setTimeout(() => {
        timer = null;
        try { saver.now(); } catch (e) { onError(e); }
      }, Math.max(0, at - performance.now()));
      return new Promise((res) => { waiting.push(res); });
    },
    /** Saving is over; let the guest go on without. */
    abandon() { waiting.splice(0).forEach((f) => f()); },
    idle: () => committing ?? Promise.resolve(),
  };
  return saver;
}
