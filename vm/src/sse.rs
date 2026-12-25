//! SSE, SSE2, SSE3, SSSE3, SSE4.1 and SSE4.2 (minus the string instructions' JIT paths).
//! Sticky MXCSR exception flags are not modelled; arithmetic always rounds to nearest.

use crate::cpu::*;
use crate::decode::*;
use crate::flags::*;

macro_rules! lanes {
    ($name:ident, $map2:ident, $map1:ident, $t:ty, $n:expr) => {
        #[inline(always)]
        pub fn $name(v: u128) -> [$t; $n] {
            let b = v.to_le_bytes();
            std::array::from_fn(|i| {
                <$t>::from_le_bytes(b[i * size_of::<$t>()..][..size_of::<$t>()].try_into().unwrap())
            })
        }
        #[inline(always)]
        fn $map1(f: impl Fn(usize) -> $t) -> u128 {
            let mut b = [0u8; 16];
            for i in 0..$n {
                b[i * size_of::<$t>()..][..size_of::<$t>()].copy_from_slice(&f(i).to_le_bytes());
            }
            u128::from_le_bytes(b)
        }
        #[inline(always)]
        fn $map2(a: u128, b: u128, f: impl Fn($t, $t) -> $t) -> u128 {
            let (a, b) = ($name(a), $name(b));
            $map1(|i| f(a[i], b[i]))
        }
    };
}
lanes!(l8, m8, g8, u8, 16);
lanes!(l16, m16, g16, u16, 8);
lanes!(l32, m32, g32, u32, 4);
lanes!(l64, m64, g64, u64, 2);

macro_rules! fp {
    ($m:ident, $f:ty, $u:ty, $quiet:expr, $default:expr) => {
        pub mod $m {
            /// Apply x86 NaN rules: propagate the first NaN operand quieted, else the
            /// negative default NaN.
            #[inline(always)]
            fn fix(r: $f, a: $u, b: $u) -> $u {
                if !r.is_nan() {
                    r.to_bits()
                } else if <$f>::from_bits(a).is_nan() {
                    a | $quiet
                } else if <$f>::from_bits(b).is_nan() {
                    b | $quiet
                } else {
                    $default
                }
            }
            #[inline(always)]
            pub fn arith(op: u8, a: $u, b: $u) -> $u {
                let (x, y) = (<$f>::from_bits(a), <$f>::from_bits(b));
                match op {
                    0x58 => fix(x + y, a, b),
                    0x59 => fix(x * y, a, b),
                    0x5c => fix(x - y, a, b),
                    0x5e => fix(x / y, a, b),
                    // MIN/MAX return the second operand when unordered or equal.
                    0x5d => if x < y { a } else { b },
                    0x5f => if x > y { a } else { b },
                    _ => fix(y.sqrt(), b, b), // 0x51
                }
            }
            #[inline(always)]
            pub fn cmp(pred: u8, a: $u, b: $u) -> bool {
                let (x, y) = (<$f>::from_bits(a), <$f>::from_bits(b));
                let r = match pred & 3 {
                    0 => x == y,
                    1 => x < y,
                    2 => x <= y,
                    _ => x.is_nan() || y.is_nan(),
                };
                r != (pred & 4 != 0)
            }
            /// Round to an integral value using an x86 rounding-control field.
            #[inline(always)]
            pub fn round(v: $f, rc: u32) -> $f {
                match rc & 3 {
                    0 => v.round_ties_even(),
                    1 => v.floor(),
                    2 => v.ceil(),
                    _ => v.trunc(),
                }
            }
        }
    };
}
fp!(s, f32, u32, 0x40_0000, 0xffc0_0000);
fp!(d, f64, u64, 0x8_0000_0000_0000, 0xfff8_0000_0000_0000);

pub fn f64_to_int(v: f64, size: u32) -> u64 {
    if size == 8 {
        if v >= -9223372036854775808.0 && v < 9223372036854775808.0 {
            v as i64 as u64
        } else {
            1 << 63
        }
    } else if v > -2147483649.0 && v < 2147483648.0 {
        v as i32 as u32 as u64
    } else {
        1 << 31
    }
}

fn f64_to_f32(b: u64) -> u32 {
    let v = f64::from_bits(b);
    if v.is_nan() {
        (b >> 32) as u32 & 0x8000_0000 | 0x7fc0_0000 | (b >> 29) as u32 & 0x3f_ffff
    } else {
        (v as f32).to_bits()
    }
}
fn f32_to_f64(b: u32) -> u64 {
    let v = f32::from_bits(b);
    if v.is_nan() {
        (b as u64 & 0x8000_0000) << 32 | 0x7ff8_0000_0000_0000 | (b as u64 & 0x3f_ffff) << 29
    } else {
        (v as f64).to_bits()
    }
}

const LOW64: u128 = u64::MAX as u128;

fn sat_i8(v: i16) -> u8 {
    v.clamp(-128, 127) as i8 as u8
}
fn sat_u8(v: i16) -> u8 {
    v.clamp(0, 255) as u8
}
fn sat_i16(v: i32) -> u16 {
    v.clamp(-32768, 32767) as i16 as u16
}
fn sat_u16(v: i32) -> u16 {
    v.clamp(0, 65535) as u16
}

