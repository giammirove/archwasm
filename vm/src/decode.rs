//! x86-64 (long mode) instruction decoder shared by the interpreter and the wasm compiler.
//! VEX/EVEX are rejected: the guest CPUID does not advertise AVX.

pub const NOREG: u8 = 0xff;
pub const RIP: u8 = 0x10;

pub const SEG_NONE: u8 = 0;
pub const SEG_FS: u8 = 1;
pub const SEG_GS: u8 = 2;

pub const REP_NONE: u8 = 0;
pub const REP_F3: u8 = 1;
pub const REP_F2: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The byte window ended before the instruction did.
    NeedMore,
    /// Not a valid instruction on this CPU (raises #UD).
    Invalid,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Insn {
    /// `map << 8 | opcode`; map 0 = one byte, 1 = 0F, 2 = 0F38, 3 = 0F3A.
    pub op: u16,
    pub len: u8,
    /// Effective operand size in bytes for non-byte forms: 2, 4 or 8.
    pub osz: u8,
    pub rep: u8,
    pub seg: u8,
    pub rex: u8,
    pub p66: bool,
    pub lock: bool,
    pub addr32: bool,
    /// Whether the rm operand is a register.
    pub rm_is_reg: bool,
    /// ModRM.reg extended with REX.R (use `& 7` for opcode groups).
    pub reg: u8,
    /// Register rm extended with REX.B; also the register of `+r` opcodes.
    pub rm: u8,
    pub base: u8,
    pub index: u8,
    /// Index shift, 0..=3.
    pub scale: u8,
    pub disp: i64,
    /// Sign-extended immediate. ENTER packs `size | level << 16`.
    pub imm: i64,
}

impl Insn {
    /// Whether there is an explicit memory operand.
    pub fn has_mem(&self) -> bool {
        !self.rm_is_reg && (self.base != NOREG || self.index != NOREG || self.disp != 0)
    }
    pub fn has_rex(&self) -> bool {
        self.rex != 0
    }
    pub fn w(&self) -> bool {
        self.rex & 8 != 0
    }
}

struct Cursor<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let end = self.pos + N;
        if end > 15 {
            return Err(DecodeError::Invalid);
        }
        let s = self.b.get(self.pos..end).ok_or(DecodeError::NeedMore)?;
        self.pos = end;
        Ok(s.try_into().unwrap())
    }
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take::<1>()?[0])
    }
    fn i8(&mut self) -> Result<i64, DecodeError> {
        Ok(self.u8()? as i8 as i64)
    }
    fn i16(&mut self) -> Result<i64, DecodeError> {
        Ok(i16::from_le_bytes(self.take()?) as i64)
    }
    fn i32(&mut self) -> Result<i64, DecodeError> {
        Ok(i32::from_le_bytes(self.take()?) as i64)
    }
    fn i64(&mut self) -> Result<i64, DecodeError> {
        Ok(i64::from_le_bytes(self.take()?))
    }
}

fn has_modrm(map: u16, op: u8) -> bool {
    match map {
        0 => matches!(op,
            0x00..=0x3f if op & 7 < 4)
            || matches!(op, 0x63 | 0x69 | 0x6b | 0x80..=0x8f | 0xc0 | 0xc1 | 0xc6 | 0xc7
                | 0xd0..=0xd3 | 0xd8..=0xdf | 0xf6 | 0xf7 | 0xfe | 0xff),
        1 => !matches!(op, 0x05..=0x09 | 0x0b | 0x0e | 0x30..=0x37 | 0x77 | 0x80..=0x8f
            | 0xa0..=0xa2 | 0xa8..=0xaa | 0xc8..=0xcf),
        _ => true,
    }
}

fn invalid(map: u16, op: u8) -> bool {
    match map {
        0 => matches!(op, 0x06 | 0x07 | 0x0e | 0x16 | 0x17 | 0x1e | 0x1f | 0x27 | 0x2f | 0x37
            | 0x3f | 0x60..=0x62 | 0x82 | 0x9a | 0xc4 | 0xc5 | 0xce | 0xd4..=0xd6 | 0xea),
        1 => matches!(op, 0x04 | 0x0a | 0x0c | 0x0f | 0x24..=0x27 | 0x36 | 0x39 | 0x3b..=0x3f),
        _ => false,
    }
}

