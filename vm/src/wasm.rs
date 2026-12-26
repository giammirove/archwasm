//! Minimal WebAssembly binary encoder.

#[derive(Default)]
pub struct Code(pub Vec<u8>, pub Hints, pub Trace);

/// Accesses to the first 64 locals, one bit each, since the trace was last taken.
#[derive(Default, Clone, Copy)]
pub struct Trace {
    /// Read before being written for certain.
    pub used: u64,
    /// Written on every way through.
    pub set: u64,
    /// Written on some ways.
    pub maybe: u64,
    /// Locals that may differ from their copy in memory, kept up to date by `set`.
    pub dirty: u64,
    /// Locals that hold their value.
    pub valid: u64,
    /// Open blocks, now and where code is unconditional.
    pub depth: i32,
    pub base: i32,
    pub off: bool,
}

/// Offsets of `if` instructions that are nearly always (true) or hardly ever taken.
pub type Hints = Vec<(u32, bool)>;

pub const I32: u8 = 0x7f;
pub const I64: u8 = 0x7e;
pub const V128: u8 = 0x7b;
pub const VOID: u8 = 0x40;

pub fn uleb(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = v as u8 & 0x7f;
        v >>= 7;
        out.push(b | if v != 0 { 0x80 } else { 0 });
        if v == 0 {
            return;
        }
    }
}
pub fn sleb(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let b = v as u8 & 0x7f;
        v >>= 7;
        let done = (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0);
        out.push(b | if done { 0 } else { 0x80 });
        if done {
            return;
        }
    }
}

macro_rules! ops {
    ($($name:ident = $b:expr;)*) => { $(pub const $name: u8 = $b;)* };
}
ops! {
    I32_EQZ = 0x45; I32_EQ = 0x46; I32_NE = 0x47; I32_LT_S = 0x48; I32_LT_U = 0x49;
    I32_GT_S = 0x4a; I32_GT_U = 0x4b; I32_LE_S = 0x4c; I32_LE_U = 0x4d; I32_GE_S = 0x4e; I32_GE_U = 0x4f;
    I64_EQZ = 0x50; I64_EQ = 0x51; I64_NE = 0x52; I64_LT_S = 0x53; I64_LT_U = 0x54;
    I64_GT_S = 0x55; I64_GT_U = 0x56; I64_LE_S = 0x57; I64_LE_U = 0x58; I64_GE_U = 0x5a;
    F32_EQ = 0x5b; F32_NE = 0x5c; F32_LT = 0x5d; F64_EQ = 0x61; F64_NE = 0x62; F64_LT = 0x63;
    F64_GE = 0x66;
    I32_CLZ = 0x67; I32_CTZ = 0x68; I32_POPCNT = 0x69; I32_ADD = 0x6a; I32_SUB = 0x6b;
    I32_MUL = 0x6c; I32_DIV_U = 0x6e; I32_AND = 0x71; I32_OR = 0x72; I32_XOR = 0x73;
    I32_SHL = 0x74; I32_SHR_S = 0x75; I32_SHR_U = 0x76; I32_ROTL = 0x77; I32_ROTR = 0x78;
    I64_CLZ = 0x79; I64_CTZ = 0x7a; I64_POPCNT = 0x7b; I64_ADD = 0x7c; I64_SUB = 0x7d;
    I64_MUL = 0x7e; I64_DIV_S = 0x7f; I64_DIV_U = 0x80; I64_REM_S = 0x81; I64_REM_U = 0x82;
    I64_AND = 0x83; I64_OR = 0x84; I64_XOR = 0x85; I64_SHL = 0x86; I64_SHR_S = 0x87;
    I64_SHR_U = 0x88; I64_ROTL = 0x89; I64_ROTR = 0x8a;
    F32_SQRT = 0x91; F32_ADD = 0x92; F32_SUB = 0x93; F32_MUL = 0x94; F32_DIV = 0x95;
    F64_SQRT = 0x9f; F64_ADD = 0xa0; F64_SUB = 0xa1; F64_MUL = 0xa2; F64_DIV = 0xa3;
    I32_WRAP = 0xa7; I64_EXT_S = 0xac; I64_EXT_U = 0xad; F32_CONV_I64_S = 0xb4;
    F32_DEMOTE = 0xb6; F64_CONV_I64_S = 0xb9; F64_PROMOTE = 0xbb;
    I32_EXT8 = 0xc0; I32_EXT16 = 0xc1; I64_EXT8 = 0xc2; I64_EXT16 = 0xc3; I64_EXT32 = 0xc4;
}

