//! x87 with software 80-bit extended arithmetic. Precision control and exception flags are
//! not modelled; transcendental functions are evaluated in f64.

use crate::mmu::{RD, WR};
use crate::cpu::*;
use crate::decode::*;
use crate::flags::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(C)]
pub struct F80 {
    pub m: u64,
    /// Sign in bit 15, biased exponent below it.
    pub se: u16,
}

const EXP: i32 = 0x7fff;
const BIAS: i32 = 16383;
const TOP: u64 = 1 << 63;

impl F80 {
    pub const ZERO: F80 = F80 { m: 0, se: 0 };
    pub const ONE: F80 = F80 { m: TOP, se: BIAS as u16 };
    pub const NAN: F80 = F80 { m: 3 << 62, se: 0xffff };

    fn exp(self) -> i32 {
        (self.se & 0x7fff) as i32
    }
    pub fn sign(self) -> bool {
        self.se >> 15 != 0
    }
    pub fn is_nan(self) -> bool {
        self.exp() == EXP && self.m << 1 != 0
    }
    pub fn is_inf(self) -> bool {
        self.exp() == EXP && self.m << 1 == 0
    }
    pub fn is_zero(self) -> bool {
        self.m == 0
    }
    pub fn neg(self) -> F80 {
        F80 { m: self.m, se: self.se ^ 0x8000 }
    }
    pub fn abs(self) -> F80 {
        F80 { m: self.m, se: self.se & 0x7fff }
    }
    fn quiet(self) -> F80 {
        F80 { m: self.m | 3 << 62, se: self.se }
    }
    /// NaN result of a two-operand instruction: the one with the larger significand.
    fn pick_nan(self, o: F80) -> F80 {
        let (a, b) = (self.quiet(), o.quiet());
        if !o.is_nan() || (self.is_nan() && (a.m > b.m || (a.m == b.m && !a.sign()))) { a } else { b }
    }
    fn inf(sign: bool) -> F80 {
        F80 { m: TOP, se: EXP as u16 | (sign as u16) << 15 }
    }
    /// Exponent and normalised mantissa of a finite nonzero value.
    fn norm(self) -> (i32, u64) {
        let z = self.m.leading_zeros();
        (self.exp().max(1) - z as i32, self.m << z)
    }

    /// Round `m * 2^(e - BIAS - 127)` to nearest even, where bit 127 is the leading bit.
    /// The lowest bit of `m` may be used as a sticky bit.
    fn pack(sign: bool, mut e: i32, mut m: u128) -> F80 {
        if m == 0 {
            return F80 { m: 0, se: (sign as u16) << 15 };
        }
        let z = m.leading_zeros();
        m <<= z;
        e -= z as i32;
        if e <= 0 {
            let s = (1 - e) as u32;
            m = if s > 127 { 1 } else { m >> s | (m << (128 - s) != 0) as u128 };
            e = 0;
        }
        let mut hi = (m >> 64) as u64;
        let lo = m as u64;
        if lo > TOP || (lo == TOP && hi & 1 != 0) {
            let (h, over) = hi.overflowing_add(1);
            hi = h;
            if over {
                hi = TOP;
                e += 1;
            }
        }
        if e == 0 && hi & TOP != 0 {
            e = 1;
        }
        if e >= EXP {
            return F80::inf(sign);
        }
        F80 { m: hi, se: e as u16 | (sign as u16) << 15 }
    }

    pub fn from_i64(v: i64) -> F80 {
        F80::pack(v < 0, BIAS + 63, (v.unsigned_abs() as u128) << 64)
    }

    pub fn from_f64(v: f64) -> F80 {
        let b = v.to_bits();
        let sign = b >> 63 != 0;
        let (e, f) = ((b >> 52 & 0x7ff) as i32, b << 12 >> 1);
        match e {
            0x7ff => F80 { m: TOP | f | if f != 0 { 1 << 62 } else { 0 }, se: 0x7fff | (sign as u16) << 15 },
            0 => F80::pack(sign, BIAS - 1022, (f as u128) << 64),
            _ => F80 { m: TOP | f, se: (e - 1023 + BIAS) as u16 | (sign as u16) << 15 },
        }
    }
    pub fn from_f32(v: f32) -> F80 {
        F80::from_f64(v as f64)
    }

