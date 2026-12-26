#!/usr/bin/env python3
"""Count the guest instructions a command runs, by kernel function.
Usage: count.py 'COMMAND' [OPERATIONS] [VMLINUX]   (needs `cargo build --release -p vm --example native --features profile`)"""
import atexit, bisect, collections, os, re, subprocess, sys, threading, time
root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
cmd, ops = sys.argv[1], int(sys.argv[2]) if len(sys.argv) > 2 else 1
kernel = sys.argv[3] if len(sys.argv) > 3 else f'{root}/build/kernel/vmlinux'
p = subprocess.Popen([f'{root}/target/release/examples/native', kernel, f'{root}/build/bench.ext4', 'console=ttyS0 root=/dev/vda rw norandmaps virtio_mmio.device=4K@0xd0000000:5 virtio_mmio.device=4K@0xd0001000:6 quiet init=/bin/bash', '1024'],
                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
atexit.register(p.kill)
out, err = bytearray(), bytearray()
def pump(f, b):
    while d := os.read(f.fileno(), 65536): b.extend(d)
for f, b in ((p.stdout, out), (p.stderr, err)): threading.Thread(target=pump, args=(f, b), daemon=True).start()
def wait(pat, n=180):
    end = time.time() + n
    while not re.search(pat, out):
        if time.time() > end or p.poll() is not None: sys.exit(f'no {pat}: {out[-800:]} {err[-800:]}')
        time.sleep(.05)
def send(b): p.stdin.write(b); p.stdin.flush(); time.sleep(.3)
wait(rb'# $'); send(b'mount -t proc proc /proc; ' + cmd.encode() + b'; echo WA""RM\n'); wait(b'WARM'); time.sleep(.5)
send(b'\x01'); send(cmd.encode() + b'; echo DO""NE\n'); wait(b'DONE'); send(b'\x02'); time.sleep(2); p.kill()
syms = sorted((int(a, 16), n) for a, t, n in (l.split()[:3] for l in subprocess.check_output(['nm', kernel], text=True).splitlines() if len(l.split()) == 3) if t in 'tT')
keys, c = [s[0] for s in syms], collections.Counter()
for a, n in re.findall(r'@(\w+) (\d+)', err.decode()):
    a = int(a, 16)
    c['[user]' if a >> 63 == 0 else syms[bisect.bisect_right(keys, a) - 1][1]] += int(n)
t = sum(c.values()); print(out[out.find(b'WARM'):].decode()[-300:]); print(f'{t / ops:.0f} instructions per operation')
for k, v in c.most_common(45): print(f'{100 * v / t:5.1f}% {v / ops:9.0f} {k}')
