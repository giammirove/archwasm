#!/usr/bin/env node
// Boot the page in headless Chromium and run shell commands in the guest.
// Usage: node web/browser-test.mjs [--local] [SCREENSHOT.png]   (needs Node 22+ for WebSocket)
// --local opens dist-local/ from disk instead of serving dist/.
import { spawn } from 'node:child_process';
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('..', import.meta.url));
const port = 8099;
const local = process.argv.includes('--local');
if (local) process.argv.splice(process.argv.indexOf('--local'), 1);
const profile = mkdtempSync(`${root}build/tmp/chromium-`);
const server = spawn(process.execPath, [`${root}web/serve.mjs`, String(port), 'arch'], { stdio: 'inherit' });
let chrome;
const launch = () => spawn('chromium', ['--headless=new', '--remote-debugging-port=0', `--user-data-dir=${profile}`,
  // Chromium's sandbox does not work for root, as in a container.
  ...(process.getuid() ? [] : ['--no-sandbox']), '--no-first-run', '--window-size=900,700', 'about:blank'], { stdio: ['ignore', 'ignore', 'pipe'] });
const done = (code) => {
  server.kill();
  chrome.on('exit', () => { rmSync(profile, { recursive: true, force: true }); process.exit(code); });
  chrome.kill();
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
try {
  let cdp;
  const connect = async () => {
    chrome = launch();
    const base = await new Promise((res, rej) => {
      let s = '';
      chrome.stderr.on('data', (d) => { const m = /ws:\/\/([^/\s]+)\//.exec(s += d); if (m) res(m[1]); });
      chrome.on('exit', () => rej(new Error(`chromium exited: ${s.slice(-500)}`)));
      setTimeout(() => rej(new Error('chromium did not start')), 30000);
    });
    const page = (await (await fetch(`http://${base}/json`)).json()).find((t) => t.type === 'page');
    const ws = new WebSocket(page.webSocketDebuggerUrl);
    await new Promise((r) => { ws.onopen = r; });
    let id = 0;
    const waiting = new Map();
    ws.onmessage = ({ data }) => {
      const m = JSON.parse(data);
      if (m.id) { waiting.get(m.id)(m); waiting.delete(m.id); }
      else if (m.method === 'Runtime.exceptionThrown') console.log('page exception:', m.params.exceptionDetails.exception?.description);
    };
    cdp = (method, params = {}) => new Promise((r) => { waiting.set(++id, r); ws.send(JSON.stringify({ id, method, params })); });
    await cdp('Runtime.enable');
  };
  await connect();
  const js = async (expression) => {
    const { result } = await cdp('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
    if (result.exceptionDetails) throw new Error(`in the page: ${result.exceptionDetails.exception?.description}`);
    return result.result.value;
  };
  const screen = () => js(`(()=>{const b=window.arch?.term.buffer.active; if(!b) return ''; let s=''; for(let i=0;i<b.length;i++) s+=b.getLine(i).translateToString(true)+'\\n'; return s.trimEnd()})()`);
  const until = async (re, ms, what) => {
    const end = performance.now() + ms;
    for (;;) {
      const s = await screen();
      if (re.test(s)) return s;
      if (performance.now() > end) throw new Error(`timed out waiting for ${what}; status: ${await js("document.getElementById('status')?.textContent")}\n${s.slice(-1500)}`);
      await sleep(50);
    }
  };
  const status = () => js("document.getElementById('status').textContent");
  const run = async (cmd, limit = 90000) => {
    await js(`arch.term.clear(); arch.term.input(${JSON.stringify(`${cmd}; echo EN""D\r`)}); 0`);
    const out = (await until(/^END$/m, limit, cmd)).split('\n').slice(1).filter((l) => l !== 'END').join('\n');
    console.log(out);
    return out;
  };
  const type = (s) => js(`arch.term.input(${JSON.stringify(s.replaceAll('\n', '\r'))}); 0`); // as the Enter key
  const login = async (what) => {
    await until(/login: *$/, 180000, `the login prompt ${what}`);
    await type('root\n');
    await until(/root@\w+ \S+# *$/, 90000, `the shell prompt ${what}`);
  };
  const open = (url) => cdp('Page.navigate', { url });
  const url = local ? `file://${root}dist-local/index.html` : `http://localhost:${port}/arch/`;
  const check = (ok, what) => { console.log(`${ok ? 'ok' : 'FAILED'}: ${what}`); if (!ok) failures++; };
  let failures = 0;
  const seconds = (t) => `${((performance.now() - t) / 1000).toFixed(1)} s`;

  let t0 = performance.now();
  await open(url);
  await until(/^\[root@\w+ ~\]# *$/m, 120000, 'the first shell prompt');
  await until(/^\s*\[root@\w+ ~\]# *$/, 60000, 'a clear screen');
  console.log(`first visit: shell after ${seconds(t0)}; page says: ${await status()}`);
  await run('systemctl is-system-running --wait; systemctl --failed --no-legend; date; stty size; free -m | head -2');
  await type('clear; head -1 > /tmp/answer; echo got $(cat /tmp/answer).\n');
  await sleep(1000);
  await type('Yes\n');
  await sleep(2000);
  check(/^got Yes\.$/m.test(await screen()), 'programs understand the Enter key');
  await type('\x03');
  await run('time pacman -Sy --noconfirm --noprogressbar tree', 300000);

  console.log('--- reload with programs running');
  await type('clear; SECRET=kept; sleep 1234 & cat > /dev/shm/in-memory <<< volatile; echo marker > /root/note\n');
  await sleep(500);
  await type('for i in $(seq 100000); do echo count $i; sleep 0.2; done\n');
  await until(/count 12$/m, 60000, 'the counter');
  // IndexedDB cannot be written while the page goes away, so there the last seconds are lost.
  if (local) await sleep(8000);
  const before = +/count (\d+)\s*$/.exec(await screen())[1];
  t0 = performance.now();
  await cdp('Page.reload');
  await sleep(300);
  await until(new RegExp(`count ${before + 5}$`, 'm'), 60000, 'the counter to go on');
  console.log(`counting again after ${seconds(t0)}; page says: ${await status()}`);
  const s = await screen();
  check(s.includes(`count ${before - 1}\n`), 'earlier output is still on the screen');
  const numbers = [...s.matchAll(/^count (\d+)$/gm)].map((m) => +m[1]);
  check(numbers.every((n, k) => !k || n === numbers[k - 1] + 1), 'the counter went on without a gap');
  await type('\x03');
  await sleep(1000);
  const out = await run('echo $SECRET; cat /dev/shm/in-memory /root/note; jobs; tree --version');
  check(/kept\nvolatile\nmarker/.test(out) && /sleep 1234/.test(out) && /tree v/.test(out), 'shell, programs, memory and files are as before');
  await run('curl -sI http://mirror.lcarilla.de/archlinux/core/os/x86_64/core.db | head -1; date; systemctl is-system-running');

  console.log('--- the browser dies');
  await run('echo survives > /root/late; sync');
  chrome.kill('SIGKILL');
  await sleep(2000);
  await connect();
  await open(url);
  await sleep(1000);
  for (let k = 0; k < 120 && !/continued/.test(await status()); k++) await sleep(500);
  await until(/# *$/, 60000, 'the machine after a crash');
  console.log('page says:', await status());
  check(/survives/.test(await run('cat /root/late; echo $SECRET')), 'a synced file survives');

  console.log('--- reboot, and a reload during it');
  await js('arch.term.clear(); 0');
  await type('reboot\n');
  await sleep(6000);
  await cdp('Page.reload');
  await login('after rebooting');
  check(/survives[^]*tree 2/.test(await run('cat /root/late; pacman -Q tree; systemctl is-system-running --wait')), 'files are there after a reboot');

  console.log('--- the restart button, then power-off, then the erase button');
  await js("window.confirm = () => true; document.getElementById('restart').click(); 0");
  await sleep(3000);
  await login('after a restart');
  check(/survives/.test(await run('cat /root/late')), 'files are there after a restart');
  await type('poweroff\n');
  for (let k = 0; k < 120 && !/powered off/.test(await status()); k++) await sleep(500);
  console.log('page says:', await status());
  await cdp('Page.reload');
  await sleep(1000);
  await login('after power-off');
  check(/survives/.test(await run('cat /root/late')), 'files are there after power-off');
  await js("window.confirm = () => true; document.getElementById('erase').click(); 0");
  await sleep(3000);
  t0 = performance.now();
  await until(/^\s*\[root@\w+ ~\]# *$/, 60000, 'a new shell');
  check(/^0$/m.test(await run('ls /root | wc -l')), 'erasing gives a new machine');
  console.log('storage used, MB:', await js("navigator.storage.estimate().then((e) => Math.round(e.usage / 1e6))"));
  if (process.argv[2]) {
    const shot = await cdp('Page.captureScreenshot', { format: 'png' });
    writeFileSync(process.argv[2], Buffer.from(shot.result.data, 'base64'));
  }
  console.log(failures ? `${failures} FAILED` : 'all passed');
  done(failures ? 1 : 0);
} catch (e) {
  console.error(e.message);
  done(1);
}