    /// Narrow to an IEEE format with `mant` fraction bits and `ebits` exponent bits.
    fn narrow(self, mant: u32, ebits: u32) -> u64 {
        let emax = (1i32 << ebits) - 1;
        let sign = (self.sign() as u64) << (mant + ebits);
        if self.is_nan() {
            return sign | (emax as u64) << mant | 1 << (mant - 1) | self.m << 2 >> (65 - mant) ;
        }
        if self.is_inf() {
            return sign | (emax as u64) << mant;
        }
        if self.is_zero() {
            return sign;
        }
        let (e, m) = self.norm();
        let mut e = e - BIAS + (emax >> 1);
        let mut shift = 63 - mant;
        if e <= 0 {
            shift += (1 - e).min(70) as u32;
            e = 0;
        }
        let wide = (m as u128) << 64 >> shift;
        let sticky = ((m as u128) << 64 << (128 - shift).min(127)) != 0 && shift > 64;
        let mut hi = (wide >> 64) as u64;
        let lo = wide as u64 | sticky as u64;
        if lo > TOP || (lo == TOP && hi & 1 != 0) {
            hi += 1;
        }
        // Adding (not or-ing) lets a mantissa carry bump the exponent.
        let r = if e == 0 { hi } else { ((e as u64 - 1) << mant) + hi };
        if r >= (emax as u64) << mant { sign | (emax as u64) << mant } else { sign | r }
    }
    pub fn to_f64(self) -> f64 {
        f64::from_bits(self.narrow(52, 11))
    }
    pub fn to_f32(self) -> f32 {
        f32::from_bits(self.narrow(23, 8) as u32)
    }

    /// Round to an integral value with an x86 rounding-control field.
    pub fn round(self, rc: u32) -> F80 {
        if self.exp() >= BIAS + 63 || self.is_zero() {
            return self;
        }
        let neg = self.sign();
        let e = self.exp() - BIAS;
        let (int, frac) = if e < -1 {
            (0, 1)
        } else {
            let w = (self.m as u128) << 64 >> (63 - e);
            ((w >> 64) as u64, w as u64)
        };
        let up = match rc & 3 {
            0 => frac > TOP || (frac == TOP && int & 1 != 0),
            1 => neg && frac != 0,
            2 => !neg && frac != 0,
            _ => false,
        };
        F80::pack(neg, BIAS + 63, (int as u128 + up as u128) << 64)
    }
    /// Convert to a signed integer of `size` bytes, or its indefinite value.
    pub fn to_int(self, rc: u32, size: u32) -> i64 {
        let bad = -1i64 << (size * 8 - 1);
        let r = self.round(rc);
        if r.is_zero() {
            return 0;
        }
        let e = r.exp() - BIAS;
        if e >= 64 {
            return bad;
        }
        let v = (r.m >> (63 - e)) as i128;
        let v = if r.sign() { -v } else { v };
        if v < bad as i128 || v > !bad as i128 { bad } else { v as i64 }
    }

