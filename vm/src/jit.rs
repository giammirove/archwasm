//! x86-64 to WebAssembly compiler.
//!
//! A region becomes one wasm function `(fuel: i32) -> status`. Guest registers live in wasm
//! locals, loaded on entry and written back on the single exit path. Memory accesses probe
//! the software TLB inline. Instructions without an inline translation call the interpreter.
//!
//! Known deviations from hardware, chosen for speed: NaN payloads and signs from arithmetic
//! follow wasm rules, SSE alignment faults are not raised, and flags that are
//! provably overwritten before being read are not materialised for a fault in between.

use crate::cpu::*;
use crate::decode::*;
use crate::flags::*;
use crate::mmu::{Area, IMAGE, Tlb, TlbEnt, RD, TLB_BITS, WR};
use crate::region::*;
use crate::wasm::*;
use std::mem::offset_of;

/// Jump cache entries for supervisor and user code. The kernel has more code that is live at
/// once; the user half is cleared on every address space switch, so it stays small.
pub const JC_SIZE: [usize; 2] = [32768, 4096];
#[repr(C)]
pub struct JumpCache {
    kernel: [JumpEnt; JC_SIZE[0]],
    user: [JumpEnt; JC_SIZE[1]],
}
impl JumpCache {
    pub fn half(&mut self, user: bool) -> &mut [JumpEnt] {
        if user { &mut self.user } else { &mut self.kernel }
    }
}
const fn jc_shift(user: bool) -> u32 {
    64 - JC_SIZE[user as usize].trailing_zeros()
}
fn jc_offset(user: bool) -> u32 {
    (if user { offset_of!(JumpCache, user) } else { offset_of!(JumpCache, kernel) }) as u32
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct JumpEnt {
    pub rip: u64,
    pub func: u32,
    /// Entry number, in the upper half.
    pub entry: u32,
}
impl JumpEnt {
    pub const EMPTY: JumpEnt = JumpEnt { rip: !0, func: 0, entry: 0 };
    pub fn new(rip: u64, func: u32, entry: u32) -> Self {
        JumpEnt { rip, func, entry }
    }
}
/// Multiplicative hash: nearby and page-aliased addresses must not collide.
const JC_MUL: u64 = 0x9e37_79b9_7f4a_7c15;
pub fn jc_slot(rip: u64, user: bool) -> usize {
    (rip.wrapping_mul(JC_MUL) >> jc_shift(user)) as usize
}

/// Region status: look up `rip` and continue, raise `cpu.jit_exc`, or poll and continue.
pub const ST_NEXT: i32 = 0;
pub const ST_FAULT: i32 = 1;
pub const ST_POLL: i32 = 2;
/// The instruction at `rip` needs the interpreter.
pub const ST_MISS: i32 = 3;

// Local variable numbering.
const FUEL: u32 = 0;
const R: u32 = 1;
/// Guest registers passed from region to region as arguments: RSP, RDI, RSI, RDX. V8 has registers
/// for five arguments; the first is FUEL. They come first among the guest registers' locals.
pub const ARG_REGS: [usize; 4] = [4, 7, 6, 2];
const ARGS: u64 = 0xf << R;
/// Local of each guest register, relative to R.
const PLACE: [u32; 16] = [4, 5, 3, 6, 0, 7, 2, 1, 8, 9, 10, 11, 12, 13, 14, 15];
const CCD: u32 = 17;
const CCS: u32 = 18;
const CCA: u32 = 19;
const VA: u32 = 20;
const A: u32 = 21;
const B: u32 = 22;
const T: u32 = 23;
const NEXT: u32 = 24;
/// Compiled calls that may be open at once: each takes a frame on the wasm stack.
const MAX_CALLS: i32 = 100;
/// In TI: go back to the dispatcher instead of looking up NEXT, to start with an empty stack.
const RETURN: i32 = -1;
const U: u32 = 25;
const OP: u32 = 26;
const ST: u32 = 27;
const TI: u32 = 28;
const X: u32 = 29;
const VT: u32 = 45;
const FA: u32 = 47;
const FB: u32 = 48;
const TBL: u32 = 49;
/// Start of an access group's range, as a guest address (temporary).
const GA: u32 = 50;
/// Host addresses of the live access groups' ranges, or 0 if the range check failed.
const G: u32 = 51;
const GROUP_LOCALS: usize = 6;
/// Largest range covered by one translation. A range that straddles a page boundary sends
/// every access in it down the slow path: in a bash loop, 256 bytes caused 20 million slow
/// accesses and 14% more instructions, while 32 bytes broke even.
const GROUP_SPAN: i64 = 32;
/// The same in the kernel's fixed areas, where page boundaries do not matter; less than a page.
const AREA_SPAN: i64 = 2048;
const LOCALS: &[(u32, u8)] = &[(21, I64), (3, I32), (18, V128), (2, 0x7c), (1, I32), (1, I64), (GROUP_LOCALS as u32, I32), (1, I64), (1, I32)];
/// `cpu.expect` as it was before a call.
const EXPECT: u32 = G + GROUP_LOCALS as u32;
/// Open calls including the one being made.
const COUNT: u32 = EXPECT + 1;

const IMPORTS: &[(&str, &[u8], &[u8])] = &[
    ("jit_ld", &[I64, I32], &[I64]),
    ("jit_st", &[I64, I32, I64], &[I32]),
    ("jit_ld128", &[I64], &[I32]),
    ("jit_st128", &[I64], &[I32]),
    ("jit_exec", &[I32, I64], &[I32]),
    ("jit_flags", &[I32, I64, I64], &[I64]),
    ("jit_reach", &[I64, I32], &[I64]),
    ("jit_tsc", &[], &[I64]),
];
const F_LD: u32 = 0;
const F_ST: u32 = 1;
const F_LD128: u32 = 2;
const F_ST128: u32 = 3;
const F_EXEC: u32 = 4;
const F_FLAGS: u32 = 5;
const F_REACH: u32 = 6;
const F_TSC: u32 = 7;

/// What is statically known about how the current flags were produced.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Unknown,
    /// Recorded operation and size; CCA additionally holds the first operand for SUB and the
    /// carry-out for ADC/SBB.
    Op(u32, u32),
    /// UCOMISD-style comparison of FA with FB.
    Fcmp,
    /// Literal flag bits in CCD, with CF also in CCA.
    Carry,
}

#[derive(Clone, Copy, PartialEq)]
enum Label {
    Exit,
    /// Exit after storing the registers in the set that U says.
    Cold,
    Loop(usize),
    Merge(usize),
    Plain,
}

const L_CF: u8 = 1;
const L_REST: u8 = 2;
pub(crate) const L_ALL: u8 = 3;

/// A guest address as an unknown value, identified by number, plus a constant.
#[derive(Clone, Copy, PartialEq)]
struct Sym {
    id: u32,
    off: i64,
}

/// Accesses in one block at constant distances from each other. The first translates the
/// whole range; the others reuse the result.
struct Group {
    id: u32,
    lo: i64,
    hi: i64,
    write: bool,
    /// Kernel area the accesses are expected in; without one they use the TLB.
    area: Option<Area>,
    first: usize,
    last: usize,
    /// Block of the first access.
    block: usize,
    /// Local holding the host address of `lo`, if the group is worth one.
    local: Option<u32>,
}

/// What is known at some point of a region.
#[derive(Clone)]
struct Known {
    syms: [Sym; 16],
    abs: u32,
    /// Groups whose first access has run on every way here.
    groups: Vec<usize>,
}

/// See `Trace`.
#[derive(Clone, Copy, Default)]
struct Effect {
    used: u64,
    set: u64,
    maybe: u64,
    /// State is stored, except for these.
    spill: bool,
    skip: u64,
    /// All state is replaced by what is in memory.
    reload: bool,
}

/// The locals that hold guest state.
const STATE: u64 = 0xffff << R | 0xffff << X | 1 << CCD | 1 << CCS | 1 << OP;

enum Access {
    Single,
    /// Translate the range of this group.
    Lead(usize),
    Reuse(usize),
}

struct Emit<'a> {
    c: Code,
    r: &'a Region,
    labels: Vec<Label>,
    cpu: u32,
    user: bool,
    /// Kernel area the current instruction's memory operand was in so far, if usable.
    area: Option<Area>,
    /// The same for the stack.
    stack_area: Option<Area>,
    history: &'a History,
    live_cpu: *mut Cpu,
    /// Whether SYSCALL and SYSRET are enabled.
    sce: bool,
    /// What each block's instructions, and then its end, do to the guest state's locals.
    effects: Vec<Vec<Effect>>,
    /// State that may differ from memory at each block's start and end.
    dirty: Vec<(u64, u64)>,
    /// State that is read later, or stored on leaving, before being replaced.
    live_state: Vec<Vec<u64>>,
    /// Position in the current block, and state valid at each block's end.
    pos: usize,
    seen_live: Vec<u64>,
    valid_out: Vec<u64>,
    /// Sets of state stored on unusual ways out.
    cold: Vec<(u64, u64)>,
    kind: Kind,
    /// Whether the current block has changed `kind` or might have, given another entry kind.
    touched: bool,
    /// Kind at each block's end, or None when the block does not touch the flags.
    out_kind: Vec<Option<Kind>>,
    in_kind: Vec<Kind>,
    /// Flags read after the current instruction before being overwritten.
    live: u8,
    live_in: Vec<u8>,
    /// Address of the current instruction and of the one after it.
    at: u64,
    next: u64,
    /// The current instruction ends the region.
    leaving: bool,
    keep: Vec<Box<Insn>>,
    /// Symbolic register values, and the absolute-address base (RIP-relative operands).
    /// Renewed whenever the interpreter may have changed registers or address space.
    syms: [Sym; 16],
    abs: u32,
    next_sym: u32,
    /// The current instruction calls a function that is not part of the region.
    calling: bool,
    /// Some path ends in a return.
    returns: bool,
    /// Numbers given to sums of a base and a scaled index.
    sums: std::collections::HashMap<(u32, u32, u8), u32>,
    /// Symbolic value of VA.
    va: Sym,
    /// Label depth of the current block; anything deeper is conditional.
    base_depth: usize,
    groups: Vec<Group>,
    /// Groups that can be reused here.
    known_groups: Vec<usize>,
    current: usize,
    /// What is known at the end of each block, and on each way into merge blocks.
    after: Vec<Option<Known>>,
    arrivals: Vec<Vec<Known>>,
    /// Group of each memory access in emission order, filled by the first pass.
    accesses: Vec<usize>,
    access_no: usize,
    planned: bool,
    planned_state: bool,
}

/// Combine compiled regions into one module.
pub fn link(funcs: &[&Code]) -> Vec<u8> {
    module(IMPORTS, (&[I32, I64, I64, I64, I64], &[I32]), funcs)
}

pub struct Compiled {
    /// One function, to be passed to `link`.
    pub func: Code,
    /// Decoded instructions the generated code points at; must outlive it.
    pub keep: Vec<Box<Insn>>,
}

pub fn compile(r: &Region, cpu: *mut Cpu, user: bool, history: &History) -> Compiled {
    let n = r.blocks.len();
    let mut e = Emit {
        c: Code::default(),
        r,
        labels: vec![],
        cpu: cpu as usize as u32,
        user,
        area: None,
        stack_area: None,
        history,
        live_cpu: cpu,
        // SAFETY: the caller passes the live CPU.
        sce: unsafe { (*cpu).efer & 1 != 0 },
        effects: r.blocks.iter().map(|b| vec![Effect::default(); b.insns.len() + 1]).collect(),
        dirty: vec![(0, 0); n],
        live_state: r.blocks.iter().map(|b| vec![0; b.insns.len() + 2]).collect(),
        pos: 0,
        seen_live: vec![0; n],
        valid_out: vec![0; n],
        cold: vec![],
        kind: Kind::Unknown,
        touched: false,
        out_kind: vec![None; n],
        in_kind: vec![Kind::Unknown; n],
        live: L_ALL,
        live_in: vec![L_ALL; n],
        at: 0,
        next: 0,
        leaving: false,
        keep: vec![],
        syms: [Sym { id: 0, off: 0 }; 16],
        abs: 0,
        next_sym: 0,
        calling: false,
        returns: false,
        sums: Default::default(),
        va: Sym { id: 0, off: 0 },
        base_depth: 0,
        groups: vec![],
        known_groups: vec![],
        current: 0,
        after: vec![None; n],
        arrivals: vec![vec![]; n],
        accesses: vec![],
        access_no: 0,
        planned: false,
        planned_state: false,
    };
    e.flag_liveness();
    // The first pass discovers register usage and flag kinds; the second emits final code.
    e.body();
    e.solve_kinds();
    e.plan_groups();
    e.solve_state();
    e.planned_state = true;
    e.c = Code::default();
    e.keep.clear();
    e.cold.clear();
    e.body();
    let body = std::mem::take(&mut e.c);
    if r.entries.len() > 1 {
        // The entry number comes in the upper half of the fuel.
        e.c.get(FUEL);
        e.c.i32(16);
        e.c.op(I32_SHR_U);
        e.c.set(TI);
        e.c.get(FUEL);
        e.c.i32(0xffff);
        e.c.op(I32_AND);
        e.c.set(FUEL);
    }
    e.load_state(e.live_state[r.order[0]][0] & !ARGS);
    if crate::run::helpers::PROFILE {
        // Count region executions in `cpu.jit_runs`.
        let at = e.cpu + offset_of!(Cpu, jit_runs) as u32;
        e.c.i32(0);
        e.c.i32(0);
        e.c.mem(0x29, at);
        e.c.i64(1);
        e.c.op(I64_ADD);
        e.c.mem(0x37, at);
    }
    let mut c = std::mem::take(&mut e.c);
    c.ops(&[0x02, VOID, 0x02, VOID]);
    c.append(&body);
    c.op(0x0b);
    e.c = c;
    for (k, (set, missing)) in std::mem::take(&mut e.cold).into_iter().enumerate() {
        e.c.get(U);
        e.c.i64(k as i64);
        e.c.op(I64_EQ);
        e.c.ops(&[0x04, VOID]);
        e.store_state(set & !ARGS);
        e.load_state(missing);
        e.c.br(1);
        e.c.op(0x0b);
    }
    e.c.op(0x0b);
    e.exit_sequence();
    e.c.op(0x0b);
    Compiled { func: function(LOCALS, &e.c), keep: e.keep }
}

/// Push the arguments for the next region besides the fuel, from the `valid` locals or memory.
fn push_args(c: &mut Code, cpu: u32, valid: u64) {
    c.2.off = true;
    for (k, r) in ARG_REGS.into_iter().enumerate() {
        let l = R + k as u32;
        if valid >> l & 1 != 0 {
            c.get(l);
        } else {
            c.i32(0);
            c.mem(0x29, cpu + offset_of!(Cpu, regs) as u32 + r as u32 * 8);
        }
    }
    c.2.off = false;
}

/// `(flags read, flags overwritten)` for liveness; unknown instructions read everything.
pub(crate) fn flag_effect(i: &Insn) -> (u8, u8) {
    let op = i.op as u8;
    let k = i.reg & 7;
    let cond = |c: u8| match c >> 1 & 7 {
        1 => L_CF,
        3 => L_ALL,
        _ => L_REST,
    };
    match i.op {
        0x00..=0x3f => (if matches!(op >> 3, 2 | 3) { L_CF } else { 0 }, L_ALL),
        0x80 | 0x81 | 0x83 => (if matches!(k, 2 | 3) { L_CF } else { 0 }, L_ALL),
        0x84 | 0x85 | 0xa8 | 0xa9 | 0x69 | 0x6b | 0x1af | 0x1b0 | 0x1b1 | 0x1c0 | 0x1c1 => (0, L_ALL),
        0xf6 | 0xf7 if k != 2 => (0, if k < 6 { L_ALL } else { 0 }),
        0xf6 | 0xf7 => (0, 0),
        0xfe | 0xff if k < 2 => (0, L_REST),
        0xff => (0, 0),
        0xc0 | 0xc1 if k >= 4 && i.imm & 31 != 0 => (0, L_ALL),
        0xd0 | 0xd1 if k >= 4 => (0, L_ALL),
        // Rotates and variable shifts may leave flags alone; RCL/RCR read CF.
        0xc0 | 0xc1 | 0xd0..=0xd3 => (if matches!(k, 2 | 3) { L_ALL } else { 0 }, 0),
        0x1a4 | 0x1a5 | 0x1ac | 0x1ad => (0, 0),
        0x1a3 | 0x1ab | 0x1b3 | 0x1bb | 0x1ba => (L_REST, L_CF),
        0x1bc | 0x1bd | 0x12e | 0x12f => (0, L_ALL),
        0x1b8 if i.rep == REP_F3 => (0, L_ALL),
        0x140..=0x14f | 0x190..=0x19f => (cond(op), 0),
        0xfa..=0xfc => (0, 0),
        0x9d => (0, L_ALL),
        0x101 if i.rm_is_reg && k == 7 && i.rm & 7 < 2 => (0, 0),
        0x131 => (0, 0),
        0x1ae if i.rm_is_reg => (0, 0),
        0x50..=0x5f | 0x63 | 0x68 | 0x6a | 0x86..=0x8d | 0x90..=0x99 | 0xb0..=0xbf | 0xc6 | 0xc7
        | 0xc9 | 0x10d | 0x118..=0x11f | 0x1b6 | 0x1b7 | 0x1be | 0x1bf | 0x1c8..=0x1cf => (0, 0),
        0x110..=0x117 | 0x128..=0x12d | 0x150..=0x17f | 0x1c2..=0x1c6 | 0x1d0..=0x1fe => (0, 0),
        _ => (L_ALL, 0),
    }
}

