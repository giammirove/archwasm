//! Integer and system instruction interpreter. Also serves as the fallback for
//! instructions the wasm compiler does not inline.
//!
//! Register and flag state is committed only after every memory access has succeeded, so a
//! faulting instruction can be restarted. `Cpu::rip` already points past the instruction.

use crate::cpu::*;
use crate::decode::*;
use crate::flags::*;
use crate::mem::PAGE;
use crate::mmu::{RD, WR};

impl Cpu {
    #[inline(always)]
    pub fn reg(&self, r: u8, size: u32) -> u64 {
        self.regs[r as usize & 15] & mask(size)
    }
    #[inline(always)]
    pub fn set_reg(&mut self, r: u8, size: u32, v: u64) {
        let p = &mut self.regs[r as usize & 15];
        *p = match size {
            8 => v,
            4 => v as u32 as u64,
            _ => *p & !mask(size) | v & mask(size),
        };
    }
    /// Byte register access honouring AH/CH/DH/BH when no REX prefix is present.
    #[inline(always)]
    pub fn reg8(&self, i: &Insn, r: u8) -> u64 {
        if !i.has_rex() && r & 0xc == 4 {
            self.regs[r as usize & 3] >> 8 & 0xff
        } else {
            self.regs[r as usize & 15] & 0xff
        }
    }
    #[inline(always)]
    pub fn set_reg8(&mut self, i: &Insn, r: u8, v: u64) {
        if !i.has_rex() && r & 0xc == 4 {
            let p = &mut self.regs[r as usize & 3];
            *p = *p & !0xff00 | (v & 0xff) << 8;
        } else {
            self.set_reg(r, 1, v);
        }
    }
    #[inline(always)]
    fn greg(&self, i: &Insn, r: u8, size: u32) -> u64 {
        if size == 1 { self.reg8(i, r) } else { self.reg(r, size) }
    }
    #[inline(always)]
    fn set_greg(&mut self, i: &Insn, r: u8, size: u32, v: u64) {
        if size == 1 { self.set_reg8(i, r, v) } else { self.set_reg(r, size, v) }
    }

    /// Effective address without the segment base (what LEA computes).
    #[inline(always)]
    pub fn lea(&self, i: &Insn) -> u64 {
        let mut a = i.disp as u64;
        if i.base == RIP {
            a = a.wrapping_add(self.rip);
        } else if i.base != NOREG {
            a = a.wrapping_add(self.regs[i.base as usize & 15]);
        }
        if i.index != NOREG {
            a = a.wrapping_add(self.regs[i.index as usize & 15] << i.scale);
        }
        if i.addr32 { a as u32 as u64 } else { a }
    }
    #[inline(always)]
    fn seg_base(&self, i: &Insn) -> u64 {
        match i.seg {
            SEG_FS => self.base[FS],
            SEG_GS => self.base[GS],
            _ => 0,
        }
    }
    #[inline(always)]
    pub fn ea(&self, i: &Insn) -> u64 {
        self.lea(i).wrapping_add(self.seg_base(i))
    }
    #[inline(always)]
    pub fn rm(&mut self, i: &Insn, size: u32) -> Res<u64> {
        if i.rm_is_reg {
            Ok(self.greg(i, i.rm, size))
        } else {
            let a = self.ea(i);
            self.ld(a, size)
        }
    }
    #[inline(always)]
    pub fn set_rm(&mut self, i: &Insn, size: u32, v: u64) -> Res<()> {
        if i.rm_is_reg {
            self.set_greg(i, i.rm, size, v);
            Ok(())
        } else {
            let a = self.ea(i);
            self.st(a, size, v)
        }
    }

    #[inline(always)]
    fn set_cc(&mut self, kind: u32, size: u32, dst: u64, src: u64) {
        self.cc_op = cc(kind, size);
        self.cc_dst = dst;
        self.cc_src = src;
    }
    fn cf(&self) -> u64 {
        self.arith_flags() & CF
    }

    /// Compute a two-operand ALU result with the flag record to commit afterwards.
    #[inline(always)]
    fn alu(&self, op: u8, size: u32, a: u64, b: u64) -> (u64, u32, u64) {
        let m = mask(size);
        match op & 7 {
            0 => (a.wrapping_add(b) & m, K_ADD, b),
            1 => (a | b, K_LOGIC, 0),
            2 => {
                let c = self.cf();
                (a.wrapping_add(b).wrapping_add(c) & m, if c != 0 { K_ADC } else { K_ADD }, b)
            }
            3 => {
                let c = self.cf();
                (a.wrapping_sub(b).wrapping_sub(c) & m, if c != 0 { K_SBB } else { K_SUB }, b)
            }
            4 => (a & b, K_LOGIC, 0),
            6 => (a ^ b, K_LOGIC, 0),
            _ => (a.wrapping_sub(b) & m, K_SUB, b),
        }
    }

