//! CPU state, privileged state changes and exception delivery.

use crate::flags::*;
use crate::fpu::Fpu;
use crate::jit::{JumpCache, JumpEnt};
use crate::mem::Mem;
use crate::mmu::{Filled, PageSet, Tlb};
use crate::state::{Field, Stream};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exc {
    pub vec: u8,
    pub err: Option<u32>,
}
pub type Res<T> = Result<T, Exc>;

pub const PF_VEC: u8 = 14;

impl Exc {
    pub const DE: Exc = Exc { vec: 0, err: None };
    pub const UD: Exc = Exc { vec: 6, err: None };
    pub const NM: Exc = Exc { vec: 7, err: None };
    pub fn gp(e: u32) -> Exc {
        Exc { vec: 13, err: Some(e) }
    }
}

/// What the CPU needs from the rest of the machine.
pub trait Bus {
    fn mmio_read(&mut self, mem: &mut Mem, pa: u64, size: u32) -> u64;
    fn mmio_write(&mut self, mem: &mut Mem, pa: u64, size: u32, v: u64);
    fn io_read(&mut self, port: u16, size: u32) -> u32;
    fn io_write(&mut self, port: u16, size: u32, v: u32);
    /// Acknowledge and return the highest-priority pending interrupt vector.
    fn irq_ack(&mut self) -> Option<u8>;
    /// Advance timers; returns whether an interrupt is waiting to be acknowledged.
    fn poll(&mut self) -> bool;
    /// Time of the next timer event, for sleeping while halted.
    fn next_event_ns(&mut self) -> u64;
    /// Nanoseconds since the machine was created.
    fn now_ns(&mut self) -> u64;
    fn random(&mut self) -> u64;
    /// Console input from the user.
    fn input(&mut self, _bytes: &[u8]) {}
    /// Deliver network traffic and finished disk reads; called before each stretch of guest execution.
    fn service(&mut self, _mem: &mut Mem) {}
    /// Save or restore the devices.
    fn state(&mut self, _s: &mut crate::state::Stream) {}
    /// The machine continues after having stood still for a while: let the guest notice.
    fn resumed(&mut self) {}
    /// Report progress of an HTTP request. Returns how many bytes still wait for the guest, or
    /// `usize::MAX` once it has lost interest.
    fn http(&mut self, _id: u32, _ev: Option<crate::net::HttpEvent>) -> usize {
        usize::MAX
    }
    /// 0 while running, 1 for powered off, 2 for a requested reset.
    fn shutdown(&self) -> i32 {
        0
    }
}

pub const ES: usize = 0;
pub const CS: usize = 1;
pub const SS: usize = 2;
pub const DS: usize = 3;
pub const FS: usize = 4;
pub const GS: usize = 5;

pub const RAX: usize = 0;
pub const RCX: usize = 1;
pub const RDX: usize = 2;
pub const RBX: usize = 3;
pub const RSP: usize = 4;
pub const RBP: usize = 5;
pub const RSI: usize = 6;
pub const RDI: usize = 7;

