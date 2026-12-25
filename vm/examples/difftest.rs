//! Differential test: run instructions harvested from real binaries on the host CPU and in
//! the interpreter with identical random state, and compare the results.
//!
//! Usage: difftest ROUNDS ELF...
use std::arch::global_asm;
use std::collections::{BTreeMap, HashSet};
use vm::cpu::{Bus, Cpu, CS};
use vm::decode::*;
use vm::flags::*;
use vm::mem::Mem;

const DATA: u64 = 0x1000_0000; // scratch data, mapped at the same address natively and in the guest
const DATA_LEN: usize = 0x4000;

#[repr(C, align(16))]
#[derive(Clone)]
struct State {
    regs: [u64; 16],
    flags: u64,
    code: u64,
    host_sp: u64,
    pad: u64,
    fx: [u8; 512],
}

extern "C" {
    fn run_native(s: *mut State);
}
global_asm!(r#"
.globl run_native
run_native:
    push rbx; push rbp; push r12; push r13; push r14; push r15
    sub rsp, 536
    fxsave [rsp]
    mov [rip + CUR], rdi
    mov [rdi + 144], rsp
    fxrstor [rdi + 160]
    push qword ptr [rdi + 128]
    popfq
    mov rax, [rdi]; mov rcx, [rdi+8]; mov rdx, [rdi+16]; mov rbx, [rdi+24]
    mov rbp, [rdi+40]; mov rsi, [rdi+48]
    mov r8, [rdi+64]; mov r9, [rdi+72]; mov r10, [rdi+80]; mov r11, [rdi+88]
    mov r12, [rdi+96]; mov r13, [rdi+104]; mov r14, [rdi+112]; mov r15, [rdi+120]
    push qword ptr [rdi + 136]
    mov rdi, [rdi+56]
    call [rsp]
    push rdi
    mov rdi, [rip + CUR]
    mov [rdi], rax; mov [rdi+8], rcx; mov [rdi+16], rdx; mov [rdi+24], rbx
    mov [rdi+40], rbp; mov [rdi+48], rsi
    mov [rdi+64], r8; mov [rdi+72], r9; mov [rdi+80], r10; mov [rdi+88], r11
    mov [rdi+96], r12; mov [rdi+104], r13; mov [rdi+112], r14; mov [rdi+120], r15
    pop rax
    mov [rdi+56], rax
    pushfq
    pop qword ptr [rdi+128]
    cld
    fxsave [rdi + 160]
    mov rsp, [rdi + 144]
    fxrstor [rsp]
    add rsp, 536
    pop r15; pop r14; pop r13; pop r12; pop rbp; pop rbx
    ret
.bss
CUR: .quad 0
.text
"#);

extern "C" {
    fn mmap(a: *mut u8, l: usize, p: i32, f: i32, fd: i32, o: i64) -> *mut u8;
}

#[repr(C)]
struct SigAction { handler: usize, mask: [u64; 16], flags: i32, restorer: usize }
extern "C" { fn sigaction(s: i32, a: *const SigAction, o: *mut SigAction) -> i32; }
static FAULT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static ESCAPE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Skip a faulting test instruction by resuming at a RET stored next to it.
extern "C" fn on_fault(sig: i32, _: usize, uc: *mut u64) {
    use std::sync::atomic::Ordering::SeqCst;
    if FAULT.swap(sig, SeqCst) != 0 {
        std::process::abort();
    }
    unsafe { *uc.add(5 + 16) = ESCAPE.load(SeqCst) };
}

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
    /// Values biased towards arithmetic edge cases.
    fn value(&mut self) -> u64 {
        let r = self.next();
        match self.next() % 8 {
            0 => 0,
            1 => !0,
            2 => 1 << (r % 64),
            3 => (1u64 << (r % 64)).wrapping_sub(1),
            4 => r & 0xff,
            5 => r as i32 as u64,
            _ => r,
        }
    }
    fn fp64(&mut self) -> u64 {
        let r = self.next();
        match self.next() % 10 {
            0 => 0,
            1 => 1 << 63,
            2 => f64::INFINITY.to_bits(),
            3 => f64::NAN.to_bits() | r & 0xffff,
            4 => r & 0xf_ffff_ffff_ffff,
            5 => ((r as i16) as f64 / 2.0).to_bits(),
            6 => (r as i64 as f64).to_bits(),
            _ => ((r as i32) as f64 * 1.0e-3).to_bits(),
        }
    }
    fn xmm(&mut self) -> u128 {
        let mut half = || match self.next() % 4 {
            0 => self.fp64(),
            1 => {
                let f = |r: &mut Rng| (f64::from_bits(r.fp64()) as f32).to_bits() as u64;
                f(self) | f(self) << 32
            }
            2 => self.next(),
            _ => self.value(),
        };
        half() as u128 | (half() as u128) << 64
    }
}