    pub fn add(self, o: F80) -> F80 {
        if self.is_nan() || o.is_nan() {
            return self.pick_nan(o);
        }
        match (self.is_inf(), o.is_inf()) {
            (true, true) if self.sign() != o.sign() => return F80::NAN,
            (true, _) => return self,
            (_, true) => return o,
            _ => {}
        }
        if self.is_zero() && o.is_zero() {
            return if self.sign() == o.sign() { self } else { F80::ZERO };
        }
        if self.is_zero() {
            return o;
        }
        if o.is_zero() {
            return self;
        }
        let (mut a, mut b) = ((self.norm(), self.sign()), (o.norm(), o.sign()));
        if a.0 < b.0 {
            std::mem::swap(&mut a, &mut b);
        }
        let ((ea, ma), sa) = a;
        let ((eb, mb), sb) = b;
        let sh = (ea - eb) as u32;
        // Keep one bit of headroom for the carry.
        let x = (ma as u128) << 63;
        let y = (mb as u128) << 63;
        let y = if sh == 0 { y } else if sh > 126 { 1 } else { y >> sh | (y << (128 - sh) != 0) as u128 };
        let m = if sa == sb { x + y } else { x - y };
        if m == 0 { F80::ZERO } else { F80::pack(sa, ea + 1, m) }
    }
    pub fn sub(self, o: F80) -> F80 {
        if o.is_nan() { self.add(o) } else { self.add(o.neg()) }
    }
    pub fn mul(self, o: F80) -> F80 {
        if self.is_nan() || o.is_nan() {
            return self.pick_nan(o);
        }
        let s = self.sign() != o.sign();
        if self.is_inf() || o.is_inf() {
            return if self.is_zero() || o.is_zero() { F80::NAN } else { F80::inf(s) };
        }
        if self.is_zero() || o.is_zero() {
            return F80 { m: 0, se: (s as u16) << 15 };
        }
        let ((ea, ma), (eb, mb)) = (self.norm(), o.norm());
        F80::pack(s, ea + eb - BIAS + 1, ma as u128 * mb as u128)
    }
    pub fn div(self, o: F80) -> F80 {
        if self.is_nan() || o.is_nan() {
            return self.pick_nan(o);
        }
        let s = self.sign() != o.sign();
        match (self.is_inf() || o.is_zero(), o.is_inf() || self.is_zero()) {
            (true, true) => {
                let zero_by_inf = self.is_zero() && o.is_inf();
                return if zero_by_inf { F80 { m: 0, se: (s as u16) << 15 } } else { F80::NAN };
            }
            (true, _) => return F80::inf(s),
            (_, true) => return F80 { m: 0, se: (s as u16) << 15 },
            _ => {}
        }
        let ((ea, ma), (eb, mb)) = (self.norm(), o.norm());
        // Two-step long division giving 64 + 63 quotient bits plus sticky.
        let n = (ma as u128) << 63;
        let (q1, r1) = (n / mb as u128, n % mb as u128);
        let n2 = r1 << 63;
        let (q2, r2) = (n2 / mb as u128, n2 % mb as u128);
        let q = q1 << 63 | q2;
        F80::pack(s, ea - eb + BIAS + 1, q | (r2 != 0) as u128)
    }
    pub fn sqrt(self) -> F80 {
        if self.is_nan() {
            return self.quiet();
        }
        if self.is_zero() {
            return self;
        }
        if self.sign() {
            return F80::NAN;
        }
        if self.is_inf() {
            return self;
        }
        let (e, m) = self.norm();
        let e = e - BIAS;
        // Radicand r in [2^126, 2^128) with an even exponent; root has 64 bits.
        let r = if e & 1 == 0 { (m as u128) << 63 } else { (m as u128) << 64 };
        let mut root: u128 = 0;
        let mut rem: u128 = 0;
        // 66 result bits: 64 from r, 2 more for rounding.
        for k in 0..66 {
            let two = if k < 64 { r >> (126 - 2 * k) & 3 } else { 0 };
            rem = rem << 2 | two;
            let t = root << 2 | 1;
            root <<= 1;
            if rem >= t {
                rem -= t;
                root |= 1;
            }
        }
        let z = root.leading_zeros();
        F80::pack(false, e.div_euclid(2) + BIAS, root << z | (rem != 0) as u128)
    }
    pub fn cmp(self, o: F80) -> Option<std::cmp::Ordering> {
        if self.is_nan() || o.is_nan() {
            return None;
        }
        if self.is_zero() && o.is_zero() {
            return Some(std::cmp::Ordering::Equal);
        }
        let key = |v: F80| {
            let k = ((v.exp() as i128) << 64) | v.m as i128;
            if v.sign() { -k } else { k }
        };
        Some(key(self).cmp(&key(o)))
    }
    pub fn scale(self, n: i32) -> F80 {
        if self.is_nan() || self.is_inf() || self.is_zero() {
            return self;
        }
        let (e, m) = self.norm();
        F80::pack(self.sign(), e + n.clamp(-70000, 70000), (m as u128) << 64)
    }
}

