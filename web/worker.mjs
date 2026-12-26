// Runs the machine off the main thread, and keeps it in the browser so that a later visit goes on
// where this one stopped. In the version for opening from disk (web/offline.js) `offline` is
// defined; files then come from the page, and the machine is kept in IndexedDB.
import { createMachine } from './machine.mjs';
import { openDisk, chunkedBase, gunzip } from './disk.mjs';
import { RAM, PAGE, createStore, createSaver, memoryFiles, privateFiles, databaseFiles, pack, unpack } from './state.mjs';

const offline = globalThis.offline;

const get = async (path, options) => {
  if (offline) return new Response(await offline.file(path));
  const r = await fetch(new URL(path, import.meta.url), options);
  if (!r.ok) throw new Error(`${path}: HTTP ${r.status}`);
  return r;
};
const getChunk = async (name) => gunzip(await get(`disk/${name}.bin`));

const SAVED = 'archwasm-machine';
const OLD = 'archwasm-disk'; // versions that kept only the disk
const NO_MACHINE = pack({ machine: null });
const warn = (text) => postMessage({ warning: text });
const done = (q) => new Promise((res, rej) => { q.onsuccess = () => res(q.result); q.onerror = () => rej(q.error); });

/** Open what is saved in this browser: a store, and the disk image it builds upon. */
async function openSaved(current) {
  const files = [];
  try {
    if (offline) return await openDatabase(current);
    const top = await navigator.storage.getDirectory();
    const dir = await top.getDirectoryHandle(SAVED, { create: true });
    const open = async (d, name) => {
      const handle = await d.getFileHandle(name, { create: true });
      let f;
      for (let tries = 1; !f; tries++) {
        // After a reload, the previous page may take a moment to let go of the files.
        f = await handle.createSyncAccessHandle().catch((e) => { if (e.name !== 'NoModificationAllowedError' || tries === 20) throw e; });
        if (!f) await new Promise((r) => setTimeout(r, 250));
      }
      files.push(f);
      return f;
    };
    // Only one tab can hold these files, which keeps two machines apart.
    const store = createStore(privateFiles(await open(dir, 'pages'), [await open(dir, 'log0'), await open(dir, 'log1')]));
    const image = await open(dir, 'image.json');
    const text = (f) => { const b = new Uint8Array(f.getSize()); f.read(b, { at: 0 }); return new TextDecoder().decode(b); };
    let manifest = current;
    if (store.blob) manifest = JSON.parse(text(image));
    else {
      const old = await top.getDirectoryHandle(OLD).catch(() => null);
      const index = old && await open(old, 'index');
      if (index?.getSize()) {
        const data = await open(old, 'data');
        manifest = JSON.parse(text(await open(old, 'image.json')));
        const numbers = new Uint32Array(index.getSize() >> 2);
        index.read(new Uint8Array(numbers.buffer), { at: 0 });
        const b = new Uint8Array(PAGE);
        numbers.forEach((nr, k) => { data.read(b, { at: k * PAGE }); store.put(nr, b); });
      }
      image.truncate(0);
      image.write(new TextEncoder().encode(JSON.stringify(manifest)), { at: 0 });
      image.flush();
      if (store.size) store.commit(NO_MACHINE);
      if (old) {
        files.splice(4).forEach((f) => f.close());
        await top.removeEntry(OLD, { recursive: true });
      }
    }
    image.close();
    return { store, manifest };
  } catch (e) {
    for (const f of files) f.close();
    return { why: e.name === 'NoModificationAllowedError' ? 'the machine is open in another tab' : `this browser cannot save it (${e.message})` };
  }
}