/// Integer operations of the form `xmm = f(xmm, xmm/m128)` in the 66 0F map.
fn packed_int(op: u8, a: u128, b: u128) -> Option<u128> {
    let cnt = b as u64;
    Some(match op {
        0x60 => { let (x, y) = (l8(a), l8(b)); g8(|i| if i & 1 == 0 { x[i / 2] } else { y[i / 2] }) }
        0x61 => { let (x, y) = (l16(a), l16(b)); g16(|i| if i & 1 == 0 { x[i / 2] } else { y[i / 2] }) }
        0x62 => { let (x, y) = (l32(a), l32(b)); g32(|i| if i & 1 == 0 { x[i / 2] } else { y[i / 2] }) }
        0x68 => { let (x, y) = (l8(a), l8(b)); g8(|i| if i & 1 == 0 { x[8 + i / 2] } else { y[8 + i / 2] }) }
        0x69 => { let (x, y) = (l16(a), l16(b)); g16(|i| if i & 1 == 0 { x[4 + i / 2] } else { y[4 + i / 2] }) }
        0x6a => { let (x, y) = (l32(a), l32(b)); g32(|i| if i & 1 == 0 { x[2 + i / 2] } else { y[2 + i / 2] }) }
        0x6c => a & LOW64 | b << 64,
        0x6d => a >> 64 | b & !LOW64,
        0x63 => { let (x, y) = (l16(a), l16(b)); g8(|i| sat_i8(if i < 8 { x[i] } else { y[i - 8] } as i16)) }
        0x67 => { let (x, y) = (l16(a), l16(b)); g8(|i| sat_u8(if i < 8 { x[i] } else { y[i - 8] } as i16)) }
        0x6b => { let (x, y) = (l32(a), l32(b)); g16(|i| sat_i16(if i < 4 { x[i] } else { y[i - 4] } as i32)) }
        0x64 => m8(a, b, |x, y| if x as i8 > y as i8 { !0 } else { 0 }),
        0x65 => m16(a, b, |x, y| if x as i16 > y as i16 { !0 } else { 0 }),
        0x66 => m32(a, b, |x, y| if x as i32 > y as i32 { !0 } else { 0 }),
        0x74 => m8(a, b, |x, y| if x == y { !0 } else { 0 }),
        0x75 => m16(a, b, |x, y| if x == y { !0 } else { 0 }),
        0x76 => m32(a, b, |x, y| if x == y { !0 } else { 0 }),
        0xd1 => m16(a, a, |x, _| if cnt > 15 { 0 } else { x >> cnt }),
        0xd2 => m32(a, a, |x, _| if cnt > 31 { 0 } else { x >> cnt }),
        0xd3 => m64(a, a, |x, _| if cnt > 63 { 0 } else { x >> cnt }),
        0xe1 => m16(a, a, |x, _| ((x as i16) >> cnt.min(15)) as u16),
        0xe2 => m32(a, a, |x, _| ((x as i32) >> cnt.min(31)) as u32),
        0xf1 => m16(a, a, |x, _| if cnt > 15 { 0 } else { x << cnt }),
        0xf2 => m32(a, a, |x, _| if cnt > 31 { 0 } else { x << cnt }),
        0xf3 => m64(a, a, |x, _| if cnt > 63 { 0 } else { x << cnt }),
        0xd4 => m64(a, b, u64::wrapping_add),
        0xfb => m64(a, b, u64::wrapping_sub),
        0xfc => m8(a, b, u8::wrapping_add),
        0xfd => m16(a, b, u16::wrapping_add),
        0xfe => m32(a, b, u32::wrapping_add),
        0xf8 => m8(a, b, u8::wrapping_sub),
        0xf9 => m16(a, b, u16::wrapping_sub),
        0xfa => m32(a, b, u32::wrapping_sub),
        0xd8 => m8(a, b, u8::saturating_sub),
        0xd9 => m16(a, b, u16::saturating_sub),
        0xdc => m8(a, b, u8::saturating_add),
        0xdd => m16(a, b, u16::saturating_add),
        0xe8 => m8(a, b, |x, y| (x as i8).saturating_sub(y as i8) as u8),
        0xe9 => m16(a, b, |x, y| (x as i16).saturating_sub(y as i16) as u16),
        0xec => m8(a, b, |x, y| (x as i8).saturating_add(y as i8) as u8),
        0xed => m16(a, b, |x, y| (x as i16).saturating_add(y as i16) as u16),
        0xd5 => m16(a, b, u16::wrapping_mul),
        0xe4 => m16(a, b, |x, y| (x as u32 * y as u32 >> 16) as u16),
        0xe5 => m16(a, b, |x, y| (x as i16 as i32 * y as i16 as i32 >> 16) as u16),
        0xf4 => m64(a, b, |x, y| (x as u32 as u64) * (y as u32 as u64)),
        0xf5 => { let (x, y) = (l16(a), l16(b)); g32(|i| {
            let p = |j: usize| x[j] as i16 as i32 * y[j] as i16 as i32;
            p(2 * i).wrapping_add(p(2 * i + 1)) as u32
        }) }
        0xf6 => { let (x, y) = (l8(a), l8(b)); g64(|i| (0..8).map(|j| x[i * 8 + j].abs_diff(y[i * 8 + j]) as u64).sum()) }
        0xda => m8(a, b, u8::min),
        0xde => m8(a, b, u8::max),
        0xea => m16(a, b, |x, y| (x as i16).min(y as i16) as u16),
        0xee => m16(a, b, |x, y| (x as i16).max(y as i16) as u16),
        0xe0 => m8(a, b, |x, y| (x as u16 + y as u16 + 1 >> 1) as u8),
        0xe3 => m16(a, b, |x, y| (x as u32 + y as u32 + 1 >> 1) as u16),
        0xdb | 0x54 => a & b,
        0xdf | 0x55 => !a & b,
        0xeb | 0x56 => a | b,
        0xef | 0x57 => a ^ b,
        _ => return None,
    })
}