    /// Shift/rotate group. Returns the result and new arithmetic flags, or None if the
    /// masked count is zero and nothing changes.
    fn shift(&self, op: u8, size: u32, v: u64, count: u64) -> Option<(u64, u32, u64, u64)> {
        let bits = size * 8;
        let n = (count & if size == 8 { 63 } else { 31 }) as u32;
        if n == 0 {
            return None;
        }
        let m = mask(size);
        let f = self.arith_flags();
        let top = |x: u64| x >> (bits - 1) & 1;
        let rot = |r: u64, c: u64, o: u64| {
            Some((r & m, cc(K_FLAGS, size), f & !(CF | OF) | c | (o & 1) << 11, 0))
        };
        match op & 7 {
            0 => {
                let k = n % bits;
                let r = if k == 0 { v } else { (v << k | v >> (bits - k)) & m };
                rot(r, r & 1, top(r) ^ r)
            }
            1 => {
                let k = n % bits;
                let r = if k == 0 { v } else { (v >> k | v << (bits - k)) & m };
                rot(r, top(r), top(r) ^ top(r << 1))
            }
            2 | 3 => {
                // Rotate through carry: treat CF:v as a (bits + 1)-wide value.
                let k = n % (bits + 1);
                let wide = v as u128 | ((f & CF) as u128) << bits;
                let w = bits + 1;
                let k = if op & 7 == 2 || k == 0 { k } else { w - k };
                let r = if k == 0 { wide } else { wide << k | wide >> (w - k) };
                let (res, c) = (r as u64 & m, (r >> bits) as u64 & 1);
                rot(res, c, if op & 7 == 2 { top(res) ^ c } else { top(res) ^ top(res << 1) })
            }
            4 | 6 => {
                let prev = if n > 64 { 0 } else { v.checked_shl(n - 1).unwrap_or(0) };
                Some((prev << 1 & m, cc(K_SHL, size), prev << 1 & m, prev & m))
            }
            5 => {
                let prev = v >> (n - 1);
                Some((prev >> 1, cc(K_SHR, size), prev >> 1, prev))
            }
            _ => {
                let prev = (sext(v, size) >> (n - 1)) as u64;
                let r = ((prev as i64) >> 1) as u64 & m;
                Some((r, cc(K_SHR, size), r, prev & m))
            }
        }
    }

    fn group2(&mut self, i: &Insn, size: u32, count: u64) -> Res<()> {
        let v = self.rm(i, size)?;
        if let Some((r, op, dst, src)) = self.shift(i.reg, size, v, count) {
            self.set_rm(i, size, r)?;
            self.cc_op = op;
            self.cc_dst = dst;
            self.cc_src = src;
        } else if i.rm_is_reg && size == 4 {
            self.set_reg(i.rm, 4, v);
        }
        Ok(())
    }

    fn double_shift(&mut self, i: &Insn, count: u64, left: bool) -> Res<()> {
        let size = i.osz as u32;
        let bits = size * 8;
        let n = (count & if size == 8 { 63 } else { 31 }) as u32;
        let a = self.rm(i, size)?;
        if n == 0 {
            if i.rm_is_reg {
                self.set_reg(i.rm, size, a);
            }
            return Ok(());
        }
        let b = self.reg(i.reg, size);
        // For 16-bit operands with count > 16 the result is architecturally undefined.
        let (r, prev, kind) = if left {
            let w = (a as u128) << bits | b as u128;
            let s = |k: u32| (w << k >> bits) as u64 & mask(size);
            (s(n), s(n - 1), K_SHL)
        } else {
            let w = (b as u128) << bits | a as u128;
            let s = |k: u32| (w >> k) as u64 & mask(size);
            (s(n), s(n - 1), K_SHR)
        };
        self.set_rm(i, size, r)?;
        self.set_cc(kind, size, r, prev);
        Ok(())
    }

    fn group3(&mut self, i: &Insn, size: u32) -> Res<()> {
        let a = self.rm(i, size)?;
        let m = mask(size);
        match i.reg & 7 {
            0 | 1 => self.set_cc(K_LOGIC, size, a & i.imm as u64 & m, 0),
            2 => self.set_rm(i, size, !a & m)?,
            3 => {
                let r = a.wrapping_neg() & m;
                self.set_rm(i, size, r)?;
                self.set_cc(K_SUB, size, r, a);
            }
            4 | 5 => {
                let signed = i.reg & 7 == 5;
                let x = self.reg(0, size);
                let p = if signed {
                    (sext(x, size) as i128 * sext(a, size) as i128) as u128
                } else {
                    x as u128 * a as u128
                };
                let lo = p as u64 & m;
                let hi = (p >> (size * 8)) as u64 & m;
                let over = if signed {
                    p as i128 != sext(lo, size) as i128
                } else {
                    hi != 0
                };
                if size == 1 {
                    self.set_reg(0, 2, p as u64 & 0xffff);
                } else {
                    self.set_reg(0, size, lo);
                    self.set_reg(2, size, hi);
                }
                self.set_cc(K_MUL, size, lo, over as u64);
            }
            k => {
                if a == 0 {
                    return Err(Exc::DE);
                }
                let n = if size == 1 {
                    self.reg(0, 2) as u128
                } else {
                    (self.reg(2, size) as u128) << (size * 8) | self.reg(0, size) as u128
                };
                let (q, r) = if k == 6 {
                    let d = a as u128;
                    // 64-bit fast path: 128-bit division is slow on wasm.
                    let (q, r) = if n >> 64 == 0 {
                        ((n as u64 / a) as u128, n as u64 % a)
                    } else {
                        (n / d, (n % d) as u64)
                    };
                    if q > m as u128 {
                        return Err(Exc::DE);
                    }
                    (q as u64, r)
                } else {
                    let s = 128 - size * 16;
                    let n = ((n << s) as i128) >> s;
                    let d = sext(a, size) as i128;
                    let (q, r) = match i64::try_from(n) {
                        Ok(n) if n != i64::MIN => {
                            ((n / d as i64) as i128, (n % d as i64) as i128)
                        }
                        _ => {
                            let q = n.checked_div(d).ok_or(Exc::DE)?;
                            (q, n % d)
                        }
                    };
                    let lim = 1i128 << (size * 8 - 1);
                    if q >= lim || q < -lim {
                        return Err(Exc::DE);
                    }
                    (q as u64, r as u64)
                };
                if size == 1 {
                    self.set_reg(0, 2, q & 0xff | (r & 0xff) << 8);
                } else {
                    self.set_reg(0, size, q);
                    self.set_reg(2, size, r);
                }
            }
        }
        Ok(())
    }

