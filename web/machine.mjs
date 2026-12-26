// Host side shared by Node and the browser worker: wires the wasm core to a disk and console.

/**
 * Loads modules of compiled regions. Each module places its functions in the table itself, from
 * the slot it is given. The table grows in chunks because V8 copies it on every growth.
 */
export function regionLoader(getExports) {
  let first = 0, next = 0, end = 0;
  return {
    /** Returns the first slot used, or 0 if the browser has no room for more code. */
    compile(p, n, count) {
      const ex = getExports();
      const t = ex.__indirect_function_table;
      while (next + count > end) {
        const at = t.grow(4096);
        first ||= next = at;
        end = at + 4096;
      }
      try {
        const module = new WebAssembly.Module(new Uint8Array(ex.memory.buffer, p >>> 0, n));
        new WebAssembly.Instance(module, { m: { m: ex.memory, t, b: next }, e: ex });
      } catch (e) {
        if (e instanceof WebAssembly.CompileError || e instanceof WebAssembly.LinkError) throw e;
        console.warn(`emptying the code cache: ${e}`);
        return 0;
      }
      next += count;
      return next - count;
    },
    /** Drop all modules, so that the browser can free them. */
    discard_code() {
      const t = getExports().__indirect_function_table;
      for (let k = first; k < next; k++) t.set(k, null);
      next = first;
    },
  };
}

/** Kernel command line describing this machine; add options after it. */
export const CMDLINE = 'console=ttyS0 root=/dev/vda rw norandmaps virtio_mmio.device=4K@0xd0000000:5 virtio_mmio.device=4K@0xd0001000:6';

/**
 * Performs the guest's HTTP requests with `fetch`. Requests go out over HTTPS, and in a page
 * only to servers that allow it (CORS). `report` returns the bytes the guest has yet to take,
 * or -1 if it gave up.
 */
function httpClient(report) {
  const active = new Map();
  // Conditional headers are dropped because they would need the server's permission; the full
  // answer is always correct. The rest is up to the browser.
  const dropped = /^(user-agent|accept-encoding|proxy-|if-|te$|upgrade|keep-alive)/i;
  // Servers may compress these on the way, and the length then is not that of the content.
  const maybeCompressed = /^$|^text\/|json|javascript|xml|wasm|svg/i;
  const enc = new TextEncoder();
  const HEAD = 0, DATA = 1, END = 2, FAILED = 3, ASK = 4;
  const perform = async (id, method, url, headers, body, signal) => {
    await null; // never report from within the call that started the request
    const none = new Uint8Array(0);
    try {
      const partial = headers.some(([n]) => /^if-range$/i.test(n));
      headers = headers.filter(([n]) => !dropped.test(n) && !(partial && /^range$/i.test(n)));
      const r = await fetch(url, {
        method, headers, signal, credentials: 'omit', referrerPolicy: 'no-referrer', cache: 'no-cache',
        body: body.length ? body : undefined,
      });
      const exact = !r.headers.has('content-encoding') && !maybeCompressed.test(r.headers.get('content-type') ?? '');
      const skip = /^(connection|keep-alive|transfer-encoding|content-encoding|trailer|upgrade)$/;
      const lines = [...r.headers].filter(([n]) => !skip.test(n) && (exact || n !== 'content-length'));
      let waiting = report(id, HEAD, r.status, enc.encode(lines.map(([n, v]) => `${n}: ${v}\n`).join('')));
      const reader = r.body?.getReader();
      while (reader && waiting >= 0) {
        const { done, value } = await reader.read();
        if (done) break;
        waiting = report(id, DATA, 0, value);
        while (waiting > 4 << 20) {
          await new Promise((res) => setTimeout(res, 5));
          if (signal.aborted) return;
          waiting = report(id, ASK, 0, none);
        }
      }
      if (waiting >= 0) report(id, END, 0, none);
    } catch (e) {
      if (!signal.aborted) {
        report(id, FAILED, 0, enc.encode(`${url}: ${e.message}. Only servers that allow access from web pages (CORS) can be reached.`));
      }
    } finally {
      active.delete(id);
    }
  };
  return {
    start(id, head, body) {
      const [method, url, ...lines] = head.trimEnd().split('\n');
      const headers = lines.map((l) => [l.slice(0, l.indexOf(':')), l.slice(l.indexOf(':') + 1).trim()]);
      const abort = new AbortController();
      active.set(id, abort);
      perform(id, method, url.replace(/^http:\/\/([^/:]*)(:80)?(?=\/|$)/, 'https://$1'), headers, body, abort.signal);
    },
    abort: (id) => active.get(id)?.abort(),
    abortAll: () => active.forEach((a) => a.abort()),
  };
}

/**
 * @param {object} o
 * @param {BufferSource|WebAssembly.Module} o.core   compiled Rust core
 * @param {Uint8Array} [o.kernel]   vmlinux; without it, fill in the RAM and call `load`
 * @param {number} [o.now]  what the guest's clock starts from, in ms, when loading a saved state
 * @param {string} [o.append]  extra kernel options
 * @param {number} o.ramMb
 * @param {ReturnType<import('./disk.mjs').openDisk>} o.disk  pass the same one again after a reboot
 * @param {(bytes: Uint8Array) => void} o.onConsole
 */