/// Partial remainder: returns the remainder and the low quotient bits.
fn prem(a: F80, b: F80, nearest: bool) -> (F80, u64) {
    if a.is_nan() || b.is_nan() || a.is_inf() || b.is_zero() {
        return (if a.is_nan() || b.is_nan() { a.pick_nan(b) } else { F80::NAN }, 0);
    }
    if b.is_inf() || a.is_zero() {
        return (a, 0);
    }
    let ((ea, ma), (eb, mb)) = (a.norm(), b.norm());
    if ea < eb - 1 {
        return (a, 0);
    }
    let (mut r, mut q) = (ma as u128, 0u64);
    let d = mb as u128;
    // Work at the scale of b; when ea == eb - 1 only the nearest variant can subtract.
    let mut half_scale = false;
    if ea < eb {
        half_scale = true;
    } else {
        for k in (0..=(ea - eb)).rev() {
            q <<= 1;
            if r >= d {
                r -= d;
                q |= 1;
            }
            if k > 0 {
                r <<= 1;
            }
        }
    }
    let mut sign = a.sign();
    let (mut r2, d2) = if half_scale { (r, d * 2) } else { (r * 2, d * 2) };
    if nearest && (r2 > d2 / 2 || (r2 == d2 / 2 && q & 1 != 0)) {
        r2 = d2 - r2;
        sign = !sign;
        q = q.wrapping_add(1);
    }
    if r2 == 0 {
        return (F80 { m: 0, se: (a.sign() as u16) << 15 }, q);
    }
    let z = r2.leading_zeros();
    // r2 is in units of 2^(eb - 64) relative to the bias.
    (F80::pack(sign, eb - 1 + 64 - z as i32, r2 << z), q)
}

/// x87 register file, control and tag state.
#[repr(C)]
#[derive(Clone)]
pub struct Fpu {
    pub st: [F80; 8],
    pub cw: u16,
    /// Status word without TOP.
    pub sw: u16,
    pub top: u8,
    /// One bit per physical register, set when it holds a value.
    pub valid: u8,
}

crate::fields!(F80: m se);
crate::fields!(Fpu: st cw sw top valid);

impl Fpu {
    pub fn reset(&mut self) {
        *self = Fpu { st: [F80::ZERO; 8], cw: 0x37f, sw: 0, top: 0, valid: 0 };
    }
    fn at(&self, i: u8) -> usize {
        (self.top + i) as usize & 7
    }
    fn get(&self, i: u8) -> F80 {
        let p = self.at(i);
        if self.valid >> p & 1 == 0 { F80::NAN } else { self.st[p] }
    }
    fn set(&mut self, i: u8, v: F80) {
        let p = self.at(i);
        self.st[p] = v;
        self.valid |= 1 << p;
    }
    fn push(&mut self, v: F80) {
        self.top = self.top.wrapping_sub(1) & 7;
        self.set(0, v);
    }
    fn pop(&mut self) {
        self.valid &= !(1 << self.top);
        self.top = (self.top + 1) & 7;
    }
    fn status(&self) -> u16 {
        self.sw & !0x3800 | (self.top as u16) << 11
    }
    fn rc(&self) -> u32 {
        (self.cw >> 10 & 3) as u32
    }
    /// Full 16-bit tag word, distinguishing only empty from valid.
    fn tags(&self) -> u16 {
        (0..8).map(|i| if self.valid >> i & 1 == 0 { 3 << (2 * i) } else { 0 }).sum()
    }
    /// Set C3, C2, C0 from a comparison.
    fn set_cmp(&mut self, r: Option<std::cmp::Ordering>) {
        use std::cmp::Ordering::*;
        self.sw = self.sw & !0x4700 | match r {
            Some(Greater) => 0,
            Some(Less) => 0x100,
            Some(Equal) => 0x4000,
            None => 0x4500,
        };
    }
    fn arith(op: u8, a: F80, b: F80) -> F80 {
        match op {
            0 => a.add(b),
            1 => a.mul(b),
            4 => a.sub(b),
            5 => b.sub(a),
            6 => a.div(b),
            _ => b.div(a),
        }
    }
}

impl Cpu {
    fn ld80(&mut self, a: u64) -> Res<F80> {
        Ok(F80 { m: self.ld(a, 8)?, se: self.ld(a.wrapping_add(8), 2)? as u16 })
    }
    fn st80(&mut self, a: u64, v: F80) -> Res<()> {
        self.st(a, 8, v.m)?;
        self.st(a.wrapping_add(8), 2, v.se as u64)
    }