#[repr(C, align(16))]
pub struct Cpu {
    pub regs: [u64; 16],
    pub xmm: [u128; 16],
    pub rip: u64,
    pub cc_dst: u64,
    pub cc_src: u64,
    pub cc_op: u32,
    pub mxcsr: u32,
    /// EFLAGS without the lazily tracked arithmetic bits.
    pub rflags: u64,
    /// Segment bases indexed like `sel`; only FS and GS matter in long mode.
    pub base: [u64; 6],
    pub sel: [u16; 6],
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub efer: u64,
    pub kernel_gs: u64,
    pub star: u64,
    pub lstar: u64,
    pub cstar: u64,
    pub sfmask: u64,
    pub tsc_aux: u64,
    pub pat: u64,
    pub tsc_offset: u64,
    pub gdt: (u64, u16),
    pub idt: (u64, u16),
    pub tr: (u16, u64),
    pub ldtr: u16,
    pub dr: [u64; 8],
    pub fpu: Fpu,
    pub halted: bool,
    /// Suppress interrupts until one more instruction has run (after STI / MOV SS).
    pub shadow: bool,
    /// Turns wasm bytes into a function table index; None disables the compiler.
    /// Load a module with this many regions; returns the table slot of the first, or 0 if the
    /// browser is out of space for code.
    pub compile: Option<fn(&[u8], u32) -> u32>,
    /// Forget all loaded modules.
    pub discard: Option<fn()>,
    pub fuel: i32,
    /// Compiled calls that wait for their function to return. More than `MAX_CALLS`: none of
    /// them may go on, since code or mappings have changed.
    pub calls: i32,
    /// Where the last of them goes on.
    pub expect: u64,
    /// See `find_areas`; unused ones are empty.
    pub areas: [crate::mmu::Area; crate::mmu::AREAS],
    /// Set when a memory helper called from compiled code recorded `jit_exc`.
    pub jit_fault: u32,
    pub jit_exc: Exc,
    pub jit_tmp: u128,
    /// Region executions, counted in profile builds.
    pub jit_runs: u64,
    pub tlb: Tlb,
    /// Compiled-region lookup by RIP for supervisor and user code.
    pub jc: JumpCache,
    /// Virtual pages holding code of the regions in each half of `jc`, as a hashed set.
    pub jc_pages: [PageSet; 2],
    /// How often the user half was cleared.
    pub jc_epoch: u32,
    /// Slots of each half in use.
    pub jc_filled: [Filled<1024>; 2],
    pub mem: Mem,
    pub bus: Box<dyn Bus>,
}

crate::fields!(Cpu: regs xmm rip cc_dst cc_src cc_op mxcsr rflags base sel cr0 cr2 cr3 cr4 efer
    kernel_gs star lstar cstar sfmask tsc_aux pat tsc_offset gdt idt tr ldtr dr fpu halted shadow);

/// Guest TSC frequency. The TSC is derived from host time, so 1 tick is 1 ns.
pub const TSC_HZ: u64 = 1_000_000_000;

impl Cpu {
    pub fn new(mem: Mem, bus: Box<dyn Bus>) -> Box<Cpu> {
        // Built in place: the TLB is too large to pass through a wasm stack comfortably.
        let mut c = Box::<Cpu>::new_uninit();
        unsafe {
            let p = c.as_mut_ptr();
            std::ptr::write_bytes(p as *mut u8, 0, std::mem::offset_of!(Cpu, tlb));
            (&raw mut (*p).mem).write(mem);
            (&raw mut (*p).bus).write(bus);
            (*p).tlb.flush();
            (*p).jc.half(false).fill(JumpEnt::EMPTY);
            (*p).jc.half(true).fill(JumpEnt::EMPTY);
            (*p).jc_pages = [PageSet::NEW; 2];
            (*p).jc_filled = [Filled::NEW; 2];
            let mut c = c.assume_init();
            c.mxcsr = 0x1f80;
            c.fpu.reset();
            c.pat = 0x0007_0406_0007_0406;
            c.dr[6] = 0xffff_0ff0;
            c.dr[7] = 0x400;
            c
        }
    }

    /// Everything but RAM, for `restore`.
    pub fn save(&mut self) -> Vec<u8> {
        let mut s = Stream::save();
        self.io(&mut s);
        self.bus.state(&mut s);
        s.finish()
    }
    /// Returns false if the state is unusable; the machine must then be thrown away.
    pub fn restore(&mut self, state: Vec<u8>) -> bool {
        let mut s = Stream::load(state);
        if !s.bad {
            self.io(&mut s);
            self.bus.state(&mut s);
        }
        self.areas = Default::default();
        self.tlb.flush();
        s.complete()
    }

    #[inline(always)]
    pub fn cpl(&self) -> u8 {
        self.sel[CS] as u8 & 3
    }
    #[inline(always)]
    pub fn user(&self) -> bool {
        self.sel[CS] & 3 == 3
    }

    pub fn mmio_read(&mut self, pa: u64, size: u32) -> u64 {
        self.bus.mmio_read(&mut self.mem, pa, size)
    }
    pub fn mmio_write(&mut self, pa: u64, size: u32, v: u64) {
        self.bus.mmio_write(&mut self.mem, pa, size, v)
    }