impl Code {
    pub fn op(&mut self, b: u8) {
        match b {
            2..=4 => self.2.depth += 1,
            0x0b => self.2.depth -= 1,
            _ => {}
        }
        self.0.push(b);
    }
    pub fn ops(&mut self, b: &[u8]) {
        b.iter().for_each(|b| self.op(*b));
    }
    /// Operands that are not opcodes.
    pub fn bytes(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }
    fn written(&mut self, l: u32) {
        let t = &mut self.2;
        if t.off || l >= 64 {
            return;
        }
        t.dirty |= 1 << l;
        if t.depth == t.base {
            t.set |= 1 << l;
            t.valid |= 1 << l;
        } else {
            t.maybe |= 1 << l;
        }
    }
    pub fn get(&mut self, l: u32) {
        if !self.2.off && l < 64 {
            self.2.used |= 1 << l & !self.2.set;
        }
        self.op(0x20);
        uleb(&mut self.0, l as u64);
    }
    pub fn set(&mut self, l: u32) {
        self.written(l);
        self.op(0x21);
        uleb(&mut self.0, l as u64);
    }
    pub fn tee(&mut self, l: u32) {
        self.written(l);
        self.op(0x22);
        uleb(&mut self.0, l as u64);
    }
    pub fn i32(&mut self, v: i32) {
        self.op(0x41);
        sleb(&mut self.0, v as i64);
    }
    pub fn i64(&mut self, v: i64) {
        self.op(0x42);
        sleb(&mut self.0, v);
    }
    pub fn mem(&mut self, op: u8, offset: u32) {
        self.op(op);
        self.op(0);
        uleb(&mut self.0, offset as u64);
    }
    pub fn simd(&mut self, op: u32) {
        self.op(0xfd);
        uleb(&mut self.0, op as u64);
    }
    pub fn simd_mem(&mut self, op: u32, offset: u32) {
        self.simd(op);
        self.op(0);
        uleb(&mut self.0, offset as u64);
    }
    pub fn call(&mut self, f: u32) {
        self.op(0x10);
        uleb(&mut self.0, f as u64);
    }
    pub fn br(&mut self, d: u32) {
        self.op(0x0c);
        uleb(&mut self.0, d as u64);
    }
    pub fn br_if(&mut self, d: u32) {
        self.op(0x0d);
        uleb(&mut self.0, d as u64);
    }
    /// Say which way the `if` that comes next goes.
    pub fn hint(&mut self, likely: bool) {
        self.1.push((self.0.len() as u32, likely));
    }
    pub fn append(&mut self, c: &Code) {
        let at = self.0.len() as u32;
        self.0.extend_from_slice(&c.0);
        self.1.extend(c.1.iter().map(|h| (h.0 + at, h.1)));
    }
    pub fn select(&mut self) {
        self.op(0x1b);
    }
}

/// The contents of a function with the given locals, as `module` expects them.
pub fn function(locals: &[(u32, u8)], body: &Code) -> Code {
    let mut f = Code::default();
    uleb(&mut f.0, locals.len() as u64);
    for (n, t) in locals {
        uleb(&mut f.0, *n as u64);
        f.op(*t);
    }
    f.append(body);
    f
}

/// Assemble a module that puts `funcs`, all of type `ty`, into table `m.t` from slot `m.b` on.
/// It imports memory `m.m` and the functions in `imports` (name, params, results) from `e`.
pub fn module(imports: &[(&str, &[u8], &[u8])], ty: (&[u8], &[u8]), funcs: &[&Code]) -> Vec<u8> {
    let mut m = Vec::with_capacity(funcs.iter().map(|f| f.0.len() + 8).sum::<usize>() + 512);
    m.extend(b"\0asm\x01\0\0\0");
    let section = |m: &mut Vec<u8>, id: u8, c: Vec<u8>| {
        m.push(id);
        uleb(m, c.len() as u64);
        m.extend(c);
    };
    let count = funcs.len() as u64;
    let mut c = vec![];
    uleb(&mut c, imports.len() as u64 + 1);
    // Type 0 is the region signature, used for indirect tail calls.
    for (p, r) in std::iter::once(ty).chain(imports.iter().map(|i| (i.1, i.2))) {
        c.push(0x60);
        uleb(&mut c, p.len() as u64);
        c.extend(p);
        uleb(&mut c, r.len() as u64);
        c.extend(r);
    }
    section(&mut m, 1, c);
    let mut c = vec![];
    uleb(&mut c, imports.len() as u64 + 3);
    c.extend(b"\x01m\x01m\x02\0\x01\x01m\x01t\x01\x70\0\0\x01m\x01b\x03\x7f\0");
    for (k, i) in imports.iter().enumerate() {
        c.extend(b"\x01e");
        uleb(&mut c, i.0.len() as u64);
        c.extend(i.0.as_bytes());
        c.push(0);
        uleb(&mut c, k as u64 + 1);
    }
    section(&mut m, 2, c);
    let mut c = vec![];
    uleb(&mut c, count);
    c.resize(c.len() + funcs.len(), 0);
    section(&mut m, 3, c);
    let mut c = b"\x01\0\x23\0\x0b".to_vec(); // at `global.get 0`
    uleb(&mut c, count);
    (0..count).for_each(|k| uleb(&mut c, imports.len() as u64 + k));
    section(&mut m, 9, c);
    let mut c = b"\x19metadata.code.branch_hint".to_vec();
    uleb(&mut c, funcs.iter().filter(|f| !f.1.is_empty()).count() as u64);
    for (k, f) in funcs.iter().enumerate().filter(|(_, f)| !f.1.is_empty()) {
        uleb(&mut c, (imports.len() + k) as u64);
        uleb(&mut c, f.1.len() as u64);
        for (at, likely) in &f.1 {
            uleb(&mut c, *at as u64);
            c.extend([1, *likely as u8]);
        }
    }
    section(&mut m, 0, c);
    let mut c = vec![];
    uleb(&mut c, count);
    for f in funcs {
        uleb(&mut c, f.0.len() as u64);
        c.extend(&f.0);
    }
    section(&mut m, 10, c);
    m
}