    pub fn exec_x87(&mut self, i: &Insn) -> Res<()> {
        if self.cr0 & 0xc != 0 {
            return Err(Exc::NM);
        }
        let op = i.op as u8 & 7;
        if i.rm_is_reg {
            return self.x87_reg(op, i.reg & 7, i.rm & 7);
        }
        let a = self.ea(i);
        let k = i.reg & 7;
        match (op, k) {
            // Arithmetic with a memory operand: m32, i32, m64, i16.
            (0 | 2 | 4 | 6, _) => {
                let v = match op {
                    0 => F80::from_f32(f32::from_bits(self.ld(a, 4)? as u32)),
                    2 => F80::from_i64(self.ld(a, 4)? as i32 as i64),
                    4 => F80::from_f64(f64::from_bits(self.ld(a, 8)?)),
                    _ => F80::from_i64(self.ld(a, 2)? as i16 as i64),
                };
                let s = self.fpu.get(0);
                if k == 2 || k == 3 {
                    self.fpu.set_cmp(s.cmp(v));
                    if k == 3 {
                        self.fpu.pop();
                    }
                } else {
                    self.fpu.set(0, Fpu::arith(k, s, v));
                }
            }
            (1, 0) => { let v = self.ld(a, 4)?; self.fpu.push(F80::from_f32(f32::from_bits(v as u32))) }
            (5, 0) => { let v = self.ld(a, 8)?; self.fpu.push(F80::from_f64(f64::from_bits(v))) }
            (3, 0) => { let v = self.ld(a, 4)?; self.fpu.push(F80::from_i64(v as i32 as i64)) }
            (7, 0) => { let v = self.ld(a, 2)?; self.fpu.push(F80::from_i64(v as i16 as i64)) }
            (7, 5) => { let v = self.ld(a, 8)?; self.fpu.push(F80::from_i64(v as i64)) }
            (3, 5) => { let v = self.ld80(a)?; self.fpu.push(v) }
            (1, 2 | 3) => { let v = self.fpu.get(0).to_f32().to_bits(); self.st(a, 4, v as u64)?; if k == 3 { self.fpu.pop() } }
            (5, 2 | 3) => { let v = self.fpu.get(0).to_f64().to_bits(); self.st(a, 8, v)?; if k == 3 { self.fpu.pop() } }
            (3, 7) => { let v = self.fpu.get(0); self.st80(a, v)?; self.fpu.pop() }
            // Integer stores; k == 1 is FISTTP, which always truncates.
            (3 | 5 | 7, 1..=3) | (7, 7) => {
                let n = match (op, k) { (3, _) => 4, (5, _) | (7, 7) => 8, _ => 2 };
                let rc = if k == 1 { 3 } else { self.fpu.rc() };
                let v = self.fpu.get(0).to_int(rc, n);
                self.st(a, n, v as u64)?;
                if k != 2 {
                    self.fpu.pop();
                }
            }
            (1, 5) => self.fpu.cw = self.ld(a, 2)? as u16,
            (1, 7) => self.st(a, 2, self.fpu.cw as u64)?,
            (5, 7) => self.st(a, 2, self.fpu.status() as u64)?,
            (1, 4) => {
                let v = [self.ld(a, 2)?, self.ld(a + 4, 2)?, self.ld(a + 8, 2)?];
                self.set_env(v[0] as u16, v[1] as u16, v[2] as u16);
            }
            (1, 6) => self.st_env(a)?,
            (5, 6) => {
                self.st_env(a)?;
                for k in 0..8 {
                    let v = self.fpu.st[self.fpu.at(k)];
                    self.st80(a + 28 + k as u64 * 10, v)?;
                }
                self.fpu.reset();
            }
            (5, 4) => {
                let v = [self.ld(a, 2)?, self.ld(a + 4, 2)?, self.ld(a + 8, 2)?];
                self.set_env(v[0] as u16, v[1] as u16, v[2] as u16);
                for k in 0..8 {
                    let v = self.ld80(a + 28 + k as u64 * 10)?;
                    let p = self.fpu.at(k);
                    self.fpu.st[p] = v;
                }
            }
            (7, 4) => {
                // FBLD: 18 packed decimal digits.
                let (lo, hi) = (self.ld(a, 8)?, self.ld(a + 8, 2)?);
                let v = (0..18).rev().fold(0i64, |v, d| {
                    v * 10 + (if d < 16 { lo >> (4 * d) } else { hi >> (4 * (d - 16)) } & 15) as i64
                });
                let v = F80::from_i64(v);
                self.fpu.push(if hi >> 15 != 0 { v.neg() } else { v });
            }
            (7, 6) => {
                let s = self.fpu.get(0);
                let mut v = s.to_int(self.fpu.rc(), 8).unsigned_abs();
                if v >= 1_000_000_000_000_000_000 {
                    // Packed BCD indefinite.
                    self.st(a, 8, 0xc000_0000_0000_0000)?;
                    self.st(a + 8, 2, 0xffff)?;
                    self.fpu.pop();
                    return Ok(());
                }
                let (mut lo, mut hi) = (0u64, 0u64);
                for d in 0..18 {
                    if d < 16 { lo |= v % 10 << (4 * d) } else { hi |= v % 10 << (4 * (d - 16)) }
                    v /= 10;
                }
                self.st(a, 8, lo)?;
                self.st(a + 8, 2, hi | (s.sign() as u64) << 15)?;
                self.fpu.pop();
            }
            _ => return Err(Exc::UD),
        }
        Ok(())
    }

