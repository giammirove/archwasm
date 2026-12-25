#!/usr/bin/env node
// Boot Arch with systemd, log in on the serial console and report the system's state.
// Usage: node web/boot-test.mjs [--log FILE] [COMMAND...]
import { readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { createMachine } from './machine.mjs';
import { openDisk } from './disk.mjs';
import { fileBase } from './node-disk.mjs';

const root = fileURLToPath(new URL('..', import.meta.url));
const args = process.argv.slice(2);
const log = args[0] === '--log' ? args.splice(0, 2)[1] : null;
const t0 = performance.now();
const secs = () => ((performance.now() - t0) / 1000).toFixed(1);
let text = '', raw = '';
const decode = new TextDecoder();
const m = await createMachine({
  core: readFileSync(process.env.CORE ?? `${root}target/wasm32-unknown-unknown/release/archwasm.wasm`),
  kernel: readFileSync(process.env.KERNEL ?? `${root}build/kernel/vmlinux`),
  ramMb: 512,
  disk: openDisk(fileBase(process.env.DISK ?? `${root}build/arch.ext4`)),
  onConsole: (b) => {
    const s = decode.decode(b, { stream: true });
    raw += s;
    text += s;
    text = text.replace(/\x1b\][^\x07\x1b]*(\x07|\x1b\\)|\x1b\[[0-9;?!]*[a-zA-Z]|\r/g, '');
  },
});
const finish = (code) => { if (log) writeFileSync(log, raw); process.exit(code); };
const expect = async (re, limit, what) => {
  const end = performance.now() + limit * 1000;
  while (!re.test(text)) {
    if (performance.now() > end) {
      console.log(`timed out waiting for ${what}; last output:\n${text.slice(-2500)}`);
      finish(1);
    }
    await new Promise((r) => setTimeout(r, 50));
  }
};
const send = (s) => { text = ''; m.input(new TextEncoder().encode(s)); };
const run = async (cmd, limit = 120) => {
  send(`${cmd}; echo EN""D\n`);
  await expect(/^END$/m, limit, cmd);
  return text.slice(text.indexOf('\n') + 1, text.lastIndexOf('\nEND') + 1).trim();
};
m.run().then((how) => { console.log(`[${secs()} s] machine stopped: ${how}`); finish(0); });
await expect(/login: $/, 240, 'the login prompt');
console.log(`[${secs()} s] login prompt`);
if (process.env.STATS) console.log(m.stats());
send('root\n');
await expect(/[#$] $/, 60, 'a root shell');
console.log(`[${secs()} s] logged in as root`);
if (process.env.STATS) console.log(m.stats(), m.events());
for (const c of args.length ? args : [
  'stty cols 150; export SYSTEMD_PAGER= SYSTEMD_COLORS=0; systemctl is-system-running --wait',
  'systemctl --failed --no-legend',
  'systemd-analyze', 'systemd-analyze blame | head -12',
  'journalctl -b -p warning --no-pager -o cat | sort | uniq -c | sort -rn | head -30',
  'free -m; ps ax | wc -l; uname -r']) console.log(`\n$ ${c}\n${await run(c, 240)}`);
send('poweroff\n');
await new Promise((r) => setTimeout(r, 60000));
console.log(`did not power off within 60 s:\n${text.slice(-1500)}`);
finish(1);
