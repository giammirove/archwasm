#!/usr/bin/env node
// Run Arch Linux in Node: node web/node.mjs [--append "extra kernel args"] [--ram MB]
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { createMachine } from './machine.mjs';
import { openDisk } from './disk.mjs';
import { fileBase } from './node-disk.mjs';

const root = fileURLToPath(new URL('..', import.meta.url));
const opt = (name, def) => {
  const k = process.argv.indexOf(`--${name}`);
  return k < 0 ? def : process.argv[k + 1];
};
const disk = openDisk(fileBase(opt('disk', `${root}build/arch.ext4`)));
let m;
const start = async () => {
  m = await createMachine({
    core: readFileSync(`${root}target/wasm32-unknown-unknown/release/archwasm.wasm`),
    kernel: readFileSync(opt('kernel', `${root}build/kernel/vmlinux`)),
    append: opt('append', ''),
    ramMb: +opt('ram', 512),
    jit: !process.argv.includes('--no-jit'),
    disk,
    onConsole: (b) => process.stdout.write(b),
  });
  return m.run();
};
if (process.stdin.isTTY) process.stdin.setRawMode(true);
process.stdin.on('data', (b) => {
  if (b.length === 1 && b[0] === 0x1d) process.exit(0); // Ctrl-]
  m?.input(b);
});
if (process.argv.includes('--stats')) process.on('exit', () => console.error('\n', m.stats()));
while (await start() === 'reboot');
process.exit(0);