    fn incdec(&mut self, i: &Insn, size: u32) -> Res<()> {
        let a = self.rm(i, size)?;
        let inc = i.reg & 7 == 0;
        let r = if inc { a.wrapping_add(1) } else { a.wrapping_sub(1) } & mask(size);
        let cf = self.cf();
        self.set_rm(i, size, r)?;
        self.set_cc(if inc { K_INC } else { K_DEC }, size, r, cf);
        Ok(())
    }

    fn imul2(&mut self, i: &Insn, a: u64, b: u64) {
        let size = i.osz as u32;
        let p = sext(a, size) as i128 * sext(b, size) as i128;
        let r = p as u64 & mask(size);
        self.set_reg(i.reg, size, r);
        self.set_cc(K_MUL, size, r, (p != sext(r, size) as i128) as u64);
    }

    fn bit_op(&mut self, i: &Insn, kind: u8, bit: u64, from_reg: bool) -> Res<()> {
        let size = i.osz as u32;
        let bits = size as u64 * 8;
        let n = bit & (bits - 1);
        let addr = if i.rm_is_reg {
            0
        } else if from_reg {
            // A register bit offset addresses memory beyond the operand.
            let word = sext(bit, size) >> bits.trailing_zeros();
            let a = self.lea(i).wrapping_add((word * size as i64) as u64);
            (if i.addr32 { a as u32 as u64 } else { a }).wrapping_add(self.seg_base(i))
        } else {
            self.ea(i)
        };
        let v = if i.rm_is_reg { self.reg(i.rm, size) } else { self.ld(addr, size)? };
        let r = match kind {
            0 => v,
            1 => v | 1 << n,
            2 => v & !(1 << n),
            _ => v ^ 1 << n,
        };
        if kind != 0 {
            if i.rm_is_reg {
                self.set_reg(i.rm, size, r);
            } else {
                self.st(addr, size, r)?;
            }
        }
        let f = self.arith_flags() & !CF | v >> n & 1;
        self.set_arith(f);
        Ok(())
    }

    fn require_io(&self, port: u16) -> Res<()> {
        let _ = port;
        if self.cpl() as u64 > self.rflags >> 12 & 3 { Err(Exc::gp(0)) } else { Ok(()) }
    }
    fn require_cpl0(&self) -> Res<()> {
        if self.cpl() != 0 { Err(Exc::gp(0)) } else { Ok(()) }
    }

    /// MOVS, STOS, LODS, CMPS, SCAS with optional REP. Progress is committed per step so
    /// that a fault in the middle resumes correctly.
    fn string(&mut self, i: &Insn) -> Res<()> {
        let op = i.op as u8;
        let size = if op & 1 == 0 { 1 } else { i.osz as u32 };
        let step = if self.rflags & DF != 0 { -(size as i64) } else { size as i64 } as u64;
        let rep = i.rep != REP_NONE;
        let amask = if i.addr32 { 0xffff_ffff } else { !0u64 };
        let seg = self.seg_base(i);
        loop {
            let count = self.regs[RCX] & amask;
            if rep && count == 0 {
                return Ok(());
            }
            let si = (self.regs[RSI] & amask).wrapping_add(seg);
            let di = self.regs[RDI] & amask;
            let mut done = 1;
            let mut stop = false;
            match op & 0xfe {
                0xa4 => {
                    done = if rep { self.movs_bulk(si, di, count, size) } else { 0 };
                    if done == 0 {
                        let v = self.ld(si, size)?;
                        self.st(di, size, v)?;
                        done = 1;
                    }
                }
                0xaa => {
                    let v = self.reg(0, size);
                    done = if rep { self.stos_bulk(di, v, count, size) } else { 0 };
                    if done == 0 {
                        self.st(di, size, v)?;
                        done = 1;
                    }
                }
                0xac => {
                    let v = self.ld(si, size)?;
                    self.set_reg(0, size, v);
                }
                0xa6 => {
                    let a = self.ld(si, size)?;
                    let b = self.ld(di, size)?;
                    self.set_cc(K_SUB, size, a.wrapping_sub(b) & mask(size), b);
                    stop = (a == b) != (i.rep == REP_F3);
                }
                _ => {
                    let a = self.reg(0, size);
                    let b = self.ld(di, size)?;
                    self.set_cc(K_SUB, size, a.wrapping_sub(b) & mask(size), b);
                    stop = (a == b) != (i.rep == REP_F3);
                }
            }
            let adv = |r: u64| r.wrapping_add(step.wrapping_mul(done)) & amask;
            if matches!(op & 0xfe, 0xa4 | 0xa6 | 0xac) {
                self.regs[RSI] = adv(self.regs[RSI]);
            }
            if op & 0xfe != 0xac {
                self.regs[RDI] = adv(self.regs[RDI]);
            }
            if !rep {
                return Ok(());
            }
            self.regs[RCX] = count.wrapping_sub(done) & amask;
            if stop {
                return Ok(());
            }
        }
    }

    /// Copy as many elements as fit in the current source and destination pages.
    fn movs_bulk(&mut self, si: u64, di: u64, count: u64, size: u32) -> u64 {
        if self.rflags & DF != 0 {
            return 0;
        }
        let room = (PAGE - si % PAGE).min(PAGE - di % PAGE) / size as u64;
        let n = room.min(count);
        let bytes = n * size as u64;
        // An overlapping forward copy replicates bytes; leave that to the element loop.
        if n == 0 || di.wrapping_sub(si) < bytes {
            return 0;
        }
        match (self.tlb_hit(si, 1, RD), self.tlb_hit(di, 1, WR)) {
            (Some(s), Some(d)) => unsafe { std::ptr::copy(s, d, bytes as usize) },
            _ => return 0,
        }
        n
    }