    fn set_env(&mut self, cw: u16, sw: u16, tw: u16) {
        let f = &mut self.fpu;
        f.cw = cw;
        f.sw = sw & !0x3800;
        f.top = (sw >> 11 & 7) as u8;
        f.valid = (0..8).map(|i| ((tw >> (2 * i) & 3 != 3) as u8) << i).sum();
    }
    fn st_env(&mut self, a: u64) -> Res<()> {
        let f = &self.fpu;
        let w = [f.cw as u64, f.status() as u64, f.tags() as u64, 0, 0, 0, 0];
        for (k, v) in w.into_iter().enumerate() {
            self.st(a + k as u64 * 4, 4, v | if k < 3 { 0xffff_0000 } else { 0 })?;
        }
        Ok(())
    }

    fn x87_reg(&mut self, op: u8, k: u8, r: u8) -> Res<()> {
        let f = &mut self.fpu;
        let (s0, sr) = (f.get(0), f.get(r));
        match (op, k) {
            (0, 2 | 3) => { f.set_cmp(s0.cmp(sr)); if k == 3 { f.pop() } }
            (0, _) => f.set(0, Fpu::arith(k, s0, sr)),
            // For DC and DE the subtract and divide encodings are swapped.
            (4, 0 | 1 | 4..=7) | (6, 0 | 1 | 4..=7) => {
                let kind = if k >= 4 { k ^ 1 } else { k };
                f.set(r, Fpu::arith(kind, sr, s0));
                if op == 6 {
                    f.pop();
                }
            }
            (6, 3) if r == 1 => { f.set_cmp(s0.cmp(sr)); f.pop(); f.pop() }
            (2, 5) if r == 1 => { f.set_cmp(s0.cmp(sr)); f.pop(); f.pop() }
            (1, 0) => f.push(sr),
            (1, 1) => { f.set(0, sr); f.set(r, s0) }
            (1, 2) if r == 0 => {}
            (1, 4) => match r {
                0 => f.set(0, s0.neg()),
                1 => f.set(0, s0.abs()),
                4 => f.set_cmp(s0.cmp(F80::ZERO)),
                5 => {
                    let empty = f.valid >> f.top & 1 == 0;
                    let v = f.st[f.top as usize];
                    let c = if empty { 0x4100 } else if v.is_nan() { 0x100 } else if v.is_inf() { 0x500 }
                        else if v.is_zero() { 0x4000 } else if v.exp() == 0 { 0x4400 } else { 0x400 };
                    f.sw = f.sw & !0x4700 | c | (v.sign() as u16) << 9;
                }
                _ => return Err(Exc::UD),
            },
            (1, 5) => {
                let c = |m, e: i32| F80 { m, se: (BIAS + e) as u16 };
                f.push(match r {
                    0 => F80::ONE,
                    1 => c(0xd49a_784b_cd1b_8afe, 1),  // log2(10)
                    2 => c(0xb8aa_3b29_5c17_f0bc, 0),  // log2(e)
                    3 => c(0xc90f_daa2_2168_c235, 1),  // pi
                    4 => c(0x9a20_9a84_fbcf_f799, -2), // log10(2)
                    5 => c(0xb172_17f7_d1cf_79ac, -1), // ln(2)
                    6 => F80::ZERO,
                    _ => return Err(Exc::UD),
                });
            }
            (1, 6) | (1, 7) => return self.x87_func((k & 1) << 3 | r),
            (2, 0..=3) | (3, 0..=3) => {
                let fl = self.arith_flags();
                let c = [CF, ZF, CF | ZF, PF][k as usize];
                if (fl & c != 0) == (op == 2) {
                    self.fpu.set(0, sr);
                }
            }
            (3, 4) => match r {
                2 => f.sw &= 0x7f00,
                3 => f.reset(),
                0 | 1 | 4 => {}
                _ => return Err(Exc::UD),
            },
            (3 | 7, 5 | 6) => {
                use std::cmp::Ordering::*;
                if op == 7 {
                    f.pop();
                }
                self.set_arith(match s0.cmp(sr) {
                    None => ZF | PF | CF,
                    Some(Less) => CF,
                    Some(Equal) => ZF,
                    Some(Greater) => 0,
                });
            }
            (5, 0) | (7, 0) => { let p = f.at(r); f.valid &= !(1 << p); if op == 7 { f.pop() } }
            (5, 2) => f.set(r, s0),
            (5, 3) => { f.set(r, s0); f.pop() }
            (5, 4) => f.set_cmp(s0.cmp(sr)),
            (5, 5) => { f.set_cmp(s0.cmp(sr)); f.pop() }
            (7, 4) if r == 0 => {
                let v = f.status() as u64;
                self.set_reg(0, 2, v);
            }
            _ => return Err(Exc::UD),
        }
        Ok(())
    }

