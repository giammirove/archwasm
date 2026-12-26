//! Runs instruction encodings through the compiler and the interpreter from identical random
//! state and compares the outcome.

use super::*;
use vm::cpu::{Bus, CS};
use vm::decode::*;
use vm::flags::*;

struct NoBus;
impl Bus for NoBus {
    fn mmio_read(&mut self, _: &mut Mem, _: u64, _: u32) -> u64 { 0 }
    fn mmio_write(&mut self, _: &mut Mem, _: u64, _: u32, _: u64) {}
    fn io_read(&mut self, _: u16, _: u32) -> u32 { 0 }
    fn io_write(&mut self, _: u16, _: u32, _: u32) {}
    fn poll(&mut self) -> bool { false }
    fn next_event_ns(&mut self) -> u64 { 0 }
    fn irq_ack(&mut self) -> Option<u8> { None }
    fn now_ns(&mut self) -> u64 { 0 }
    fn random(&mut self) -> u64 { 0 }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn value(&mut self) -> u64 {
        let r = self.next();
        match self.next() % 9 {
            0 => 0,
            1 => !0,
            2 => 1 << (r % 64),
            3 => (1u64 << (r % 64)).wrapping_sub(1),
            4 => r & 0xff,
            5 => r as i32 as u64,
            6 => ((r as i16) as f64 / 2.0).to_bits(),
            7 => (((r as i16) as f32 / 4.0).to_bits() as u64) << 32 | ((r >> 16) as i16 as f32).to_bits() as u64,
            _ => r,
        }
    }
}

/// Results that legitimately differ (NaN payloads, undefined flags) and could steer a loop.
fn inexact(i: &Insn) -> bool {
    matches!(i.op, 0xd8..=0xdf | 0x1a3 | 0x1ab | 0x1b3 | 0x1bb | 0x1ba | 0x12a..=0x12f | 0x151..=0x153 | 0x158..=0x15f
        | 0x17c | 0x17d | 0x1c2 | 0x1d0 | 0x1e6)
        || i.op >= 0x200
}

const DATA: u64 = 0x1000_0000;
const CODE: u64 = 0x2000_0000;
/// Loop iterations before a region must give up control.
const FUEL: i32 = 4;

fn dump(c: &Cpu) -> (Vec<u64>, [u128; 16], u64) {
    let mut r = c.regs.to_vec();
    r.push(c.rip);
    (r, c.xmm, c.arith_flags())
}