/// Whether the instruction can be run in isolation in user mode with a memory operand steered
/// into the scratch area.
fn eligible(i: &Insn) -> bool {
    let op = i.op as u8;
    let k = i.reg & 7;
    let lockable = !i.rm_is_reg && match i.op {
        0x00..=0x37 => op & 7 < 2,
        0x80 | 0x81 | 0x83 => k != 7,
        0xf6 | 0xf7 => k == 2 || k == 3,
        0x86 | 0x87 | 0xfe | 0xff | 0x1b0 | 0x1b1 | 0x1c0 | 0x1c1 | 0x1ab | 0x1b3 | 0x1bb => true,
        0x1ba => k > 4,
        _ => false,
    };
    if i.lock && !lockable {
        return false;
    }
    // Only seven x87 registers are populated, so that loads have room.
    if (0xd8..=0xdf).contains(&i.op) && i.rm_is_reg && i.rm & 7 == 7 && !matches!((i.op, k), (0xd9, 4..=7) | (0xdb, 4)) {
        return false;
    }
    let ok = match i.op >> 8 {
        0 => match op {
            0x50..=0x5f | 0x6c..=0x7f | 0x8c | 0x8e | 0x8f | 0x9b..=0x9d | 0xa0..=0xa3 | 0xc2 | 0xc3
            | 0xc8..=0xcf | 0xd7 | 0xe0..=0xf1 | 0xf4 | 0xfa | 0xfb => false,
            0xa4..=0xa7 | 0xaa..=0xaf => true,
            // FNSTENV/FNSAVE record the FP instruction pointer; FLDENV/FRSTOR load garbage.
            0xd9 if !i.rm_is_reg && matches!(k, 4 | 5 | 6) => false,
            0xdd if !i.rm_is_reg && matches!(k, 4 | 6) => false,
            // Transcendentals are approximated.
            0xd9 if i.rm_is_reg && (k == 6 || k == 7) => matches!((k, i.rm & 7), (6, 4..=7) | (7, 0 | 2 | 4 | 5)),
            0xdb if i.rm_is_reg && k == 4 && i.rm & 7 != 2 && i.rm & 7 != 3 => false,
            0xff => k < 2,
            _ => true,
        },
        1 => !matches!(op, 0x00..=0x09 | 0x0b | 0x20..=0x23 | 0x30..=0x37 | 0x52 | 0x53 | 0x80..=0x8f
            | 0xa0..=0xa2 | 0xa8..=0xaa | 0xae | 0xb9 | 0xc7 | 0xff | 0x77)
            && !(op == 0x1e || op == 0x01),
        _ => i.p66 || i.op & 0xff >= 0xf0,
    };
    let uses_sp = i.base == 4 || (i.reg & 15 == 4) || (i.rm_is_reg && i.rm == 4) || (i.rm == 4 && matches!(i.op, 0x90..=0x97 | 0xb0..=0xbf | 0x1c8..=0x1cf));
    ok && !uses_sp && i.base != RIP && i.seg == SEG_NONE && !i.addr32
        && (i.rm_is_reg || i.base != NOREG || !mem_operand(i))
        // Give every memory operand an independent base.
        && !(i.base != NOREG && i.base == i.index)
}

fn mem_operand(i: &Insn) -> bool {
    i.base != NOREG || i.index != NOREG || i.disp != 0
}

