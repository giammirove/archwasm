// The machine's disk: a read-only base image plus a store of changed blocks on top.
//
// base:  size, ready(from, to) -> bool (starts fetching if false), read(off, out) -> bool,
//        onReady: called when something arrived
// store: from state.mjs

import { PAGE, createStore, memoryFiles } from './state.mjs';

const BLOCK = PAGE;

export function openDisk(base, store = createStore(memoryFiles())) {
  const flushes = new Map(); // by request: whether it has finished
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
    onWrite: () => {},
    /** Makes writes durable; may return a promise. */
    onFlush: () => null,
    ready(off, n, write) {
      let ok = true;
      for (const r of runs(off, n)) {
        const whole = write && r.at === 0 && r.len % BLOCK === 0;
        if (r.slot !== undefined) {
          if (!whole && !store.ready(r.slot, Math.ceil((r.at + r.len) / BLOCK))) ok = false;
          continue;
        }
        // Writes of whole blocks do not depend on the old contents.
        if (whole) continue;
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
      try { return disk.change(off, src); } catch { return false; } // storage is full: an I/O error
    },
    change(off, src) {
      for (let k = 0; k < src.length;) {
        const at = (off + k) % BLOCK;
        const nr = (off + k - at) / BLOCK;
        const part = src.subarray(k, k + BLOCK - at);
        if (part.length === BLOCK) store.put(nr, part);
        else if (store.find(nr) !== undefined) store.patch(nr, part, at);
        else {
          const whole = new Uint8Array(BLOCK);
          if (!base.read(nr * BLOCK, whole)) return false;
          whole.set(part, at);
          store.put(nr, whole);
        }
        k += part.length;
      }
      disk.onWrite();
      return true;
    },
    /** Returns whether the flush is done. If not, `onReady` tells when to ask again. */
    flush(id) {
      if (!flushes.has(id)) {
        const promise = disk.onFlush();
        if (!promise) return true;
        flushes.set(id, false);
        promise.then(() => { flushes.set(id, true); disk.onReady(); });
      }
      return flushes.get(id) && flushes.delete(id);
    },
  };
  base.onReady = store.onReady = () => disk.onReady();
  return disk;
}

/**
 * Base image in separately compressed chunks, fetched when needed (see scripts/build-site.mjs).
 * @param {{size: number, chunk: number, chunks: Record<number, string>, boot?: number[]}} manifest
 *   names of the chunks by number; those missing are all zeros
 * @param {{ahead?: number[]}} [options]  chunks to fetch in advance
 * @param {(name: string) => Promise<Uint8Array>} load
 */
export function chunkedBase(manifest, load, { keep = 1024, ahead = [], onError = () => {} } = {}) {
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
  queue.push(...ahead);
  pump();
  return base;
}

/** Decompress a gzip response. */
export async function gunzip(response) {
  return new Uint8Array(await new Response(response.body.pipeThrough(new DecompressionStream('gzip'))).arrayBuffer());
}