async function openDatabase(current) {
  const opening = indexedDB.open(SAVED, 1);
  opening.onupgradeneeded = () => opening.result.createObjectStore('pages');
  const db = await done(opening);
  const store = createStore(await databaseFiles(db, (e) => warn(`The machine is no longer saved: ${e?.message ?? e}`)));
  const table = (mode) => db.transaction('pages', mode).objectStore('pages');
  if (store.blob) return { store, manifest: await done(table('readonly').get('image')) };
  let manifest = current;
  if ((await indexedDB.databases()).some((d) => d.name === OLD)) {
    const old = await done(indexedDB.open(OLD));
    const read = (key) => done(old.transaction('disk').objectStore('disk').get(key));
    const meta = await read('meta');
    for (let k = 0, numbers, group; k < (meta?.count ?? 0); k++) {
      if (k % 1024 === 0) numbers = await read(`n${k / 1024}`);
      if (k % 16 === 0) group = await read(`d${k / 16}`);
      store.put(numbers[k % 1024], group.subarray(k % 16 * PAGE, (k % 16 + 1) * PAGE));
    }
    manifest = meta?.manifest ?? current;
    old.close();
  }
  await done(table('readwrite').put(manifest, 'image'));
  if (store.size) await store.commit(NO_MACHINE);
  await done(indexedDB.deleteDatabase(OLD));
  return { store, manifest };
}

let machine = null, store = null, saver = null, quitting = false;
let size = {}; // of the terminal
const early = [];

// The latest output, to fill the terminal on the next visit.
const KEEP = 64 << 10;
let screen = [], screenSize = 0;
const recent = () => {
  const b = new Uint8Array(screenSize);
  let at = 0;
  for (const s of screen) { b.set(s, at); at += s.length; }
  // Start at a line, so as not to cut a control sequence in half.
  const from = b.length > KEEP ? b.indexOf(10, b.length - KEEP) + 1 : 0;
  return b.slice(from);
};
const show = (b) => {
  screen.push(b.slice());
  screenSize += b.length;
  if (screenSize > 4 * KEEP) { screen = [recent()]; screenSize = screen[0].length; }
  saver?.active();
  postMessage({ output: b }, [b.buffer]);
};

const giveUp = (e) => {
  saver?.abandon();
  saver = null;
  warn(`The machine is no longer saved: ${e.message}`);
};

const forgetRam = () => { for (const nr of [...store.numbers()]) if (nr >= RAM) store.remove(nr); };

