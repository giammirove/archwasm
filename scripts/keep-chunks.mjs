#!/usr/bin/env node
// Copy into dist/ the disk chunks of earlier images that the live site still serves: machines
// saved in browsers refer to them. Needed when dist/ was built from nothing.
// Usage: node scripts/keep-chunks.mjs https://USER.github.io/REPOSITORY/
import { createHash } from 'node:crypto';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { gunzipSync } from 'node:zlib';

const site = process.argv[2];
const dist = fileURLToPath(new URL('../dist/', import.meta.url));

/** Fetch a file; null if it does not exist. Anything else that goes wrong stops the build. */
async function get(path) {
  for (let tries = 1; ; tries++) {
    try {
      const r = await fetch(new URL(path, site));
      if (r.status === 404) return null;
      if (!r.ok) throw new Error(`${path}: HTTP ${r.status}`);
      return Buffer.from(await r.arrayBuffer());
    } catch (e) {
      if (tries === 5) throw e;
      await new Promise((r) => setTimeout(r, 500 << tries));
    }
  }
}

const names = (manifest) => Object.values(manifest.chunks);
const live = await get('disk.json');
const kept = new Set(names(JSON.parse(readFileSync(`${dist}disk.json`))));
if (live) {
  for (const name of [...names(JSON.parse(live)), ...JSON.parse(await get('kept.json') ?? '[]')]) {
    if (!/^[0-9a-f]{24}$/.test(name)) throw new Error(`not a chunk: ${name}`);
    kept.add(name);
  }
}
const missing = [...kept].filter((name) => !existsSync(`${dist}disk/${name}.bin`));
const count = missing.length;
await Promise.all(Array.from({ length: 16 }, async () => {
  for (let name; (name = missing.pop());) {
    const b = await get(`disk/${name}.bin`);
    if (!b) throw new Error(`the live site lacks chunk ${name}`);
    if (!createHash('sha256').update(gunzipSync(b)).digest('hex').startsWith(name)) throw new Error(`chunk ${name} is damaged`);
    writeFileSync(`${dist}disk/${name}.bin`, b);
  }
}));
writeFileSync(`${dist}kept.json`, JSON.stringify([...kept]));
console.log(live ? `${kept.size} disk chunks, ${count} of them fetched from the live site` : 'there is no live site yet');
