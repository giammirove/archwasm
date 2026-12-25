// The machine's disk: a read-only base image plus a store of changed blocks on top.
//
// base:  size, ready(from, to) -> bool (starts fetching if false), read(off, out) -> bool,
//        onReady: called when something arrived
// store: find(block) -> slot or undefined, read(slot, out, at), add(block, data),
//        write(slot, data, at), flush()

export const BLOCK = 4096;

export function openDisk(base, store = memoryStore()) {
  /** Split [off, off + n) into runs that come from one place, contiguous there. */
  function* runs(off, n) {
    for (let k = 0; k < n;) {
      const at = (off + k) % BLOCK;
      const nr = (off + k - at) / BLOCK;
      const slot = store.find(nr);
      let len = BLOCK - at;
      for (let i = 1; k + len < n; i++, len += BLOCK) {
        const s = store.find(nr + i);
        if (slot === undefined ? s !== undefined : s !== slot + i) break;
      }
      len = Math.min(len, n - k);
      yield { k, len, at, nr, slot };
      k += len;
    }
  }
  const disk = {
    size: base.size,
    onReady: () => {},
    ready(off, n, write) {
      let ok = true;
      for (const r of runs(off, n)) {
        if (r.slot !== undefined) continue;
        // Writes of whole blocks do not depend on the old contents.
        if (write && r.at === 0 && r.len % BLOCK === 0) continue;
        if (!base.ready(off + r.k, off + r.k + r.len)) ok = false;
      }
      return ok;
    },
    read(off, out) {
      for (const r of runs(off, out.length)) {
        const part = out.subarray(r.k, r.k + r.len);
        if (r.slot !== undefined) store.read(r.slot, part, r.at);
        else if (!base.read(off + r.k, part)) return false;
      }
      return true;
    },
    write(off, src) {
      for (let k = 0; k < src.length;) {
        const at = (off + k) % BLOCK;
        const nr = (off + k - at) / BLOCK;
        const part = src.subarray(k, k + BLOCK - at);
        const slot = store.find(nr);
        if (slot !== undefined) store.write(slot, part, at);
        else if (part.length === BLOCK) store.add(nr, part);
        else {
          const whole = new Uint8Array(BLOCK);
          if (!base.read(nr * BLOCK, whole)) return false;
          whole.set(part, at);
          store.add(nr, whole);
        }
        k += part.length;
      }
      return true;
    },
    flush() { store.flush(); return true; },
  };
  base.onReady = () => disk.onReady();
  return disk;
}

/** Changes that last as long as the page. */
export function memoryStore() {
  const slots = new Map(), blocks = [];
  return {
    find: (nr) => slots.get(nr),
    read(slot, out, at) {
      for (let k = 0; k < out.length; slot++, at = 0) {
        const part = blocks[slot].subarray(at, at + out.length - k);
        out.set(part, k);
        k += part.length;
      }
    },
    add(nr, data) { slots.set(nr, blocks.push(data.slice()) - 1); },
    write(slot, data, at) { blocks[slot].set(data, at); },
    flush() {},
  };
}

/**
 * Changes kept in two files. `data` holds the changed blocks in order of first change, `index`
 * the block number of each as a 32-bit integer. Numbers are only written by `flush`, after the
 * data they refer to, so after a crash the disk has everything up to the last flush.
 * Both are FileSystemSyncAccessHandles.
 */
export function fileStore(data, index) {
  const slots = new Map();
  const saved = new Uint32Array(Math.floor(index.getSize() / 4));
  index.read(new Uint8Array(saved.buffer), { at: 0 });
  saved.forEach((nr, slot) => slots.set(nr, slot));
  let count = saved.length;
  let fresh = [];
  const all = (n, want) => { if (n !== want) throw new Error('the browser could not access the saved disk'); };
  return {
    find: (nr) => slots.get(nr),
    read(slot, out, at) { all(data.read(out, { at: slot * BLOCK + at }), out.length); },
    add(nr, b) {
      all(data.write(b, { at: count * BLOCK }), BLOCK);
      slots.set(nr, count++);
      fresh.push(nr);
    },
    write(slot, b, at) { all(data.write(b, { at: slot * BLOCK + at }), b.length); },
    flush() {
      data.flush();
      if (!fresh.length) return;
      const b = new Uint8Array(Uint32Array.from(fresh).buffer);
      all(index.write(b, { at: (count - fresh.length) * 4 }), b.length);
      index.flush();
      fresh = [];
    },
  };
}

/**
 * Base image in separately compressed chunks, fetched when needed (see scripts/build-site.mjs).
 * @param {{size: number, chunk: number, chunks: Record<number, string>, boot?: number[]}} manifest
 *   names of the chunks by number; those missing are all zeros
 * @param {(name: string) => Promise<Uint8Array>} load
 */
export function chunkedBase(manifest, load, { keep = 1024, onError = () => {} } = {}) {
  const { size, chunk, chunks } = manifest;
  const cache = new Map(); // number -> contents, least recently used first
  const failed = new Set();
  const busy = new Set();
  const queue = [];
  const PARALLEL = 8;
  const pause = (ms) => new Promise((r) => setTimeout(r, ms));
  const fetchOne = async (n) => {
    for (let tries = 1; ; tries++) {
      try {
        const b = await load(chunks[n]);
        if (b.length !== Math.min(chunk, size - n * chunk)) throw new Error(`disk chunk ${n} is incomplete`);
        return b;
      } catch (e) {
        if (tries === 5) throw e;
        await pause(250 << tries);
      }
    }
  };
  const pump = async () => {
    while (busy.size < PARALLEL && queue.length) {
      const n = queue.shift();
      if (busy.has(n) || cache.has(n)) continue;
      busy.add(n);
      fetchOne(n).then((b) => {
        cache.set(n, b);
        if (cache.size > keep) cache.delete(cache.keys().next().value);
      }, (e) => {
        failed.add(n);
        onError(e);
      }).finally(() => {
        busy.delete(n);
        base.onReady();
        pump();
      });
    }
  };
  const used = new Set();
  const base = {
    size,
    onReady: () => {},
    /** Chunks read so far, in order. */
    used,
    ready(from, to) {
      let ok = true;
      for (let n = Math.floor(from / chunk); n * chunk < to; n++) {
        if (!(n in chunks) || cache.has(n) || failed.has(n)) continue;
        ok = false;
        if (!busy.has(n)) queue.unshift(n); // ahead of anything fetched in advance
      }
      if (!ok) pump();
      return ok;
    },
    read(off, out) {
      if (off + out.length > size) return false;
      for (let k = 0; k < out.length;) {
        const at = (off + k) % chunk;
        const n = (off + k - at) / chunk;
        const len = Math.min(chunk - at, out.length - k);
        if (n in chunks) {
          const b = cache.get(n);
          if (!b) { failed.delete(n); return false; } // failed; the next attempt fetches again
          used.add(n);
          cache.delete(n);
          cache.set(n, b);
          out.set(b.subarray(at, at + len), k);
        } else out.fill(0, k, k + len);
        k += len;
      }
      return true;
    },
  };
  queue.push(...(manifest.boot ?? []));
  pump();
  return base;
}

/** Decompress a gzip response. */
export async function gunzip(response) {
  return new Uint8Array(await new Response(response.body.pipeThrough(new DecompressionStream('gzip'))).arrayBuffer());
}
