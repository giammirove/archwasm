#!/usr/bin/env node
// Assemble the static site in dist/: the page, the emulator, the kernel, and the disk image as
// compressed chunks. Any static web host can serve the result, from any folder.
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

const CHUNK = 256 * 1024;
const root = fileURLToPath(new URL('..', import.meta.url));
const out = `${root}dist/`;
const zip = (b) => promisify(gzip)(b, { level: 9 });
mkdirSync(`${out}disk`, { recursive: true });

for (const f of ['index.html', 'worker.mjs', 'machine.mjs', 'disk.mjs']) cpSync(`${root}web/${f}`, out + f);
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

// Boot once from the chunks to learn which ones the page should fetch ahead.
const load = async (name) => gunzip(new Response(readFileSync(`${out}disk/${name}.bin`)));
const base = chunkedBase({ size, chunk: CHUNK, chunks }, load);
let text = '';
const m = await createMachine({ core, kernel, ramMb: 512, disk: openDisk(base), onConsole: (b) => { text = (text + Buffer.from(b)).slice(-4000); } });
const ran = m.run();
const limit = performance.now() + 300_000;
while (!/login: $/.test(text)) {
  if (performance.now() > limit) throw new Error(`the site does not boot:\n${text}`);
  await new Promise((r) => setTimeout(r, 100));
}
m.input(Buffer.from('root\n'));
await new Promise((r) => setTimeout(r, 8000));
m.stop();
await ran;
const boot = [...base.used];
writeFileSync(`${out}disk.json`, JSON.stringify({ size, chunk: CHUNK, boot, chunks }));

const wanted = new Set(Object.values(chunks).map((c) => `${c}.bin`));
if (process.argv.includes('--prune')) for (const f of readdirSync(`${out}disk`)) if (!wanted.has(f)) rmSync(`${out}disk/${f}`);
const mb = (files) => (files.reduce((s, f) => s + statSync(out + f).size, 0) / 1e6).toFixed(1);
const files = readdirSync(out, { recursive: true }).filter((f) => statSync(out + f).isFile());
console.log(`dist/: ${files.length} files, ${mb(files)} MB; core ${mb(['core.bin'])} MB, kernel ${mb(['kernel.bin'])} MB`);
console.log(`disk: ${wanted.size} chunks, ${mb([...wanted].map((f) => `disk/${f}`))} MB; a boot fetches ${boot.length} of them, ${mb([...new Set(boot.map((n) => `disk/${chunks[n]}.bin`))])} MB`);
process.exit(0);
