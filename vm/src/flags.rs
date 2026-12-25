//! Lazy arithmetic flags. An operation records its kind, operand size, result and one
//! auxiliary value; EFLAGS bits are derived only when something reads them.

pub const CF: u64 = 1;
pub const PF: u64 = 1 << 2;
pub const AF: u64 = 1 << 4;
pub const ZF: u64 = 1 << 6;
pub const SF: u64 = 1 << 7;
pub const TF: u64 = 1 << 8;
pub const IF: u64 = 1 << 9;
pub const DF: u64 = 1 << 10;
pub const OF: u64 = 1 << 11;
pub const IOPL: u64 = 3 << 12;
pub const NT: u64 = 1 << 14;
pub const RF: u64 = 1 << 16;
pub const AC: u64 = 1 << 18;
pub const ID: u64 = 1 << 21;
pub const ARITH: u64 = CF | PF | AF | ZF | SF | OF;

/// `cc_op` is `kind << 2 | log2(size)`.
pub const K_FLAGS: u32 = 0; // dst = literal flag bits
pub const K_ADD: u32 = 1; // src = second operand
pub const K_ADC: u32 = 2; // src = second operand, carry-in was 1
pub const K_SUB: u32 = 3; // src = second operand
pub const K_SBB: u32 = 4; // src = second operand, borrow-in was 1
pub const K_LOGIC: u32 = 5;
pub const K_INC: u32 = 6; // src = preserved CF
pub const K_DEC: u32 = 7; // src = preserved CF
pub const K_SHL: u32 = 8; // src = operand shifted by count - 1
pub const K_SHR: u32 = 9; // src = operand shifted by count - 1 (SHR and SAR)
pub const K_MUL: u32 = 10; // src = nonzero when the product overflowed

#[inline(always)]
pub fn mask(size: u32) -> u64 {
    !0u64 >> (64 - size * 8)
}
#[inline(always)]
pub fn sext(v: u64, size: u32) -> i64 {
    let s = 64 - size * 8;
    ((v << s) as i64) >> s
}
#[inline(always)]
pub fn cc(kind: u32, size: u32) -> u32 {
    kind << 2 | size.trailing_zeros()
}

/// Derive the arithmetic flags for a recorded operation. `dst` must be masked to size.
pub fn compute(op: u32, dst: u64, src: u64) -> u64 {
    let (kind, size) = (op >> 2, 1u32 << (op & 3));
    if kind == K_FLAGS {
        return dst & ARITH;
    }
    let bits = size * 8;
    let top = |v: u64| v >> (bits - 1) & 1;
    let src_m = src & mask(size);
    let (cf, of, af) = match kind {
        K_ADD | K_ADC => {
            let carry = (kind == K_ADC) as u64;
            let a = dst.wrapping_sub(src_m).wrapping_sub(carry) & mask(size);
            let cf = if carry == 1 { dst <= a } else { dst < a };
            (cf as u64, top((a ^ dst) & (src_m ^ dst)), (a ^ src_m ^ dst) >> 4 & 1)
        }
        K_SUB | K_SBB => {
            let carry = (kind == K_SBB) as u64;
            let a = dst.wrapping_add(src_m).wrapping_add(carry) & mask(size);
            let cf = if carry == 1 { a <= src_m } else { a < src_m };
            (cf as u64, top((a ^ src_m) & (a ^ dst)), (a ^ src_m ^ dst) >> 4 & 1)
        }
        K_INC => (src & 1, (dst == 1 << (bits - 1)) as u64, (dst & 15 == 0) as u64),
        K_DEC => (src & 1, (dst == mask(size) >> 1) as u64, (dst & 15 == 15) as u64),
        K_SHL => (top(src), top(src) ^ top(dst), 0),
        K_SHR => (src & 1, top(src) ^ top(dst), 0),
        K_MUL => ((src != 0) as u64, (src != 0) as u64, 0),
        _ => (0, 0, 0),
    };
    let pf = ((dst as u8).count_ones() & 1 ^ 1) as u64;
    cf | pf << 2 | af << 4 | ((dst == 0) as u64) << 6 | top(dst) << 7 | of << 11
}
