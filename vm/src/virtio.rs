//! virtio-mmio (version 2) transport with a block or network device behind it.

use crate::devices::Host;
use crate::mem::Mem;
use crate::net::{Net, GUEST_MAC};

const QUEUE_MAX: u16 = 256;

#[derive(Default, Clone)]
struct Queue {
    num: u16,
    ready: bool,
    desc: u64,
    avail: u64,
    used: u64,
    last: u16,
}

pub struct Virtio {
    device_id: u32,
    features: u64,
    config: Vec<u8>,
    feat_sel: u32,
    status: u32,
    isr: u32,
    sel: usize,
    q: Vec<Queue>,
    /// Disk requests whose data the host is still fetching.
    waiting: Vec<u16>,
    /// When to report the network link as up again.
    link_up_at: Option<u64>,
    /// Present in network devices, whose queues are receive (0) and transmit (1).
    pub net: Option<Net>,
}

struct Desc {
    addr: u64,
    len: u32,
    write: bool,
}

crate::fields!(Queue: num ready desc avail used last);
crate::fields!(Virtio: config feat_sel status isr sel q waiting link_up_at);

impl Queue {
    /// Take the next buffer the guest made available: the index of its first descriptor.
    fn pop(&mut self, mem: &Mem) -> Option<u16> {
        if !self.ready || self.num == 0 || self.last == mem.r16(self.avail + 2) {
            return None;
        }
        let head = mem.r16(self.avail + 4 + (self.last % self.num) as u64 * 2);
        self.last = self.last.wrapping_add(1);
        Some(head)
    }

    fn chain(&self, mem: &Mem, head: u16) -> Vec<Desc> {
        let mut chain = Vec::new();
        let mut d = head;
        loop {
            let at = self.desc + (d % self.num) as u64 * 16;
            let flags = mem.r16(at + 12);
            chain.push(Desc { addr: mem.r64(at), len: mem.r32(at + 8), write: flags & 2 != 0 });
            if flags & 1 == 0 || chain.len() > self.num as usize {
                return chain;
            }
            d = mem.r16(at + 14);
        }
    }

    /// Hand a buffer back. Returns whether the guest wants an interrupt for it.
    fn push(&self, mem: &mut Mem, head: u16, written: u32) -> bool {
        let used_idx = mem.r16(self.used + 2);
        let e = self.used + 4 + (used_idx % self.num) as u64 * 8;
        mem.w32(e, head as u32);
        mem.w32(e + 4, written);
        mem.w16(self.used + 2, used_idx.wrapping_add(1));
        mem.r16(self.avail) & 1 == 0
    }
}

impl Virtio {
    fn new(device_id: u32, features: u64, config: Vec<u8>, queues: usize, net: Option<Net>) -> Self {
        Virtio {
            device_id,
            features: features | 1 << 32, // VERSION_1
            config,
            feat_sel: 0,
            status: 0,
            isr: 0,
            sel: 0,
            q: vec![Queue::default(); queues],
            waiting: Vec::new(),
            link_up_at: None,
            net,
        }
    }

    pub fn block(sectors: u64) -> Self {
        let mut config = vec![0u8; 64];
        config[0..8].copy_from_slice(&sectors.to_le_bytes());
        config[12..16].copy_from_slice(&(QUEUE_MAX as u32 - 2).to_le_bytes()); // seg_max
        // SEG_MAX, FLUSH.
        Virtio::new(2, 1 << 2 | 1 << 9, config, 1, None)
    }

    pub fn network() -> Self {
        // CSUM, GUEST_CSUM, MAC, GUEST_TSO4, HOST_TSO4, STATUS: neither side computes checksums, and
        // segments of up to 64 KiB cross in one piece.
        let features = 1 | 1 << 1 | 1 << 5 | 1 << 7 | 1 << 11 | 1 << 16;
        let config = [&GUEST_MAC[..], &[1, 0]].concat(); // the link is up
        Virtio::new(1, features, config, 2, Some(Net::default()))
    }

    /// Unplug the network cable for a moment. The guest then looks at the network afresh, and
    /// in particular asks for the time.
    pub fn replug(&mut self, now: u64) {
        self.set_link(false);
        self.link_up_at = Some(now + 300_000_000);
    }
    fn set_link(&mut self, up: bool) {
        self.config[6] = up as u8;
        self.isr |= 2; // configuration changed
    }
    pub fn tick(&mut self, now: u64) {
        if self.link_up_at.is_some_and(|t| t <= now) {
            self.link_up_at = None;
            self.set_link(true);
        }
    }
    pub fn deadline(&self) -> u64 {
        let net = self.net.as_ref().map_or(u64::MAX, |n| n.deadline());
        net.min(self.link_up_at.unwrap_or(u64::MAX))
    }

    pub fn irq(&self) -> bool {
        self.isr != 0
    }

    pub fn read(&self, off: u64, size: u32) -> u64 {
        if off >= 0x100 {
            let at = (off - 0x100) as usize;
            return (0..size as usize)
                .map(|k| (*self.config.get(at + k).unwrap_or(&0) as u64) << (8 * k))
                .sum();
        }
        (match off {
            0x00 => 0x7472_6976,
            0x04 => 2,
            0x08 => self.device_id,
            0x0c => 0x554d_4551,
            0x10 => (self.features >> (self.feat_sel & 1) * 32) as u32,
            0x34 if self.sel < self.q.len() => QUEUE_MAX as u32,
            0x44 => self.q.get(self.sel).is_some_and(|q| q.ready) as u32,
            0x60 => self.isr,
            0x70 => self.status,
            _ => 0,
        }) as u64
    }