/// Flags left undefined by the instruction for this shift count.
fn undefined(i: &Insn, cl: u64) -> u64 {
    let op = i.op as u8;
    let k = i.reg & 7;
    let count = if i.op < 0x100 {
        match op { 0xc0 | 0xc1 => i.imm as u64, 0xd0 | 0xd1 => 1, _ => cl }
    } else {
        match op { 0xa4 | 0xac => i.imm as u64, _ => cl }
    } & if i.osz == 8 && op & 1 == 1 || i.op >= 0x100 && i.osz == 8 { 63 } else { 31 };
    let bits = if op & 1 == 0 && i.op < 0x100 { 8 } else { i.osz as u64 * 8 };
    match i.op {
        0xc0 | 0xc1 | 0xd0..=0xd3 => match k {
            0..=3 => if count != 1 { OF } else { 0 },
            _ => AF | if count != 1 { OF } else { 0 } | if count >= bits { CF } else { 0 },
        },
        0x1a4 | 0x1a5 | 0x1ac | 0x1ad => AF | if count != 1 { OF } else { 0 },
        0x69 | 0x6b | 0x1af => SF | ZF | AF | PF,
        0xf6 | 0xf7 if k == 4 || k == 5 => SF | ZF | AF | PF,
        0xf6 | 0xf7 if k > 5 => ARITH,
        0xf6 | 0xf7 if k < 2 => AF,
        0x1a3 | 0x1ab | 0x1b3 | 0x1bb | 0x1ba => OF | SF | AF | PF,
        0x1bc | 0x1bd => ARITH & !ZF,
        _ => 0,
    }
}