async function start({ ramMb, append, save, terminal }) {
  size = terminal;
  let kernel;
  const [core, current] = await Promise.all([get('core.bin').then(gunzip), get('disk.json', { cache: 'no-cache' }).then((r) => r.json())]);
  const saved = save ? await openSaved(current) : { why: 'saving is turned off' };
  store = saved.store ?? createStore(memoryFiles());
  const manifest = saved.manifest ?? current;
  postMessage({ saving: saved.store ? null : saved.why });

  const [head, state, output] = store.blob ? unpack(store.blob) : [{}];
  const begun = append ? null : head.machine;
  // A new machine starts from one that has already booted, if there is one of this size.
  const ready = !store.blob && !append && manifest === current && current.start?.[ramMb];
  const base = chunkedBase(manifest, getChunk, {
    ahead: begun || ready ? [] : manifest.boot,
    onError: (e) => warn(`Could not read the disk: ${e.message}. If the site has changed, erase the machine to start again.`),
  });
  const disk = openDisk(base, store);
  const config = { core, append, ramMb, disk, onConsole: show };

  if (begun) {
    const m = await createMachine({ ...config, ramMb: begun.ramMb, now: begun.now });
    const pages = [...store.numbers()].filter((nr) => nr >= RAM).map((nr) => [store.find(nr), nr - RAM]).sort((a, b) => a[0] - b[0]);
    for (let k = 0; k < pages.length; k++) {
      const [slot, p] = pages[k];
      if (k % 512 === 0) for (const [s] of pages.slice(k, k + 1024)) store.ready(s, 1); // ask for more than needed now
      while (!store.ready(slot, 1)) await new Promise((r) => { store.onReady = r; });
      store.read(slot, m.page(p), 0);
    }
    store.onReady = () => disk.onReady();
    if (m.load(state)) {
      machine = m;
      screen = [output];
      screenSize = output.length;
      postMessage({ resumed: output, terminal: begun.terminal });
      size = begun.terminal;
    }
  } else if (ready) {
    const m = await createMachine({ ...config, now: ready.now });
    await Promise.all(ready.chunks.map(async (name) => {
      const b = await getChunk(name);
      const count = new Uint32Array(b.buffer, 0, 1)[0];
      const numbers = new Uint32Array(b.buffer, 4, count);
      numbers.forEach((nr, k) => {
        const page = b.subarray(4 + count * 4 + k * PAGE, 4 + count * 4 + (k + 1) * PAGE);
        if (nr < RAM) return store.put(nr, page);
        m.page(nr - RAM).set(page);
        m.markDirty(nr - RAM);
      });
    }));
    if (!m.load(await getChunk(ready.state))) throw new Error('the prepared machine does not fit this version');
    machine = m;
    const text = new TextEncoder().encode(ready.screen);
    screen = [text];
    screenSize = text.length;
    postMessage({ resumed: text });
    // The shell has yet to learn the size of this terminal.
    m.input(new TextEncoder().encode(` stty rows ${size.rows} cols ${size.cols}; history -c; clear\n`));
  }
  if (!machine) forgetRam();

  if (saved.store) {
    saver = createSaver({
      store,
      machine: () => machine,
      describe: (s) => pack({ machine: { ramMb: machine.ramMb, now: machine.now(), terminal: size } }, s, recent()),
      onError: giveUp,
    });
    disk.onWrite = () => saver?.active();
    disk.onFlush = () => saver?.flush() ?? null;
  }
  let how;
  do {
    if (!machine) {
      kernel ??= await get('kernel.bin').then(gunzip);
      machine = await createMachine({ ...config, kernel });
    }
    early.splice(0).forEach((b) => machine.input(b));
    how = await machine.run(() => { try { saver?.step(); } catch (e) { giveUp(e); } });
    if (quitting) return;
    machine = null;
    if (saver) {
      await saver.idle();
      forgetRam();
      await store.commit(NO_MACHINE); // the next visit boots
    }
  } while (how === 'reboot');
  store.close();
  postMessage({ stopped: true });
}

/** Stop, forget the running machine or also its disk, and have the page reload. */
async function quit(erase) {
  quitting = true;
  const m = machine;
  machine = null;
  m?.stop();
  await saver?.idle();
  if (!erase && saver) {
    forgetRam();
    await store.commit(NO_MACHINE);
  }
  saver = null;
  store?.close();
  if (erase && offline) {
    const q = indexedDB.deleteDatabase(SAVED);
    await new Promise((res, rej) => {
      q.onsuccess = res;
      q.onerror = () => rej(q.error);
      q.onblocked = () => rej(new Error('it is open in another tab'));
    });
  } else if (erase) {
    const top = await navigator.storage.getDirectory();
    await top.removeEntry(SAVED, { recursive: true }).catch((e) => { if (e.name !== 'NotFoundError') throw e; });
  }
  postMessage({ reload: true });
}

onmessage = ({ data }) => {
  if (data.file) offline.received(data.file, data.bytes);
  else if (data.input) {
    saver?.active();
    machine ? machine.input(data.input) : early.push(data.input);
  } else if (data.terminal) size = data.terminal;
  else if (data.save) {
    try { if (machine) saver?.now(); } catch (e) { warn(`The machine could not be saved: ${e.message}`); }
  } else if (data.restart || data.erase) quit(data.erase).catch((e) => warn(`That did not work: ${e.message}`));
  else if (data.start) start(data.start).catch((e) => {
    machine = saver = null; // never save a broken machine
    if (!quitting) postMessage({ error: `${e}\n${e?.stack ?? ''}` });
  });
};