    #[inline]
    pub fn arith_flags(&self) -> u64 {
        compute(self.cc_op, self.cc_dst, self.cc_src)
    }
    pub fn eflags(&self) -> u64 {
        self.rflags & !ARITH | self.arith_flags() | 2
    }
    #[inline]
    pub fn set_arith(&mut self, f: u64) {
        self.cc_op = K_FLAGS << 2;
        self.cc_dst = f & ARITH;
    }
    pub fn set_eflags(&mut self, f: u64) {
        self.rflags = f & !ARITH | 2;
        self.set_arith(f);
    }

    #[inline]
    pub fn cond(&self, code: u8) -> bool {
        let f = self.arith_flags();
        let r = match code >> 1 & 7 {
            0 => f & OF != 0,
            1 => f & CF != 0,
            2 => f & ZF != 0,
            3 => f & (CF | ZF) != 0,
            4 => f & SF != 0,
            5 => f & PF != 0,
            6 => (f & SF != 0) != (f & OF != 0),
            _ => f & ZF != 0 || (f & SF != 0) != (f & OF != 0),
        };
        r != (code & 1 != 0)
    }

    pub fn push(&mut self, v: u64) -> Res<()> {
        let sp = self.regs[RSP].wrapping_sub(8);
        self.st(sp, 8, v)?;
        self.regs[RSP] = sp;
        Ok(())
    }
    pub fn pop(&mut self) -> Res<u64> {
        let v = self.ld(self.regs[RSP], 8)?;
        self.regs[RSP] = self.regs[RSP].wrapping_add(8);
        Ok(v)
    }

    /// Run `f` with supervisor rights, for descriptor-table accesses made by user code.
    fn as_kernel<T>(&mut self, f: impl FnOnce(&mut Self) -> Res<T>) -> Res<T> {
        let cs = self.sel[CS];
        self.sel[CS] = cs & !3;
        let r = f(self);
        self.sel[CS] = cs;
        r
    }

    pub fn descriptor(&mut self, sel: u16) -> Res<u64> {
        let off = (sel & !7) as u64;
        // There is no LDT support; a selector with TI set is out of range.
        if sel & 4 != 0 || off + 7 > self.gdt.1 as u64 {
            return Err(Exc::gp(sel as u32 & !3));
        }
        let at = self.gdt.0.wrapping_add(off);
        self.as_kernel(|c| c.ld(at, 8))
    }

    pub fn load_seg(&mut self, seg: usize, sel: u16) -> Res<()> {
        let mut base = 0;
        if sel & !3 != 0 {
            let d = self.descriptor(sel)?;
            if d >> 47 & 1 == 0 {
                return Err(Exc { vec: 11, err: Some(sel as u32 & !3) });
            }
            base = d >> 16 & 0xff_ffff | d >> 56 << 24;
        }
        self.sel[seg] = sel;
        if seg == FS || seg == GS {
            self.base[seg] = base;
        }
        Ok(())
    }

    pub fn load_cs(&mut self, sel: u16) -> Res<()> {
        let d = self.descriptor(sel)?;
        // Must be a present 64-bit code segment.
        if d >> 53 & 1 == 0 || d >> 47 & 1 == 0 || d >> 43 & 1 == 0 {
            return Err(Exc::gp(sel as u32 & !3));
        }
        self.sel[CS] = sel;
        Ok(())
    }

    pub fn load_tr(&mut self, sel: u16) -> Res<()> {
        let lo = self.descriptor(sel)?;
        let hi = self.descriptor(sel + 8)?;
        self.tr = (sel, lo >> 16 & 0xff_ffff | lo >> 56 << 24 | hi << 32);
        Ok(())
    }

