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
const chrome = spawn('chromium', ['--headless=new', '--remote-debugging-port=0', `--user-data-dir=${profile}`,
  '--no-first-run', '--window-size=900,700', 'about:blank'], { stdio: ['ignore', 'ignore', 'pipe'] });
const done = (code) => {
  server.kill();
  chrome.on('exit', () => { rmSync(profile, { recursive: true, force: true }); process.exit(code); });
  chrome.kill();
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
try {
  const base = await new Promise((res, rej) => {
    let s = '';
    chrome.stderr.on('data', (d) => { const m = /ws:\/\/([^/\s]+)\//.exec(s += d); if (m) res(m[1]); });
    chrome.on('exit', () => rej(new Error(`chromium exited: ${s.slice(-500)}`)));
    setTimeout(() => rej(new Error('chromium did not start')), 15000);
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
  const cdp = (method, params = {}) => new Promise((r) => { waiting.set(++id, r); ws.send(JSON.stringify({ id, method, params })); });
  const js = async (expression) => (await cdp('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true })).result.result.value;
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
  await cdp('Runtime.enable');
  const t0 = performance.now();
  await cdp('Page.navigate', { url: local ? `file://${root}dist-local/index.html` : `http://localhost:${port}/arch/` });
  await until(/login: *$/, 180000, 'the login prompt');
  console.log(`page load to login prompt: ${((performance.now() - t0) / 1000).toFixed(2)} s`);
  await js(`arch.term.input('root\\n'); 0`);
  await until(/root@\w+ \S+# *$/, 90000, 'the shell prompt');
  console.log(`page load to shell prompt: ${((performance.now() - t0) / 1000).toFixed(2)} s`);
  const run = async (cmd, limit = 90000) => {
    await js(`arch.term.clear(); arch.term.input(${JSON.stringify(`${cmd}; echo EN""D\n`)}); 0`);
    console.log((await until(/^END$/m, limit, cmd)).split('\n').slice(1).filter((l) => l !== 'END').join('\n'));
  };
  const status = () => js("document.getElementById('status').textContent");
  console.log('page says:', await status());
  const login = async (what) => {
    await until(/login: *$/, 180000, `the login prompt ${what}`);
    await js(`arch.term.input('root\\n'); 0`);
    await until(/root@\w+ \S+# *$/, 90000, `the shell prompt ${what}`);
  };
  await run('systemctl is-system-running --wait; systemctl --failed --no-legend');
  await run('time (seq 1 300000 | sort -r | md5sum)');
  await run('curl -sS -m 20 http://archlinux.org/; curl -sS -m 5 https://archlinux.org/');
  await run('time pacman -Sy --noconfirm --noprogressbar fastfetch git', 300000);
  await run('sha256sum /usr/bin/git');
  await js(`arch.term.clear(); arch.term.input('reboot\\n'); 0`);
  await login('after a reboot');
  await run('pacman -Q git; echo kept > /root/note; sync; echo unsynced > /root/late');
  console.log('--- reloading the page without shutting down');
  await cdp('Page.reload');
  await sleep(2000);
  await login('after reloading the page');
  console.log('page says:', await status());
  await run('systemctl is-system-running --wait; cat /root/note; pacman -Qkk git 2>&1 | tail -1; sha256sum /usr/bin/git; dmesg | grep -i ext4; ls /lost+found | wc -l');
  console.log('storage used, MB:', await js("navigator.storage.estimate().then((e) => Math.round(e.usage / 1e6))"));
  if (process.argv[2]) {
    const shot = await cdp('Page.captureScreenshot', { format: 'png' });
    writeFileSync(process.argv[2], Buffer.from(shot.result.data, 'base64'));
  }
  console.log('--- erasing the saved disk');
  await js("window.confirm = () => true; document.getElementById('reset').click(); 0");
  await sleep(3000);
  await login('after erasing the disk');
  await run('ls /root | wc -l; pacman -Q git');
  done(0);
} catch (e) {
  console.error(e.message);
  done(1);
}
