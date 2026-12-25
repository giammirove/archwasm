//! Native debugging build of the machine (the wasm build is the product).
//! Usage: native VMLINUX DISK CMDLINE [MEM_MB] ; the disk image is never modified.
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};
use vm::{boot, cpu::Cpu, devices::*, mem::Mem, run::*};

struct NativeHost {
    t0: Instant,
    disk: std::fs::File,
    overlay: HashMap<u64, Box<[u8; 512]>>,
    seed: u64,
}
impl Host for NativeHost {
    fn now_ns(&mut self) -> u64 { self.t0.elapsed().as_nanos() as u64 }
    fn unix_ms(&mut self) -> u64 {
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64
    }
    fn random(&mut self) -> u64 {
        self.seed = self.seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (self.seed ^ self.seed >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z ^ z >> 27
    }
    fn console(&mut self, b: &[u8]) {
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(b).and_then(|_| o.flush());
    }
    fn disk_sectors(&mut self) -> u64 { self.disk.metadata().unwrap().len() / 512 }
    fn disk_read(&mut self, off: u64, buf: &mut [u8]) -> bool {
        if self.disk.read_exact_at(buf, off).is_err() { return false }
        for (k, s) in buf.chunks_mut(512).enumerate() {
            if let Some(o) = self.overlay.get(&(off / 512 + k as u64)) {
                s.copy_from_slice(&o[..s.len()]);
            }
        }
        true
    }
    fn disk_write(&mut self, off: u64, buf: &[u8]) -> bool {
        for (k, s) in buf.chunks_exact(512).enumerate() {
            self.overlay.insert(off / 512 + k as u64, Box::new(s.try_into().unwrap()));
        }
        true
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let kernel = std::fs::read(&a[1]).unwrap();
    let mb: u64 = a.get(4).map_or(512, |s| s.parse().unwrap());
    let host = NativeHost {
        t0: Instant::now(),
        disk: std::fs::File::open(&a[2]).unwrap(),
        overlay: HashMap::new(),
        seed: SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos() as u64,
    };
    let mut c = Cpu::new(Mem::new(mb << 20), Box::new(Machine::new(Box::new(host))));
    boot::load(&mut c, &kernel, &a[3]).unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut b = [0u8; 256];
        while let Ok(n @ 1..) = std::io::stdin().read(&mut b) {
            if tx.send(b[..n].to_vec()).is_err() { break }
        }
    });
    let mut cache = BlockCache::new();
    let trace = std::env::var_os("TRACE").is_some();
    let mut last = Instant::now();
    while c.bus.shutdown() == 0 {
        while let Ok(b) = rx.try_recv() {
            // With the `profile` feature: ^A clears the instruction counts, ^B prints them.
            match b[0] {
                1 => cache.entry_rips.clear(),
                2 => cache.entry_rips.iter().for_each(|(k, n)| eprintln!("@{:x} {n}", k.0)),
                _ => c.bus.input(&b),
            }
        }
        c.bus.service(&mut c.mem);
        if c.run(&mut cache, 20_000) == Stop::Halted {
            let (now, next) = (c.bus.now_ns(), c.bus.next_event_ns());
            std::thread::sleep(Duration::from_nanos(next.saturating_sub(now).min(5_000_000)));
        }
        if trace && last.elapsed().as_secs() >= 2 {
            last = Instant::now();
            eprintln!("{}", c.dump());
        }
    }
}
