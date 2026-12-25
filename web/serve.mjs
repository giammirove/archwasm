#!/usr/bin/env node
// Serve dist/ on this machine only, for trying the site; any static web server will do.
// Usage: serve.mjs [PORT] [FOLDER]   FOLDER serves it below /FOLDER/, as GitHub Pages does.
import { createServer } from 'node:http';
import { readFileSync, readdirSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const dist = fileURLToPath(new URL('../dist/', import.meta.url));
const types = { html: 'text/html', mjs: 'text/javascript', js: 'text/javascript', css: 'text/css', json: 'application/json' };
const [port = 8080, folder] = process.argv.slice(2);
const prefix = folder ? `/${folder}/` : '/';
createServer((req, res) => {
  const { pathname } = new URL(req.url, 'http://localhost');
  const name = pathname.slice(prefix.length) || 'index.html';
  // Only names found by listing the folder are served.
  const ok = pathname.startsWith(prefix) && (readdirSync(dist).includes(name)
    || (name.startsWith('disk/') && /^[0-9a-f]+\.bin$/.test(name.slice(5))));
  let body;
  try { if (ok) body = readFileSync(dist + name); } catch { /* missing or a folder */ }
  if (!body) return res.writeHead(404).end();
  res.writeHead(200, { 'Content-Type': types[name.split('.').pop()] ?? 'application/octet-stream', 'Content-Length': body.length, 'Cache-Control': name.startsWith('disk/') ? 'max-age=31536000, immutable' : 'no-cache' });
  res.end(body);
}).listen(+port, '127.0.0.1', () => console.log(`http://localhost:${port}${prefix}`));