    /// D9 F0..FF.
    fn x87_func(&mut self, n: u8) -> Res<()> {
        let f = &mut self.fpu;
        let (a, b) = (f.get(0), f.get(1));
        let x = a.to_f64();
        let one = |f: &mut Fpu, v: f64| f.set(0, F80::from_f64(v));
        match n {
            0x0 => one(f, (x * std::f64::consts::LN_2).exp_m1()),
            0x1 => { let v = b.mul(log2(a)); f.pop(); f.set(0, v) }
            0x2 => { one(f, x.tan()); f.push(F80::ONE); f.sw &= !0x400 }
            0x3 => { let v = b.to_f64().atan2(x); f.pop(); f.set(0, F80::from_f64(v)) }
            0x4 => {
                // FXTRACT: exponent in ST1, significand in ST0.
                if a.is_zero() || a.is_nan() || a.is_inf() {
                    let e = if a.is_zero() { F80::inf(true) } else { a.abs() };
                    f.set(0, e);
                    f.push(a);
                } else {
                    let (e, m) = a.norm();
                    f.set(0, F80::from_i64((e - BIAS) as i64));
                    f.push(F80 { m, se: BIAS as u16 | a.se & 0x8000 });
                }
            }
            0x5 | 0x8 => {
                let (r, q) = prem(a, b, n == 5);
                f.set(0, r);
                let c = (q & 4) << 6 | (q & 2) << 13 | (q & 1) << 9;
                f.sw = f.sw & !0x4700 | c as u16;
            }
            0x6 => f.top = f.top.wrapping_sub(1) & 7,
            0x7 => f.top = (f.top + 1) & 7,
            0x9 => {
                let v = b.mul(F80::from_f64(x.ln_1p() * std::f64::consts::LOG2_E));
                f.pop();
                f.set(0, v);
            }
            0xa => f.set(0, a.sqrt()),
            0xb => { let (s, c) = x.sin_cos(); one(f, s); f.push(F80::from_f64(c)); f.sw &= !0x400 }
            0xc => { let rc = f.rc(); f.set(0, a.round(rc)) }
            0xd => {
                let v = if a.is_nan() || b.is_nan() {
                    a.pick_nan(b)
                } else if b.is_inf() {
                    // Scaling by an infinite power of two is a multiplication by 0 or infinity.
                    a.mul(if b.sign() { F80::ZERO } else { F80::inf(false) })
                } else {
                    a.scale(b.to_int(3, 4).clamp(-70000, 70000) as i32 * if b.sign() || b.to_int(3, 4) >= 0 { 1 } else { -1 })
                };
                f.set(0, v)
            }
            0xe => { one(f, x.sin()); f.sw &= !0x400 }
            _ => { one(f, x.cos()); f.sw &= !0x400 }
        }
        Ok(())
    }