    fn stos_bulk(&mut self, di: u64, v: u64, count: u64, size: u32) -> u64 {
        if self.rflags & DF != 0 {
            return 0;
        }
        let n = ((PAGE - di % PAGE) / size as u64).min(count);
        if n == 0 {
            return 0;
        }
        let Some(d) = self.tlb_hit(di, 1, WR) else { return 0 };
        unsafe {
            if v == (v & 0xff).wrapping_mul(0x0101_0101_0101_0101) & mask(size) {
                std::ptr::write_bytes(d, v as u8, (n * size as u64) as usize);
            } else {
                for k in 0..(n * size as u64) as usize {
                    *d.add(k) = (v >> (k % size as usize * 8)) as u8;
                }
            }
        }
        n
    }

    fn cmpxchg_wide(&mut self, i: &Insn) -> Res<()> {
        let a = self.ea(i);
        let half = i.osz.max(4) as u32;
        let (lo, hi) = if half == 8 {
            if a & 15 != 0 {
                return Err(Exc::gp(0));
            }
            // Probe for write first: the instruction always performs a locked store.
            let v = self.ld128(a)?;
            (v as u64, (v >> 64) as u64)
        } else {
            let v = self.ld(a, 8)?;
            (v & 0xffff_ffff, v >> 32)
        };
        let equal = lo == self.reg(0, half) && hi == self.reg(2, half);
        let (nlo, nhi) = if equal { (self.reg(3, half), self.reg(1, half)) } else { (lo, hi) };
        if half == 8 {
            self.st128(a, nlo as u128 | (nhi as u128) << 64)?;
        } else {
            self.st(a, 8, nlo | nhi << 32)?;
        }
        if !equal {
            self.set_reg(0, half, lo);
            self.set_reg(2, half, hi);
        }
        let f = self.arith_flags() & !ZF | if equal { ZF } else { 0 };
        self.set_arith(f);
        Ok(())
    }

    fn group7(&mut self, i: &Insn) -> Res<()> {
        if i.rm_is_reg {
            match (i.reg & 7, i.rm & 7) {
                (7, 0) => {
                    self.require_cpl0()?;
                    std::mem::swap(&mut self.base[GS], &mut self.kernel_gs);
                    return Ok(());
                }
                (7, 1) => {
                    self.regs[RCX] = self.tsc_aux as u32 as u64;
                    self.rdtsc();
                    return Ok(());
                }
                (4, _) => {
                    let v = self.cr0;
                    return self.set_rm(i, i.osz as u32, v);
                }
                (6, _) => {
                    self.require_cpl0()?;
                    self.cr0 = self.cr0 & !0xe | self.reg(i.rm, 2) & 0xf;
                    return Ok(());
                }
                _ => return Err(Exc::UD),
            }
        }
        let a = self.ea(i);
        match i.reg & 7 {
            k @ (0 | 1) => {
                let t = if k == 0 { self.gdt } else { self.idt };
                self.st(a, 2, t.1 as u64)?;
                self.st(a + 2, 8, t.0)
            }
            k @ (2 | 3) => {
                self.require_cpl0()?;
                let t = (self.ld(a + 2, 8)?, self.ld(a, 2)? as u16);
                if k == 2 { self.gdt = t } else { self.idt = t }
                Ok(())
            }
            4 => {
                let v = self.cr0;
                self.st(a, 2, v)
            }
            6 => {
                self.require_cpl0()?;
                self.cr0 = self.cr0 & !0xe | self.ld(a, 2)? & 0xf;
                Ok(())
            }
            7 => {
                self.require_cpl0()?;
                crate::run::helpers::event(if a >> 63 != 0 { 7 } else { 8 });
                self.invalidate_page(a);
                Ok(())
            }
            _ => Err(Exc::UD),
        }
    }

    fn rdtsc(&mut self) {
        let t = self.tsc();
        self.regs[RAX] = t as u32 as u64;
        self.regs[RDX] = t >> 32;
    }

    fn mov_cr(&mut self, i: &Insn) -> Res<()> {
        self.require_cpl0()?;
        if i.op & 2 == 0 {
            let v = match i.reg {
                0 => self.cr0,
                2 => self.cr2,
                3 => self.cr3,
                4 => self.cr4,
                8 => 0,
                _ => return Err(Exc::UD),
            };
            self.regs[i.rm as usize] = v;
        } else {
            let v = self.regs[i.rm as usize];
            match i.reg {
                0 => {
                    self.cr0 = v;
                    self.efer = self.efer & !(1 << 10)
                        | if v >> 31 & 1 != 0 && self.efer >> 8 & 1 != 0 { 1 << 10 } else { 0 };
                    self.tlb.flush();
                    self.flush_regions(true, true);
                }
                2 => self.cr2 = v,
                3 => {
                    self.cr3 = v;
                    self.tlb.flush_address_space();
                    crate::run::helpers::event(9);
                    // Kernel text is mapped identically in every address space.
                    self.flush_regions(false, true);
                }
                4 => {
                    self.cr4 = v;
                    self.tlb.flush();
                    self.flush_regions(true, true);
                }
                8 => {}
                _ => return Err(Exc::UD),
            }
        }
        Ok(())
    }

    /// Execute one instruction. On entry `rip` points just past it.
    pub fn exec(&mut self, i: &Insn) -> Res<()> {
        match i.op >> 8 {
            0 => self.exec_one_byte(i),
            1 => self.exec_0f(i),
            _ => self.exec_0f38_3a(i),
        }
    }