impl Cpu {
    fn xrm(&mut self, i: &Insn) -> Res<u128> {
        if i.rm_is_reg {
            Ok(self.xmm[i.rm as usize])
        } else {
            let a = self.ea(i);
            self.ld128(a)
        }
    }
    /// Like `xrm` but memory operands must be 16-byte aligned.
    fn xrm_a(&mut self, i: &Insn) -> Res<u128> {
        if !i.rm_is_reg && self.ea(i) & 15 != 0 {
            return Err(Exc::gp(0));
        }
        self.xrm(i)
    }
    /// Read a scalar of `n` bytes from the low part of xmm or from memory.
    fn xrm_n(&mut self, i: &Insn, n: u32) -> Res<u64> {
        if i.rm_is_reg {
            Ok(self.xmm[i.rm as usize] as u64 & mask(n))
        } else {
            let a = self.ea(i);
            self.ld(a, n)
        }
    }
    fn set_low(&mut self, r: u8, n: u32, v: u64) {
        let x = &mut self.xmm[r as usize];
        let m = mask(n) as u128;
        *x = *x & !m | v as u128 & m;
    }
    fn rc(&self) -> u32 {
        self.mxcsr >> 13 & 3
    }

    fn fp_check(&self) -> Res<()> {
        // CR0.TS or CR0.EM.
        if self.cr0 & 0xc != 0 { Err(Exc::NM) } else { Ok(()) }
    }