/// Decode one instruction from the start of `bytes`.
pub fn decode(bytes: &[u8]) -> Result<Insn, DecodeError> {
    let mut c = Cursor { b: bytes, pos: 0 };
    let mut i = Insn { base: NOREG, index: NOREG, ..Default::default() };

    let mut op = loop {
        let b = c.u8()?;
        match b {
            0x66 => i.p66 = true,
            0x67 => i.addr32 = true,
            0xf0 => i.lock = true,
            0xf2 => i.rep = REP_F2,
            0xf3 => i.rep = REP_F3,
            0x64 => i.seg = SEG_FS,
            0x65 => i.seg = SEG_GS,
            0x26 | 0x2e | 0x36 | 0x3e => {}
            0x40..=0x4f => {
                // REX only counts when it is the last prefix.
                i.rex = b;
                continue;
            }
            _ => break b,
        }
        i.rex = 0;
    };

    let mut map = 0u16;
    if op == 0x0f {
        op = c.u8()?;
        map = 1;
        if op == 0x38 || op == 0x3a {
            map = if op == 0x38 { 2 } else { 3 };
            op = c.u8()?;
        }
    }
    if invalid(map, op) {
        return Err(DecodeError::Invalid);
    }
    i.op = map << 8 | op as u16;
    i.osz = if i.rex & 8 != 0 { 8 } else if i.p66 { 2 } else { 4 };
    i.rm = op & 7 | (i.rex & 1) << 3;

    if has_modrm(map, op) {
        modrm(&mut c, &mut i, map, op)?;
        // 8F with a nonzero reg field is AMD XOP; C6/C7 have only the MOV form.
        if matches!(i.op, 0x8f | 0xc6 | 0xc7) && i.reg & 7 != 0 {
            return Err(DecodeError::Invalid);
        }
    }
    i.imm = immediate(&mut c, &i, map, op)?;
    i.len = c.pos as u8;
    Ok(i)
}

fn modrm(c: &mut Cursor, i: &mut Insn, map: u16, op: u8) -> Result<(), DecodeError> {
    let m = c.u8()?;
    let (md, rm) = (m >> 6, m & 7);
    i.reg = m >> 3 & 7 | (i.rex & 4) << 1;
    i.rm = rm | (i.rex & 1) << 3;
    // MOV to/from control and debug registers ignores mod.
    if md == 3 || (map == 1 && (0x20..=0x23).contains(&op)) {
        i.rm_is_reg = true;
        return Ok(());
    }
    if rm == 4 {
        let sib = c.u8()?;
        i.scale = sib >> 6;
        let index = sib >> 3 & 7 | (i.rex & 2) << 2;
        if index != 4 {
            i.index = index;
        }
        if sib & 7 == 5 && md == 0 {
            i.disp = c.i32()?;
            return Ok(());
        }
        i.base = sib & 7 | (i.rex & 1) << 3;
    } else if rm == 5 && md == 0 {
        i.base = RIP;
        i.disp = c.i32()?;
        return Ok(());
    } else {
        i.base = i.rm;
    }
    match md {
        1 => i.disp = c.i8()?,
        2 => i.disp = c.i32()?,
        _ => {}
    }
    Ok(())
}

fn immediate(c: &mut Cursor, i: &Insn, map: u16, op: u8) -> Result<i64, DecodeError> {
    let immz = |c: &mut Cursor| if i.osz == 2 { c.i16() } else { c.i32() };
    match map {
        0 => match op {
            0x00..=0x3f if op & 7 == 4 => c.i8(),
            0x00..=0x3f if op & 7 == 5 => immz(c),
            0x68 | 0x69 | 0x81 | 0xa9 | 0xc7 => immz(c),
            0x6a | 0x6b | 0x70..=0x80 | 0x83 | 0xa8 | 0xb0..=0xb7 | 0xc0 | 0xc1 | 0xc6 | 0xcd
            | 0xe0..=0xe7 | 0xeb => c.i8(),
            0xa0..=0xa3 if i.addr32 => Ok(c.i32()? as u32 as i64),
            0xa0..=0xa3 => c.i64(),
            0xb8..=0xbf if i.osz == 8 => c.i64(),
            0xb8..=0xbf => immz(c),
            0xc2 | 0xca => Ok(c.i16()? as u16 as i64),
            0xc8 => Ok(c.i16()? as u16 as i64 | (c.u8()? as i64) << 16),
            0xe8 | 0xe9 => c.i32(),
            0xf6 if i.reg & 7 < 2 => c.i8(),
            0xf7 if i.reg & 7 < 2 => immz(c),
            _ => Ok(0),
        },
        1 => match op {
            0x70..=0x73 | 0xa4 | 0xac | 0xba | 0xc2 | 0xc4..=0xc6 => c.i8(),
            0x80..=0x8f => c.i32(),
            _ => Ok(0),
        },
        3 => c.i8(),
        _ => Ok(0),
    }
}