    #[inline(always)]
    fn exec_one_byte(&mut self, i: &Insn) -> Res<()> {
        let op = i.op as u8;
        let size = if op & 1 == 0 { 1 } else { i.osz as u32 };
        match op {
            0x00..=0x3f => {
                let kind = op >> 3;
                let (a, b, to_rm) = match op & 7 {
                    0 | 1 => (self.rm(i, size)?, self.greg(i, i.reg, size), true),
                    2 | 3 => (self.greg(i, i.reg, size), self.rm(i, size)?, false),
                    _ => (self.reg(0, size), i.imm as u64 & mask(size), false),
                };
                let (r, cck, src) = self.alu(kind, size, a, b);
                if kind != 7 {
                    if to_rm {
                        self.set_rm(i, size, r)?;
                    } else if op & 7 >= 4 {
                        self.set_reg(0, size, r);
                    } else {
                        self.set_greg(i, i.reg, size, r);
                    }
                }
                self.set_cc(cck, size, r, src);
            }
            0x50..=0x57 => {
                let v = self.regs[i.rm as usize];
                if i.p66 {
                    let sp = self.regs[RSP].wrapping_sub(2);
                    self.st(sp, 2, v)?;
                    self.regs[RSP] = sp;
                } else {
                    self.push(v)?;
                }
            }
            0x58..=0x5f => {
                if i.p66 {
                    let v = self.ld(self.regs[RSP], 2)?;
                    self.regs[RSP] = self.regs[RSP].wrapping_add(2);
                    self.set_reg(i.rm, 2, v);
                } else {
                    let v = self.pop()?;
                    self.regs[i.rm as usize] = v;
                }
            }
            0x63 => {
                let v = self.rm(i, i.osz.min(4) as u32)?;
                self.set_reg(i.reg, i.osz as u32, sext(v, i.osz.min(4) as u32) as u64);
            }
            0x68 | 0x6a => self.push(i.imm as u64)?,
            0x69 | 0x6b => {
                let a = self.rm(i, i.osz as u32)?;
                self.imul2(i, a, i.imm as u64);
            }
            0x6c..=0x6f => {
                self.require_io(0)?;
                return self.string_io(i, size.min(4));
            }
            0x70..=0x7f => {
                if self.cond(op) {
                    self.rip = self.rip.wrapping_add(i.imm as u64);
                }
            }
            0x80 | 0x81 | 0x83 => {
                let a = self.rm(i, size)?;
                let (r, cck, src) = self.alu(i.reg, size, a, i.imm as u64 & mask(size));
                if i.reg & 7 != 7 {
                    self.set_rm(i, size, r)?;
                }
                self.set_cc(cck, size, r, src);
            }
            0x84 | 0x85 => {
                let r = self.rm(i, size)? & self.greg(i, i.reg, size);
                self.set_cc(K_LOGIC, size, r, 0);
            }
            0x86 | 0x87 => {
                let a = self.rm(i, size)?;
                let b = self.greg(i, i.reg, size);
                self.set_rm(i, size, b)?;
                self.set_greg(i, i.reg, size, a);
            }
            0x88 | 0x89 => {
                let v = self.greg(i, i.reg, size);
                self.set_rm(i, size, v)?;
            }
            0x8a | 0x8b => {
                let v = self.rm(i, size)?;
                self.set_greg(i, i.reg, size, v);
            }
            0x8c => {
                let v = *self.sel.get(i.reg as usize & 7).ok_or(Exc::UD)? as u64;
                let n = if i.rm_is_reg { i.osz as u32 } else { 2 };
                self.set_rm(i, n, v)?;
            }
            0x8d => {
                if i.rm_is_reg {
                    return Err(Exc::UD);
                }
                let a = self.lea(i);
                self.set_reg(i.reg, i.osz as u32, a);
            }
            0x8e => {
                let seg = i.reg as usize & 7;
                if seg == CS || seg > 5 {
                    return Err(Exc::UD);
                }
                let v = self.rm(i, 2)?;
                self.load_seg(seg, v as u16)?;
                self.shadow |= seg == SS;
            }
            0x8f => {
                let n = if i.p66 { 2 } else { 8 };
                let v = self.ld(self.regs[RSP], n)?;
                // The address is computed after RSP has been incremented.
                let old = self.regs[RSP];
                self.regs[RSP] = old.wrapping_add(n as u64);
                if let Err(e) = self.set_rm(i, n, v) {
                    self.regs[RSP] = old;
                    return Err(e);
                }
            }
            0x90 if i.rex & 1 == 0 => {} // NOP / PAUSE
            0x90..=0x97 => {
                let n = i.osz as u32;
                let (a, b) = (self.reg(0, n), self.reg(i.rm, n));
                self.set_reg(0, n, b);
                self.set_reg(i.rm, n, a);
            }
            0x98 => {
                let n = i.osz as u32;
                let v = sext(self.reg(0, n / 2), n / 2) as u64;
                self.set_reg(0, n, v);
            }
            0x99 => {
                let n = i.osz as u32;
                let v = (sext(self.reg(0, n), n) >> 63) as u64;
                self.set_reg(2, n, v);
            }
            0x9b => {}
            0x9c => {
                let f = self.eflags() & !RF;
                if i.p66 {
                    let sp = self.regs[RSP].wrapping_sub(2);
                    self.st(sp, 2, f)?;
                    self.regs[RSP] = sp;
                } else {
                    self.push(f)?;
                }
            }
            0x9d => {
                let mut f = if i.p66 {
                    let v = self.ld(self.regs[RSP], 2)?;
                    self.regs[RSP] = self.regs[RSP].wrapping_add(2);
                    v | self.eflags() & !0xffff
                } else {
                    self.pop()?
                };
                let cpl = self.cpl() as u64;
                let mut allowed = ARITH | TF | DF | NT | AC | ID;
                if cpl == 0 {
                    allowed |= IOPL;
                }
                if cpl <= self.rflags >> 12 & 3 {
                    allowed |= IF;
                }
                f = f & allowed | self.eflags() & !allowed;
                self.set_eflags(f & !RF);
            }
            0x9e => {
                let f = self.arith_flags() & OF | self.regs[RAX] >> 8 & 0xd5;
                self.set_arith(f);
            }
            0x9f => {
                let f = self.arith_flags() & 0xd5 | 2;
                self.regs[RAX] = self.regs[RAX] & !0xff00 | f << 8;
            }
            0xa0..=0xa3 => {
                let a = (i.imm as u64).wrapping_add(self.seg_base(i));
                if op < 0xa2 {
                    let v = self.ld(a, size)?;
                    self.set_reg(0, size, v);
                } else {
                    self.st(a, size, self.reg(0, size))?;
                }
            }
            0xa4..=0xa7 | 0xaa..=0xaf => return self.string(i),
            0xa8 | 0xa9 => {
                let r = self.reg(0, size) & i.imm as u64;
                self.set_cc(K_LOGIC, size, r, 0);
            }
            0xb0..=0xb7 => self.set_reg8(i, i.rm, i.imm as u64),
            0xb8..=0xbf => self.set_reg(i.rm, i.osz as u32, i.imm as u64),
            0xc0 | 0xc1 => return self.group2(i, size, i.imm as u64),
            0xd0 | 0xd1 => return self.group2(i, size, 1),
            0xd2 | 0xd3 => return self.group2(i, size, self.regs[RCX] & 0xff),
            0xc2 | 0xc3 => {
                let to = self.pop()?;
                self.regs[RSP] = self.regs[RSP].wrapping_add(i.imm as u64);
                self.rip = to;
            }
            0xc6 | 0xc7 => self.set_rm(i, size, i.imm as u64)?,
            0xc8 => {
                if i.imm >> 16 & 31 != 0 {
                    return Err(Exc::UD); // nested ENTER frames are not used by any compiler
                }
                self.push(self.regs[RBP])?;
                self.regs[RBP] = self.regs[RSP];
                self.regs[RSP] = self.regs[RSP].wrapping_sub(i.imm as u64 & 0xffff);
            }
            0xc9 => {
                let v = self.ld(self.regs[RBP], 8)?;
                self.regs[RSP] = self.regs[RBP].wrapping_add(8);
                self.regs[RBP] = v;
            }
            0xca | 0xcb => {
                let n = i.osz as u64;
                let sp = self.regs[RSP];
                let ip = self.ld(sp, n as u32)?;
                let cs = self.ld(sp + n, n as u32)? as u16;
                if cs & 3 != self.sel[CS] & 3 {
                    return Err(Exc::gp(cs as u32 & !3));
                }
                self.load_cs(cs)?;
                self.regs[RSP] = sp + 2 * n + i.imm as u64;
                self.rip = ip;
            }
            0xcc => self.deliver(Exc { vec: 3, err: None }, true)?,
            0xcd => self.deliver(Exc { vec: i.imm as u8, err: None }, true)?,
            0xcf => {
                if i.osz != 8 {
                    return Err(Exc::UD);
                }
                return self.iretq();
            }
            0xd7 => {
                let mut a = self.regs[RBX].wrapping_add(self.regs[RAX] & 0xff);
                if i.addr32 {
                    a = a as u32 as u64;
                }
                let v = self.ld(a.wrapping_add(self.seg_base(i)), 1)?;
                self.set_reg(0, 1, v);
            }
            0xd8..=0xdf => return self.exec_x87(i),
            0xe0..=0xe3 => {
                let m = if i.addr32 { 0xffff_ffff } else { !0 };
                let mut c = self.regs[RCX] & m;
                if op != 0xe3 {
                    c = c.wrapping_sub(1) & m;
                    self.regs[RCX] = c;
                }
                let zf = self.arith_flags() & ZF != 0;
                if match op {
                    0xe0 => c != 0 && !zf,
                    0xe1 => c != 0 && zf,
                    0xe2 => c != 0,
                    _ => c == 0,
                } {
                    self.rip = self.rip.wrapping_add(i.imm as u64);
                }
            }
            0xe4 | 0xe5 | 0xec | 0xed => {
                let port = if op < 0xe8 { i.imm as u8 as u16 } else { self.regs[RDX] as u16 };
                self.require_io(port)?;
                let n = size.min(4);
                let v = self.bus.io_read(port, n);
                self.set_reg(0, n, v as u64);
            }
            0xe6 | 0xe7 | 0xee | 0xef => {
                let port = if op < 0xe8 { i.imm as u8 as u16 } else { self.regs[RDX] as u16 };
                self.require_io(port)?;
                let n = size.min(4);
                let v = self.reg(0, n) as u32;
                self.bus.io_write(port, n, v);
            }
            0xe8 => {
                self.push(self.rip)?;
                self.rip = self.rip.wrapping_add(i.imm as u64);
            }
            0xe9 | 0xeb => self.rip = self.rip.wrapping_add(i.imm as u64),
            0xf1 => return Err(Exc { vec: 1, err: None }),
            0xf4 => {
                self.require_cpl0()?;
                self.halted = true;
                self.shadow = false; // HLT itself was the instruction after STI
            }
            0xf5 => {
                let f = self.arith_flags() ^ CF;
                self.set_arith(f);
            }
            0xf6 | 0xf7 => return self.group3(i, size),
            0xf8 | 0xf9 => {
                let f = self.arith_flags() & !CF | (op & 1) as u64;
                self.set_arith(f);
            }
            0xfa | 0xfb => {
                if self.cpl() as u64 > self.rflags >> 12 & 3 {
                    return Err(Exc::gp(0));
                }
                if op == 0xfa {
                    self.rflags &= !IF;
                } else {
                    self.shadow |= self.rflags & IF == 0;
                    self.rflags |= IF;
                }
            }
            0xfc => self.rflags &= !DF,
            0xfd => self.rflags |= DF,
            0xfe if i.reg & 7 < 2 => return self.incdec(i, 1),
            0xff => match i.reg & 7 {
                0 | 1 => return self.incdec(i, size),
                2 => {
                    let to = self.rm(i, 8)?;
                    self.push(self.rip)?;
                    self.rip = to;
                }
                4 => self.rip = self.rm(i, 8)?,
                6 => {
                    let v = self.rm(i, 8)?;
                    self.push(v)?;
                }
                _ => return Err(Exc::UD),
            },
            _ => return Err(Exc::UD),
        }
        Ok(())
    }