    pub fn exec_sse(&mut self, i: &Insn) -> Res<()> {
        self.fp_check()?;
        let op = i.op as u8;
        let r = i.reg as usize;
        match op {
            0x10 | 0x11 if i.rep != REP_NONE => {
                let n = if i.rep == REP_F3 { 4 } else { 8 };
                if op == 0x11 {
                    let v = self.xmm[r] as u64;
                    if i.rm_is_reg {
                        self.set_low(i.rm, n, v);
                    } else {
                        let a = self.ea(i);
                        self.st(a, n, v)?;
                    }
                } else if i.rm_is_reg {
                    let v = self.xmm[i.rm as usize] as u64;
                    self.set_low(i.reg, n, v);
                } else {
                    self.xmm[r] = self.xrm_n(i, n)? as u128;
                }
            }
            0x10 => self.xmm[r] = self.xrm(i)?,
            0x28 => self.xmm[r] = self.xrm_a(i)?,
            0x6f if i.rep == REP_F3 => self.xmm[r] = self.xrm(i)?,
            0x6f if i.p66 => self.xmm[r] = self.xrm_a(i)?,
            0xf0 if i.rep == REP_F2 => self.xmm[r] = self.xrm(i)?,
            0x11 | 0x29 | 0x2b | 0x7f | 0xe7 => {
                if op >= 0x7f && !i.p66 && i.rep == REP_NONE {
                    return Err(Exc::UD); // MMX
                }
                let v = self.xmm[r];
                if i.rm_is_reg {
                    self.xmm[i.rm as usize] = v;
                } else {
                    let a = self.ea(i);
                    let unaligned_ok = op == 0x11 || i.rep == REP_F3;
                    if !unaligned_ok && a & 15 != 0 {
                        return Err(Exc::gp(0));
                    }
                    self.st128(a, v)?;
                }
            }
            0x12 if i.rep != REP_NONE => {
                let v = self.xrm_dup(i)?;
                let w = l32(v);
                self.xmm[r] = if i.rep == REP_F2 {
                    v & LOW64 | v << 64
                } else {
                    g32(|k| w[k & !1])
                };
            }
            0x16 if i.rep == REP_F3 => {
                let w = l32(self.xrm(i)?);
                self.xmm[r] = g32(|k| w[k | 1]);
            }
            0x12 => {
                // MOVLPS/MOVLPD, or MOVHLPS for the register form.
                let v = if i.rm_is_reg {
                    (self.xmm[i.rm as usize] >> 64) as u64
                } else {
                    self.xrm_n(i, 8)?
                };
                self.set_low(i.reg, 8, v);
            }
            0x16 => {
                let v = self.xrm_n(i, 8)?;
                self.xmm[r] = self.xmm[r] & LOW64 | (v as u128) << 64;
            }
            0x13 | 0x17 => {
                if i.rm_is_reg {
                    return Err(Exc::UD);
                }
                let v = if op == 0x13 { self.xmm[r] } else { self.xmm[r] >> 64 };
                let a = self.ea(i);
                self.st(a, 8, v as u64)?;
            }
            0x14 | 0x15 => {
                let b = self.xrm_a(i)?;
                let a = self.xmm[r];
                let sub = match (op, i.p66) {
                    (0x14, true) => 0x6c,
                    (0x15, true) => 0x6d,
                    (0x14, false) => 0x62,
                    _ => 0x6a,
                };
                self.xmm[r] = packed_int(sub, a, b).unwrap();
            }
            0x2a => {
                let n = match i.rep {
                    REP_NONE => return Err(Exc::UD), // CVTPI2PS uses MMX
                    _ => i.osz.max(4) as u32,
                };
                let v = sext(self.rm(i, n)?, n);
                if i.rep == REP_F3 {
                    self.set_low(i.reg, 4, (v as f32).to_bits() as u64);
                } else {
                    self.set_low(i.reg, 8, (v as f64).to_bits());
                }
            }
            0x2c | 0x2d => {
                let v = match i.rep {
                    REP_F3 => f32::from_bits(self.xrm_n(i, 4)? as u32) as f64,
                    REP_F2 => f64::from_bits(self.xrm_n(i, 8)?),
                    _ => return Err(Exc::UD),
                };
                let v = d::round(v, if op == 0x2c { 3 } else { self.rc() });
                let n = i.osz.max(4) as u32;
                self.set_reg(i.reg, n, f64_to_int(v, n));
            }
            0x2e | 0x2f => {
                let (a, b) = if i.p66 {
                    let b = self.xrm_n(i, 8)?;
                    (f64::from_bits(self.xmm[r] as u64), f64::from_bits(b))
                } else {
                    let b = self.xrm_n(i, 4)?;
                    (f32::from_bits(self.xmm[r] as u32) as f64, f32::from_bits(b as u32) as f64)
                };
                self.set_arith(match a.partial_cmp(&b) {
                    None => ZF | PF | CF,
                    Some(std::cmp::Ordering::Less) => CF,
                    Some(std::cmp::Ordering::Equal) => ZF,
                    _ => 0,
                });
            }
            0x50 => {
                let v = self.xmm[i.rm as usize];
                let m = if i.p66 {
                    let w = l64(v);
                    w[0] >> 63 | w[1] >> 63 << 1
                } else {
                    l32(v).iter().enumerate().map(|(k, w)| ((w >> 31) as u64) << k).sum()
                };
                self.regs[r] = m;
            }
            0x51 | 0x58 | 0x59 | 0x5c..=0x5f => {
                let a = self.xmm[r];
                match (i.rep, i.p66) {
                    (REP_F3, _) => {
                        let b = self.xrm_n(i, 4)? as u32;
                        self.set_low(i.reg, 4, s::arith(op, a as u32, b) as u64);
                    }
                    (REP_F2, _) => {
                        let b = self.xrm_n(i, 8)?;
                        self.set_low(i.reg, 8, d::arith(op, a as u64, b));
                    }
                    (_, true) => {
                        let b = self.xrm_a(i)?;
                        self.xmm[r] = m64(a, b, |x, y| d::arith(op, x, y));
                    }
                    _ => {
                        let b = self.xrm_a(i)?;
                        self.xmm[r] = m32(a, b, |x, y| s::arith(op, x, y));
                    }
                }
            }
            0x52 | 0x53 => {
                let f = |v: u32| {
                    let x = f32::from_bits(v);
                    (if op == 0x52 { 1.0 / x.sqrt() } else { 1.0 / x }).to_bits()
                };
                if i.rep == REP_F3 {
                    let b = self.xrm_n(i, 4)? as u32;
                    self.set_low(i.reg, 4, f(b) as u64);
                } else {
                    let b = self.xrm_a(i)?;
                    self.xmm[r] = m32(b, b, |x, _| f(x));
                }
            }
            0x5a => match (i.rep, i.p66) {
                (REP_F3, _) => {
                    let v = f32_to_f64(self.xrm_n(i, 4)? as u32);
                    self.set_low(i.reg, 8, v);
                }
                (REP_F2, _) => {
                    let v = f64_to_f32(self.xrm_n(i, 8)?);
                    self.set_low(i.reg, 4, v as u64);
                }
                (_, true) => {
                    let w = l64(self.xrm_a(i)?);
                    self.xmm[r] = g32(|k| if k < 2 { f64_to_f32(w[k]) } else { 0 });
                }
                _ => {
                    let w = l32(self.xrm_n(i, 8)? as u128);
                    self.xmm[r] = g64(|k| f32_to_f64(w[k]));
                }
            },
            0x5b => {
                let w = l32(self.xrm_a(i)?);
                let rc = if i.rep == REP_F3 { 3 } else { self.rc() };
                self.xmm[r] = if i.rep == REP_NONE && !i.p66 {
                    g32(|k| (w[k] as i32 as f32).to_bits())
                } else {
                    g32(|k| f64_to_int(s::round(f32::from_bits(w[k]), rc) as f64, 4) as u32)
                };
            }
            0xe6 => {
                if i.rep == REP_F3 {
                    let w = l32(self.xrm_n(i, 8)? as u128);
                    self.xmm[r] = g64(|k| (w[k] as i32 as f64).to_bits());
                } else {
                    let rc = if i.p66 && i.rep == REP_NONE { 3 } else { self.rc() };
                    let w = l64(self.xrm_a(i)?);
                    self.xmm[r] = g32(|k| {
                        if k < 2 { f64_to_int(d::round(f64::from_bits(w[k]), rc), 4) as u32 } else { 0 }
                    });
                }
            }
            0x54..=0x57 => {
                let b = self.xrm_a(i)?;
                self.xmm[r] = packed_int(op, self.xmm[r], b).unwrap();
            }
            0x6e if i.p66 => {
                let v = self.rm(i, i.osz.max(4) as u32 & 12)?;
                self.xmm[r] = v as u128;
            }
            0x7e if i.rep == REP_F3 => self.xmm[r] = self.xrm_n(i, 8)? as u128,
            0x7e if i.p66 => {
                let v = self.xmm[r] as u64;
                self.set_rm(i, i.osz.max(4) as u32 & 12, v)?;
            }
            0xd6 if i.p66 => {
                let v = self.xmm[r] as u64;
                if i.rm_is_reg {
                    self.xmm[i.rm as usize] = v as u128;
                } else {
                    let a = self.ea(i);
                    self.st(a, 8, v)?;
                }
            }
            0x70 => {
                let v = self.xrm_a(i)?;
                let c = i.imm as usize;
                let f = |k: usize| c >> (2 * k) & 3;
                let w = l16(v);
                self.xmm[r] = match (i.rep, i.p66) {
                    (REP_F2, _) => g16(|k| if k < 4 { w[f(k)] } else { w[k] }),
                    (REP_F3, _) => g16(|k| if k < 4 { w[k] } else { w[4 + f(k - 4)] }),
                    (_, true) => { let d = l32(v); g32(|k| d[f(k)]) }
                    _ => return Err(Exc::UD),
                };
            }
            0x71..=0x73 if i.p66 && i.rm_is_reg => {
                let v = self.xmm[i.rm as usize];
                let c = i.imm as u8 as u128;
                let sub = match (op, i.reg & 7) {
                    (0x71, 2) => 0xd1, (0x71, 4) => 0xe1, (0x71, 6) => 0xf1,
                    (0x72, 2) => 0xd2, (0x72, 4) => 0xe2, (0x72, 6) => 0xf2,
                    (0x73, 2) => 0xd3, (0x73, 6) => 0xf3,
                    (0x73, k @ (3 | 7)) => {
                        let n = c as u32 * 8;
                        self.xmm[i.rm as usize] = if n > 127 { 0 } else if k == 3 { v >> n } else { v << n };
                        return Ok(());
                    }
                    _ => return Err(Exc::UD),
                };
                self.xmm[i.rm as usize] = packed_int(sub, v, c).unwrap();
            }
            0x77 => {} // EMMS
            0x7c | 0x7d | 0xd0 if i.p66 || i.rep == REP_F2 => {
                let b = self.xrm_a(i)?;
                let a = self.xmm[r];
                let (add, sub) = (0x58, 0x5c);
                self.xmm[r] = if i.p66 {
                    let (x, y) = (l64(a), l64(b));
                    match op {
                        0xd0 => g64(|k| d::arith(if k & 1 == 0 { sub } else { add }, x[k], y[k])),
                        _ => {
                            let o = if op == 0x7c { add } else { sub };
                            g64(|k| { let s = if k == 0 { x } else { y }; d::arith(o, s[0], s[1]) })
                        }
                    }
                } else {
                    let (x, y) = (l32(a), l32(b));
                    match op {
                        0xd0 => g32(|k| s::arith(if k & 1 == 0 { sub } else { add }, x[k], y[k])),
                        _ => {
                            let o = if op == 0x7c { add } else { sub };
                            g32(|k| { let s = if k < 2 { x } else { y }; s::arith(o, s[k % 2 * 2], s[k % 2 * 2 + 1]) })
                        }
                    }
                };
            }
            0xc2 => {
                let p = i.imm as u8 & 7;
                let a = self.xmm[r];
                match (i.rep, i.p66) {
                    (REP_F3, _) => {
                        let b = self.xrm_n(i, 4)? as u32;
                        self.set_low(i.reg, 4, if s::cmp(p, a as u32, b) { !0 } else { 0 });
                    }
                    (REP_F2, _) => {
                        let b = self.xrm_n(i, 8)?;
                        self.set_low(i.reg, 8, if d::cmp(p, a as u64, b) { !0 } else { 0 });
                    }
                    (_, true) => {
                        let b = self.xrm_a(i)?;
                        self.xmm[r] = m64(a, b, |x, y| if d::cmp(p, x, y) { !0 } else { 0 });
                    }
                    _ => {
                        let b = self.xrm_a(i)?;
                        self.xmm[r] = m32(a, b, |x, y| if s::cmp(p, x, y) { !0 } else { 0 });
                    }
                }
            }
            0xc4 if i.p66 => {
                let v = self.rm(i, if i.rm_is_reg { 4 } else { 2 })? as u16;
                let w = l16(self.xmm[r]);
                self.xmm[r] = g16(|k| if k == i.imm as usize & 7 { v } else { w[k] });
            }
            0xc5 if i.p66 && i.rm_is_reg => {
                self.regs[r] = l16(self.xmm[i.rm as usize])[i.imm as usize & 7] as u64;
            }
            0xc6 => {
                let b = self.xrm_a(i)?;
                let c = i.imm as usize;
                self.xmm[r] = if i.p66 {
                    let (x, y) = (l64(self.xmm[r]), l64(b));
                    g64(|k| if k == 0 { x[c & 1] } else { y[c >> 1 & 1] })
                } else {
                    let (x, y) = (l32(self.xmm[r]), l32(b));
                    g32(|k| if k < 2 { x[c >> (2 * k) & 3] } else { y[c >> (2 * k) & 3] })
                };
            }
            0xd7 if i.p66 && i.rm_is_reg => {
                let v = l8(self.xmm[i.rm as usize]);
                self.regs[r] = v.iter().enumerate().map(|(k, b)| ((b >> 7) as u64) << k).sum();
            }
            0xf7 if i.p66 && i.rm_is_reg => {
                let (v, m) = (l8(self.xmm[r]), l8(self.xmm[i.rm as usize]));
                let a = self.regs[RDI];
                for k in 0..16 {
                    if m[k] & 0x80 != 0 {
                        self.st(a.wrapping_add(k as u64), 1, v[k] as u64)?;
                    }
                }
            }
            _ if i.p66 => {
                let b = self.xrm_a(i)?;
                self.xmm[r] = packed_int(op, self.xmm[r], b).ok_or(Exc::UD)?;
            }
            _ => return Err(Exc::UD),
        }
        Ok(())
    }