fn flow(i: &Insn, live: u8) -> u8 {
    let (r, w) = flag_effect(i);
    live & !w | r
}

impl Emit<'_> {
    fn flag_liveness(&mut self) {
        let r = self.r;
        let mut changed = true;
        self.live_in.fill(0);
        while changed {
            changed = false;
            for &b in r.order.iter().rev() {
                let mut l = self.live_out(b);
                for (_, i) in r.blocks[b].insns.iter().rev() {
                    l = flow(i, l);
                }
                if l != self.live_in[b] {
                    self.live_in[b] = l;
                    changed = true;
                }
            }
        }
    }
    /// Whether block `b` ends in a call to a function that does not look at the flags.
    fn quiet_call(&self, b: usize) -> bool {
        let blk = &self.r.blocks[b];
        matches!(blk.term, Term::Call(_)) && blk.insns.last().is_some_and(|(at, i)| {
            i.op == 0xe8 && self.r.quiet.contains(&at.wrapping_add(i.len as u64).wrapping_add(i.imm as u64))
        })
    }
    fn live_out(&self, b: usize) -> u8 {
        let blk = &self.r.blocks[b];
        let mut l = match blk.term {
            Term::Call(_) if self.quiet_call(b) => return 0,
            Term::Leave | Term::Expect(_) | Term::Switch(..) | Term::Call(_) => return L_ALL,
            Term::Cond(c, ..) => match c >> 1 & 7 { 1 => L_CF, 3 => L_ALL, _ => L_REST },
            Term::Goto(_) | Term::Enter => 0,
        };
        for s in blk.succs() {
            l |= match self.r.target(s) {
                Some(t) if self.r.internal(b, t) => self.live_in[t],
                _ => L_ALL,
            };
        }
        l
    }

    /// Find where state may differ from memory, then where it is needed.
    fn solve_state(&mut self) {
        let r = self.r;
        let inner = |b: usize| r.blocks[b].succs().into_iter().filter_map(move |s| r.target(s)).filter(move |t| r.internal(b, *t));
        // Memory does not have the arguments yet.
        self.dirty[r.order[0]].0 |= ARGS;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &r.order {
                let out = self.effects[b].iter().fold(self.dirty[b].0, |d, e| if e.reload { 0 } else { d | e.set | e.maybe });
                self.dirty[b].1 = out;
                for t in inner(b) {
                    changed |= out & !self.dirty[t].0 != 0;
                    self.dirty[t].0 |= out;
                }
            }
        }
        changed = true;
        while changed {
            changed = false;
            for &b in r.order.iter().rev() {
                let mut dirty = vec![self.dirty[b].0];
                for e in &self.effects[b] {
                    let d = *dirty.last().unwrap();
                    dirty.push(if e.reload { 0 } else { d | e.set | e.maybe });
                }
                let mut live = inner(b).fold(0, |l, t| l | self.live_state[t][0]);
                let n = self.effects[b].len();
                self.live_state[b][n] = live;
                for (k, e) in self.effects[b].iter().enumerate().rev() {
                    // A write that may not happen leaves the old value in use.
                    live = e.used | e.maybe | if e.reload { 0 } else { live & !e.set } | if e.spill { dirty[k] & !e.skip } else { 0 };
                    self.live_state[b][k] = live;
                }
                // The block's end comes first when something changed there.
                let first = self.live_state[b][0];
                changed |= first != self.seen_live[b];
                self.seen_live[b] = first;
            }
        }
    }
    /// Note what the code since the last call does, as part of the current position in block `b`.
    fn note(&mut self, b: usize, k: usize) {
        if self.planned_state {
            let live = self.live_state[b][k];
            assert!(self.c.2.used & STATE & !live == 0, "unloaded state at {:x}", self.at);
        }
        let t = &mut self.c.2;
        let e = &mut self.effects[b][k];
        e.used |= t.used & STATE;
        e.set |= t.set & STATE;
        e.maybe |= t.maybe & STATE;
        (t.used, t.set, t.maybe) = (0, 0, 0);
    }
    /// Go back to the state at the end of block `b`, after code for others.
    fn resume(&mut self, b: usize) {
        self.current = b;
        self.pos = self.r.blocks[b].insns.len();
        self.c.2.dirty = self.dirty[b].1;
        self.c.2.valid = self.valid_out[b];
    }

    /// Forward dataflow over the kinds recorded by the first pass, starting optimistically.
    fn solve_kinds(&mut self) {
        let r = self.r;
        let mut state: Vec<Option<Kind>> = vec![None; r.blocks.len()];
        let entry = r.order[0];
        state[entry] = Some(Kind::Unknown);
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &r.order {
                let Some(inn) = state[b] else { continue };
                let out = self.out_kind[b].unwrap_or(inn);
                for t in r.blocks[b].succs().filter_map(|s| r.target(s)) {
                    if !r.internal(b, t) {
                        continue;
                    }
                    let new = match state[t] {
                        None => out,
                        Some(k) if k == out => k,
                        _ => Kind::Unknown,
                    };
                    if state[t] != Some(new) {
                        state[t] = Some(new);
                        changed = true;
                    }
                }
            }
        }
        for (k, s) in state.into_iter().enumerate() {
            self.in_kind[k] = s.unwrap_or(Kind::Unknown);
        }
    }

    // ---- structured control flow -------------------------------------------------------

    fn body(&mut self) {
        self.labels = vec![Label::Exit, Label::Cold];
        self.arrivals.iter_mut().for_each(Vec::clear);
        self.forget_syms();
        self.tree(self.r.order[0]);
    }

    fn tree(&mut self, b: usize) {
        let is_loop = self.r.loop_head[b];
        if is_loop {
            self.c.ops(&[0x03, VOID]);
            self.labels.push(Label::Loop(b));
        }
        let mut merges: Vec<usize> = (0..self.r.blocks.len())
            .filter(|&m| m != b && self.r.merge[m] && self.r.idom[m] == b)
            .collect();
        // Later blocks get the outer labels.
        merges.sort_by_key(|&m| std::cmp::Reverse(self.r.rpo[m]));
        for &m in &merges {
            self.c.ops(&[0x02, VOID]);
            self.labels.push(Label::Merge(m));
        }
        self.block(b);
        for &m in merges.iter().rev() {
            self.c.op(0x0b);
            self.labels.pop();
            self.tree(m);
        }
        if is_loop {
            self.c.op(0x0b);
            self.labels.pop();
        }
    }

    fn depth(&self, l: Label) -> u32 {
        self.labels.iter().rev().position(|&x| x == l).expect("label in scope") as u32
    }
    /// Leave for the address in NEXT.
    fn exit(&mut self) {
        self.hash_next(Some(self.user));
        self.depart();
    }
    /// Go to the shared exit sequence, which uses NEXT and, unless ST says to stop, TI.
    fn leave(&mut self) {
        self.hand_over();
        let d = self.depth(Label::Exit);
        self.c.br(d);
    }
    /// The same for unusual cases, with less code here.
    fn leave_cold(&mut self) {
        let set = (self.stored(), ARGS & !self.c.2.valid);
        let k = self.cold.iter().position(|s| *s == set).unwrap_or_else(|| {
            self.cold.push(set);
            self.cold.len() - 1
        });
        self.c.i64(k as i64);
        self.c.set(U);
        let d = self.depth(Label::Cold);
        self.c.br(d);
    }
    /// Set TI to the byte offset of NEXT's slot in its half of the jump cache. Without a known
    /// privilege level, bit 1 of B holds it.
    fn hash_next(&mut self, user: Option<bool>) {
        let c = &mut self.c;
        c.get(NEXT);
        c.i64(JC_MUL as i64);
        c.op(I64_MUL);
        match user {
            Some(u) => c.i64(jc_shift(u) as i64),
            None => {
                c.i64(jc_shift(true) as i64);
                c.i64(jc_shift(false) as i64);
                c.get(B);
                c.op(I32_WRAP);
                c.select();
            }
        }
        c.ops(&[I64_SHR_U, I32_WRAP]);
        c.i32(4);
        c.op(I32_SHL);
        c.set(TI);
    }
    /// Call the region for NEXT, with its slot in TI, and go on here when the function returns.
    /// Leaves for NEXT in the usual way if that is not possible.
    fn call_next(&mut self) {
        let ret = self.next;
        self.hand_over();
        let (cpu, jc) = (self.cpu, self.cpu + offset_of!(Cpu, jc) as u32 + jc_offset(self.user));
        let calls = cpu + offset_of!(Cpu, calls) as u32;
        self.c.ops(&[0x02, VOID, 0x02, VOID]);
        self.labels.extend([Label::Plain, Label::Plain]);
        let c = &mut self.c;
        c.get(FUEL);
        c.i32(1);
        c.op(I32_SUB);
        c.tee(FUEL);
        c.i32(0);
        c.op(I32_LE_S);
        c.hint(false);
        c.br_if(0);
        c.i32(0);
        c.mem(0x28, calls);
        c.i32(1);
        c.op(I32_ADD);
        c.tee(COUNT);
        c.i32(MAX_CALLS);
        c.op(I32_GT_S);
        c.hint(false);
        c.ops(&[0x04, VOID]);
        // Start over with an empty stack.
        c.i32(RETURN);
        c.set(TI);
        c.br(1);
        c.op(0x0b);
        let differs = |c: &mut Code| {
            c.get(TI);
            c.mem(0x29, jc);
            c.get(NEXT);
            c.ops(&[I64_SUB, I64_EQZ, I32_EQZ]);
            c.hint(false);
        };
        differs(c);
        c.ops(&[0x04, VOID]);
        c.get(TI);
        c.i32(16);
        c.op(I32_XOR);
        c.set(TI);
        differs(c);
        c.br_if(1);
        c.op(0x0b);
        self.returns = true;
        let expect = cpu + offset_of!(Cpu, expect) as u32;
        let c = &mut self.c;
        c.i32(0);
        c.mem(0x29, expect);
        c.set(EXPECT);
        c.i32(0);
        c.i64(ret as i64);
        c.mem(0x37, expect);
        c.i32(0);
        c.get(COUNT);
        c.mem(0x36, calls);
        c.get(TI);
        c.mem(0x28, jc + 12);
        c.get(FUEL);
        c.op(I32_OR);
        push_args(c, cpu, ARGS);
        c.get(TI);
        c.mem(0x28, jc + 8);
        c.ops(&[0x11, 0, 0]);
        // A return to the expected address, which is this one, hands back the fuel. Pass on
        // anything else: all state is in memory.
        c.tee(TI);
        c.i32(0);
        c.op(I32_GE_S);
        c.hint(false);
        c.ops(&[0x04, VOID]);
        c.get(TI);
        c.ops(&[0x0f, 0x0b]);
        c.get(TI);
        c.i32(-1);
        c.op(I32_XOR);
        c.set(FUEL);
        c.i32(0);
        c.get(COUNT);
        c.i32(1);
        c.op(I32_SUB);
        c.mem(0x36, calls);
        c.i32(0);
        c.get(EXPECT);
        c.mem(0x37, expect);
        let live = self.live_state[self.current][self.pos + 1];
        self.load_state(live);
        self.c.br(1);
        self.c.op(0x0b);
        self.labels.pop();
        let d = self.depth(Label::Exit);
        self.c.br(d);
        self.c.op(0x0b);
        self.labels.pop();
        self.reloaded(live);
        self.forget_syms();
        self.set_kind(Kind::Unknown);
    }
    fn exit_to(&mut self, va: u64) {
        self.c.i64(va as i64);
        self.c.set(NEXT);
        self.c.i32((jc_slot(va, self.user) * size_of::<JumpEnt>()) as i32);
        self.c.set(TI);
        self.depart();
    }
    /// The same where that is not expected to happen.
    fn exit_cold(&mut self, va: u64) {
        self.c.i64(va as i64);
        self.c.set(NEXT);
        self.c.i32((jc_slot(va, self.user) * size_of::<JumpEnt>()) as i32);
        self.c.set(TI);
        self.leave_cold();
    }
    fn depart(&mut self) {
        if self.calling {
            self.call_next();
        } else {
            self.leave();
        }
    }
    fn begin_if(&mut self, ty: u8) {
        self.c.ops(&[0x04, ty]);
        self.labels.push(Label::Plain);
    }
    fn likely(&mut self, ty: u8) {
        self.c.hint(true);
        self.begin_if(ty);
    }
    fn unlikely(&mut self, ty: u8) {
        self.c.hint(false);
        self.begin_if(ty);
    }
    fn begin_else(&mut self) {
        self.c.op(0x05);
    }
    fn end_if(&mut self) {
        self.c.op(0x0b);
        self.labels.pop();
    }

    fn branch(&mut self, from: usize, to: Key) {
        self.resume(from);
        let t = match self.r.target(to) {
            Some(t) if self.r.internal(from, t) => t,
            Some(_) => return self.exit_to(to.1),
            None => return self.exit_cold(to.1),
        };
        if self.r.rpo[t] <= self.r.rpo[from] {
            self.c.get(FUEL);
            self.c.i32(1);
            self.c.op(I32_SUB);
            self.c.tee(FUEL);
            self.c.i32(0);
            self.c.op(I32_GT_S);
            let d = self.depth(Label::Loop(t));
            self.c.br_if(d);
            self.exit_cold(to.1);
        } else if self.r.merge[t] {
            let d = self.depth(Label::Merge(t));
            self.c.br(d);
            let known = self.after[from].clone().unwrap();
            self.arrivals[t].push(known);
        } else {
            let known = self.after[from].clone().unwrap();
            (self.syms, self.abs, self.known_groups) = (known.syms, known.abs, known.groups);
            self.note(from, self.pos);
            self.tree(t);
            self.resume(from);
        }
    }

    fn block(&mut self, b: usize) {
        let blk = &self.r.blocks[b];
        self.kind = self.in_kind[b];
        let mut lives = vec![0; blk.insns.len()];
        let mut l = self.live_out(b);
        for (k, (_, i)) in blk.insns.iter().enumerate().rev() {
            lives[k] = l;
            l = flow(i, l);
        }
        self.touched = false;
        self.base_depth = self.labels.len();
        self.current = b;
        self.c.2.base = self.c.2.depth;
        self.c.2.dirty = self.dirty[b].0;
        self.c.2.valid = self.live_state[b][0];
        if b == self.r.order[0] && !self.r.loop_head[b] {
            self.c.2.valid |= ARGS;
        }
        if self.r.loop_head[b] {
            self.forget_syms();
        } else if self.r.merge[b] {
            self.meet(b);
        }
        for (k, (at, i)) in blk.insns.iter().enumerate() {
            self.leaving = matches!(blk.term, Term::Leave | Term::Call(_)) && k + 1 == blk.insns.len();
            self.calling = self.leaving && blk.term != Term::Leave;
            self.at = *at;
            self.next = at.wrapping_add(i.len as u64);
            self.live = lives[k];
            self.area = self.area_at(*at);
            // Stacks are in RAM, except for the tiny ones on the way in and out of the kernel.
            let odd = |pa| self.history.odd_stack.contains(&pa);
            self.stack_area = if self.phys(*at).is_some_and(odd) { None } else { self.ram_area() };
            if i.base == 4 {
                self.area = self.stack_area;
            }
            let before = self.syms;
            self.pos = k;
            if self.calling && self.quiet_call(b) {
                // Not even a fault while pushing the return address needs them.
                let flags = 1 << CCD | 1 << CCS | 1 << OP;
                self.effects[b][k].skip = flags;
                self.c.2.dirty &= !flags;
            }
            self.insn(i);
            assert_eq!(self.c.2.depth, self.c.2.base, "blocks at {at:x}");
            self.note(b, k);
            self.track(i, &before);
        }
        self.calling = false;
        self.pos = blk.insns.len();
        self.valid_out[b] = self.c.2.valid;
        if !self.planned_state {
            self.dirty[b].1 = self.c.2.dirty;
        }
        self.out_kind[b] = self.touched.then_some(self.kind);
        self.after[b] = Some(Known { syms: self.syms, abs: self.abs, groups: self.known_groups.clone() });
        match blk.term {
            Term::Goto(a) | Term::Call(a) => self.branch(b, a),
            Term::Cond(c, x, y) => {
                let k = self.kind;
                self.cond(c);
                // Branches out of the region have not been taken before.
                match (self.r.target(x).is_some(), self.r.target(y).is_some()) {
                    (true, false) => self.likely(VOID),
                    (false, true) => self.unlikely(VOID),
                    _ => self.begin_if(VOID),
                }
                self.branch(b, x);
                self.begin_else();
                self.kind = k;
                self.branch(b, y);
                self.end_if();
            }
            Term::Expect(k) => {
                // The final instruction left the actual target in NEXT.
                self.c.get(NEXT);
                self.c.i64(k.1 as i64);
                self.c.op(I64_EQ);
                self.begin_if(VOID);
                self.branch(b, k);
                self.begin_else();
                self.resume(b);
                self.exit();
                self.end_if();
            }
            Term::Switch(..) => {
                let k = self.kind;
                for t in blk.succs() {
                    self.c.get(NEXT);
                    self.c.i64(t.1 as i64);
                    self.c.op(I64_EQ);
                    self.begin_if(VOID);
                    self.kind = k;
                    self.branch(b, t);
                    self.end_if();
                }
                self.resume(b);
                self.exit();
            }
            Term::Enter => {
                self.c.get(TI);
                self.c.op(0x0e);
                // The last destination is for all other numbers.
                uleb(&mut self.c.0, blk.entries.len() as u64 - 1);
                for t in &blk.entries {
                    let t = self.r.target(*t).unwrap();
                    let d = self.depth(Label::Merge(t));
                    uleb(&mut self.c.0, d as u64);
                    self.arrivals[t].push(self.after[b].clone().unwrap());
                }
            }
            Term::Leave => {}
        }
        self.note(b, blk.insns.len());
    }

    // ---- guest state -------------------------------------------------------------------

    /// Load the given state from memory.
    fn load_state(&mut self, set: u64) {
        self.c.2.off = true;
        for r in (0..16).filter(|r| set >> (R + PLACE[*r as usize]) & 1 != 0) {
            self.c.i32(0);
            self.c.mem(0x29, self.cpu + offset_of!(Cpu, regs) as u32 + r * 8);
            self.c.set(R + PLACE[r as usize]);
        }
        for x in (0..16).filter(|x| set >> (X + x) & 1 != 0) {
            self.c.i32(0);
            self.c.simd_mem(0, self.cpu + offset_of!(Cpu, xmm) as u32 + x * 16);
            self.c.set(X + x);
        }
        for (l, op, off) in self.cc_fields().into_iter().filter(|f| set >> f.0 & 1 != 0) {
            self.c.i32(0);
            self.c.mem(op, self.cpu + off);
            self.c.set(l);
        }
        self.c.2.off = false;
    }
    /// All state is in memory again, and what is needed of it in locals.
    fn reloaded(&mut self, live: u64) {
        self.effects[self.current][self.pos].reload = true;
        (self.c.2.dirty, self.c.2.valid) = (0, live);
    }
    fn cc_fields(&self) -> [(u32, u8, u32); 3] {
        [
            (CCD, 0x29, offset_of!(Cpu, cc_dst) as u32),
            (CCS, 0x29, offset_of!(Cpu, cc_src) as u32),
            (OP, 0x28, offset_of!(Cpu, cc_op) as u32),
        ]
    }
    /// The state to store when leaving from here.
    fn stored(&mut self) -> u64 {
        self.effects[self.current][self.pos].spill = true;
        let set = self.c.2.dirty & STATE;
        assert!(!self.planned_state || set & !self.c.2.valid == 0, "stale state at {:x}: {:x}", self.at, set & !self.c.2.valid);
        set
    }
    /// Bring the state in memory up to date.
    fn spill_state(&mut self) {
        let set = self.stored();
        self.store_state(set);
    }
    /// Bring everything up to date for the next region: the arguments in locals, the rest in memory.
    fn hand_over(&mut self) {
        let set = self.stored();
        self.store_state(set & !ARGS);
        self.load_state(ARGS & !self.c.2.valid);
    }
    fn store_state(&mut self, set: u64) {
        self.c.2.off = true;
        for r in (0..16).filter(|r| set >> (R + PLACE[*r as usize]) & 1 != 0) {
            self.c.i32(0);
            self.c.get(R + PLACE[r as usize]);
            self.c.mem(0x37, self.cpu + offset_of!(Cpu, regs) as u32 + r * 8);
        }
        for x in (0..16).filter(|x| set >> (X + x) & 1 != 0) {
            self.c.i32(0);
            self.c.get(X + x);
            self.c.simd_mem(11, self.cpu + offset_of!(Cpu, xmm) as u32 + x * 16);
        }
        for (l, op, off) in self.cc_fields().into_iter().filter(|f| set >> f.0 & 1 != 0) {
            self.c.i32(0);
            self.c.get(l);
            self.c.mem(op + 0xe, self.cpu + off);
        }
        self.c.2.off = false;
    }

    fn exit_sequence(&mut self) {
        let cpu = self.cpu;
        if self.returns {
            let c = &mut self.c;
            c.get(TI);
            c.i32(RETURN);
            c.op(I32_EQ);
            c.hint(false);
            c.ops(&[0x04, VOID]);
            c.i32(0);
            c.get(NEXT);
            c.mem(0x37, cpu + offset_of!(Cpu, rip) as u32);
            c.i32(0);
            c.get(FUEL);
            c.mem(0x36, cpu + offset_of!(Cpu, fuel) as u32);
            self.store_state(ARGS);
            self.c.i32(ST_NEXT);
            self.c.ops(&[0x0f, 0x0b]);
        }
        let table = cpu
            + offset_of!(Cpu, jc) as u32
            + jc_offset(self.user);
        self.dispatch(Some(table), ARGS);
        self.store_state(ARGS);
        let c = &mut self.c;
        c.i32(0);
        c.get(NEXT);
        c.mem(0x37, cpu + offset_of!(Cpu, rip) as u32);
        c.i32(0);
        c.get(FUEL);
        c.mem(0x36, cpu + offset_of!(Cpu, fuel) as u32);
        c.get(ST);
    }

    /// Tail-call the region for NEXT through the jump cache at `table`, or TBL if not
    /// constant, starting from the slot in TI, if it is cached, fuel
    /// remains and nothing needs the dispatcher's attention. Falls through otherwise.
    /// Arguments that are not in the `valid` locals are in memory.
    fn dispatch(&mut self, table: Option<u32>, valid: u64) {
        let cpu = self.cpu;
        let c = &mut self.c;
        c.get(FUEL);
        c.i32(1);
        c.op(I32_SUB);
        c.tee(FUEL);
        c.i32(0);
        c.op(I32_GT_S);
        c.hint(true);
        c.ops(&[0x04, VOID]);
        c.get(ST);
        c.op(I32_EQZ);
        c.hint(true);
        c.ops(&[0x04, VOID]);
        for way in 0..2 {
            if way == 1 {
                c.get(TI);
                c.i32(16);
                c.op(I32_XOR);
                c.set(TI);
            }
            let entry = |c: &mut Code, op: u8, off: u32| {
                c.get(TI);
                if table.is_none() {
                    c.get(TBL);
                    c.op(I32_ADD);
                }
                c.mem(op, table.unwrap_or(0) + off);
            };
            entry(c, 0x29, 0);
            c.get(NEXT);
            c.ops(&[I64_SUB, I64_EQZ]);
            c.hint(way == 0);
            c.ops(&[0x04, VOID]);
            entry(c, 0x28, 12);
            c.get(FUEL);
            c.op(I32_OR);
            push_args(c, cpu, valid);
            entry(c, 0x28, 8);
            c.ops(&[0x13, 0, 0, 0x0b]);
        }
        c.ops(&[0x0b, 0x0b]);
    }

    /// Run one instruction in the interpreter with architectural state in memory.
    fn fallback(&mut self, i: &Insn, leave: bool) {
        self.spill_state();
        let b = Box::new(*i);
        self.c.i32(&*b as *const Insn as usize as i32);
        self.keep.push(b);
        self.c.i64(self.at as i64);
        self.c.call(F_EXEC);
        if leave && i.op != 0xf4 {
            // Continue at the new RIP without a detour through the dispatcher, unless the
            // instruction faulted. The privilege level may have changed.
            self.unlikely(VOID);
            self.c.i32(ST_POLL);
            self.c.set(ST);
            self.end_if();
            let cpu = self.cpu;
            self.c.i32(0);
            self.c.mem(0x29, cpu + offset_of!(Cpu, rip) as u32);
            self.c.set(NEXT);
            self.c.i32(0);
            self.c.mem(0x33, cpu + (offset_of!(Cpu, sel) + CS * 2) as u32);
            self.c.i64(2);
            self.c.op(I64_AND);
            self.c.set(B);
            let table = cpu + offset_of!(Cpu, jc) as u32;
            self.c.i32((table + jc_offset(true)) as i32);
            self.c.i32((table + jc_offset(false)) as i32);
            self.c.get(B);
            self.c.op(I32_WRAP);
            self.c.select();
            self.c.set(TBL);
            self.hash_next(None);
            self.dispatch(None, 0);
        } else if leave {
            self.c.op(0x1a);
        } else {
            self.unlikely(VOID);
        }
        // The handler has already updated RIP and registers in memory.
        self.c.i32(0);
        self.c.get(FUEL);
        self.c.mem(0x36, self.cpu + offset_of!(Cpu, fuel) as u32);
        self.c.i32(ST_POLL);
        self.c.op(0x0f);
        if !leave {
            self.end_if();
            let live = self.live_state[self.current][self.pos + 1];
            self.load_state(live);
            if self.c.2.depth == self.c.2.base {
                self.reloaded(live);
            }
            self.forget_syms();
        }
    }

    fn set_kind(&mut self, k: Kind) {
        self.kind = k;
        self.touched = true;
    }

    fn use_r(&mut self, r: u8) -> u32 {
        R + PLACE[r as usize]
    }
    fn def_r(&mut self, r: u8) -> u32 {
        self.syms[r as usize] = self.fresh();
        R + PLACE[r as usize]
    }
    fn xget(&mut self, x: u8) {
        self.c.get(X + x as u32);
    }
    fn xset(&mut self, x: u8) {
        self.c.set(X + x as u32);
    }

    /// Zero-extend the i64 on the stack from `size` bytes.
    fn zext(&mut self, size: u32) {
        match size {
            8 => {}
            4 => self.c.ops(&[I32_WRAP, I64_EXT_U]),
            _ => {
                self.c.i64(mask(size) as i64);
                self.c.op(I64_AND);
            }
        }
    }
    fn sext(&mut self, size: u32) {
        match size {
            1 => self.c.op(I64_EXT8),
            2 => self.c.op(I64_EXT16),
            4 => self.c.op(I64_EXT32),
            _ => {}
        }
    }
    fn high8(i: &Insn, r: u8, size: u32) -> bool {
        size == 1 && !i.has_rex() && r & 0xc == 4
    }
    fn rget(&mut self, i: &Insn, r: u8, size: u32) {
        if Self::high8(i, r, size) {
            let l = self.use_r(r & 3);
            self.c.get(l);
            self.c.i64(8);
            self.c.op(I64_SHR_U);
        } else {
            let l = self.use_r(r);
            self.c.get(l);
        }
        self.zext(size);
    }
    /// Store the masked value on the stack into a register.
    fn rset(&mut self, i: &Insn, r: u8, size: u32) {
        if size >= 4 {
            let l = self.def_r(r);
            return self.c.set(l);
        }
        let high = Self::high8(i, r, size);
        let l = self.def_r(if high { r & 3 } else { r });
        if high {
            self.c.i64(8);
            self.c.op(I64_SHL);
        }
        self.c.get(l);
        self.c.i64(if high { !0xff00 } else { !mask(size) as i64 });
        self.c.ops(&[I64_AND, I64_OR]);
        self.c.set(l);
    }

    // ---- memory ------------------------------------------------------------------------

    fn lea(&mut self, i: &Insn) {
        let mut disp = i.disp;
        let mut any = false;
        if i.base == RIP {
            disp = disp.wrapping_add(self.next as i64);
        } else if i.base != NOREG {
            let l = self.use_r(i.base);
            self.c.get(l);
            any = true;
        }
        if i.index != NOREG {
            let l = self.use_r(i.index);
            self.c.get(l);
            if i.scale != 0 {
                self.c.i64(i.scale as i64);
                self.c.op(I64_SHL);
            }
            if any {
                self.c.op(I64_ADD);
            }
            any = true;
        }
        if !any || disp != 0 {
            self.c.i64(disp);
            if any {
                self.c.op(I64_ADD);
            }
        }
        if i.addr32 {
            self.zext(4);
        }
    }
    fn ea(&mut self, i: &Insn) {
        self.lea(i);
        self.va = if i.seg != SEG_NONE || i.addr32 {
            self.fresh()
        } else if i.base == RIP {
            Sym { id: self.abs, off: self.next.wrapping_add(i.disp as u64) as i64 }
        } else {
            let syms = self.syms;
            self.sum(i, &syms)
        };
        if i.seg != SEG_NONE {
            let s = if i.seg == SEG_FS { FS } else { GS };
            self.c.i32(0);
            self.c.mem(0x29, self.cpu + (offset_of!(Cpu, base) + s * 8) as u32);
            self.c.op(I64_ADD);
        }
        self.c.set(VA);
    }

    /// The value base + index * scale + displacement for these register values. The same sum
    /// of the same values gets the same number.
    fn sum(&mut self, i: &Insn, syms: &[Sym; 16]) -> Sym {
        let of = |r: u8| if r == NOREG { Sym { id: 0, off: 0 } } else { syms[r as usize] };
        let (b, x) = (of(i.base), of(i.index));
        let off = b.off.wrapping_add(x.off.wrapping_shl(i.scale as u32)).wrapping_add(i.disp);
        if i.index == NOREG && i.base != NOREG {
            return Sym { id: b.id, off };
        }
        let key = (b.id, x.id, i.scale);
        let next = &mut self.next_sym;
        let id = *self.sums.entry(key).or_insert_with(|| {
            *next += 1;
            *next
        });
        Sym { id, off }
    }

    fn fresh(&mut self) -> Sym {
        self.next_sym += 1;
        Sym { id: self.next_sym, off: 0 }
    }
    fn forget_syms(&mut self) {
        self.syms = std::array::from_fn(|_| self.fresh());
        self.abs = self.fresh().id;
        self.va = self.fresh();
        self.known_groups.clear();
    }
    /// Keep what is known on all ways into merge block `b`.
    fn meet(&mut self, b: usize) {
        let ways = std::mem::take(&mut self.arrivals[b]);
        self.forget_syms();
        let Some((first, rest)) = ways.split_first() else { return };
        for r in 0..16 {
            if rest.iter().all(|k| k.syms[r] == first.syms[r]) {
                self.syms[r] = first.syms[r];
            }
        }
        if rest.iter().all(|k| k.abs == first.abs) {
            self.abs = first.abs;
        }
        let known = |g: &&usize| rest.iter().all(|k| k.groups.contains(g));
        self.known_groups = first.groups.iter().filter(known).copied().collect();
    }
    /// Recognise results at a constant distance from a known value. `before` holds the
    /// values the instruction started with; `def_r` has already renewed what it wrote.
    fn track(&mut self, i: &Insn, before: &[Sym; 16]) {
        if i.osz != 8 {
            return;
        }
        let (dst, src, off) = match i.op {
            0x8d if i.base != RIP && i.index != NOREG && !i.addr32 => {
                if self.syms[i.reg as usize] != before[i.reg as usize] && self.one_renewed(before) {
                    self.syms[i.reg as usize] = self.sum(i, before);
                }
                return;
            }
            0x81 | 0x83 if i.rm_is_reg && i.reg & 7 == 0 => (i.rm, i.rm, i.imm),
            0x81 | 0x83 if i.rm_is_reg && i.reg & 7 == 5 => (i.rm, i.rm, i.imm.wrapping_neg()),
            0x89 if i.rm_is_reg => (i.rm, i.reg, 0),
            0x8b if i.rm_is_reg => (i.reg, i.rm, 0),
            0x8d if i.base < 16 && i.index == NOREG && !i.addr32 => (i.reg, i.base, i.disp),
            _ => return,
        };
        // Unchanged numbering means the instruction was handled some other way.
        if self.syms[dst as usize] != before[dst as usize] && self.one_renewed(before) {
            let b = before[src as usize];
            self.syms[dst as usize] = Sym { id: b.id, off: b.off.wrapping_add(off) };
        }
    }
    /// Whether only single registers were renewed since `before`, not everything at once.
    fn one_renewed(&self, before: &[Sym; 16]) -> bool {
        (0..16).filter(|&r| self.syms[r] != before[r]).count() == 1
    }

    /// Assign locals to groups with more than one member; groups live from first to last use.
    fn plan_groups(&mut self) {
        let mut free = [0usize; GROUP_LOCALS];
        for g in self.groups.iter_mut().filter(|g| g.last > g.first) {
            if let Some(k) = (0..GROUP_LOCALS).find(|&k| free[k] <= g.first) {
                g.local = Some(G + k as u32);
                free[k] = g.last + 1;
            }
        }
        self.planned = true;
        self.access_no = 0;
    }

    /// Classify the next memory access, to VA.
    fn access(&mut self, size: u32, write: bool) -> Access {
        let n = self.access_no;
        self.access_no += 1;
        if self.planned {
            return match self.accesses[n] {
                usize::MAX => Access::Single,
                g if self.groups[g].local.is_none() => Access::Single,
                g if self.groups[g].first == n => Access::Lead(g),
                g => Access::Reuse(g),
            };
        }
        let (id, lo) = (self.va.id, self.va.off);
        let area = self.area;
        let span = if area.is_some() { AREA_SPAN } else { GROUP_SPAN };
        let mut slot = usize::MAX;
        // Conditional accesses may not run, so nothing can rely on them, and they stay out.
        if let (Some(hi), true) = (lo.checked_add(size as i64), self.labels.len() == self.base_depth) {
            let fits = |g: &Group| {
                let (l, h) = (g.lo.min(lo), g.hi.max(hi));
                // A write that may not happen must not make an earlier read ask for writing.
                let may = !write || g.write || g.block == self.current;
                may && g.id == id && g.area == area && h.checked_sub(l).is_some_and(|d| d <= span)
            };
            if let Some(k) = self.known_groups.iter().rev().copied().find(|&k| fits(&self.groups[k])) {
                let g = &mut self.groups[k];
                g.lo = g.lo.min(lo);
                g.hi = g.hi.max(hi);
                g.write |= write;
                g.last = n;
                slot = k;
            } else {
                slot = self.groups.len();
                self.known_groups.push(slot);
                self.groups.push(Group { id, lo, hi, write, area, first: n, last: n, block: self.current, local: None });
            }
        }
        self.accesses.push(slot);
        Access::Single
    }

    /// Start the hit arm of an access to VA, an IF of type `ty`, with the host address on the
    /// stack. Returns the constant offset to use with it.
    fn hit(&mut self, size: u32, write: bool, ty: u8) -> u32 {
        let acc = if write { WR } else { RD };
        match self.access(size, write) {
            Access::Single => {
                let t = self.probe(VA, size, acc);
                self.likely(ty);
                self.host_addr(VA, t);
                0
            }
            Access::Lead(k) => {
                let g = &self.groups[k];
                let (local, span, write) = (g.local.unwrap(), (g.hi - g.lo) as u32, g.write);
                let d = self.va.off - g.lo;
                let c = &mut self.c;
                c.i32(0);
                c.set(local);
                c.get(VA);
                if d != 0 {
                    c.i64(-d);
                    c.op(I64_ADD);
                }
                c.set(GA);
                let t = self.probe(GA, span, if write { WR } else { RD });
                self.likely(ty);
                self.host_addr(GA, t);
                self.c.tee(local);
                d as u32
            }
            Access::Reuse(k) => {
                let g = &self.groups[k];
                let (local, d) = (g.local.unwrap(), self.va.off - g.lo);
                self.c.get(local);
                self.likely(ty);
                self.c.get(local);
                d as u32
            }
        }
    }

    /// Probe the TLB for the address in local `va`; leaves "hit" on the stack and the slot
    /// in TI.
    fn probe(&mut self, va: u32, size: u32, acc: usize) -> u32 {
        let table = self.cpu
            + (offset_of!(Cpu, tlb) + offset_of!(Tlb, data)) as u32
            + ((self.user as usize * 2 + acc) * size_of::<[TlbEnt; 1 << TLB_BITS]>()) as u32;
        let c = &mut self.c;
        c.get(va);
        c.op(I32_WRAP);
        c.i32(8);
        c.op(I32_SHR_U);
        c.i32(((1 << TLB_BITS) - 1) << 4);
        c.op(I32_AND);
        c.tee(TI);
        // Within the entry's page: at most a page less `size` above its tag. The tag comes
        // first because V8 reads a right operand in memory twice.
        c.mem(0x29, table);
        c.get(va);
        c.op(I64_SUB);
        c.i64(size as i64 - 4096);
        c.op(I64_GE_U);
        table + 8
    }
    fn host_addr(&mut self, va: u32, addend: u32) {
        self.c.get(va);
        self.c.op(I32_WRAP);
        self.c.get(TI);
        self.c.mem(0x28, addend);
        self.c.op(I32_ADD);
    }
    /// Leave through the exit path to raise the recorded fault at the current instruction.
    fn fault(&mut self) {
        self.c.i64(self.at as i64);
        self.c.set(NEXT);
        self.c.i32(ST_FAULT);
        self.c.set(ST);
        self.leave_cold();
    }

    fn load_op(&mut self, size: u32, off: u32) {
        self.c.mem(match size { 1 => 0x31, 2 => 0x33, 4 => 0x35, _ => 0x29 }, off);
    }
    fn store_op(&mut self, size: u32, off: u32) {
        self.c.mem(match size { 1 => 0x3c, 2 => 0x3d, 4 => 0x3e, _ => 0x37 }, off);
    }
    /// Host address of the variable VA stands for, if it is a kernel variable.
    fn variable(&mut self, size: u32) -> Option<(u32, u32)> {
        if self.user || self.va.id != self.abs {
            return None;
        }
        // SAFETY: the caller of `compile` passes the live CPU.
        let c = unsafe { &mut *self.live_cpu };
        let pa = c.image_pa(self.va.off as u64, size)?;
        let open = c.mem.open.as_ptr() as usize as u32 + (pa / 4096) as u32;
        Some((c.mem.ram as usize as u32 + pa as u32, open))
    }
    fn ram_area(&self) -> Option<Area> {
        // SAFETY: as above.
        Some(unsafe { (*self.live_cpu).areas[0] }).filter(|a| !self.user && a.bytes != 0)
    }
    fn phys(&self, at: u64) -> Option<u64> {
        self.r.pages.iter().find(|p| p.0 == at & !4095).map(|p| p.1 | at & 4095)
    }
    fn area_at(&self, at: u64) -> Option<Area> {
        if self.user {
            return None;
        }
        let k = *self.history.areas.get(&self.phys(at)?)?;
        // While the kernel starts, its first task and stack are in the image; those of all
        // later tasks are not. The TLB copes with both.
        if k as usize == IMAGE {
            return None;
        }
        // SAFETY: as above.
        unsafe { (*self.live_cpu).areas }.get(k as usize).copied().filter(|a| a.bytes != 0)
    }
    /// Host address of an area, and of the `open` flag of its first page.
    fn area_host(&self, a: Area) -> (u32, u32) {
        // SAFETY: as above.
        let m = unsafe { &(*self.live_cpu).mem };
        (m.ram as usize as u32 + a.pa as u32, m.open.as_ptr() as usize as u32 + (a.pa / 4096) as u32)
    }
    /// Make VA accessible if it is expected in a kernel area. Returns a local and an offset
    /// that add up to its host address. Accesses in a group share one check.
    fn reach(&mut self, size: u32, write: bool) -> Option<(u32, u32)> {
        let a = self.area?;
        let (ram, open) = self.area_host(a);
        let (local, span, write, d) = match self.access(size, write) {
            Access::Single => (None, size, write, 0),
            Access::Lead(k) => {
                let g = &self.groups[k];
                (g.local, (g.hi - g.lo) as u32, g.write, self.va.off - g.lo)
            }
            Access::Reuse(k) => {
                let g = &self.groups[k];
                return Some((g.local.unwrap(), ram.wrapping_add((self.va.off - g.lo) as u32)));
            }
        };
        let local = local.unwrap_or(TI);
        let c = &mut self.c;
        c.ops(&[0x02, VOID, 0x02, VOID]);
        c.get(VA);
        c.i64((a.va as i64).wrapping_add(d).wrapping_neg());
        c.op(I64_ADD);
        c.tee(GA);
        c.i64((a.bytes - span as u64) as i64);
        c.op(I64_GT_U);
        c.hint(false);
        c.br_if(0);
        c.get(GA);
        c.op(I32_WRAP);
        c.set(local);
        if write {
            let flag = |c: &mut Code, off: u32| {
                c.get(local);
                if off != 0 {
                    c.i32(off as i32);
                    c.op(I32_ADD);
                }
                c.i32(12);
                c.op(I32_SHR_U);
                c.mem(0x2d, open);
            };
            if span > 1 {
                // This page and the next.
                flag(c, 0);
                c.i32(3);
                c.op(I32_EQ);
                c.hint(true);
                c.br_if(1);
            }
            flag(c, 0);
            if span > 1 {
                flag(c, span - 1);
                c.op(I32_AND);
            }
            c.i32(1);
            c.op(I32_AND);
            c.op(I32_EQZ);
            c.hint(span > 1);
            c.br_if(0);
        }
        c.br(1);
        c.op(0x0b);
        // Somewhere else, or not written to before.
        c.get(VA);
        if d != 0 {
            c.i64(-d);
            c.op(I64_ADD);
        }
        c.i32((span | (write as u32) << 16) as i32);
        c.call(F_REACH);
        c.tee(GA);
        c.op(I32_WRAP);
        c.i32(ram as i32);
        c.op(I32_SUB);
        c.set(local);
        c.get(GA);
        c.op(I64_EQZ);
        self.labels.push(Label::Plain);
        self.unlikely(VOID);
        self.c.i64(self.at as i64);
        self.c.set(NEXT);
        self.c.i32(ST_MISS);
        self.c.set(ST);
        self.leave_cold();
        self.end_if();
        self.end_if();
        Some((local, ram.wrapping_add(d as u32)))
    }
    /// Start a store to a kernel variable with local `v`; what follows, up to the end of the
    /// block it opens, is for pages that have not been written to before.
    fn write_variable(&mut self, size: u32, v: u32, (at, open): (u32, u32)) {
        self.c.ops(&[0x02, VOID, 0x02, VOID]);
        self.labels.push(Label::Plain);
        let c = &mut self.c;
        c.i32(0);
        c.mem(0x2d, open);
        c.i32(1);
        c.op(I32_AND);
        c.op(I32_EQZ);
        c.hint(false);
        c.br_if(0);
        c.i32(0);
        c.get(v);
        match size {
            16 => c.simd_mem(11, at),
            _ => c.mem(match size { 1 => 0x3c, 2 => 0x3d, 4 => 0x3e, _ => 0x37 }, at),
        }
        c.br(1);
        c.op(0x0b);
    }

    /// Load from VA, leaving a zero-extended i64.
    fn load(&mut self, size: u32) {
        if let Some((at, _)) = self.variable(size) {
            self.c.i32(0);
            return self.load_op(size, at);
        }
        if let Some((local, off)) = self.reach(size, false) {
            self.c.get(local);
            return self.load_op(size, off);
        }
        let off = self.hit(size, false, I64);
        self.load_op(size, off);
        self.begin_else();
        self.c.get(VA);
        self.c.i32(size as i32);
        self.c.call(F_LD);
        self.c.i32(0);
        self.c.mem(0x28, self.cpu + offset_of!(Cpu, jit_fault) as u32);
        self.unlikely(VOID);
        self.fault();
        self.end_if();
        self.end_if();
    }
    /// Store local `v` to VA.
    fn store(&mut self, size: u32, v: u32) {
        if let Some(at) = self.variable(size) {
            self.write_variable(size, v, at);
        } else if let Some((local, off)) = self.reach(size, true) {
            self.c.get(local);
            self.c.get(v);
            return self.store_op(size, off);
        } else {
            let off = self.hit(size, true, VOID);
            self.c.get(v);
            self.store_op(size, off);
            self.begin_else();
        }
        self.c.get(VA);
        self.c.i32(size as i32);
        self.c.get(v);
        self.c.call(F_ST);
        self.unlikely(VOID);
        self.fault();
        self.end_if();
        self.end_if();
    }
    fn load128(&mut self) {
        if let Some((local, off)) = self.reach(16, false) {
            self.c.get(local);
            return self.c.simd_mem(0, off);
        }
        let off = self.hit(16, false, V128);
        self.c.simd_mem(0, off);
        self.begin_else();
        self.c.get(VA);
        self.c.call(F_LD128);
        self.unlikely(VOID);
        self.fault();
        self.end_if();
        self.c.i32(0);
        self.c.simd_mem(0, self.cpu + offset_of!(Cpu, jit_tmp) as u32);
        self.end_if();
    }
    /// Store the v128 local `v` to VA.
    fn store128(&mut self, v: u32) {
        if let Some(at) = self.variable(16) {
            self.write_variable(16, v, at);
        } else if let Some((local, off)) = self.reach(16, true) {
            self.c.get(local);
            self.c.get(v);
            return self.c.simd_mem(11, off);
        } else {
            let off = self.hit(16, true, VOID);
            self.c.get(v);
            self.c.simd_mem(11, off);
            self.begin_else();
        }
        self.c.i32(0);
        self.c.get(v);
        self.c.simd_mem(11, self.cpu + offset_of!(Cpu, jit_tmp) as u32);
        self.c.get(VA);
        self.c.call(F_ST128);
        self.unlikely(VOID);
        self.fault();
        self.end_if();
        self.end_if();
    }

    /// Push the rm operand, zero-extended.
    fn rm(&mut self, i: &Insn, size: u32) {
        if i.rm_is_reg {
            self.rget(i, i.rm, size);
        } else {
            self.ea(i);
            self.load(size);
        }
    }
    /// Write local `v` back to an rm operand whose address is still in VA.
    fn rm_set(&mut self, i: &Insn, size: u32, v: u32) {
        if i.rm_is_reg {
            self.c.get(v);
            self.rset(i, i.rm, size);
        } else {
            self.store(size, v);
        }
    }

    fn push(&mut self, v: u32) {
        let sp = self.use_r(4);
        self.c.get(sp);
        self.c.i64(-8);
        self.c.op(I64_ADD);
        self.c.set(VA);
        let s = self.syms[4];
        self.va = Sym { id: s.id, off: s.off.wrapping_sub(8) };
        let area = std::mem::replace(&mut self.area, self.stack_area);
        self.store(8, v);
        self.area = area;
        self.c.get(VA);
        let sp = self.def_r(4);
        self.c.set(sp);
        self.syms[4] = self.va;
    }
    /// Pop into local `v`, then release the stack slot plus `extra` bytes.
    fn pop(&mut self, v: u32, extra: i64) {
        let sp = self.use_r(4);
        self.c.get(sp);
        self.c.set(VA);
        let s = self.syms[4];
        self.va = s;
        let area = std::mem::replace(&mut self.area, self.stack_area);
        self.load(8);
        self.area = area;
        self.c.set(v);
        self.c.get(sp);
        self.c.i64(8 + extra);
        self.c.op(I64_ADD);
        let sp = self.def_r(4);
        self.c.set(sp);
        self.syms[4] = Sym { id: s.id, off: s.off.wrapping_add(8 + extra) };
    }

    // ---- flags -------------------------------------------------------------------------

    /// Record flags for an operation: result in local `d`, second operand in local `s`.
    fn set_cc(&mut self, kind: u32, size: u32, d: u32, s: Option<u32>) {
        if self.live == 0 {
            return;
        }
        self.c.get(d);
        self.c.set(CCD);
        if let Some(s) = s {
            self.c.get(s);
            self.c.set(CCS);
        }
        self.c.i32(cc(kind, size) as i32);
        self.c.set(OP);
        self.set_kind(Kind::Op(kind, size));
    }

    /// `rflags = rflags & and | or`, for the bits kept in memory.
    fn rflags(&mut self, and: u64, or: u64) {
        let at = self.cpu + offset_of!(Cpu, rflags) as u32;
        self.c.i32(0);
        self.c.i32(0);
        self.c.mem(0x29, at);
        self.c.i64(and as i64);
        self.c.op(I64_AND);
        self.c.i64(or as i64);
        self.c.op(I64_OR);
        self.c.mem(0x37, at);
    }

    /// Push all arithmetic flags as an i64.
    fn flags(&mut self) {
        self.c.get(OP);
        self.c.get(CCD);
        self.c.get(CCS);
        self.c.call(F_FLAGS);
    }

    /// Push CF as an i64 of 0 or 1.
    fn carry(&mut self) {
        match self.kind {
            Kind::Op(K_INC | K_DEC, _) => self.c.get(CCS),
            Kind::Op(K_ADC | K_SBB, _) | Kind::Carry => self.c.get(CCA),
            _ => {
                self.cond(2);
                self.c.op(I64_EXT_U);
            }
        }
    }

    fn cond(&mut self, code: u8) {
        let base = code & !1;
        if self.cond_direct(base) {
            if code & 1 != 0 {
                self.c.op(I32_EQZ);
            }
            return;
        }
        self.flags();
        self.c.set(U);
        let bit = |c: &mut Code, m: u64| {
            c.get(U);
            c.i64(m as i64);
            c.ops(&[I64_AND, I64_EQZ, I32_EQZ]);
        };
        match base >> 1 {
            0 => bit(&mut self.c, OF),
            1 => bit(&mut self.c, CF),
            2 => bit(&mut self.c, ZF),
            3 => bit(&mut self.c, CF | ZF),
            4 => bit(&mut self.c, SF),
            5 => bit(&mut self.c, PF),
            k => {
                bit(&mut self.c, SF);
                bit(&mut self.c, OF);
                self.c.op(I32_NE);
                if k == 7 {
                    bit(&mut self.c, ZF);
                    self.c.op(I32_OR);
                }
            }
        }
        if code & 1 != 0 {
            self.c.op(I32_EQZ);
        }
    }

    /// Emit an even condition code from the statically known flag producer.
    fn cond_direct(&mut self, code: u8) -> bool {
        let (k, size) = match self.kind {
            Kind::Carry if code == 2 => {
                self.c.get(CCA);
                self.c.op(I32_WRAP);
                return true;
            }
            Kind::Unknown | Kind::Carry => return false,
            Kind::Fcmp => {
                let cmp = |c: &mut Code, op: u8| {
                    c.get(FA);
                    c.get(FB);
                    c.op(op);
                };
                match code {
                    0 | 8 => self.c.i32(0),
                    2 => { cmp(&mut self.c, F64_GE); self.c.op(I32_EQZ) }
                    4 => {
                        cmp(&mut self.c, F64_LT);
                        cmp(&mut self.c, 0x64);
                        self.c.ops(&[I32_OR, I32_EQZ]);
                    }
                    6 => { cmp(&mut self.c, 0x64); self.c.op(I32_EQZ) }
                    10 => {
                        self.c.get(FA);
                        self.c.get(FA);
                        self.c.op(F64_NE);
                        self.c.get(FB);
                        self.c.get(FB);
                        self.c.ops(&[F64_NE, I32_OR]);
                    }
                    12 => self.c.i32(0), // SF and OF are both clear
                    _ => {
                        cmp(&mut self.c, F64_LT);
                        cmp(&mut self.c, 0x64);
                        self.c.ops(&[I32_OR, I32_EQZ]);
                    }
                }
                return true;
            }
            Kind::Op(k, s) => (k, s),
        };
        let signed = |e: &mut Self, l: u32| {
            e.c.get(l);
            e.sext(size);
        };
        match (code, k) {
            (4, _) => {
                self.c.get(CCD);
                self.c.op(I64_EQZ);
            }
            (8, _) => {
                signed(self, CCD);
                self.c.i64(0);
                self.c.op(I64_LT_S);
            }
            (10, _) => {
                self.c.get(CCD);
                self.c.op(I32_WRAP);
                self.c.i32(255);
                self.c.ops(&[I32_AND, I32_POPCNT]);
                self.c.i32(1);
                self.c.ops(&[I32_AND, I32_EQZ]);
            }
            (2, K_SUB) => { self.c.get(CCA); self.c.get(CCS); self.c.op(I64_LT_U) }
            (6, K_SUB) => { self.c.get(CCA); self.c.get(CCS); self.c.op(I64_LE_U) }
            (12, K_SUB) => { signed(self, CCA); signed(self, CCS); self.c.op(I64_LT_S) }
            (14, K_SUB) => { signed(self, CCA); signed(self, CCS); self.c.op(I64_LE_S) }
            (0 | 2, K_LOGIC) => self.c.i32(0),
            (6, K_LOGIC) => { self.c.get(CCD); self.c.op(I64_EQZ) }
            (12, K_LOGIC) => { signed(self, CCD); self.c.i64(0); self.c.op(I64_LT_S) }
            (14, K_LOGIC) => { signed(self, CCD); self.c.i64(0); self.c.op(I64_LE_S) }
            (2, K_ADD) => { self.c.get(CCD); self.c.get(CCS); self.c.op(I64_LT_U) }
            (2, K_ADC | K_SBB) => { self.c.get(CCA); self.c.op(I32_WRAP) }
            (2, K_INC | K_DEC | K_MUL) => { self.c.get(CCS); self.c.i64(0); self.c.op(I64_NE) }
            (2, K_SHR) => { self.c.get(CCS); self.c.op(I32_WRAP); self.c.i32(1); self.c.op(I32_AND) }
            (2, K_SHL) => { signed(self, CCS); self.c.i64(0); self.c.op(I64_LT_S) }
            _ => return false,
        }
        true
    }

    // ---- instructions ------------------------------------------------------------------

    /// ALU operation on locals A and B, result in T, flags recorded once `commit` is called.
    fn alu(&mut self, op: u8, size: u32) {
        let c = &mut self.c;
        match op {
            2 | 3 => {
                self.carry();
                self.c.set(U);
                let c = &mut self.c;
                c.get(A);
                c.get(B);
                c.op(if op == 2 { I64_ADD } else { I64_SUB });
                c.get(U);
                c.op(if op == 2 { I64_ADD } else { I64_SUB });
            }
            _ => {
                c.get(A);
                c.get(B);
                c.op(match op { 0 => I64_ADD, 1 => I64_OR, 4 => I64_AND, 6 => I64_XOR, _ => I64_SUB });
            }
        }
        if matches!(op, 0 | 2 | 3 | 5 | 7) {
            self.zext(size);
        }
        self.c.set(T);
    }
    fn alu_cc(&mut self, op: u8, size: u32) {
        if self.live == 0 {
            return;
        }
        match op {
            0 => self.set_cc(K_ADD, size, T, Some(B)),
            5 | 7 => {
                self.set_cc(K_SUB, size, T, Some(B));
                self.c.get(A);
                self.c.set(CCA);
            }
            2 | 3 => {
                // The recorded kind depends on the carry-in; carry-out goes to CCA.
                let (with, without) = if op == 2 { (K_ADC, K_ADD) } else { (K_SBB, K_SUB) };
                self.set_cc(with, size, T, Some(B));
                let c = &mut self.c;
                c.i32(cc(with, size) as i32);
                c.i32(cc(without, size) as i32);
                c.get(U);
                c.op(I32_WRAP);
                c.select();
                c.set(OP);
                // carry = r < a || (cin && r == a); borrow = a < b || (cin && a == b)
                let (x, y) = if op == 2 { (T, A) } else { (A, B) };
                c.get(x);
                c.get(y);
                c.op(I64_LT_U);
                c.get(x);
                c.get(y);
                c.op(I64_EQ);
                c.get(U);
                c.ops(&[I32_WRAP, I32_AND, I32_OR, I64_EXT_U]);
                c.set(CCA);
            }
            _ => self.set_cc(K_LOGIC, size, T, None),
        }
    }

    fn insn(&mut self, i: &Insn) {
        let done = match i.op >> 8 {
            0 => self.one_byte(i),
            1 => self.two_byte(i) || self.sse(i),
            _ => self.sse3x(i),
        };
        if !done {
            self.fallback(i, self.leaving);
            // The interpreter may have changed the flags in any way.
            if !(i.op >> 8 == 1 && (0x10..0x80).contains(&(i.op as u8))) {
                self.set_kind(Kind::Unknown);
            }
        }
    }

    fn one_byte(&mut self, i: &Insn) -> bool {
        let op = i.op as u8;
        let size = if op & 1 == 0 { 1 } else { i.osz as u32 };
        let osz = i.osz as u32;
        match op {
            0x00..=0x3f => {
                let k = op >> 3;
                let form = op & 7;
                // XOR/SUB of a register with itself is the idiomatic zero.
                if matches!(k, 5 | 6) && form < 4 && i.rm_is_reg && i.rm == i.reg && size >= 4 {
                    self.c.i64(0);
                    self.c.tee(T);
                    self.rset(i, i.reg, size);
                    self.set_cc(K_LOGIC, size, T, None);
                    return true;
                }
                match form {
                    0 | 1 => {
                        self.rm(i, size);
                        self.c.set(A);
                        self.rget(i, i.reg, size);
                        self.c.set(B);
                    }
                    2 | 3 => {
                        self.rm(i, size);
                        self.c.set(B);
                        self.rget(i, i.reg, size);
                        self.c.set(A);
                    }
                    _ => {
                        let l = self.use_r(0);
                        self.c.get(l);
                        self.zext(size);
                        self.c.set(A);
                        self.c.i64((i.imm as u64 & mask(size)) as i64);
                        self.c.set(B);
                    }
                }
                self.alu(k, size);
                if k != 7 {
                    if form < 2 {
                        self.rm_set(i, size, T);
                    } else {
                        self.c.get(T);
                        if form >= 4 {
                            let plain = Insn { rex: 0x40, ..*i };
                            self.rset(&plain, 0, size);
                        } else {
                            self.rset(i, i.reg, size);
                        }
                    }
                }
                self.alu_cc(k, size);
            }
            0x80 | 0x81 | 0x83 => {
                let k = i.reg & 7;
                self.rm(i, size);
                self.c.set(A);
                self.c.i64((i.imm as u64 & mask(size)) as i64);
                self.c.set(B);
                self.alu(k, size);
                if k != 7 {
                    self.rm_set(i, size, T);
                }
                self.alu_cc(k, size);
            }
            0x50..=0x57 if !i.p66 => {
                self.rget(i, i.rm, 8);
                self.c.set(A);
                self.push(A);
            }
            0x58..=0x5f if !i.p66 => {
                self.pop(A, 0);
                self.c.get(A);
                self.rset(i, i.rm, 8);
            }
            0x63 => {
                self.rm(i, osz.min(4));
                self.sext(osz.min(4));
                self.zext(osz);
                self.rset(i, i.reg, osz);
            }
            0x68 | 0x6a if !i.p66 => {
                self.c.i64(i.imm);
                self.c.set(A);
                self.push(A);
            }
            0x69 | 0x6b => {
                self.rm(i, osz);
                self.c.set(A);
                self.c.i64((i.imm as u64 & mask(osz)) as i64);
                self.c.set(B);
                self.imul(i, osz);
            }
            0x84 | 0x85 => {
                self.rm(i, size);
                self.rget(i, i.reg, size);
                self.c.op(I64_AND);
                self.c.set(T);
                self.set_cc(K_LOGIC, size, T, None);
            }
            0xa8 | 0xa9 => {
                let l = self.use_r(0);
                self.c.get(l);
                self.c.i64((i.imm as u64 & mask(size)) as i64);
                self.c.op(I64_AND);
                self.c.set(T);
                self.set_cc(K_LOGIC, size, T, None);
            }
            0x86 | 0x87 => {
                self.rm(i, size);
                self.c.set(A);
                self.rget(i, i.reg, size);
                self.c.set(B);
                self.rm_set(i, size, B);
                self.c.get(A);
                self.rset(i, i.reg, size);
            }
            0x88 | 0x89 => {
                self.rget(i, i.reg, size);
                self.c.set(A);
                if !i.rm_is_reg {
                    self.ea(i);
                }
                self.rm_set(i, size, A);
            }
            0x8a | 0x8b => {
                self.rm(i, size);
                self.rset(i, i.reg, size);
            }
            0x8c if i.reg & 7 < 6 => {
                self.c.i32(0);
                self.c.mem(0x33, self.cpu + offset_of!(Cpu, sel) as u32 + (i.reg as u32 & 7) * 2);
                self.c.set(A);
                if !i.rm_is_reg {
                    self.ea(i);
                }
                self.rm_set(i, if i.rm_is_reg { osz } else { 2 }, A);
            }
            0x8d if !i.rm_is_reg => {
                self.lea(i);
                self.zext(osz);
                self.rset(i, i.reg, osz);
            }
            0x90 if i.rex & 1 == 0 => {}
            0x90..=0x97 => {
                self.rget(i, 0, osz);
                self.c.set(A);
                self.rget(i, i.rm, osz);
                self.rset(i, 0, osz);
                self.c.get(A);
                self.rset(i, i.rm, osz);
            }
            0x98 => {
                let l = self.use_r(0);
                self.c.get(l);
                self.sext(osz / 2);
                self.zext(osz);
                self.rset(i, 0, osz);
            }
            0x99 => {
                let l = self.use_r(0);
                self.c.get(l);
                self.sext(osz);
                self.c.i64(63);
                self.c.op(I64_SHR_S);
                self.zext(osz);
                self.rset(i, 2, osz);
            }
            0xb0..=0xb7 => {
                self.c.i64(i.imm & 0xff);
                self.rset(i, i.rm, 1);
            }
            0xb8..=0xbf => {
                self.c.i64((i.imm as u64 & mask(osz)) as i64);
                self.rset(i, i.rm, osz);
            }
            0xc6 | 0xc7 => {
                self.c.i64((i.imm as u64 & mask(size)) as i64);
                self.c.set(A);
                if !i.rm_is_reg {
                    self.ea(i);
                }
                self.rm_set(i, size, A);
            }
            0xc0 | 0xc1 | 0xd0..=0xd3 => return self.shift(i, size),
            0xc2 | 0xc3 => {
                self.pop(NEXT, i.imm);
                if self.leaving {
                    // Subtracting, since V8 would read memory twice for a comparison.
                    self.field(0x29, offset_of!(Cpu, expect));
                    self.c.get(NEXT);
                    self.c.ops(&[I64_SUB, I64_EQZ]);
                    self.likely(VOID);
                    self.spill_state();
                    // All bits of the fuel inverted: negative, unlike any status.
                    self.c.get(FUEL);
                    self.c.i32(-1);
                    self.c.op(I32_XOR);
                    self.c.op(0x0f);
                    self.begin_else();
                    self.hash_next(Some(self.user));
                    self.end_if();
                    self.leave();
                }
            }
            0xfa | 0xfb if !self.user => {
                // A pending interrupt is noticed at the next dispatcher visit.
                self.rflags(if op == 0xfa { !IF } else { !0 }, if op == 0xfb { IF } else { 0 });
            }
            0xfc => self.rflags(!DF, 0),
            0x9c if !i.p66 => {
                self.flags();
                self.c.i32(0);
                self.c.mem(0x29, self.cpu + offset_of!(Cpu, rflags) as u32);
                self.c.i64((!(ARITH | RF)) as i64);
                self.c.ops(&[I64_AND, I64_OR]);
                self.c.i64(2);
                self.c.op(I64_OR);
                self.c.set(A);
                self.push(A);
            }
            0x9d if !i.p66 && !self.user => {
                self.pop(A, 0);
                self.c.i32(0);
                self.c.get(A);
                self.c.i64((TF | IF | DF | IOPL | NT | AC | ID) as i64);
                self.c.op(I64_AND);
                self.c.i64(2);
                self.c.op(I64_OR);
                self.c.mem(0x37, self.cpu + offset_of!(Cpu, rflags) as u32);
                self.c.get(A);
                self.c.i64(ARITH as i64);
                self.c.op(I64_AND);
                self.c.set(CCD);
                self.c.i32((K_FLAGS << 2) as i32);
                self.c.set(OP);
                self.set_kind(Kind::Unknown);
                self.exit_to(self.next);
            }
            0xc9 => {
                let bp = self.use_r(5);
                self.c.get(bp);
                self.c.set(VA);
                self.va = self.syms[5];
                self.load(8);
                self.rset(i, 5, 8);
                self.c.get(VA);
                self.c.i64(8);
                self.c.op(I64_ADD);
                self.rset(i, 4, 8);
            }
            0xe8 => {
                self.c.i64(self.next as i64);
                self.c.set(A);
                self.push(A);
                if self.leaving {
                    self.exit_to(self.next.wrapping_add(i.imm as u64));
                }
            }
            0xf6 | 0xf7 => return self.group3(i, size),
            0xfe | 0xff if i.reg & 7 < 2 => {
                let inc = i.reg & 7 == 0;
                self.rm(i, size);
                self.c.i64(if inc { 1 } else { -1 });
                self.c.op(I64_ADD);
                self.zext(size);
                self.c.set(T);
                if self.live & L_CF != 0 {
                    self.carry();
                    self.c.set(B);
                } else {
                    self.c.i64(0);
                    self.c.set(B);
                }
                self.rm_set(i, size, T);
                self.set_cc(if inc { K_INC } else { K_DEC }, size, T, Some(B));
            }
            0xff if i.reg & 7 == 2 => {
                self.rm(i, 8);
                self.c.set(B);
                self.c.i64(self.next as i64);
                self.c.set(A);
                self.push(A);
                self.c.get(B);
                self.c.set(NEXT);
                if self.leaving {
                    self.exit();
                }
            }
            0xff if i.reg & 7 == 4 => {
                self.rm(i, 8);
                self.c.set(NEXT);
                if self.leaving {
                    self.exit();
                }
            }
            0xff if i.reg & 7 == 6 && !i.p66 => {
                self.rm(i, 8);
                self.c.set(A);
                self.push(A);
            }
            _ => return false,
        }
        true
    }

    /// Two-operand signed multiply of A and B into the reg operand.
    fn imul(&mut self, i: &Insn, size: u32) {
        let c = &mut self.c;
        if size == 8 {
            c.get(A);
            c.get(B);
            c.op(I64_MUL);
            c.set(T);
            if self.live != 0 {
                self.mul_high(true);
                let c = &mut self.c;
                c.get(T);
                c.i64(63);
                c.ops(&[I64_SHR_S, I64_NE, I64_EXT_U]);
                c.set(B);
            }
        } else {
            c.get(A);
            self.sext(size);
            self.c.get(B);
            self.sext(size);
            self.c.op(I64_MUL);
            self.c.tee(U);
            self.zext(size);
            self.c.set(T);
            if self.live != 0 {
                self.c.get(U);
                self.c.get(T);
                self.sext(size);
                self.c.ops(&[I64_NE, I64_EXT_U]);
                self.c.set(B);
            }
        }
        self.c.get(T);
        self.rset(i, i.reg, size);
        self.set_cc(K_MUL, size, T, Some(B));
    }

    /// Push the high 64 bits of A * B, by 32-bit limbs.
    fn mul_high(&mut self, signed: bool) {
        let c = &mut self.c;
        let lo = |c: &mut Code, l| { c.get(l); c.i64(0xffff_ffff); c.op(I64_AND) };
        let hi = |c: &mut Code, l| { c.get(l); c.i64(32); c.op(I64_SHR_U) };
        // t = ahi * blo + (alo * blo >> 32)
        hi(c, A);
        lo(c, B);
        c.op(I64_MUL);
        lo(c, A);
        lo(c, B);
        c.op(I64_MUL);
        c.i64(32);
        c.ops(&[I64_SHR_U, I64_ADD]);
        c.set(U);
        // high = ahi * bhi + (t >> 32) + ((alo * bhi + (t & mask)) >> 32)
        hi(c, A);
        hi(c, B);
        c.op(I64_MUL);
        hi(c, U);
        c.op(I64_ADD);
        lo(c, A);
        hi(c, B);
        c.op(I64_MUL);
        lo(c, U);
        c.op(I64_ADD);
        c.i64(32);
        c.ops(&[I64_SHR_U, I64_ADD]);
        if signed {
            for (x, y) in [(A, B), (B, A)] {
                c.get(x);
                c.i64(63);
                c.op(I64_SHR_S);
                c.get(y);
                c.ops(&[I64_AND, I64_SUB]);
            }
        }
    }

    fn group3(&mut self, i: &Insn, size: u32) -> bool {
        let k = i.reg & 7;
        match k {
            0 | 1 => {
                self.rm(i, size);
                self.c.i64((i.imm as u64 & mask(size)) as i64);
                self.c.op(I64_AND);
                self.c.set(T);
                self.set_cc(K_LOGIC, size, T, None);
            }
            2 => {
                self.rm(i, size);
                self.c.i64(mask(size) as i64);
                self.c.op(I64_XOR);
                self.c.set(T);
                self.rm_set(i, size, T);
            }
            3 => {
                self.rm(i, size);
                self.c.set(B);
                self.c.i64(0);
                self.c.tee(A);
                self.c.get(B);
                self.c.op(I64_SUB);
                self.zext(size);
                self.c.set(T);
                self.rm_set(i, size, T);
                self.alu_cc(5, size);
            }
            4 | 5 if size >= 4 => {
                let signed = k == 5;
                self.rm(i, size);
                self.c.set(B);
                self.rget(i, 0, size);
                self.c.set(A);
                if size == 8 {
                    self.mul_high(signed);
                    self.c.set(VA);
                    self.c.get(A);
                    self.c.get(B);
                    self.c.op(I64_MUL);
                    self.c.set(T);
                } else {
                    for l in [A, B] {
                        self.c.get(l);
                        if signed {
                            self.sext(4);
                        }
                    }
                    self.c.op(I64_MUL);
                    self.c.tee(U);
                    self.c.i64(32);
                    self.c.op(I64_SHR_U);
                    self.c.set(VA);
                    self.c.get(U);
                    self.zext(4);
                    self.c.set(T);
                }
                self.c.get(T);
                self.rset(i, 0, size);
                self.c.get(VA);
                self.rset(i, 2, size);
                if self.live != 0 {
                    // Overflow when the high half is not the extension of the low half.
                    self.c.get(VA);
                    if signed {
                        self.c.get(T);
                        self.sext(size);
                        self.c.i64(63);
                        self.c.op(I64_SHR_S);
                        self.zext(size);
                    } else {
                        self.c.i64(0);
                    }
                    self.c.ops(&[I64_NE, I64_EXT_U]);
                    self.c.set(B);
                    self.set_cc(K_MUL, size, T, Some(B));
                }
            }
            6 | 7 if size >= 4 => {
                let kind = self.kind;
                self.rm(i, size);
                self.c.set(B);
                self.rget(i, 0, size);
                self.c.set(A);
                self.rget(i, 2, size);
                self.c.set(U);
                // Common case: the dividend's high half is just the extension of the low half.
                self.c.get(U);
                if k == 7 {
                    self.c.get(A);
                    self.sext(size);
                    self.c.i64(63);
                    self.c.op(I64_SHR_S);
                    self.zext(size);
                    self.c.op(I64_EQ);
                    // Excludes divisors 0 and -1.
                    self.c.get(B);
                    self.c.i64(1);
                    self.c.op(I64_ADD);
                    self.zext(size);
                    self.c.i64(1);
                    self.c.op(I64_GT_U);
                } else {
                    self.c.op(I64_EQZ);
                    self.c.get(B);
                    self.c.i64(0);
                    self.c.op(I64_NE);
                }
                self.c.op(I32_AND);
                self.begin_if(VOID);
                if k == 7 {
                    for l in [A, B] {
                        self.c.get(l);
                        self.sext(size);
                        self.c.set(l);
                    }
                }
                self.c.get(A);
                self.c.get(B);
                self.c.op(if k == 7 { I64_DIV_S } else { I64_DIV_U });
                self.c.tee(T);
                self.zext(size);
                self.rset(i, 0, size);
                self.c.get(A);
                self.c.get(T);
                self.c.get(B);
                self.c.ops(&[I64_MUL, I64_SUB]);
                self.zext(size);
                self.rset(i, 2, size);
                self.begin_else();
                self.fallback(i, false);
                self.end_if();
                self.set_kind(kind);
            }
            _ => return false,
        }
        true
    }

    fn shift(&mut self, i: &Insn, size: u32) -> bool {
        let op = i.op as u8;
        let k = i.reg & 7;
        let cm = if size == 8 { 63 } else { 31 };
        let count = match op {
            0xc0 | 0xc1 => Some(i.imm & cm),
            0xd0 | 0xd1 => Some(1),
            _ => None,
        };
        if k < 4 {
            // Rotates: only without observable flags and at full register widths.
            if k > 1 || size < 4 || (self.live != 0 && count.is_none_or(|n| n == 0)) {
                return false;
            }
            self.rm(i, size);
            if size == 4 {
                self.c.op(I32_WRAP);
            }
            match count {
                Some(n) => self.c.i64(n),
                None => { let l = self.use_r(1); self.c.get(l) }
            }
            if size == 4 {
                self.c.ops(&[I32_WRAP, if k == 0 { I32_ROTL } else { I32_ROTR }, I64_EXT_U]);
            } else {
                self.c.op(if k == 0 { I64_ROTL } else { I64_ROTR });
            }
            self.c.set(T);
            self.rm_set(i, size, T);
            if self.live != 0 {
                let top = size as i64 * 8 - 1;
                let bit = |c: &mut Code, n: i64| {
                    c.get(T);
                    c.i64(n);
                    c.op(I64_SHR_U);
                    c.i64(1);
                    c.op(I64_AND);
                };
                self.flags();
                let c = &mut self.c;
                c.i64(!(CF | OF) as i64);
                c.op(I64_AND);
                bit(c, if k == 0 { 0 } else { top });
                c.op(I64_OR);
                // OF is the XOR of CF (ROL) or the next bit (ROR) with the top bit.
                bit(c, top);
                bit(c, if k == 0 { 0 } else { top - 1 });
                c.op(I64_XOR);
                c.i64(11);
                c.ops(&[I64_SHL, I64_OR]);
                c.set(CCD);
                c.i32((K_FLAGS << 2) as i32);
                c.set(OP);
                self.set_kind(Kind::Unknown);
            }
            return true;
        }
        if count == Some(0) {
            if i.rm_is_reg && size == 4 {
                self.rget(i, i.rm, 4);
                self.rset(i, i.rm, 4);
            }
            return true;
        }
        if count.is_none() && self.live != 0 && !i.rm_is_reg {
            return false;
        }
        self.rm(i, size);
        if k == 7 {
            self.sext(size);
        }
        self.c.set(A);
        match count {
            Some(n) => self.c.i64(n),
            None => {
                let l = self.use_r(1);
                self.c.get(l);
                self.c.i64(cm);
                self.c.op(I64_AND);
            }
        }
        self.c.set(B);
        let sh = match k { 5 => I64_SHR_U, 7 => I64_SHR_S, _ => I64_SHL };
        self.c.get(A);
        self.c.get(B);
        self.c.op(sh);
        self.zext(size);
        self.c.set(T);
        if self.live == 0 {
            self.rm_set(i, size, T);
            return true;
        }
        if count.is_none() {
            self.c.get(B);
            self.c.i64(0);
            self.c.op(I64_NE);
            self.begin_if(VOID);
        }
        // CF comes from the operand shifted by one less.
        self.c.get(A);
        self.c.get(B);
        self.c.i64(1);
        self.c.op(I64_SUB);
        self.c.op(sh);
        self.zext(size);
        self.c.set(U);
        self.rm_set(i, size, T);
        self.set_cc(if k == 5 || k == 7 { K_SHR } else { K_SHL }, size, T, Some(U));
        if count.is_none() {
            if size == 4 {
                self.begin_else();
                self.c.get(T);
                self.rset(i, i.rm, 4);
            }
            self.end_if();
            self.set_kind(Kind::Unknown);
        }
        true
    }

    fn field(&mut self, op: u8, at: usize) {
        self.c.i32(0);
        self.c.mem(op, self.cpu + at as u32);
    }
    /// Set all flags from local A.
    fn set_eflags(&mut self) {
        self.c.get(A);
        self.c.i64(ARITH as i64);
        self.c.op(I64_AND);
        self.c.set(CCD);
        self.c.i32((K_FLAGS << 2) as i32);
        self.c.set(OP);
        self.c.i32(0);
        self.c.get(A);
        self.c.i64(!ARITH as i64);
        self.c.op(I64_AND);
        self.c.i64(2);
        self.c.op(I64_OR);
        self.c.mem(0x37, self.cpu + offset_of!(Cpu, rflags) as u32);
    }
    /// Load CS and SS with the selector in the upper bits of STAR plus these offsets.
    fn star_selectors(&mut self, shift: i64, cs: i32, ss: i32, rpl: i32) {
        for (seg, add) in [(CS, cs), (SS, ss)] {
            self.c.i32(0);
            self.field(0x29, offset_of!(Cpu, star));
            self.c.i64(shift);
            self.c.ops(&[I64_SHR_U, I32_WRAP]);
            self.c.i32(0xfffc);
            self.c.op(I32_AND);
            self.c.i32(add + rpl);
            self.c.op(I32_ADD);
            self.c.mem(0x3b, self.cpu + (offset_of!(Cpu, sel) + seg * 2) as u32);
        }
    }
    /// Leave for NEXT at a known, different privilege level.
    fn cross(&mut self, user: bool) {
        self.spill_state();
        let table = self.cpu + offset_of!(Cpu, jc) as u32 + jc_offset(user);
        self.hash_next(Some(user));
        self.dispatch(Some(table), self.c.2.valid);
        self.c.i32(0);
        self.c.get(NEXT);
        self.c.mem(0x37, self.cpu + offset_of!(Cpu, rip) as u32);
        self.c.i32(0);
        self.c.get(FUEL);
        self.c.mem(0x36, self.cpu + offset_of!(Cpu, fuel) as u32);
        self.c.i32(ST_NEXT);
        self.c.op(0x0f);
    }
    fn syscall(&mut self) {
        self.flags();
        self.field(0x29, offset_of!(Cpu, rflags));
        self.c.i64(!ARITH as i64);
        self.c.ops(&[I64_AND, I64_OR]);
        self.c.i64(!RF as i64);
        self.c.op(I64_AND);
        self.c.i64(2);
        self.c.op(I64_OR);
        self.c.set(T);
        let rcx = self.def_r(1);
        self.c.i64(self.next as i64);
        self.c.set(rcx);
        let r11 = self.def_r(11);
        self.c.get(T);
        self.c.set(r11);
        self.c.get(T);
        self.field(0x29, offset_of!(Cpu, sfmask));
        self.c.i64(-1);
        self.c.ops(&[I64_XOR, I64_AND]);
        self.c.set(A);
        self.set_eflags();
        self.star_selectors(32, 0, 8, 0);
        self.field(0x29, offset_of!(Cpu, lstar));
        self.c.set(NEXT);
        self.cross(false);
    }
    fn sysret(&mut self) {
        let r11 = self.use_r(11);
        self.c.get(r11);
        self.c.i64((ARITH | TF | IF | DF | IOPL | NT | AC | ID) as i64);
        self.c.op(I64_AND);
        self.c.set(A);
        self.set_eflags();
        self.star_selectors(48, 16, 8, 3);
        let rcx = self.use_r(1);
        self.c.get(rcx);
        self.c.set(NEXT);
        self.cross(true);
    }

    /// Flags of BT and its relatives, with the bit in T.
    fn bit_flags(&mut self) {
        if self.live == 0 {
            return;
        }
        // ZF survives; the other flags are architecturally undefined.
        if self.live & L_REST != 0 {
            self.cond(4);
            self.c.op(I64_EXT_U);
            self.c.i64(6);
            self.c.op(I64_SHL);
        } else {
            self.c.i64(0);
        }
        self.c.get(T);
        self.c.tee(CCA);
        self.c.op(I64_OR);
        self.c.set(CCD);
        self.c.i32((K_FLAGS << 2) as i32);
        self.c.set(OP);
        self.set_kind(Kind::Carry);
    }

    /// Instructions that switching between processes and reading the clock are made of.
    fn system(&mut self, i: &Insn) -> bool {
        // SAFETY: the caller of `compile` passes the live CPU.
        let cr4 = unsafe { (*self.live_cpu).cr4 };
        let (k, reg) = (i.reg & 7, i.rm_is_reg);
        let base = |k: u8| offset_of!(Cpu, base) + if k & 1 == 0 { FS } else { GS } * 8;
        match i.op & 0xff {
            // RDFSBASE, RDGSBASE, WRFSBASE, WRGSBASE
            0xae if reg && i.rep == REP_F3 && k < 4 && i.osz == 8 && cr4 >> 16 & 1 != 0 => {
                if k < 2 {
                    self.field(0x29, base(k));
                    self.rset(i, i.rm, 8);
                } else {
                    self.c.i32(0);
                    self.rget(i, i.rm, 8);
                    self.c.mem(0x37, self.cpu + base(k) as u32);
                }
            }
            // RDTSC, RDTSCP
            0x31 if !self.user => self.tsc(),
            0x01 if !self.user && reg && k == 7 && i.rm & 7 == 1 => {
                self.tsc();
                self.field(0x35, offset_of!(Cpu, tsc_aux));
                let l = self.def_r(1);
                self.c.set(l);
            }
            // SHLD, SHRD
            0xa4 | 0xa5 | 0xac | 0xad if i.osz == 8 && reg && self.live == 0 => {
                let left = i.op & 8 == 0;
                let (one, rest) = if left { (I64_SHL, I64_SHR_U) } else { (I64_SHR_U, I64_SHL) };
                if i.op & 1 == 0 {
                    self.c.i64(i.imm & 63);
                } else {
                    let l = self.use_r(1);
                    self.c.get(l);
                }
                self.c.set(T);
                self.rget(i, i.rm, 8);
                self.c.get(T);
                self.c.op(one);
                // In two steps, for counts of 0.
                self.rget(i, i.reg, 8);
                self.c.i64(1);
                self.c.op(rest);
                self.c.get(T);
                self.c.i64(-1);
                self.c.op(I64_XOR);
                self.c.op(rest);
                self.c.op(I64_OR);
                self.rset(i, i.rm, 8);
            }
            _ => return false,
        }
        true
    }
    fn tsc(&mut self) {
        self.c.call(F_TSC);
        self.c.tee(T);
        self.c.i64(0xffff_ffff);
        self.c.op(I64_AND);
        let l = self.def_r(0);
        self.c.set(l);
        self.c.get(T);
        self.c.i64(32);
        self.c.op(I64_SHR_U);
        let l = self.def_r(2);
        self.c.set(l);
    }

    fn two_byte(&mut self, i: &Insn) -> bool {
        let op = i.op as u8;
        let osz = i.osz as u32;
        let bsz = if op & 1 == 0 { 1 } else { osz };
        if self.system(i) {
            return true;
        }
        match op {
            0x0d | 0x18..=0x1f => {}
            0x05 if self.leaving && self.sce => self.syscall(),
            0x07 if self.leaving && self.sce && !self.user && i.w() => self.sysret(),
            0x01 if i.rm_is_reg && i.reg & 7 == 7 && i.rm & 7 == 0 && !self.user => {
                // SWAPGS
                let gs = self.cpu + (offset_of!(Cpu, base) + GS * 8) as u32;
                let other = self.cpu + offset_of!(Cpu, kernel_gs) as u32;
                let c = &mut self.c;
                c.i32(0);
                c.mem(0x29, gs);
                c.set(A);
                c.i32(0);
                c.i32(0);
                c.mem(0x29, other);
                c.mem(0x37, gs);
                c.i32(0);
                c.get(A);
                c.mem(0x37, other);
            }
            0x40..=0x4f => {
                self.rm(i, osz);
                self.c.set(A);
                self.c.get(A);
                self.rget(i, i.reg, osz);
                self.cond(op & 15);
                self.c.select();
                self.rset(i, i.reg, osz);
            }
            0x90..=0x9f => {
                self.cond(op & 15);
                self.c.op(I64_EXT_U);
                self.c.set(A);
                if !i.rm_is_reg {
                    self.ea(i);
                }
                self.rm_set(i, 1, A);
            }
            0xa3 | 0xba if op == 0xa3 && i.rm_is_reg || op == 0xba && i.reg & 7 == 4 => {
                self.rm(i, osz);
                if op == 0xa3 {
                    self.rget(i, i.reg, osz);
                    self.c.i64(osz as i64 * 8 - 1);
                    self.c.op(I64_AND);
                } else {
                    self.c.i64(i.imm & (osz as i64 * 8 - 1));
                }
                self.c.op(I64_SHR_U);
                self.c.i64(1);
                self.c.op(I64_AND);
                self.c.set(T);
                self.bit_flags();
            }
            0xa3 | 0xab | 0xb3 | 0xba | 0xbb if op != 0xba || i.reg & 7 > 4 => {
                let bits = osz as i64 * 8;
                let what = if op == 0xba { i.reg & 3 } else { op >> 3 & 3 };
                if i.rm_is_reg {
                    self.rget(i, i.rm, osz);
                } else if op == 0xba {
                    self.ea(i);
                    self.load(osz);
                } else {
                    // A bit number from a register reaches beyond the operand.
                    if i.addr32 {
                        return false;
                    }
                    self.ea(i);
                    self.c.get(VA);
                    self.rget(i, i.reg, osz);
                    self.sext(osz);
                    self.c.i64(bits.trailing_zeros() as i64);
                    self.c.op(I64_SHR_S);
                    self.c.i64(osz.trailing_zeros() as i64);
                    self.c.ops(&[I64_SHL, I64_ADD]);
                    self.c.set(VA);
                    self.va = self.fresh();
                    self.load(osz);
                }
                self.c.set(A);
                if op == 0xba {
                    self.c.i64(i.imm & (bits - 1));
                } else {
                    self.rget(i, i.reg, osz);
                    self.c.i64(bits - 1);
                    self.c.op(I64_AND);
                }
                self.c.set(B);
                if what != 0 {
                    self.c.get(A);
                    self.c.i64(1);
                    self.c.get(B);
                    self.c.op(I64_SHL);
                    match what {
                        1 => self.c.op(I64_OR),
                        2 => {
                            self.c.i64(-1);
                            self.c.ops(&[I64_XOR, I64_AND]);
                        }
                        _ => self.c.op(I64_XOR),
                    }
                    self.c.set(U);
                    self.rm_set(i, osz, U);
                }
                self.c.get(A);
                self.c.get(B);
                self.c.op(I64_SHR_U);
                self.c.i64(1);
                self.c.op(I64_AND);
                self.c.set(T);
                self.bit_flags();
            }
            0xa4 | 0xac if self.live == 0 && osz >= 4 => {
                let bits = osz as i64 * 8;
                let n = i.imm & (bits - 1);
                if n == 0 || (osz == 4 && i.imm & 31 == 0) {
                    return false;
                }
                self.rm(i, osz);
                self.c.i64(n);
                self.c.op(if op == 0xa4 { I64_SHL } else { I64_SHR_U });
                self.rget(i, i.reg, osz);
                self.c.i64(bits - n);
                self.c.op(if op == 0xa4 { I64_SHR_U } else { I64_SHL });
                self.c.op(I64_OR);
                self.zext(osz);
                self.c.set(T);
                self.rm_set(i, osz, T);
            }
            0xaf => {
                self.rm(i, osz);
                self.c.set(B);
                self.rget(i, i.reg, osz);
                self.c.set(A);
                self.imul(i, osz);
            }
            0xb0 | 0xb1 => {
                self.rm(i, bsz);
                self.c.set(B);
                let ax = self.use_r(0);
                self.c.get(ax);
                self.zext(bsz);
                self.c.set(A);
                self.c.get(A);
                self.c.get(B);
                self.c.op(I64_EQ);
                self.begin_if(VOID);
                self.rget(i, i.reg, bsz);
                self.c.set(T);
                self.rm_set(i, bsz, T);
                self.begin_else();
                if !i.rm_is_reg {
                    self.store(bsz, B);
                }
                self.c.get(B);
                let plain = Insn { rex: 0x40, ..*i };
                self.rset(&plain, 0, bsz);
                self.end_if();
                self.alu(7, bsz);
                self.alu_cc(7, bsz);
            }
            0xb6 | 0xb7 | 0xbe | 0xbf => {
                let n = if op & 1 == 0 { 1 } else { 2 };
                self.rm(i, n);
                if op & 8 != 0 {
                    self.sext(n);
                    self.zext(osz);
                }
                self.rset(i, i.reg, osz);
            }
            0xb8 if i.rep == REP_F3 => {
                self.rm(i, osz);
                self.c.op(I64_POPCNT);
                self.c.tee(T);
                self.rset(i, i.reg, osz);
                // CF, OF, SF, PF clear: the same as a logic result, except PF.
                self.c.get(T);
                self.c.op(I64_EQZ);
                self.c.op(I64_EXT_U);
                self.c.i64(6);
                self.c.op(I64_SHL);
                self.c.set(T);
                self.set_cc(K_FLAGS, 1, T, None);
                self.set_kind(Kind::Unknown);
            }
            0xbc | 0xbd if osz >= 4 => {
                self.rm(i, osz);
                self.c.tee(T);
                self.c.i64(0);
                self.c.op(I64_NE);
                self.begin_if(VOID);
                if op == 0xbc {
                    self.c.get(T);
                    self.c.op(I64_CTZ);
                } else {
                    self.c.i64(63);
                    self.c.get(T);
                    self.c.ops(&[I64_CLZ, I64_SUB]);
                }
                self.rset(i, i.reg, osz);
                self.end_if();
                self.set_cc(K_LOGIC, osz, T, None);
            }
            0xc0 | 0xc1 if !i.rm_is_reg => {
                self.rm(i, bsz);
                self.c.set(A);
                self.rget(i, i.reg, bsz);
                self.c.set(B);
                self.alu(0, bsz);
                self.store(bsz, T);
                self.c.get(A);
                self.rset(i, i.reg, bsz);
                self.alu_cc(0, bsz);
            }
            0xc3 if i.rep == REP_NONE && !i.p66 && !i.rm_is_reg => {
                self.rget(i, i.reg, osz);
                self.c.set(A);
                self.ea(i);
                self.store(osz, A);
            }
            0xc8..=0xcf if osz >= 4 => {
                // Swap bytes by shuffling the low lane.
                self.rget(i, i.rm, osz);
                self.c.simd(18);
                self.c.tee(VT);
                self.c.get(VT);
                self.shuffle(std::array::from_fn(|b| osz as u8 - 1 - b as u8 % osz as u8));
                self.c.simd(29);
                self.c.op(0);
                self.zext(osz);
                self.rset(i, i.rm, osz);
            }
            _ => return false,
        }
        true
    }

    // ---- SSE ---------------------------------------------------------------------------

    /// Push a full xmm/m128 operand.
    fn xrm(&mut self, i: &Insn) {
        if i.rm_is_reg {
            self.xget(i.rm);
        } else {
            self.ea(i);
            self.load128();
        }
    }
    /// Push the low scalar of an xmm/m operand as f32 (n = 4) or f64 (n = 8).
    fn frm(&mut self, i: &Insn, n: u32) {
        if i.rm_is_reg {
            self.xget(i.rm);
            self.lane(n);
        } else {
            self.ea(i);
            self.load(n);
            if n == 4 {
                self.c.ops(&[I32_WRAP, 0xbe]);
            } else {
                self.c.op(0xbf);
            }
        }
    }
    /// Extract float lane 0 from the vector on the stack.
    fn lane(&mut self, n: u32) {
        self.c.simd(if n == 4 { 31 } else { 33 });
        self.c.op(0);
    }
    /// Replace float lane 0 of the vector below the scalar on the stack.
    fn set_lane(&mut self, n: u32) {
        self.c.simd(if n == 4 { 32 } else { 34 });
        self.c.op(0);
    }
    fn shuffle(&mut self, m: [u8; 16]) {
        self.c.simd(13);
        self.c.bytes(&m);
    }
    fn words(w: [u8; 4]) -> [u8; 16] {
        std::array::from_fn(|k| w[k / 4] * 4 + k as u8 % 4)
    }
    /// Apply a two-operand vector instruction: dst = dst op src.
    fn vbin(&mut self, i: &Insn, op: u32) {
        self.xrm(i);
        self.c.set(VT);
        self.xget(i.reg);
        self.c.get(VT);
        self.c.simd(op);
        self.xset(i.reg);
    }

    fn sse(&mut self, i: &Insn) -> bool {
        let op = i.op as u8;
        let r = i.reg;
        let scalar = match i.rep { REP_F3 => 4, REP_F2 => 8, _ => 0 };
        match op {
            0x10 | 0x11 if scalar != 0 => {
                if i.rm_is_reg {
                    let (d, s) = if op == 0x10 { (r, i.rm) } else { (i.rm, r) };
                    self.xget(d);
                    self.xget(s);
                    self.lane(scalar);
                    self.set_lane(scalar);
                    self.xset(d);
                } else if op == 0x10 {
                    self.ea(i);
                    self.load(scalar);
                    self.movq_in(r);
                } else {
                    self.xget(r);
                    self.c.simd(29);
                    self.c.op(0);
                    self.c.set(A);
                    self.ea(i);
                    self.store(scalar, A);
                }
            }
            0x10 | 0x28 => { self.xrm(i); self.xset(r) }
            0x6f if i.rep == REP_F3 || i.p66 => { self.xrm(i); self.xset(r) }
            0x11 | 0x29 | 0x2b | 0x7f | 0xe7 if op < 0x7f || i.p66 || i.rep == REP_F3 => {
                if i.rm_is_reg {
                    self.xget(r);
                    self.xset(i.rm);
                } else {
                    self.ea(i);
                    self.xget(r);
                    self.c.set(VT);
                    self.store128(VT);
                }
            }
            0x12 | 0x16 if i.rep == REP_NONE => {
                if i.rm_is_reg {
                    self.xget(r);
                    self.xget(i.rm);
                    self.shuffle(if op == 0x12 { Self::words([6, 7, 2, 3]) } else { Self::words([0, 1, 4, 5]) });
                } else {
                    self.ea(i);
                    self.load(8);
                    self.c.set(A);
                    self.xget(r);
                    self.c.get(A);
                    self.c.simd(30);
                    self.c.bytes(&[(op == 0x16) as u8]);
                }
                self.xset(r);
            }
            0x13 | 0x17 if !i.rm_is_reg => {
                self.xget(r);
                self.c.simd(29);
                self.c.bytes(&[(op == 0x17) as u8]);
                self.c.set(A);
                self.ea(i);
                self.store(8, A);
            }
            0x14 | 0x15 => {
                self.xrm(i);
                self.c.set(VT);
                self.xget(r);
                self.c.get(VT);
                self.shuffle(match (op, i.p66) {
                    (0x14, true) => Self::words([0, 1, 4, 5]),
                    (0x15, true) => Self::words([2, 3, 6, 7]),
                    (0x14, _) => Self::words([0, 4, 1, 5]),
                    _ => Self::words([2, 6, 3, 7]),
                });
                self.xset(r);
            }
            0x2a if scalar != 0 => {
                let n = i.osz.max(4) as u32;
                self.rm(i, n);
                self.sext(n);
                self.c.op(if scalar == 4 { F32_CONV_I64_S } else { F64_CONV_I64_S });
                if scalar == 4 {
                    self.c.op(F64_PROMOTE);
                }
                self.c.set(FA);
                self.xget(r);
                self.c.get(FA);
                if scalar == 4 {
                    self.c.op(F32_DEMOTE);
                }
                self.set_lane(scalar);
                self.xset(r);
                self.lost_fcmp();
            }
            0x2c if scalar != 0 => {
                let n = i.osz.max(4) as u32;
                self.frm(i, scalar);
                if scalar == 4 {
                    self.c.op(F64_PROMOTE);
                }
                self.c.tee(FA);
                self.c.ops(&[0xfc, 6]); // i64.trunc_sat_f64_s
                self.c.set(A);
                if n == 8 {
                    self.c.get(A);
                    self.c.i64(i64::MIN);
                    self.c.get(FA);
                    self.c.op(0x99);
                    self.f64_const(9223372036854775808.0);
                    self.c.op(F64_LT);
                } else {
                    self.c.get(A);
                    self.zext(4);
                    self.c.i64(0x8000_0000);
                    self.c.get(A);
                    self.c.get(A);
                    self.c.ops(&[I64_EXT32, I64_EQ]);
                    self.c.get(FA);
                    self.c.get(FA);
                    self.c.ops(&[F64_EQ, I32_AND]);
                }
                self.c.select();
                self.rset(i, r, n);
                self.lost_fcmp();
            }
            0x2e | 0x2f if i.rep == REP_NONE => {
                let n = if i.p66 { 8 } else { 4 };
                self.frm(i, n);
                if n == 4 {
                    self.c.op(F64_PROMOTE);
                }
                self.c.set(FB);
                self.xget(r);
                self.lane(n);
                if n == 4 {
                    self.c.op(F64_PROMOTE);
                }
                self.c.set(FA);
                if self.live != 0 {
                    self.set_kind(Kind::Fcmp);
                    // Materialise ZF, PF and CF for readers outside this region.
                    for (code, bit) in [(4u8, ZF), (2, CF), (10, PF)] {
                        self.c.i64(bit as i64);
                        self.c.i64(0);
                        self.cond_direct(code);
                        self.c.select();
                    }
                    self.c.ops(&[I64_OR, I64_OR]);
                    self.c.set(CCD);
                    self.c.i32((K_FLAGS << 2) as i32);
                    self.c.set(OP);
                }
            }
            0x50 if i.rm_is_reg => {
                self.xget(i.rm);
                self.c.simd(if i.p66 { 0xc4 } else { 0xa4 });
                self.c.op(I64_EXT_U);
                self.rset(i, r, 8);
            }
            0x51 | 0x58 | 0x59 | 0x5c..=0x5f => {
                let col = match op { 0x51 => 0, 0x58 => 1, 0x5c => 2, 0x59 => 3, 0x5e => 4, 0x5d => 5, _ => 6 };
                if scalar != 0 {
                    let wide = scalar == 8;
                    self.frm(i, scalar);
                    if !wide {
                        self.c.op(F64_PROMOTE);
                    }
                    // Held as f64; promotion and demotion of f32 values is exact.
                    self.c.set(FB);
                    self.xget(r);
                    let src = |e: &mut Self| {
                        e.c.get(FB);
                        if !wide {
                            e.c.op(F32_DEMOTE);
                        }
                    };
                    if op != 0x51 {
                        self.xget(r);
                        self.lane(scalar);
                    }
                    src(self);
                    match op {
                        0x5d | 0x5f => {
                            self.xget(r);
                            self.lane(scalar);
                            src(self);
                            self.c.op(match (op, wide) { (0x5d, true) => 0x63, (0x5d, _) => 0x5d, (_, true) => 0x64, _ => 0x5e });
                            self.c.select();
                        }
                        _ => {
                            let base = if wide { F64_SQRT } else { F32_SQRT };
                            self.c.op(base + col);
                        }
                    }
                    self.set_lane(scalar);
                    self.xset(r);
                    self.lost_fcmp();
                } else {
                    let base = if i.p66 { 0xef } else { 0xe3 };
                    if op == 0x51 {
                        self.xrm(i);
                        self.c.simd(base);
                    } else {
                        self.xrm(i);
                        self.c.set(VT);
                        // pmin(b, a) is a < b ? a : b, matching MINPS.
                        if matches!(op, 0x5d | 0x5f) {
                            self.c.get(VT);
                            self.xget(r);
                            self.c.simd(base + if op == 0x5d { 7 } else { 8 });
                        } else {
                            self.xget(r);
                            self.c.get(VT);
                            self.c.simd(base + col as u32);
                        }
                    }
                    self.xset(r);
                }
            }
            0x5a => match (scalar, i.p66) {
                (4, _) => {
                    self.frm(i, 4);
                    self.c.op(F64_PROMOTE);
                    self.c.set(FA);
                    self.xget(r);
                    self.c.get(FA);
                    self.set_lane(8);
                    self.xset(r);
                    self.lost_fcmp();
                }
                (8, _) => {
                    self.frm(i, 8);
                    self.c.set(FA);
                    self.xget(r);
                    self.c.get(FA);
                    self.c.op(F32_DEMOTE);
                    self.set_lane(4);
                    self.xset(r);
                    self.lost_fcmp();
                }
                (_, true) => { self.xrm(i); self.c.simd(0x5e); self.xset(r) }
                _ if i.rm_is_reg => { self.xget(i.rm); self.c.simd(0x5f); self.xset(r) }
                _ => return false,
            },
            0x5b if i.rep == REP_NONE && !i.p66 => { self.xrm(i); self.c.simd(0xfa); self.xset(r) }
            0xe6 if i.rep == REP_F3 && i.rm_is_reg => { self.xget(i.rm); self.c.simd(0xfe); self.xset(r) }
            0x54 | 0xdb if op == 0x54 || i.p66 => self.vbin(i, 0x4e),
            0x56 | 0xeb if op == 0x56 || i.p66 => self.vbin(i, 0x50),
            0x57 | 0xef if op == 0x57 || i.p66 => {
                if i.rm_is_reg && i.rm == r {
                    self.c.i64(0);
                    self.c.simd(18);
                    self.xset(r);
                } else {
                    self.vbin(i, 0x51);
                }
            }
            0x55 | 0xdf if op == 0x55 || i.p66 => {
                self.xrm(i);
                self.xget(r);
                self.c.simd(0x4f);
                self.xset(r);
            }
            0x6e if i.p66 => {
                self.rm(i, if i.osz == 8 { 8 } else { 4 });
                self.movq_in(r);
            }
            0x7e if i.rep == REP_F3 => {
                if i.rm_is_reg {
                    self.xget(i.rm);
                    self.c.simd(29);
                    self.c.op(0);
                } else {
                    self.ea(i);
                    self.load(8);
                }
                self.movq_in(r);
            }
            0x7e | 0xd6 if i.p66 => {
                let n = if op == 0xd6 || i.osz == 8 { 8 } else { 4 };
                self.xget(r);
                self.c.simd(29);
                self.c.op(0);
                self.zext(n);
                if op == 0xd6 && i.rm_is_reg {
                    self.movq_in(i.rm);
                } else if i.rm_is_reg {
                    self.rset(i, i.rm, n);
                } else {
                    self.c.set(A);
                    self.ea(i);
                    self.store(n, A);
                }
            }
            0x70 => {
                let c = i.imm as u8;
                let f = |k: usize| c >> (2 * k) & 3;
                let half = |w: [u8; 8]| std::array::from_fn(|k| w[k / 2] * 2 + k as u8 % 2);
                let m = match (i.rep, i.p66) {
                    (REP_F2, _) => half([f(0), f(1), f(2), f(3), 4, 5, 6, 7]),
                    (REP_F3, _) => half([0, 1, 2, 3, 4 + f(0), 4 + f(1), 4 + f(2), 4 + f(3)]),
                    (_, true) => Self::words([f(0), f(1), f(2), f(3)]),
                    _ => return false,
                };
                self.xrm(i);
                self.c.tee(VT);
                self.c.get(VT);
                self.shuffle(m);
                self.xset(r);
            }
            0x71..=0x73 if i.p66 && i.rm_is_reg => {
                let n = i.imm as u8 as u32;
                let k = i.reg & 7;
                self.xget(i.rm);
                if op == 0x73 && matches!(k, 3 | 7) {
                    let n = n.min(16) as u8;
                    self.c.i64(0);
                    self.c.simd(18);
                    // Bytes 16.. select from the zero vector.
                    self.shuffle(std::array::from_fn(|b| {
                        let b = b as u8;
                        if k == 3 { (b + n).min(16) } else if b >= n { b - n } else { 16 }
                    }));
                } else {
                    let bits = [16, 32, 64][op as usize - 0x71];
                    let base = [0x8b, 0xab, 0xcb][op as usize - 0x71];
                    let Some(kind) = (match k { 6 => Some(0), 4 => Some(1), 2 => Some(2), _ => None }) else { return false };
                    if n >= bits && kind != 1 {
                        self.c.op(0x1a);
                        self.c.i64(0);
                        self.c.simd(18);
                    } else {
                        self.c.i32(n.min(bits - 1) as i32);
                        self.c.simd(base + kind);
                    }
                }
                self.xset(i.rm);
            }
            0xc2 => {
                // Predicates: eq lt le unord neq nlt nle ord.
                let p = i.imm as u8 & 7;
                let base: u32 = if scalar == 8 || (scalar == 0 && i.p66) { 0x47 } else { 0x41 };
                if scalar != 0 {
                    // Compare whole vectors, then keep only the low lane of the result.
                    if !i.rm_is_reg {
                        self.ea(i);
                        self.load(scalar);
                        self.c.simd(18);
                    } else {
                        self.xget(i.rm);
                    }
                } else {
                    self.xrm(i);
                }
                self.c.set(VT);
                let cmp = |e: &mut Self, off: u32| {
                    e.xget(r);
                    e.c.get(VT);
                    e.c.simd(base + off);
                };
                match p & 3 {
                    0 => cmp(self, 0),
                    1 => cmp(self, 2),
                    2 => cmp(self, 4),
                    _ => {
                        self.xget(r);
                        self.xget(r);
                        self.c.simd(base + 1);
                        self.c.get(VT);
                        self.c.get(VT);
                        self.c.simd(base + 1);
                        self.c.simd(0x50);
                    }
                }
                if p & 4 != 0 {
                    self.c.simd(0x4d);
                }
                if scalar != 0 {
                    self.c.set(VT);
                    self.c.get(VT);
                    self.xget(r);
                    let n = scalar as u8;
                    self.shuffle(std::array::from_fn(|b| if (b as u8) < n { b as u8 } else { 16 + b as u8 }));
                }
                self.xset(r);
            }
            0xc6 => {
                let c = i.imm as u8;
                self.xrm(i);
                self.c.set(VT);
                self.xget(r);
                self.c.get(VT);
                self.shuffle(if i.p66 {
                    let (a, b) = (c & 1, 2 + (c >> 1 & 1));
                    Self::words([a * 2, a * 2 + 1, b * 2, b * 2 + 1])
                } else {
                    Self::words([c & 3, c >> 2 & 3, 4 + (c >> 4 & 3), 4 + (c >> 6)])
                });
                self.xset(r);
            }
            0xd7 if i.p66 && i.rm_is_reg => {
                self.xget(i.rm);
                self.c.simd(0x64);
                self.c.op(I64_EXT_U);
                self.rset(i, r, 8);
            }
            0xc5 if i.p66 && i.rm_is_reg => {
                self.xget(i.rm);
                self.c.simd(25);
                self.c.bytes(&[i.imm as u8 & 7]);
                self.c.op(I64_EXT_U);
                self.rset(i, r, 8);
            }
            0xc4 if i.p66 => {
                self.rm(i, if i.rm_is_reg { 4 } else { 2 });
                self.c.set(A);
                self.xget(r);
                self.c.get(A);
                self.c.op(I32_WRAP);
                self.c.simd(26);
                self.c.bytes(&[i.imm as u8 & 7]);
                self.xset(r);
            }
            0xf4 if i.p66 => {
                self.xrm(i);
                self.c.set(VT);
                self.xget(r);
                self.xget(r);
                self.shuffle(Self::words([0, 2, 0, 2]));
                self.c.get(VT);
                self.c.get(VT);
                self.shuffle(Self::words([0, 2, 0, 2]));
                self.c.simd(0xde);
                self.xset(r);
            }
            0x60..=0x62 | 0x68..=0x6a | 0x6c | 0x6d if i.p66 => {
                let n: u8 = match op { 0x60 | 0x68 => 1, 0x61 | 0x69 => 2, 0x62 | 0x6a => 4, _ => 8 };
                let from = if matches!(op, 0x68..=0x6a | 0x6d) { 8 } else { 0 };
                self.xrm(i);
                self.c.set(VT);
                self.xget(r);
                self.c.get(VT);
                self.shuffle(std::array::from_fn(|b| {
                    let b = b as u8;
                    let (e, o) = (b / n, b % n);
                    from + e / 2 * n + o + (e & 1) * 16
                }));
                self.xset(r);
            }
            _ if i.p66 => {
                let v = match op {
                    0x63 => 0x65, 0x67 => 0x66, 0x6b => 0x85,
                    0x64 => 0x27, 0x65 => 0x31, 0x66 => 0x3b,
                    0x74 => 0x23, 0x75 => 0x2d, 0x76 => 0x37,
                    0xd4 => 0xce, 0xfb => 0xd1,
                    0xfc => 0x6e, 0xfd => 0x8e, 0xfe => 0xae,
                    0xf8 => 0x71, 0xf9 => 0x91, 0xfa => 0xb1,
                    0xd8 => 0x73, 0xd9 => 0x93, 0xdc => 0x70, 0xdd => 0x90,
                    0xe8 => 0x72, 0xe9 => 0x92, 0xec => 0x6f, 0xed => 0x8f,
                    0xd5 => 0x95, 0xf5 => 0xba,
                    0xda => 0x77, 0xde => 0x79, 0xea => 0x96, 0xee => 0x98,
                    0xe0 => 0x7b, 0xe3 => 0x9b,
                    _ => return false,
                };
                self.vbin(i, v);
            }
            _ => return false,
        }
        true
    }

    /// FA/FB were reused; a pending UCOMISD can only be read from the materialised flags.
    fn lost_fcmp(&mut self) {
        let k = if self.kind == Kind::Fcmp { Kind::Unknown } else { self.kind };
        self.set_kind(k);
    }

    /// Set an xmm register to the zero-extended i64 on the stack.
    fn movq_in(&mut self, x: u8) {
        self.c.set(A);
        self.c.i64(0);
        self.c.simd(18);
        self.c.get(A);
        self.c.simd(30);
        self.c.op(0);
        self.xset(x);
    }
    fn f64_const(&mut self, v: f64) {
        self.c.op(0x44);
        self.c.ops(&v.to_le_bytes());
    }

    fn sse3x(&mut self, i: &Insn) -> bool {
        if !i.p66 || i.rep != REP_NONE {
            return false;
        }
        let r = i.reg;
        match i.op {
            0x200 => {
                self.xrm(i);
                self.c.i32(0x8f);
                self.c.simd(15);
                self.c.simd(0x4e);
                self.c.set(VT);
                self.xget(r);
                self.c.get(VT);
                self.c.simd(14);
                self.xset(r);
            }
            0x21c..=0x21e => {
                self.xrm(i);
                self.c.simd([0x60, 0x80, 0xa0][i.op as usize - 0x21c]);
                self.xset(r);
            }
            0x229 => self.vbin(i, 0xd6),
            0x22b => self.vbin(i, 0x86),
            0x237 => self.vbin(i, 0xd9),
            0x238..=0x240 => {
                self.vbin(i, [0x76, 0xb6, 0x97, 0xb7, 0x78, 0xb8, 0x99, 0xb9, 0xb5][i.op as usize - 0x238]);
            }
            0x30f => {
                let n = i.imm as u8;
                if n > 16 {
                    return false;
                }
                self.xrm(i);
                self.c.set(VT);
                self.c.get(VT);
                self.xget(r);
                self.shuffle(std::array::from_fn(|b| b as u8 + n));
                self.xset(r);
            }
            0x322 => {
                let n = if i.osz == 8 { 8 } else { 4 };
                self.rm(i, n);
                self.c.set(A);
                self.xget(r);
                self.c.get(A);
                if n == 4 {
                    self.c.op(I32_WRAP);
                }
                self.c.simd(if n == 8 { 30 } else { 28 });
                self.c.bytes(&[i.imm as u8 & if n == 8 { 1 } else { 3 }]);
                self.xset(r);
            }
            0x316 if i.rm_is_reg => {
                self.xget(r);
                if i.osz == 8 {
                    self.c.simd(29);
                    self.c.bytes(&[i.imm as u8 & 1]);
                } else {
                    self.c.simd(27);
                    self.c.bytes(&[i.imm as u8 & 3]);
                    self.c.op(I64_EXT_U);
                }
                self.rset(i, i.rm, 8);
            }
            _ => return false,
        }
        true
    }
}