    /// Deliver an interrupt or exception through the IDT. `soft` marks INT n and INT3.
    pub fn deliver(&mut self, e: Exc, soft: bool) -> Res<()> {
        let old_cs = self.sel[CS];
        let cpl = self.cpl();
        let off = e.vec as u64 * 16;
        let idt_err = (e.vec as u32) << 3 | 2;
        if off + 15 > self.idt.1 as u64 {
            return Err(Exc::gp(idt_err));
        }
        let flags = self.eflags();
        let (old_sp, old_ss, old_rip) = (self.regs[RSP], self.sel[SS], self.rip);
        let at = self.idt.0.wrapping_add(off);
        let (lo, hi) = self.as_kernel(|c| Ok((c.ld(at, 8)?, c.ld(at + 8, 8)?)))?;
        let kind = lo >> 40 & 0x1f;
        if lo >> 47 & 1 == 0 || kind & 0x1e != 0xe || (soft && (lo >> 45 & 3) < cpl as u64) {
            return Err(Exc::gp(idt_err));
        }
        let target = lo & 0xffff | lo >> 48 << 16 | hi << 32;
        let ist = lo >> 32 & 7;

        self.load_cs((lo >> 16) as u16 & !3)?;
        let r = (|| {
            let tss = self.tr.1;
            let mut sp = if ist != 0 {
                self.ld(tss + 0x1c + ist * 8, 8)?
            } else if cpl != 0 {
                self.ld(tss + 4, 8)?
            } else {
                old_sp
            } & !15;
            let mut frame = [old_ss as u64, old_sp, flags, old_cs as u64, old_rip, 0];
            let n = if let Some(err) = e.err {
                frame[5] = err as u64;
                6
            } else {
                5
            };
            for v in &frame[..n] {
                sp = sp.wrapping_sub(8);
                self.st(sp, 8, *v)?;
            }
            Ok(sp)
        })();
        match r {
            Err(x) => {
                self.sel[CS] = old_cs;
                Err(x)
            }
            Ok(sp) => {
                self.regs[RSP] = sp;
                if cpl != 0 {
                    self.sel[SS] = 0;
                }
                self.rip = target;
                self.rflags &= !(TF | NT | RF | if kind == 0xe { IF } else { 0 });
                self.halted = false;
                Ok(())
            }
        }
    }

    pub fn iretq(&mut self) -> Res<()> {
        let sp = self.regs[RSP];
        let mut f = [0u64; 5];
        for (i, v) in f.iter_mut().enumerate() {
            *v = self.ld(sp + i as u64 * 8, 8)?;
        }
        let [rip, cs, flags, new_sp, ss] = f;
        let old = self.sel[CS];
        self.load_cs(cs as u16)?;
        if self.cpl() < old as u8 & 3 {
            self.sel[CS] = old;
            return Err(Exc::gp(cs as u32 & !3));
        }
        let keep = if old & 3 == 0 { 0 } else { IF | IOPL };
        let flags = flags & !keep | self.rflags & keep;
        self.set_eflags(flags & (ARITH | TF | IF | DF | IOPL | NT | RF | AC | ID));
        self.rip = rip;
        self.regs[RSP] = new_sp;
        self.sel[SS] = ss as u16;
        Ok(())
    }

    pub fn syscall(&mut self) -> Res<()> {
        if self.efer & 1 == 0 {
            return Err(Exc::UD);
        }
        self.regs[RCX] = self.rip;
        self.regs[11] = self.eflags() & !RF;
        self.rip = self.lstar;
        let f = self.eflags() & !self.sfmask & !RF;
        self.set_eflags(f);
        let sel = (self.star >> 32) as u16 & !3;
        self.sel[CS] = sel;
        self.sel[SS] = sel + 8;
        Ok(())
    }

    pub fn sysret(&mut self, wide: bool) -> Res<()> {
        if self.cpl() != 0 {
            return Err(Exc::gp(0));
        }
        if !wide {
            return Err(Exc::UD); // compatibility mode is not implemented
        }
        self.rip = self.regs[RCX];
        self.set_eflags(self.regs[11] & (ARITH | TF | IF | DF | IOPL | NT | AC | ID));
        let sel = (self.star >> 48) as u16;
        self.sel[CS] = (sel + 16) | 3;
        self.sel[SS] = (sel + 8) | 3;
        Ok(())
    }

    pub fn tsc(&mut self) -> u64 {
        self.bus.now_ns().wrapping_add(self.tsc_offset)
    }