    /// MOVDDUP reads 8 bytes, MOVSLDUP reads 16.
    fn xrm_dup(&mut self, i: &Insn) -> Res<u128> {
        if i.rep == REP_F2 { Ok(self.xrm_n(i, 8)? as u128) } else { self.xrm(i) }
    }

    pub fn exec_sse3x(&mut self, i: &Insn) -> Res<()> {
        self.fp_check()?;
        if !i.p66 {
            return Err(Exc::UD);
        }
        let op = i.op as u8;
        let r = i.reg as usize;
        if i.op >> 8 == 3 {
            return self.exec_0f3a(i);
        }
        // Widening moves read only the bytes they need and permit unaligned memory.
        if let 0x20..=0x25 | 0x30..=0x35 = op {
            let n = [8, 4, 2, 8, 4, 8][op as usize & 7];
            let v = self.xrm_n(i, n)? as u128;
            let signed = op < 0x30;
            let (b, h, w) = (l8(v), l16(v), l32(v));
            self.xmm[r] = match (op & 7, signed) {
                (0, true) => g16(|k| b[k] as i8 as u16),
                (0, false) => g16(|k| b[k] as u16),
                (1, true) => g32(|k| b[k] as i8 as u32),
                (1, false) => g32(|k| b[k] as u32),
                (2, true) => g64(|k| b[k] as i8 as u64),
                (2, false) => g64(|k| b[k] as u64),
                (3, true) => g32(|k| h[k] as i16 as u32),
                (3, false) => g32(|k| h[k] as u32),
                (4, true) => g64(|k| h[k] as i16 as u64),
                (4, false) => g64(|k| h[k] as u64),
                (_, true) => g64(|k| w[k] as i32 as u64),
                (_, false) => g64(|k| w[k] as u64),
            };
            return Ok(());
        }
        let b = self.xrm_a(i)?;
        let a = self.xmm[r];
        let hop16 = |f: fn(i16, i16) -> i16| {
            let (x, y) = (l16(a), l16(b));
            g16(|k| {
                let s = if k < 4 { x } else { y };
                f(s[k % 4 * 2] as i16, s[k % 4 * 2 + 1] as i16) as u16
            })
        };
        let hop32 = |f: fn(u32, u32) -> u32| {
            let (x, y) = (l32(a), l32(b));
            g32(|k| {
                let s = if k < 2 { x } else { y };
                f(s[k % 2 * 2], s[k % 2 * 2 + 1])
            })
        };
        let sel = l8(self.xmm[0]);
        self.xmm[r] = match op {
            0x00 => { let x = l8(a); m8(b, b, |c, _| if c & 0x80 != 0 { 0 } else { x[c as usize & 15] }) }
            0x01 => hop16(i16::wrapping_add),
            0x02 => hop32(u32::wrapping_add),
            0x03 => hop16(i16::saturating_add),
            0x04 => { let (x, y) = (l8(a), l8(b)); g16(|k| {
                let p = |j: usize| x[j] as i32 * y[j] as i8 as i32;
                sat_i16(p(2 * k) + p(2 * k + 1))
            }) }
            0x05 => hop16(i16::wrapping_sub),
            0x06 => hop32(u32::wrapping_sub),
            0x07 => hop16(i16::saturating_sub),
            0x08 => m8(a, b, |x, y| match (y as i8).signum() { 0 => 0, 1 => x, _ => x.wrapping_neg() }),
            0x09 => m16(a, b, |x, y| match (y as i16).signum() { 0 => 0, 1 => x, _ => x.wrapping_neg() }),
            0x0a => m32(a, b, |x, y| match (y as i32).signum() { 0 => 0, 1 => x, _ => x.wrapping_neg() }),
            0x0b => m16(a, b, |x, y| ((x as i16 as i32 * y as i16 as i32 >> 14) + 1 >> 1) as u16),
            0x10 => { let (x, y) = (l8(a), l8(b)); g8(|k| if sel[k] & 0x80 != 0 { y[k] } else { x[k] }) }
            0x14 => { let (x, y) = (l32(a), l32(b)); g32(|k| if sel[k * 4 + 3] & 0x80 != 0 { y[k] } else { x[k] }) }
            0x15 => { let (x, y) = (l64(a), l64(b)); g64(|k| if sel[k * 8 + 7] & 0x80 != 0 { y[k] } else { x[k] }) }
            0x17 => {
                let f = if a & b == 0 { ZF } else { 0 } | if !a & b == 0 { CF } else { 0 };
                self.set_arith(f);
                return Ok(());
            }
            0x1c => m8(b, b, |x, _| (x as i8).unsigned_abs()),
            0x1d => m16(b, b, |x, _| (x as i16).unsigned_abs()),
            0x1e => m32(b, b, |x, _| (x as i32).unsigned_abs()),
            0x28 => m64(a, b, |x, y| (x as i32 as i64).wrapping_mul(y as i32 as i64) as u64),
            0x29 => m64(a, b, |x, y| if x == y { !0 } else { 0 }),
            0x2a => b,
            0x2b => { let (x, y) = (l32(a), l32(b)); g16(|k| sat_u16(if k < 4 { x[k] } else { y[k - 4] } as i32)) }
            0x37 => m64(a, b, |x, y| if x as i64 > y as i64 { !0 } else { 0 }),
            0x38 => m8(a, b, |x, y| (x as i8).min(y as i8) as u8),
            0x39 => m32(a, b, |x, y| (x as i32).min(y as i32) as u32),
            0x3a => m16(a, b, u16::min),
            0x3b => m32(a, b, u32::min),
            0x3c => m8(a, b, |x, y| (x as i8).max(y as i8) as u8),
            0x3d => m32(a, b, |x, y| (x as i32).max(y as i32) as u32),
            0x3e => m16(a, b, u16::max),
            0x3f => m32(a, b, u32::max),
            0x40 => m32(a, b, u32::wrapping_mul),
            0x41 => {
                let w = l16(b);
                let k = (0..8).min_by_key(|&k| w[k]).unwrap();
                w[k] as u128 | (k as u128) << 16
            }
            _ => return Err(Exc::UD),
        };
        Ok(())
    }

