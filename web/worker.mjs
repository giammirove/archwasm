// Runs the machine off the main thread.
import { createMachine } from './machine.mjs';
import { openDisk, chunkedBase, fileStore, memoryStore, gunzip } from './disk.mjs';

const get = async (path, options) => {
  const r = await fetch(new URL(path, import.meta.url), options);
  if (!r.ok) throw new Error(`${path}: HTTP ${r.status}`);
  return r;
};

const SAVED = 'archwasm-disk';
const readText = async (dir, name) => (await (await dir.getFileHandle(name)).getFile()).text();

/**
 * Open the disk saved in this browser, or start one. It remembers the image it was made from,
 * since its changes only make sense on top of that. Returns null where saving is impossible.
 */
async function savedDisk(current) {
  let data, index;
  try {
    const top = await navigator.storage.getDirectory();
    const dir = await top.getDirectoryHandle(SAVED, { create: true });
    const file = async (n) => (await dir.getFileHandle(n, { create: true })).createSyncAccessHandle();
    // Only one tab can hold these files, which keeps two machines off the same disk.
    data = await file('data');
    index = await file('index');
    let manifest = current;
    if (index.getSize() >= 4) manifest = JSON.parse(await readText(dir, 'image.json'));
    else {
      const w = await (await dir.getFileHandle('image.json', { create: true })).createSyncAccessHandle();
      const b = new TextEncoder().encode(JSON.stringify(current));
      w.truncate(0);
      w.write(b, { at: 0 });
      w.flush();
      w.close();
    }
    return { manifest, store: fileStore(data, index), close() { data.close(); index.close(); } };
  } catch (e) {
    data?.close();
    index?.close();
    return { why: e.name === 'NoModificationAllowedError' ? 'the saved disk is open in another tab' : `this browser cannot save it (${e.message})` };
  }
}

let machine, saved, resetting = false;
const early = [];

async function start({ ramMb, append, save }) {
  const [core, kernel, manifest] = await Promise.all([
    get('core.bin').then(gunzip), get('kernel.bin').then(gunzip), get('disk.json', { cache: 'no-cache' }).then((r) => r.json())]);
  saved = save ? await savedDisk(manifest) : { why: 'saving is turned off' };
  postMessage({ saving: saved.store ? null : saved.why });
  const base = chunkedBase(saved.manifest ?? manifest, async (name) => gunzip(await get(`disk/${name}.bin`)), {
    onError: (e) => postMessage({ warning: `Could not read the disk: ${e.message}` }),
  });
  const disk = openDisk(base, saved.store ?? memoryStore());
  let how;
  do {
    machine = await createMachine({ core, kernel, append, ramMb, disk, onConsole: (b) => postMessage({ output: b }, [b.buffer]) });
    early.splice(0).forEach((b) => machine.input(b));
    how = await machine.run();
  } while (how === 'reboot');
  if (resetting) return;
  disk.flush();
  saved.close?.();
  postMessage({ stopped: true });
}

async function reset() {
  resetting = true;
  machine?.stop();
  saved?.close?.();
  const top = await navigator.storage.getDirectory();
  await top.removeEntry(SAVED, { recursive: true }).catch((e) => { if (e.name !== 'NotFoundError') throw e; });
  postMessage({ reset: true });
}

const fail = (e) => { if (!resetting) postMessage({ error: `${e}\n${e?.stack ?? ""}` }); };
onmessage = ({ data }) => {
  if (data.input) machine ? machine.input(data.input) : early.push(data.input);
  else if (data.reset) reset().catch((e) => postMessage({ warning: `Could not erase the disk: ${e.message}` }));
  else start(data).catch(fail);
};