    pub fn fxsave(&mut self, a: u64) -> Res<()> {
        if a & 15 != 0 {
            return Err(Exc::gp(0));
        }
        if let Some(p) = self.tlb_hit(a, 416, WR) {
            let f = &self.fpu;
            let p = p as *mut u128;
            let head = f.cw as u128 | (f.status() as u128) << 16 | (f.valid as u128) << 32;
            // SAFETY: a hit covers the whole range.
            unsafe {
                p.write_unaligned(head);
                p.add(1).write_unaligned((self.mxcsr as u128 | 0xffff << 32) << 64);
                for k in 0..8 {
                    let v = f.st[f.at(k)];
                    p.add(2 + k as usize).write_unaligned(v.m as u128 | (v.se as u128) << 64);
                }
                (p.add(10) as *mut [u128; 16]).write_unaligned(self.xmm);
            }
            return Ok(());
        }
        // Touch the last byte first so a fault leaves nothing half-written.
        self.st(a + 408, 8, 0)?;
        let f = self.fpu.clone();
        self.st(a, 8, f.cw as u64 | (f.status() as u64) << 16 | (f.valid as u64) << 32)?;
        self.st(a + 8, 8, 0)?;
        self.st(a + 16, 8, 0)?;
        self.st(a + 24, 8, self.mxcsr as u64 | 0xffff << 32)?;
        for k in 0..8 {
            let v = f.st[f.at(k)];
            self.st128(a + 32 + k as u64 * 16, v.m as u128 | (v.se as u128) << 64)?;
        }
        for k in 0..16 {
            self.st128(a + 160 + k as u64 * 16, self.xmm[k])?;
        }
        Ok(())
    }

    pub fn fxrstor(&mut self, a: u64) -> Res<()> {
        if a & 15 != 0 {
            return Err(Exc::gp(0));
        }
        let head = self.ld(a, 8)?;
        let mxcsr = self.ld(a + 24, 4)?;
        if mxcsr & !0xffff != 0 {
            return Err(Exc::gp(0));
        }
        self.ld(a + 408, 8)?;
        let f = &mut self.fpu;
        f.cw = head as u16;
        f.sw = (head >> 16) as u16 & !0x3800;
        f.top = (head >> 27 & 7) as u8;
        f.valid = (head >> 32) as u8;
        self.mxcsr = mxcsr as u32;
        if let Some(p) = self.tlb_hit(a, 416, RD) {
            let p = p as *const u128;
            for k in 0..8 {
                // SAFETY: a hit covers the whole range.
                let v = unsafe { p.add(2 + k as usize).read_unaligned() };
                let to = self.fpu.at(k);
                self.fpu.st[to] = F80 { m: v as u64, se: (v >> 64) as u16 };
            }
            // SAFETY: as above.
            self.xmm = unsafe { (p.add(10) as *const [u128; 16]).read_unaligned() };
            return Ok(());
        }
        for k in 0..8 {
            let v = self.ld128(a + 32 + k as u64 * 16)?;
            let p = self.fpu.at(k);
            self.fpu.st[p] = F80 { m: v as u64, se: (v >> 64) as u16 };
        }
        for k in 0..16 {
            self.xmm[k] = self.ld128(a + 160 + k as u64 * 16)?;
        }
        Ok(())
    }
}

/// log2 with the exponent split off exactly, so results near powers of two stay precise.
fn log2(a: F80) -> F80 {
    if a.is_nan() || a.is_inf() || a.is_zero() || a.sign() {
        return F80::from_f64(a.to_f64().log2());
    }
    let (e, m) = a.norm();
    let frac = F80 { m, se: BIAS as u16 }.to_f64().log2();
    F80::from_i64((e - BIAS) as i64).add(F80::from_f64(frac))
}