    fn exec_0f3a(&mut self, i: &Insn) -> Res<()> {
        let op = i.op as u8;
        let r = i.reg as usize;
        let c = i.imm as u8 as usize;
        match op {
            // Extracts: xmm to general register or memory.
            0x14..=0x17 => {
                let v = self.xmm[r];
                let (n, x) = match op {
                    0x14 => (1, l8(v)[c & 15] as u64),
                    0x15 => (2, l16(v)[c & 7] as u64),
                    0x16 if i.osz == 8 => (8, l64(v)[c & 1]),
                    _ => (4, l32(v)[c & 3] as u64),
                };
                if i.rm_is_reg {
                    self.regs[i.rm as usize] = x;
                } else {
                    let a = self.ea(i);
                    self.st(a, n, x)?;
                }
                return Ok(());
            }
            0x20 | 0x22 => {
                let wide = op == 0x22 && i.osz == 8;
                let n = if op == 0x22 { if wide { 8 } else { 4 } } else if i.rm_is_reg { 4 } else { 1 };
                let v = self.rm(i, n)?;
                let a = self.xmm[r];
                self.xmm[r] = if op == 0x20 {
                    let w = l8(a);
                    g8(|k| if k == c & 15 { v as u8 } else { w[k] })
                } else if wide {
                    let w = l64(a);
                    g64(|k| if k == c & 1 { v } else { w[k] })
                } else {
                    let w = l32(a);
                    g32(|k| if k == c & 3 { v as u32 } else { w[k] })
                };
                return Ok(());
            }
            0x21 => {
                let v = if i.rm_is_reg {
                    l32(self.xmm[i.rm as usize])[c >> 6]
                } else {
                    self.xrm_n(i, 4)? as u32
                };
                let w = l32(self.xmm[r]);
                self.xmm[r] = g32(|k| {
                    if c >> k & 1 != 0 { 0 } else if k == c >> 4 & 3 { v } else { w[k] }
                });
                return Ok(());
            }
            0x0a | 0x0b => {
                let rc = if c & 4 != 0 { self.rc() } else { c as u32 & 3 };
                if op == 0x0a {
                    let v = f32::from_bits(self.xrm_n(i, 4)? as u32);
                    self.set_low(i.reg, 4, s::round(v, rc).to_bits() as u64);
                } else {
                    let v = f64::from_bits(self.xrm_n(i, 8)?);
                    self.set_low(i.reg, 8, d::round(v, rc).to_bits());
                }
                return Ok(());
            }
            0x60..=0x63 => return self.pcmpstr(i),
            _ => {}
        }
        let b = self.xrm_a(i)?;
        let a = self.xmm[r];
        let rc = if c & 4 != 0 { self.rc() } else { c as u32 & 3 };
        self.xmm[r] = match op {
            0x08 => m32(b, b, |x, _| s::round(f32::from_bits(x), rc).to_bits()),
            0x09 => m64(b, b, |x, _| d::round(f64::from_bits(x), rc).to_bits()),
            0x0c => { let (x, y) = (l32(a), l32(b)); g32(|k| if c >> k & 1 != 0 { y[k] } else { x[k] }) }
            0x0d => { let (x, y) = (l64(a), l64(b)); g64(|k| if c >> k & 1 != 0 { y[k] } else { x[k] }) }
            0x0e => { let (x, y) = (l16(a), l16(b)); g16(|k| if c >> k & 1 != 0 { y[k] } else { x[k] }) }
            0x0f => {
                // Byte-align the 32-byte value a:b.
                let (x, y) = (l8(a), l8(b));
                g8(|k| match k + c { j @ 0..16 => y[j], j @ 16..32 => x[j - 16], _ => 0 })
            }
            0x40 => {
                let (x, y) = (l32(a), l32(b));
                let p = |k: usize| if c >> (4 + k) & 1 != 0 { s::arith(0x59, x[k], y[k]) } else { 0 };
                let lo = s::arith(0x58, p(0), p(1));
                let hi = s::arith(0x58, p(2), p(3));
                let sum = s::arith(0x58, lo, hi);
                g32(|k| if c >> k & 1 != 0 { sum } else { 0 })
            }
            0x41 => {
                let (x, y) = (l64(a), l64(b));
                let p = |k: usize| if c >> (4 + k) & 1 != 0 { d::arith(0x59, x[k], y[k]) } else { 0 };
                let sum = d::arith(0x58, p(0), p(1));
                g64(|k| if c >> k & 1 != 0 { sum } else { 0 })
            }
            0x42 => {
                let (x, y) = (l8(a), l8(b));
                let (xo, yo) = ((c >> 2 & 1) * 4, (c & 3) * 4);
                g16(|k| (0..4).map(|j| x[xo + k + j].abs_diff(y[yo + j]) as u16).sum())
            }
            _ => return Err(Exc::UD),
        };
        Ok(())
    }