    fn string_io(&mut self, i: &Insn, size: u32) -> Res<()> {
        let out = i.op & 2 != 0;
        let step = if self.rflags & DF != 0 { -(size as i64) } else { size as i64 } as u64;
        let port = self.regs[RDX] as u16;
        while i.rep == REP_NONE || self.regs[RCX] != 0 {
            if out {
                let v = self.ld(self.regs[RSI].wrapping_add(self.seg_base(i)), size)?;
                self.bus.io_write(port, size, v as u32);
                self.regs[RSI] = self.regs[RSI].wrapping_add(step);
            } else {
                let v = self.bus.io_read(port, size);
                self.st(self.regs[RDI], size, v as u64)?;
                self.regs[RDI] = self.regs[RDI].wrapping_add(step);
            }
            if i.rep == REP_NONE {
                break;
            }
            self.regs[RCX] -= 1;
        }
        Ok(())
    }

    fn exec_0f(&mut self, i: &Insn) -> Res<()> {
        let op = i.op as u8;
        let osz = i.osz as u32;
        let bsz = if op & 1 == 0 { 1 } else { osz };
        match op {
            0x00 => match i.reg & 7 {
                0 => self.set_rm(i, if i.rm_is_reg { osz } else { 2 }, self.ldtr as u64)?,
                1 => self.set_rm(i, if i.rm_is_reg { osz } else { 2 }, self.tr.0 as u64)?,
                2 => {
                    self.require_cpl0()?;
                    self.ldtr = self.rm(i, 2)? as u16;
                }
                3 => {
                    self.require_cpl0()?;
                    let s = self.rm(i, 2)? as u16;
                    self.load_tr(s)?;
                }
                k @ (4 | 5) => {
                    let s = self.rm(i, 2)? as u16;
                    let ok = s & !3 != 0 && self.descriptor(s).is_ok_and(|d| {
                        let code = d >> 43 & 1 != 0;
                        let rw = d >> 41 & 1 != 0;
                        d >> 44 & 1 != 0
                            && d >> 45 & 3 >= self.cpl() as u64
                            && if k == 4 { !code || rw } else { !code && rw }
                    });
                    let f = self.arith_flags() & !ZF | if ok { ZF } else { 0 };
                    self.set_arith(f);
                }
                _ => return Err(Exc::UD),
            },
            0x01 => return self.group7(i),
            0x02 | 0x03 => {
                let s = self.rm(i, 2)? as u16;
                let d = if s & !3 == 0 { None } else { self.descriptor(s).ok() };
                let mut f = self.arith_flags() & !ZF;
                if let Some(d) = d.filter(|d| d >> 45 & 3 >= self.cpl() as u64) {
                    f |= ZF;
                    let v = if op == 2 {
                        d >> 32 & 0x00f0_ff00
                    } else {
                        let l = d & 0xffff | d >> 32 & 0xf_0000;
                        if d >> 55 & 1 != 0 { l << 12 | 0xfff } else { l }
                    };
                    self.set_reg(i.reg, osz, v);
                }
                self.set_arith(f);
            }
            0x05 => return self.syscall(),
            0x06 => {
                self.require_cpl0()?;
                self.cr0 &= !8;
            }
            0x07 => return self.sysret(i.w()),
            0x08 | 0x09 => self.require_cpl0()?,
            0x0b | 0xb9 | 0xff => return Err(Exc::UD),
            0x0d | 0x18..=0x1f => {
                // Prefetch and multi-byte NOPs. RDSSP (F3 0F 1E) is also a NOP without CET.
            }
            0x20..=0x23 => {
                if op & 1 == 0 {
                    return self.mov_cr(i);
                }
                self.require_cpl0()?;
                if op == 0x21 {
                    self.regs[i.rm as usize] = self.dr[i.reg as usize & 7];
                } else {
                    self.dr[i.reg as usize & 7] = self.regs[i.rm as usize];
                }
            }
            0x30 => {
                self.require_cpl0()?;
                let v = self.regs[RAX] & 0xffff_ffff | self.regs[RDX] << 32;
                self.wrmsr(self.regs[RCX] as u32, v)?;
            }
            0x31 => self.rdtsc(),
            0x32 => {
                self.require_cpl0()?;
                let v = self.rdmsr(self.regs[RCX] as u32)?;
                self.regs[RAX] = v as u32 as u64;
                self.regs[RDX] = v >> 32;
            }
            0x33 => return Err(Exc::gp(0)),
            0x40..=0x4f => {
                let v = self.rm(i, osz)?;
                let v = if self.cond(op) { v } else { self.reg(i.reg, osz) };
                self.set_reg(i.reg, osz, v);
            }
            0x80..=0x8f => {
                if self.cond(op) {
                    self.rip = self.rip.wrapping_add(i.imm as u64);
                }
            }
            0x90..=0x9f => {
                let v = self.cond(op) as u64;
                self.set_rm(i, 1, v)?;
            }
            0xa0 => self.push(self.sel[FS] as u64)?,
            0xa8 => self.push(self.sel[GS] as u64)?,
            0xa1 | 0xa9 => {
                let v = self.ld(self.regs[RSP], 8)?;
                self.load_seg(if op == 0xa1 { FS } else { GS }, v as u16)?;
                self.regs[RSP] = self.regs[RSP].wrapping_add(8);
            }
            0xa2 => self.cpuid(),
            0xa3 | 0xab | 0xb3 | 0xbb => {
                return self.bit_op(i, op >> 3 & 3, self.reg(i.reg, osz), true)
            }
            0xba if i.reg & 4 != 0 => return self.bit_op(i, i.reg & 3, i.imm as u64, false),
            0xa4 | 0xac => return self.double_shift(i, i.imm as u64, op == 0xa4),
            0xa5 | 0xad => return self.double_shift(i, self.regs[RCX], op == 0xa5),
            0xae => return self.group15(i),
            0xaf => {
                let b = self.rm(i, osz)?;
                self.imul2(i, self.reg(i.reg, osz), b);
            }
            0xb0 | 0xb1 => {
                let d = self.rm(i, bsz)?;
                let a = self.reg(0, bsz);
                let new = if a == d { self.greg(i, i.reg, bsz) } else { d };
                // The destination is always written, so a read-only page always faults.
                if !(i.rm_is_reg && a != d) {
                    self.set_rm(i, bsz, new)?;
                }
                if a != d {
                    self.set_reg(0, bsz, d);
                }
                self.set_cc(K_SUB, bsz, a.wrapping_sub(d) & mask(bsz), d);
            }
            0xb6 | 0xb7 | 0xbe | 0xbf => {
                let n = if op & 1 == 0 { 1 } else { 2 };
                let v = self.rm(i, n)?;
                let v = if op & 8 != 0 { sext(v, n) as u64 } else { v };
                self.set_reg(i.reg, osz, v);
            }
            0xb8 if i.rep == REP_F3 => {
                let v = self.rm(i, osz)?;
                self.set_reg(i.reg, osz, v.count_ones() as u64);
                self.set_arith(if v == 0 { ZF } else { 0 });
            }
            0xbc | 0xbd => {
                // TZCNT/LZCNT are not advertised, so F3 forms behave as BSF/BSR.
                let v = self.rm(i, osz)?;
                if v != 0 {
                    let r = if op == 0xbc { v.trailing_zeros() } else { 63 - v.leading_zeros() };
                    self.set_reg(i.reg, osz, r as u64);
                }
                self.set_cc(K_LOGIC, osz, v, 0);
            }
            0xc0 | 0xc1 => {
                let a = self.rm(i, bsz)?;
                let b = self.greg(i, i.reg, bsz);
                let r = a.wrapping_add(b) & mask(bsz);
                if i.rm_is_reg {
                    self.set_greg(i, i.reg, bsz, a);
                    self.set_greg(i, i.rm, bsz, r);
                } else {
                    self.set_rm(i, bsz, r)?;
                    self.set_greg(i, i.reg, bsz, a);
                }
                self.set_cc(K_ADD, bsz, r, b);
            }
            0xc3 if i.rep == REP_NONE && !i.p66 && !i.rm_is_reg => {
                let v = self.reg(i.reg, osz);
                self.set_rm(i, osz, v)?;
            }
            0xc7 => match (i.reg & 7, i.rm_is_reg) {
                (1, false) => return self.cmpxchg_wide(i),
                (6 | 7, true) => {
                    let v = self.bus.random();
                    self.set_reg(i.rm, osz, v);
                    self.set_arith(CF);
                }
                _ => return Err(Exc::UD),
            },
            0xc8..=0xcf => {
                let v = self.regs[i.rm as usize];
                let r = if osz == 8 { v.swap_bytes() } else { (v as u32).swap_bytes() as u64 };
                self.set_reg(i.rm, osz.max(4), r);
            }
            _ => return self.exec_sse(i),
        }
        Ok(())
    }

