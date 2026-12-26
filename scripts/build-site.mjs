#!/usr/bin/env node
// Assemble the static site in dist/: the page, the emulator, the kernel, and the disk image as
// compressed chunks. Any static web host can serve the result, from any folder.
// Also writes dist-local/, which works when index.html is opened from disk without a server. A
// page cannot read files there, so all data is in scripts (as base64, which takes a third more).
// Usage: node scripts/build-site.mjs [--prune]
// Chunks are named after their contents. Those of earlier images are kept, because disks saved
// in browsers still refer to them; --prune deletes them.
import { createHash } from 'node:crypto';
import { closeSync, cpSync, existsSync, mkdirSync, openSync, readFileSync, readSync, readdirSync, rmSync, statSync, fstatSync, writeFileSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { gzip } from 'node:zlib';
import { promisify } from 'node:util';
import { createMachine } from '../web/machine.mjs';
import { openDisk, chunkedBase, gunzip } from '../web/disk.mjs';
import { RAM, PAGE, createStore, memoryFiles } from '../web/state.mjs';

const CHUNK = 256 * 1024;
const root = fileURLToPath(new URL('..', import.meta.url));
const out = `${root}dist/`;
const zip = (b) => promisify(gzip)(b, { level: 9 });
mkdirSync(`${out}disk`, { recursive: true });

for (const f of ['index.html', 'worker.mjs', 'machine.mjs', 'disk.mjs', 'state.mjs']) cpSync(`${root}web/${f}`, out + f);
cpSync(`${root}build/xterm/package/lib/xterm.js`, `${out}xterm.js`);
cpSync(`${root}build/xterm/package/css/xterm.css`, `${out}xterm.css`);
cpSync(`${root}build/xterm/package/LICENSE`, `${out}xterm-LICENSE.txt`);
cpSync(`${root}scripts/NOTICE.txt`, `${out}NOTICE.txt`);
cpSync(`${root}build/kernel/.config`, `${out}kernel.config`);
writeFileSync(`${out}.nojekyll`, ''); // GitHub Pages: serve the files as they are

const strip = (from, to) => { execFileSync('llvm-strip', ['--strip-all', from, '-o', to]); return readFileSync(to); };
const tmp = `${root}build/tmp/strip`;
const core = strip(`${root}target/wasm32-unknown-unknown/release/archwasm.wasm`, tmp);
const kernel = strip(`${root}build/kernel/vmlinux`, tmp);
rmSync(tmp);
writeFileSync(`${out}core.bin`, await zip(core));
writeFileSync(`${out}kernel.bin`, await zip(kernel));

const fd = openSync(`${root}build/arch.ext4`, 'r');
const { size } = fstatSync(fd);
const chunks = {};
const one = async (n) => {
  const b = Buffer.alloc(Math.min(CHUNK, size - n * CHUNK));
  readSync(fd, b, 0, b.length, n * CHUNK);
  if (b.every((x) => x === 0)) return;
  const name = createHash('sha256').update(b).digest('hex').slice(0, 24);
  const path = `${out}disk/${name}.bin`;
  chunks[n] = name;
  if (!existsSync(path)) writeFileSync(path, await zip(b));
};
let next = 0;
await Promise.all(Array.from({ length: 16 }, async () => { while (next * CHUNK < size) await one(next++); }));
closeSync(fd);

/** Write a file named after its contents. */
const wanted = new Set(Object.values(chunks).map((c) => `${c}.bin`));
const keep = async (b) => {
  const name = createHash('sha256').update(b).digest('hex').slice(0, 24);
  if (!existsSync(`${out}disk/${name}.bin`)) writeFileSync(`${out}disk/${name}.bin`, await zip(b));
  wanted.add(`${name}.bin`);
  return name;
};

// Boot from the chunks, to learn which ones the page should fetch ahead, and to save machines
// that have booted already for new visitors.
const load = async (name) => gunzip(new Response(readFileSync(`${out}disk/${name}.bin`)));
let boot;
async function prepare(ramMb) {
  const base = chunkedBase({ size, chunk: CHUNK, chunks }, load);
  const store = createStore(memoryFiles());
  let text = '';
  const m = await createMachine({ core, kernel, ramMb, disk: openDisk(base, store), onConsole: (b) => {
    text += Buffer.from(b).toString('latin1');
    // Play the terminal that is asked for its size.
    if (text.endsWith('\x1b[6n\x1b8')) { text += ' '; m.input(Buffer.from('\x1b[32;100R')); }
  } });
  const ran = m.run();
  const until = async (re, what) => {
    const limit = performance.now() + 300_000;
    while (!re.test(text)) {
      if (performance.now() > limit) throw new Error(`the site does not boot; waited for ${what}:\n${text.slice(-3000)}`);
      await new Promise((r) => setTimeout(r, 100));
    }
  };
  // End lines as the Enter key does. The login program sets up the terminal for what it gets, and
  // after a \n programs would no longer understand Enter.
  const type = (s) => { text = ''; m.input(Buffer.from(s.replaceAll('\n', '\r'))); };
  const login = async () => { type('root\n'); await until(/# $/, 'a shell'); };
  await until(/login: $/, 'the login prompt');
  await login();
  boot ??= [...base.used];
  // Make unused memory zero, which takes no space, then have the usual programs in memory again.
  // The machine is left with root logged in, who has no password in any case.
  type(`unset HISTFILE; systemctl is-system-running --wait; sync; echo 3 > /proc/sys/vm/drop_caches; mount -t tmpfs -o size=100% zero /mnt; \
dd if=/dev/zero of=/mnt/z bs=1M count=$(( $(awk '/MemAvailable/ {print $2}' /proc/meminfo) / 1024 - 24 )) status=none; umount /mnt; echo RE""ADY\n`);
  await until(/READY[^]*# $/, 'memory to be cleared');
  type('exit\n');
  await until(/login: $/, 'the login prompt');
  await login();
  type('ls / /usr/bin | tail -1; pacman -Q | tail -1; sync; history -c; clear\n');
  await until(/\x1b\[2?J[^]*# $/, 'a clear screen');
  await new Promise((r) => setTimeout(r, 4000)); // let things settle
  m.stop();
  await ran;
  const screen = ''; // the page has the shell print a new prompt
  const pages = [...store.numbers()].map((nr) => { const b = new Uint8Array(PAGE); store.read(store.find(nr), b, 0); return [nr, b]; });
  for (let some; (some = m.takeDirty()).length;) for (const p of some) pages.push([RAM + p, m.page(p).slice()]);
  // Empty pages are left out, on disk only where the image is empty as well.
  const useful = pages.filter(([nr, b]) => b.some((x) => x) || (nr < RAM && Math.floor(nr * PAGE / CHUNK) in chunks));
  const names = [];
  for (let k = 0; k < useful.length; k += 512) {
    const part = useful.slice(k, k + 512);
    names.push(await keep(Buffer.concat([Uint32Array.of(part.length, ...part.map((p) => p[0])), ...part.map((p) => p[1])].map((a) => Buffer.from(a.buffer, a.byteOffset, a.byteLength)))));
  }
  const total = names.reduce((n, c) => n + statSync(`${out}disk/${c}.bin`).size, 0);
  console.log(`prepared machine with ${ramMb} MB: ${useful.filter(([nr]) => nr >= RAM).length} pages of memory and ${useful.filter(([nr]) => nr < RAM).length} of disk, ${(total / 1e6).toFixed(1)} MB to download`);
  return { now: m.now(), state: await keep(m.saveState()), chunks: names, screen };
}
const start = {};
for (const ramMb of [512, 256]) start[ramMb] = await prepare(ramMb); // computers, phones
writeFileSync(`${out}disk.json`, JSON.stringify({ size, chunk: CHUNK, boot, start, chunks }));

if (process.argv.includes('--prune')) for (const f of readdirSync(`${out}disk`)) if (!wanted.has(f)) rmSync(`${out}disk/${f}`);
// The version without a server: the worker's modules become one script inside offline.js.
const local = `${root}dist-local/`;
if (process.argv.includes('--prune')) rmSync(local, { recursive: true, force: true });
mkdirSync(`${local}files/disk`, { recursive: true });
const module = (f) => readFileSync(`${root}web/${f}`, 'utf8').replace(/^import .*;$/gm, '').replace(/^export /gm, '');
const prelude = `globalThis.offline = {
  waiting: new Map(),
  file(name) {
    return new Promise((res, rej) => { this.waiting.set(name, [res, rej]); postMessage({ need: name }); });
  },
  received(name, bytes) {
    const [res, rej] = this.waiting.get(name);
    this.waiting.delete(name);
    bytes ? res(bytes) : rej(new Error(\`\${name} is missing\`));
  },
};\n`;
const program = prelude + ['state.mjs', 'disk.mjs', 'machine.mjs', 'worker.mjs'].map((f) => `// ${f}\n${module(f)}`).join('\n');
if (/^\s*(import|export)\b|import\.meta(?!\.url\), options)/m.test(program)) throw new Error('module syntax left in the offline worker');
const page = readFileSync(`${root}web/index.html`, 'utf8');
writeFileSync(`${local}index.html`, page.replace('<!-- offline -->', '<script src="offline.js"></script>'));
writeFileSync(`${local}offline.js`, readFileSync(`${root}web/offline.js`, 'utf8')
  .replace("'WORKER'", () => JSON.stringify(program.replaceAll('import.meta.url', "''"))));
for (const f of ['xterm.js', 'xterm.css', 'xterm-LICENSE.txt', 'NOTICE.txt', 'kernel.config']) cpSync(out + f, local + f);
for (const f of ['core.bin', 'kernel.bin', 'disk.json', ...[...wanted].map((c) => `disk/${c}`)]) {
  writeFileSync(`${local}files/${f}.js`, `file('${f}','${readFileSync(out + f).toString('base64')}')`);
}
const localFiles = readdirSync(local, { recursive: true }).map((f) => statSync(local + f)).filter((f) => f.isFile());
console.log(`dist-local/: ${localFiles.length} files, ${(localFiles.reduce((s, f) => s + f.size, 0) / 1e6).toFixed(1)} MB`);

const mb = (files) => (files.reduce((s, f) => s + statSync(out + f).size, 0) / 1e6).toFixed(1);
const files = readdirSync(out, { recursive: true }).filter((f) => statSync(out + f).isFile());
console.log(`dist/: ${files.length} files, ${mb(files)} MB; core ${mb(['core.bin'])} MB, kernel ${mb(['kernel.bin'])} MB`);
console.log(`${wanted.size} chunks, ${mb([...wanted].map((f) => `disk/${f}`))} MB; a boot fetches ${boot.length} of them, ${mb([...new Set(boot.map((n) => `disk/${chunks[n]}.bin`))])} MB`);
process.exit(0);
