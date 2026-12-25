// Use an uncompressed image file as the base of a disk, in Node.
import { openSync, readSync, fstatSync } from 'node:fs';

export function fileBase(path) {
  const fd = openSync(path, 'r');
  return {
    size: fstatSync(fd).size,
    ready: () => true,
    read: (off, out) => readSync(fd, out, 0, out.length, off) === out.length,
  };
}