fn text_sections(path: &str) -> Vec<Vec<u8>> {
    let b = std::fs::read(path).unwrap();
    let r = |o: usize, n: usize| b[o..o + n].iter().rev().fold(0usize, |a, x| a << 8 | *x as usize);
    let (off, n) = (r(40, 8), r(60, 2));
    (0..n)
        .map(|k| off + k * 64)
        .filter(|&s| r(s + 4, 4) == 1 && r(s + 8, 8) & 4 != 0)
        .map(|s| b[r(s + 24, 8)..][..r(s + 32, 8)].to_vec())
        .collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let rounds: u64 = args[1].parse().unwrap();
    // One entry per (opcode, prefixes, group, register/memory form, width), several encodings each.
    let mut found: BTreeMap<(u16, u8, bool, u8, u8, bool), (HashSet<Vec<u8>>, u64)> = BTreeMap::new();
    for f in &args[2..] {
        for t in text_sections(f) {
            let mut p = 0;
            while p < t.len() {
                match decode(&t[p..]) {
                    Ok(i) => {
                        let group = matches!(i.op, 0x80..=0x83 | 0xc0 | 0xc1 | 0xd0..=0xdf | 0xf6 | 0xf7
                            | 0xfe | 0xff | 0x1ba | 0x171..=0x173);
                        let x87r = (0xd8..=0xdf).contains(&i.op) && i.rm_is_reg;
                        let key = (i.op, i.rep, i.p66, if group { i.reg & 7 } else { 0 } | if x87r { (i.rm & 7) << 3 } else { 0 }, i.osz, i.rm_is_reg);
                        if eligible(&i) {
                            let e = found.entry(key).or_default();
                            if e.0.len() < 40 {
                                e.0.insert(t[p..p + i.len as usize].to_vec());
                            }
                        }
                        p += i.len as usize;
                    }
                    Err(_) => p += 1,
                }
            }
        }
    }

    // Export harvested encodings for the compiler self-test: singles, then random pairs.
    if let Some(path) = std::env::var_os("EXPORT") {
        let all: Vec<&Vec<u8>> = found.values().flat_map(|e| e.0.iter().take(6)).collect();
        let mut out = vec![];
        let mut rng = Rng(77);
        for e in &all {
            out.push(e.len() as u8);
            out.extend(e.iter());
        }
        for _ in 0..6000 {
            let seq: Vec<u8> = (0..3).flat_map(|_| all[rng.next() as usize % all.len()].clone()).collect();
            out.push(seq.len() as u8);
            out.extend(seq);
        }
        std::fs::write(path, out).unwrap();
        return;
    }

    unsafe {
        let d = mmap(DATA as *mut u8, DATA_LEN, 3, 0x32, -1, 0);
        assert_eq!(d as u64, DATA);
    }
    let code = unsafe { mmap(std::ptr::null_mut(), 4096, 7, 0x22, -1, 0) };

    unsafe {
        use std::sync::atomic::Ordering::SeqCst;
        *code.add(64) = 0xc3;
        ESCAPE.store(code as u64 + 64, SeqCst);
        let a = SigAction { handler: on_fault as usize, mask: [0; 16], flags: 4, restorer: 0 };
        for s in [4, 7, 8, 11] {
            sigaction(s, &a, std::ptr::null_mut());
        }
    }

    // Guest: identity-map the scratch area through 4 KiB pages at physical 0x10000.
    let mut c = Cpu::new(Mem::new(0x40000), Box::new(NoBus));
    c.mem.w64(0x1000, 0x2007);
    c.mem.w64(0x2000, 0x3007);
    c.mem.w64(0x3000 + (DATA >> 21 & 511) * 8, 0x4007);
    for p in 0..DATA_LEN as u64 / 4096 {
        c.mem.w64(0x4000 + p * 8, 0x10007 + p * 4096);
    }
    c.cr3 = 0x1000;
    c.cr0 = 0x8001_0033;
    c.sel[CS] = 0x33;

    let trace = std::env::var_os("TRACE").is_some();
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let (mut runs, mut bad_forms, mut skipped) = (0u64, 0u64, 0u64);
    for (key, (encs, _)) in &found {
        let mut fails = 0;
        for enc in encs {
            let i = decode(enc).unwrap();
            for _ in 0..rounds {
                let mut s = State { regs: [0; 16], flags: 0, code: code as u64, host_sp: 0, pad: 0, fx: [0; 512] };
                for r in s.regs.iter_mut() {
                    *r = rng.value();
                }
                let mid = DATA + 0x2000 + rng.next() % 64 * 16;
                if !i.rm_is_reg && mem_operand(&i) {
                    let reg_offset = matches!(i.op, 0x1a3 | 0x1ab | 0x1b3 | 0x1bb);
                    if i.index != NOREG {
                        s.regs[i.index as usize] = rng.next() % 32;
                    }
                    if reg_offset {
                        s.regs[i.reg as usize] = (rng.next() % 4096).wrapping_sub(2048);
                    }
                    let idx = if i.index != NOREG { s.regs[i.index as usize] << i.scale } else { 0 };
                    s.regs[i.base as usize] = mid.wrapping_sub(i.disp as u64).wrapping_sub(idx);
                }
                let string = matches!(i.op, 0xa4..=0xa7 | 0xaa..=0xaf);
                if string {
                    s.regs[6] = mid + rng.next() % 32;
                    s.regs[7] = mid + rng.next() % 64;
                    s.regs[1] = rng.next() % 40;
                }
                if matches!(i.op, 0xf6 | 0xf7) && i.reg & 7 >= 6 && rng.next() % 4 != 0 {
                    s.regs[2] = if i.reg & 7 == 7 && s.regs[0] >> (i.osz as u32 * 8 - 1) & 1 == 1 { !0 } else { 0 };
                }
                s.flags = 0x202 | rng.next() & ARITH | if string && rng.next() % 4 == 0 { DF } else { 0 };
                let mut data = [0u8; DATA_LEN];
                for k in 0..DATA_LEN / 16 {
                    data[k * 16..][..16].copy_from_slice(&rng.xmm().to_le_bytes());
                }
                // x87 and SSE state, built through the interpreter's own FXRSTOR layout.
                s.fx[0..2].copy_from_slice(&0x37fu16.to_le_bytes());
                let depth = 7u16;
                let top = 8 - depth;
                s.fx[2..4].copy_from_slice(&(top << 11).to_le_bytes());
                s.fx[4] = (0xffu16 << top) as u8;
                s.fx[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
                for k in 0..depth as usize {
                    let v = vm::fpu::F80::from_f64(f64::from_bits(rng.fp64()));
                    s.fx[32 + k * 16..][..8].copy_from_slice(&v.m.to_le_bytes());
                    s.fx[40 + k * 16..][..2].copy_from_slice(&v.se.to_le_bytes());
                }
                for k in 0..16 {
                    s.fx[160 + k * 16..][..16].copy_from_slice(&rng.xmm().to_le_bytes());
                }
                let before = s.clone();

                // Interpreter.
                c.mem.slice_mut(0x10000, DATA_LEN).unwrap().copy_from_slice(&data);
                c.mem.slice_mut(0x10000 + 0x3e00, 512).unwrap().copy_from_slice(&s.fx);
                c.fxrstor(DATA + 0x3e00).unwrap();
                c.mem.slice_mut(0x10000 + 0x3e00, 512).unwrap().copy_from_slice(&data[0x3e00..]);
                c.regs = s.regs;
                c.set_eflags(s.flags);
                c.rip = 0x5000 + enc.len() as u64;
                if c.exec(&i).is_err() {
                    skipped += 1;
                    continue;
                }
                // Host.
                if trace { eprintln!("{:x} {enc:02x?}", i.op); }
                unsafe {
                    std::ptr::copy(data.as_ptr(), DATA as *mut u8, DATA_LEN);
                    std::ptr::copy(enc.as_ptr(), code, enc.len());
                    *code.add(enc.len()) = 0xc3;
                    run_native(&mut s);
                }
                runs += 1;
                let mut diff = String::new();
                let sig = FAULT.swap(0, std::sync::atomic::Ordering::SeqCst);
                if sig != 0 {
                    diff += &format!(" native signal {sig}, vm succeeded;");
                }
                for r in (0..16).filter(|r| *r != 4) {
                    if s.regs[r] != c.regs[r] {
                        diff += &format!(" r{r}: cpu={:x} vm={:x}", s.regs[r], c.regs[r]);
                    }
                }
                let m = (ARITH | DF) & !undefined(&i, before.regs[1]);
                if (s.flags ^ c.eflags()) & m != 0 {
                    diff += &format!(" flags: cpu={:x} vm={:x}", s.flags & m, c.eflags() & m);
                }
                for k in 0..16 {
                    let v = u128::from_le_bytes(s.fx[160 + k * 16..][..16].try_into().unwrap());
                    if v != c.xmm[k] {
                        diff += &format!(" xmm{k}: cpu={v:032x} vm={:032x}", c.xmm[k]);
                    }
                }
                if (0xd8..=0xdf).contains(&i.op) {
                    let sw = u16::from_le_bytes([s.fx[2], s.fx[3]]);
                    // C1 reports rounding direction and exception bits are sticky; compare TOP, C0, C2, C3.
                    let vsw = c.fpu.sw & !0x3800 | (c.fpu.top as u16) << 11;
                    let cmp_mask = if matches!((i.op, i.reg & 7), (0xd8 | 0xda | 0xdc | 0xde, 2 | 3) | (0xdd, 4 | 5)) || i.op == 0xd9 && i.rm_is_reg && i.reg & 7 >= 4 { 0x7d00 } else { 0x3800 };
                    if (sw ^ vsw) & cmp_mask != 0 {
                        diff += &format!(" fsw: cpu={sw:x} vm={vsw:x}");
                    }
                    if s.fx[4] != c.fpu.valid {
                        diff += &format!(" ftw: cpu={:x} vm={:x}", s.fx[4], c.fpu.valid);
                    }
                    for k in 0..8usize {
                        let p = (c.fpu.top as usize + k) & 7;
                        if c.fpu.valid >> p & 1 == 0 { continue; }
                        let m = u64::from_le_bytes(s.fx[32 + k * 16..][..8].try_into().unwrap());
                        let se = u16::from_le_bytes([s.fx[40 + k * 16], s.fx[41 + k * 16]]);
                        if (m, se) != (c.fpu.st[p].m, c.fpu.st[p].se) {
                            diff += &format!(" st{k}: cpu={se:04x}:{m:016x} vm={:04x}:{:016x}", c.fpu.st[p].se, c.fpu.st[p].m);
                        }
                    }
                }
                let host = unsafe { std::slice::from_raw_parts(DATA as *const u8, DATA_LEN) };
                if let Some(k) = (0..DATA_LEN).find(|&k| host[k] != c.mem.r8(0x10000 + k as u64)) {
                    diff += &format!(" mem+{k:x}: cpu={:02x?} vm={:02x?}", &host[k..(k + 8).min(DATA_LEN)], c.mem.slice(0x10000 + k as u64, 8.min(DATA_LEN - k)).unwrap());
                }
                if !diff.is_empty() {
                    fails += 1;
                    if fails == 1 {
                        println!("{:03x} {enc:02x?} {diff}\n     in: rax={:x} rcx={:x} rdx={:x} flags={:x} reg={:x} rm={:x}", i.op, before.regs[0], before.regs[1], before.regs[2], before.flags, before.regs[i.reg as usize & 15], before.regs[i.rm as usize & 15]);
                    }
                }
            }
        }
        if fails > 0 {
            bad_forms += 1;
            println!("     ^ {fails} failures for form {key:x?}");
        }
    }
    println!("forms={} failing={bad_forms} runs={runs} skipped_faulting={skipped}", found.len());
}