export async function createMachine({ core, kernel = new Uint8Array(0), now = 0, append = '', ramMb, disk, onConsole, jit = true }) {
  let ex;
  const bytes = (p, n) => new Uint8Array(ex.memory.buffer, p >>> 0, n);
  let t0 = performance.now() - now;

  const host = {
    now_ns: () => (performance.now() - t0) * 1e6,
    unix_ms: () => Date.now(),
    random_u32: () => crypto.getRandomValues(new Uint32Array(1))[0] | 0,
    console: (p, n) => onConsole(bytes(p, n).slice()),
    log: (p, n) => console.error(new TextDecoder().decode(bytes(p, n).slice())),
    ...regionLoader(() => ex),
    disk_ready: (off, n, write) => disk.ready(off, n, write !== 0) | 0,
    disk_read: (off, p, n) => disk.read(off, bytes(p, n)) | 0,
    disk_write: (off, p, n) => disk.write(off, bytes(p, n)) | 0,
    disk_flush: (id) => disk.flush(id) | 0,
    http(id, p, n, bp, bn) {
      http.start(id >>> 0, new TextDecoder().decode(bytes(p, n).slice()), bytes(bp, bn).slice());
      return 1;
    },
    http_abort: (id) => http.abort(id >>> 0),
  };

  const module = core instanceof WebAssembly.Module ? core : await WebAssembly.compile(core);
  ex = (await WebAssembly.instantiate(module, { host })).exports;
  const put = (b) => {
    const p = ex.alloc(b.length);
    bytes(p, b.length).set(b);
    return p;
  };
  const cmd = new TextEncoder().encode(`${CMDLINE} ${append}`);
  const vm = ex.create(ramMb, disk.size / 512, put(kernel), kernel.length, put(cmd), cmd.length, jit ? 1 : 0);

  const DIRTY_BATCH = 256;
  const dirty = ex.alloc(DIRTY_BATCH * 4 + 4) + 3 & ~3;
  let stopped = false;
  let wake = null;
  disk.onReady = () => wake?.();
  const http = httpClient((id, kind, status, b) => {
    const r = ex.http_event(vm, id, kind, status, put(b), b.length);
    wake?.();
    return r;
  });
  return {
    exports: ex,
    stats: () => Object.fromEntries(['regions', 'wasmBytes', 'compileMs', 'entries', 'interpretedBlocks', 'slowMem', 'regionRuns', 'modules', 'discards', 'renewals']
      .map((k, n) => [k, ex.stat(vm, n)])),
    /** Event counts; only in builds with the `profile` feature. */
    events: () => Object.fromEntries(['recompiledChangedCode', 'recompiledOtherVersion', 'recompiledOtherAddress',
      'compiledUser', 'compiledKernel', 'lookupMiss', 'lookupHaveRegion', 'invlpgKernel', 'invlpgUser', 'cr3Write',
      'codeWritten', 'kernelJumpsFlushed', 'userJumpsFlushed'].map((k, n) => [k, ex.stat(vm, 0x2000 + n)])),
    logEntries: () => ex.log_entries(vm),
    /** Interpreter fallbacks by opcode; only counted in builds with the `profile` feature. */
    fallbacks: () => Array.from({ length: 0x400 }, (_, k) => [k.toString(16), ex.stat(vm, 0x1000 + k)])
      .filter((e) => e[1]).sort((a, b) => b[1] - a[1]),
    input(b) {
      ex.input(vm, put(b), b.length);
      wake?.();
    },
    stop() { stopped = true; wake?.(); },
    ramMb,
    /** Contents of a RAM page. */
    page: (p) => bytes(ex.ram(vm) + p * 4096, 4096),
    DIRTY_BATCH,
    /** Up to DIRTY_BATCH changed RAM pages; fewer mean there are no others. */
    takeDirty: () => new Uint32Array(ex.memory.buffer, dirty, ex.take_dirty(vm, dirty, DIRTY_BATCH)).slice(),
    markDirty: (p) => ex.mark_dirty(vm, p),
    now: () => performance.now() - t0,
    /** Everything but RAM. */
    saveState: () => { const n = ex.save_state(vm); return bytes(ex.saved_state(), n).slice(); },
    /** Returns false if the state is from an incompatible version. */
    load(state) {
      if (!ex.load_state(vm, put(state), state.length)) return false;
      ex.resumed(vm);
      return true;
    },
    /** Runs until the guest stops, calling `between` regularly; resolves to 'poweroff', 'reboot' or 'stopped'. */
    async run(between = () => {}) {
      const chan = new MessageChannel();
      const yieldNow = () => new Promise((r) => { chan.port1.onmessage = r; chan.port2.postMessage(0); });
      let expected = performance.now();
      try { while (!stopped) {
        // If the browser froze the page or the computer slept, the guest's clock stands still.
        const late = performance.now() - expected;
        if (late > 1000) {
          t0 += late;
          if (late > 10000) ex.resumed(vm);
        }
        const until = performance.now() + 10;
        let r;
        do r = ex.run(vm, 20000); while (r === 0 && performance.now() < until);
        if (r < 0) return r === -2 ? 'reboot' : 'poweroff';
        between();
        expected = performance.now() + Math.max(0, r / 1000);
        if (r === 0) await yieldNow();
        else await new Promise((res) => {
          const t = setTimeout(done, r / 1000);
          function done() { clearTimeout(t); wake = null; res(); }
          wake = done;
        });
      } } finally {
        chan.port1.close();
        http.abortAll();
      }
      return 'stopped';
    },
  };
}