    pub fn write(&mut self, off: u64, v: u32, mem: &mut Mem, host: &mut dyn Host) {
        match off {
            0x14 => self.feat_sel = v,
            0x30 => self.sel = v as usize,
            0x50 if self.net.is_some() => self.run_network(v == 1, mem, host),
            0x50 => self.run_block(mem, host),
            0x64 => self.isr &= !v,
            0x70 => {
                self.status = v;
                if v == 0 {
                    self.q.fill(Queue::default());
                    self.waiting.clear();
                    self.isr = 0;
                }
            }
            _ => {
                let Some(q) = self.q.get_mut(self.sel) else { return };
                let lo = |r: &mut u64| *r = *r & !0xffff_ffff | v as u64;
                let hi = |r: &mut u64| *r = *r & 0xffff_ffff | (v as u64) << 32;
                match off {
                    0x38 => q.num = (v as u16).min(QUEUE_MAX),
                    0x44 => q.ready = v & 1 != 0,
                    0x80 => lo(&mut q.desc),
                    0x84 => hi(&mut q.desc),
                    0x90 => lo(&mut q.avail),
                    0x94 => hi(&mut q.avail),
                    0xa0 => lo(&mut q.used),
                    0xa4 => hi(&mut q.used),
                    _ => {}
                }
            }
        }
    }

    /// Process new disk requests and those whose data may have arrived, in any order.
    pub fn run_block(&mut self, mem: &mut Mem, host: &mut dyn Host) {
        let mut todo = std::mem::take(&mut self.waiting);
        todo.extend(std::iter::from_fn(|| self.q[0].pop(mem)));
        for head in todo {
            let chain = self.q[0].chain(mem, head);
            let (off, len) = block_range(&chain, mem);
            let flush = chain.first().is_some_and(|d| mem.r32(d.addr) == FLUSH);
            if flush && !host.disk_flush(head as u32) || len != 0 && !host.disk_ready(off, len, mem.r32(chain[0].addr) == 1) {
                self.waiting.push(head);
                continue;
            }
            let written = block_request(&chain, mem, host);
            self.isr |= self.q[0].push(mem, head, written) as u32;
        }
    }

    /// Process sent frames if `sent`, then hand over whatever is waiting for the guest.
    pub fn run_network(&mut self, sent: bool, mem: &mut Mem, host: &mut dyn Host) {
        let Some(net) = &mut self.net else { return };
        if sent {
            let now = host.now_ns();
            while let Some(head) = self.q[1].pop(mem) {
                let chain = self.q[1].chain(mem, head);
                let mut frame = Vec::new();
                for d in chain.iter().filter(|d| !d.write && d.len < 1 << 17) {
                    frame.extend(mem.slice(d.addr, d.len as usize).unwrap_or(&[]));
                }
                if frame.len() > NET_HEADER {
                    net.receive(&frame[NET_HEADER..], now, host);
                }
                self.isr |= self.q[1].push(mem, head, 0) as u32;
            }
        }
        while !net.frames.is_empty() {
            let Some(head) = self.q[0].pop(mem) else { break };
            let chain = self.q[0].chain(mem, head);
            let f = net.frames.pop_front().unwrap();
            let mut b = vec![0u8; NET_HEADER];
            b[0] = 2; // DATA_VALID
            if f.mss != 0 {
                b[1] = 1; // TCPv4 segments, 54 bytes of headers
                b[2] = 54;
                b[4..6].copy_from_slice(&f.mss.to_le_bytes());
            }
            b[10] = 1; // one buffer
            b.extend(f.bytes);
            let mut at = 0;
            for d in chain.iter().filter(|d| d.write) {
                let n = (d.len as usize).min(b.len() - at);
                if let Some(s) = mem.slice_mut(d.addr, n) {
                    s.copy_from_slice(&b[at..at + n]);
                }
                at += n;
            }
            self.isr |= self.q[0].push(mem, head, at as u32) as u32;
        }
    }
}

const NET_HEADER: usize = 12;
const FLUSH: u32 = 4;

/// The disk range a request touches; empty unless it reads or writes.
fn block_range(chain: &[Desc], mem: &Mem) -> (u64, u64) {
    if chain.len() < 3 || mem.r32(chain[0].addr) > 1 {
        return (0, 0);
    }
    let len = chain[1..chain.len() - 1].iter().map(|d| d.len as u64).sum();
    (mem.r64(chain[0].addr + 8).wrapping_mul(512), len)
}

fn block_request(chain: &[Desc], mem: &mut Mem, host: &mut dyn Host) -> u32 {
    let (Some(head), Some(tail)) = (chain.first(), chain.last()) else { return 0 };
    let kind = mem.r32(head.addr);
    let mut off = mem.r64(head.addr + 8).wrapping_mul(512);
    let mut written = 1;
    let mut ok = true;
    for d in chain.get(1..chain.len() - 1).unwrap_or(&[]) {
        let n = d.len as usize;
        match kind {
            0 if d.write => {
                ok &= mem.slice_mut(d.addr, n).is_some_and(|b| host.disk_read(off, b));
                written += d.len;
            }
            1 => ok &= mem.slice(d.addr, n).is_some_and(|b| host.disk_write(off, b)),
            8 => {
                let id = b"archwasm";
                if let Some(b) = mem.slice_mut(d.addr, n) {
                    b.fill(0);
                    let k = id.len().min(n);
                    b[..k].copy_from_slice(&id[..k]);
                }
                written += d.len;
            }
            FLUSH => {}
            _ => ok = false,
        }
        off = off.wrapping_add(n as u64);
    }
    mem.w8(tail.addr, if ok { 0 } else { 1 });
    written
}