/// Input: repeated `len, bytes`. Each entry is a short straight-line instruction sequence.
/// With `looped`, each is followed by a conditional jump back to its start, which also
/// exercises faults in later iterations.
///
/// # Safety
/// `p` must come from `alloc(n)`; must not be mixed with a running machine.
#[no_mangle]
pub unsafe extern "C" fn selftest(p: *mut u8, n: usize, rounds: u32, looped: u32) -> u32 {
    std::panic::set_hook(Box::new(|p| {
        let s = p.to_string();
        log(s.as_ptr(), s.len());
    }));
    let list = Box::from_raw(std::ptr::slice_from_raw_parts_mut(p, n));
    let mut c = Cpu::new(Mem::new(0x80000), Box::new(NoBus));
    CPU = &mut *c;
    helpers::HOLD_FAULTS = true;
    c.mem.w64(0x1000, 0x2007);
    c.mem.w64(0x2000, 0x3007);
    c.mem.w64(0x3000 + (DATA >> 21 & 511) * 8, 0x4007);
    c.mem.w64(0x3000 + (CODE >> 21 & 511) * 8, 0x5007);
    for p in 0..4 {
        c.mem.w64(0x4000 + p * 8, 0x10007 + p * 4096);
    }
    c.mem.w64(0x5000, 0x20007);
    c.cr3 = 0x1000;
    c.cr0 = 0x8001_0033;
    c.sel[CS] = 0x33;
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut bad = 0;
    let mut at = 0;
    while at < n {
        let len = list[at] as usize;
        let code = &list[at + 1..at + 1 + len];
        at += 1 + len;
        // Sequence, then INT3 so that the region ends through the dispatcher's fallback.
        c.mem.slice_mut(0x20000, 4096).unwrap().fill(0xf4);
        c.mem.slice_mut(0x20000, len).unwrap().copy_from_slice(code);
        let mut tail = len as u64;
        let mut back = None;
        if looped != 0 {
            let mut j = [0x0f, 0x80 | (rng.next() & 15) as u8, 0, 0, 0, 0];
            j[2..].copy_from_slice(&(-(len as i32 + 6)).to_le_bytes());
            c.mem.slice_mut(0x20000 + tail, 6).unwrap().copy_from_slice(&j);
            back = decode(&j).ok();
            tail += 6;
        }
        // JMP to an unmapped address: a clean region exit.
        c.mem.slice_mut(0x20000 + tail, 5).unwrap().copy_from_slice(&[0xe9, 0, 0, 0, 0x10]);
        let end = CODE + tail + 5 + 0x1000_0000;
        let mut insns = vec![];
        let mut o = 0;
        while o < len {
            let i = decode(&code[o..]).unwrap();
            o += i.len as usize;
            insns.push(i);
        }
        if looped != 0 && insns.iter().any(inexact) {
            continue;
        }
        c.tlb.flush();
        let region = vm::region::discover(&mut c, CODE, &Default::default()).unwrap();
        let out = vm::jit::compile(&region, &mut *c, true, &Default::default());
        let module = vm::jit::link(&[&out.func]);
        let func = compile(module.as_ptr(), module.len(), 1);
        let f: extern "C" fn(i32) -> i32 = std::mem::transmute(func as usize);
        for _ in 0..rounds {
            let mut regs: [u64; 16] = std::array::from_fn(|_| rng.value());
            let mid = DATA + 0x2000 + rng.next() % 64 * 16;
            regs[4] = DATA + 0x1000;
            for i in &insns {
                if !i.rm_is_reg && i.base != NOREG && i.base != RIP && i.base != 4 {
                    if i.index != NOREG {
                        regs[i.index as usize] = rng.next() % 32;
                    }
                    let idx = if i.index != NOREG { regs[i.index as usize] << i.scale } else { 0 };
                    regs[i.base as usize] = mid.wrapping_sub(i.disp as u64).wrapping_sub(idx);
                }
            }
            let xmm = std::array::from_fn(|_| rng.value() as u128 | (rng.value() as u128) << 64);
            let flags = rng.next() & ARITH;
            let data: Vec<u8> = (0..0x800).flat_map(|_| rng.value().to_le_bytes()).collect();
            let mut result = vec![];
            let mut faulted = false;
            let mut unaligned = false;
            for pass in 0..2 {
                c.mem.slice_mut(0x10000, 0x4000).unwrap().copy_from_slice(&data);
                c.regs = regs;
                c.xmm = xmm;
                c.set_eflags(flags | 0x202);
                c.rip = CODE;
                c.jit_fault = 0;
                c.fpu.reset();
                let mut fault = false;
                if pass == 0 {
                    'run: for _ in 0..FUEL {
                        for i in &insns {
                            let at = c.rip;
                            c.rip += i.len as u64;
                            if let Err(e) = c.exec(i) {
                                // Compiled code does not check SSE operand alignment.
                                unaligned = e.vec == 13;
                                c.rip = at;
                                fault = true;
                                break 'run;
                            }
                        }
                        match &back {
                            Some(j) => {
                                c.rip += j.len as u64;
                                let _ = c.exec(j);
                            }
                            None => c.rip = end,
                        }
                        if c.rip != CODE {
                            c.rip = end;
                            break;
                        }
                    }
                    if unaligned || fault && looped == 0 {
                        break;
                    }
                    faulted = fault;
                } else {
                    f(if looped != 0 { FUEL } else { 1 });
                }
                result.push((dump(&c), c.mem.slice(0x10000, 0x4000).unwrap().to_vec()));
            }
            if let [a, b] = &mut result[..] {
                // Flags that the code overwrites later are not materialised for a fault.
                let undefined = if faulted { ARITH } else { 0 } | insns.iter().fold(0, |u, i| match i.op {
                    0x1a3 | 0x1ab | 0x1b3 | 0x1bb | 0x1ba => OF | SF | AF | PF | u,
                    _ => u,
                });
                a.0 .2 &= !undefined;
                b.0 .2 &= !undefined;
                // NaN results may differ in sign and payload.
                let nan = |v: u128| {
                    let w = [v as u64, (v >> 64) as u64];
                    let f = [w[0] as u32, (w[0] >> 32) as u32, w[1] as u32, (w[1] >> 32) as u32];
                    w.iter().any(|x| f64::from_bits(*x).is_nan()) || f.iter().any(|x| f32::from_bits(*x).is_nan())
                };
                let mut m = String::new();
                for k in 0..17 {
                    if a.0 .0[k] != b.0 .0[k] {
                        m += &format!(" r{k}: int={:x} jit={:x}", a.0 .0[k], b.0 .0[k]);
                    }
                }
                for k in 0..16 {
                    let (x, y) = (a.0 .1[k], b.0 .1[k]);
                    if x != y && !(nan(x) && nan(y)) {
                        m += &format!(" xmm{k}: int={x:032x} jit={y:032x}");
                    }
                }
                if a.0 .2 != b.0 .2 {
                    m += &format!(" flags: int={:x} jit={:x}", a.0 .2, b.0 .2);
                }
                if let Some(k) = (0..0x4000).find(|&k| a.1[k] != b.1[k]) {
                    m += &format!(" mem+{k:x}: int={:02x?} jit={:02x?}", &a.1[k..(k + 8).min(0x4000)], &b.1[k..(k + 8).min(0x4000)]);
                }
                if !m.is_empty() {
                    bad += 1;
                    let ops: Vec<_> = insns.iter().map(|i| format!("{:x}", i.op)).collect();
                    let s = format!("{ops:?} {code:02x?}{m}  in: regs={:x?} flags={flags:x}", &regs[..4]);
                    log(s.as_ptr(), s.len());
                    break;
                }
            }
        }
    }
    bad
}