    fn exec_0f38_3a(&mut self, i: &Insn) -> Res<()> {
        match i.op {
            // MOVBE is not advertised but decodes cheaply; CRC32 shares the opcodes.
            0x2f0 | 0x2f1 if i.rep == REP_F2 => {
                let n = if i.op & 1 == 0 { 1 } else { i.osz as u32 };
                let v = self.rm(i, n)?;
                let mut crc = self.regs[i.reg as usize] as u32;
                for k in 0..n {
                    crc ^= (v >> (k * 8)) as u8 as u32;
                    for _ in 0..8 {
                        crc = crc >> 1 ^ if crc & 1 != 0 { 0x82f6_3b78 } else { 0 };
                    }
                }
                self.set_reg(i.reg, 8, crc as u64);
                Ok(())
            }
            _ => self.exec_sse3x(i),
        }
    }

    fn group15(&mut self, i: &Insn) -> Res<()> {
        if i.rm_is_reg {
            return match (i.rep, i.reg & 7) {
                (REP_F3, k @ 0..=3) => {
                    if self.cr4 >> 16 & 1 == 0 {
                        return Err(Exc::UD);
                    }
                    let seg = if k & 1 == 0 { FS } else { GS };
                    let n = i.osz.max(4) as u32;
                    if k < 2 {
                        self.set_reg(i.rm, n, self.base[seg]);
                    } else {
                        self.base[seg] = self.reg(i.rm, n);
                    }
                    Ok(())
                }
                (_, 5..=7) => Ok(()), // fences
                _ => Err(Exc::UD),
            };
        }
        let a = self.ea(i);
        match i.reg & 7 {
            0 => self.fxsave(a),
            1 => self.fxrstor(a),
            2 => {
                self.mxcsr = self.ld(a, 4)? as u32;
                Ok(())
            }
            3 => self.st(a, 4, self.mxcsr as u64),
            7 => Ok(()), // CLFLUSH
            _ => Err(Exc::UD),
        }
    }
}