    pub fn rdmsr(&mut self, n: u32) -> Res<u64> {
        Ok(match n {
            0x10 => self.tsc(),
            0x1b => 0xfee0_0900,
            0x277 => self.pat,
            0xc000_0080 => self.efer,
            0xc000_0081 => self.star,
            0xc000_0082 => self.lstar,
            0xc000_0083 => self.cstar,
            0xc000_0084 => self.sfmask,
            0xc000_0100 => self.base[FS],
            0xc000_0101 => self.base[GS],
            0xc000_0102 => self.kernel_gs,
            0xc000_0103 => self.tsc_aux,
            0x1a0 => 1, // fast string operations enabled
            0x8b => 0xff << 32, // microcode revision
            // Architectural MSRs that read as zero here: MTRRs, misc-enable, microcode, etc.
            0x17 | 0xfe | 0x2ff | 0x174..=0x176 | 0x140 | 0x34 => 0,
            _ => return Err(Exc::gp(0)),
        })
    }

    pub fn wrmsr(&mut self, n: u32, v: u64) -> Res<()> {
        match n {
            0x10 => {
                let now = self.bus.now_ns();
                self.tsc_offset = v.wrapping_sub(now);
            }
            0x277 => self.pat = v,
            0xc000_0080 => self.efer = v,
            0xc000_0081 => self.star = v,
            0xc000_0082 => self.lstar = v,
            0xc000_0083 => self.cstar = v,
            0xc000_0084 => self.sfmask = v,
            0xc000_0100 => self.base[FS] = v,
            0xc000_0101 => self.base[GS] = v,
            0xc000_0102 => self.kernel_gs = v,
            0xc000_0103 => self.tsc_aux = v,
            0x1b | 0x8b | 0x1a0 | 0x2ff | 0x174..=0x176 | 0x140 => {}
            _ => return Err(Exc::gp(0)),
        }
        Ok(())
    }

    pub fn cpuid(&mut self) {
        let (leaf, sub) = (self.regs[RAX] as u32, self.regs[RCX] as u32);
        let text = |s: &[u8; 48], i: usize| {
            let w = |j: usize| u32::from_le_bytes(s[i * 16 + j * 4..][..4].try_into().unwrap());
            [w(0), w(1), w(2), w(3)]
        };
        let brand = b"x86-64 to WebAssembly translating CPU (Rust)\0\0\0\0";
        let [a, b, c, d] = match leaf {
            // "GenuineIntel": lets the kernel take the TSC frequency from leaf 0x15.
            0 => [0x16, 0x756e_6547, 0x6c65_746e, 0x4965_6e69],
            1 => {
                // Family 6, model 0x5c (Goldmont): an x86-64-v2 part without AVX.
                let ecx = 1 | 1 << 9 | 1 << 13 | 1 << 19 | 1 << 20 | 1 << 22 | 1 << 23 | 1 << 30;
                let edx = 1 | 1 << 3 | 1 << 4 | 1 << 5 | 1 << 6 | 1 << 8 | 1 << 13 | 1 << 15
                    | 1 << 16 | 1 << 19 | 1 << 23 | 1 << 24 | 1 << 25 | 1 << 26;
                [0x0005_06c9, 8 << 8 | 1 << 16, ecx, edx]
            }
            // FSGSBASE, ERMS, RDSEED; EDX: FSRM.
            7 if sub == 0 => [0, 1 | 1 << 9 | 1 << 18, 0, 1 << 4],
            0x15 => [1, (TSC_HZ / 25_000_000) as u32, 25_000_000, 0],
            0x16 => [(TSC_HZ / 1_000_000) as u32, (TSC_HZ / 1_000_000) as u32, 100, 0],
            0x8000_0000 => [0x8000_0008, 0, 0, 0],
            // LAHF; SYSCALL, NX, 1 GiB pages, RDTSCP, LM.
            0x8000_0001 => [0, 0, 1, 1 << 11 | 1 << 20 | 1 << 26 | 1 << 27 | 1 << 29],
            0x8000_0002..=0x8000_0004 => text(brand, (leaf - 0x8000_0002) as usize),
            0x8000_0007 => [0, 0, 0, 1 << 8], // invariant TSC
            0x8000_0008 => [39 | 48 << 8, 0, 0, 0],
            _ => [0; 4],
        };
        self.regs[RAX] = a as u64;
        self.regs[RBX] = b as u64;
        self.regs[RCX] = c as u64;
        self.regs[RDX] = d as u64;
    }
}