    /// PCMPESTRM, PCMPESTRI, PCMPISTRM, PCMPISTRI.
    fn pcmpstr(&mut self, i: &Insn) -> Res<()> {
        let c = i.imm as u8;
        let b = self.xrm(i)?;
        let a = self.xmm[i.reg as usize];
        let words = c & 1 != 0;
        let n = if words { 8 } else { 16 };
        let signed = c & 2 != 0;
        let get = |v: u128, k: usize| -> i32 {
            match (words, signed) {
                (false, false) => l8(v)[k] as i32,
                (false, true) => l8(v)[k] as i8 as i32,
                (true, false) => l16(v)[k] as i32,
                (true, true) => l16(v)[k] as i16 as i32,
            }
        };
        let len = |v: u128, r: usize| -> usize {
            if i.op & 2 != 0 {
                (0..n).find(|&k| get(v, k) == 0).unwrap_or(n)
            } else {
                let x = if i.w() { self.regs[r] as i64 } else { self.regs[r] as i32 as i64 };
                x.unsigned_abs().min(n as u64) as usize
            }
        };
        let (la, lb) = (len(a, RAX), len(b, RDX));
        let mut res = 0u32;
        for j in 0..n {
            let hit = match c >> 2 & 3 {
                0 => j < lb && (0..la).any(|k| get(a, k) == get(b, j)),
                1 => j < lb && (0..la / 2).any(|k| get(a, 2 * k) <= get(b, j) && get(b, j) <= get(a, 2 * k + 1)),
                2 => match (j < la, j < lb) {
                    (true, true) => get(a, j) == get(b, j),
                    (false, false) => true,
                    _ => false,
                },
                _ => (0..la).all(|k| j + k >= n || (j + k < lb && get(a, k) == get(b, j + k))),
            };
            res |= (hit as u32) << j;
        }
        let all = (1u32 << n) - 1;
        match c >> 4 & 3 {
            1 => res ^= all,
            3 => res ^= (1u32 << lb) - 1,
            _ => {}
        }
        if i.op & 1 != 0 {
            let idx = if res == 0 {
                n as u32
            } else if c & 0x40 != 0 {
                31 - res.leading_zeros()
            } else {
                res.trailing_zeros()
            };
            self.regs[RCX] = idx as u64;
        } else {
            self.xmm[0] = if c & 0x40 == 0 {
                res as u128
            } else if words {
                g16(|k| if res >> k & 1 != 0 { !0 } else { 0 })
            } else {
                g8(|k| if res >> k & 1 != 0 { !0 } else { 0 })
            };
        }
        let f = if res != 0 { CF } else { 0 }
            | if lb < n { ZF } else { 0 }
            | if la < n { SF } else { 0 }
            | if res & 1 != 0 { OF } else { 0 };
        self.set_arith(f);
        Ok(())
    }
}
