//! Discovers the control-flow graph of a compilation region and orders it for structured
//! code generation.

use crate::cpu::Cpu;
use crate::decode::*;
use crate::mem::PAGE;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

const MAX_INSNS: usize = 700;
const MAX_BLOCKS: usize = 140;
/// Calls are not inlined by default: measured on bash, awk and xz it cut region crossings by
/// more than half but ran slower, since every crossing then saves and reloads the registers
/// of all the merged functions, and V8 takes far longer to optimise the larger bodies.
const MAX_INLINE_DEPTH: u32 = 0;

/// Destinations of an indirect jump that can stay in the region.
pub const WAYS: usize = 16;

/// What the interpreter has seen of the code, by physical address.
#[derive(Default)]
pub struct History {
    /// Blocks that have run.
    pub ran: HashSet<u64>,
    /// Where indirect jumps went, and how often.
    pub jumps: HashMap<u64, Vec<(u64, u32)>>,
}

/// A code address within one inlined activation. Context 0 is the region's own function.
pub type Key = (u32, u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Term {
    /// Continue at this address. After a direct call the return address is pushed first.
    Goto(Key),
    /// Conditional branch: condition code, taken, not taken.
    Cond(u8, Key, Key),
    /// The final instruction computes the next address; if it is this one, stay in the region.
    Expect(Key),
    /// The same with several candidates, most frequent first; unused places are 0.
    Switch(u32, [u64; WAYS]),
    /// Control leaves through the final instruction.
    Leave,
}

pub struct Block {
    pub key: Key,
    /// Instructions with their addresses. A Goto/Cond jump instruction is not included.
    pub insns: Vec<(u64, Insn)>,
    pub term: Term,
}

struct Context {
    parent: u32,
    depth: u32,
    /// Where an inlined activation returns to, and its entry point.
    ret: u64,
    entry: u64,
}

pub struct Region {
    pub blocks: Vec<Block>,
    pub index: HashMap<Key, usize>,
    /// Reverse postorder number of each block; `order[rpo]` is the block.
    pub rpo: Vec<usize>,
    pub order: Vec<usize>,
    pub idom: Vec<usize>,
    pub loop_head: Vec<bool>,
    pub merge: Vec<bool>,
    /// Virtual page, physical page and content generation the code was read from.
    pub pages: Vec<(u64, u64, u32)>,
}

impl Block {
    pub fn succs(&self) -> impl Iterator<Item = Key> {
        match self.term {
            Term::Goto(a) | Term::Expect(a) => vec![a],
            Term::Cond(_, a, b) => vec![a, b],
            Term::Switch(ctx, to) => to.iter().filter(|t| **t != 0).map(|t| (ctx, *t)).collect(),
            Term::Leave => vec![],
        }
        .into_iter()
    }
}

fn fetch(c: &mut Cpu, pages: &mut Vec<(u64, u64, u32)>, va: u64) -> Option<Insn> {
    let mut buf = [0u8; 15];
    let mut n = 0;
    while n < 15 {
        let at = va.wrapping_add(n as u64);
        let page = at & !(PAGE - 1);
        let pa = match pages.iter().find(|p| p.0 == page) {
            Some(p) => p.1,
            None => {
                let user = c.user();
                // A fault here only ends the region; it is raised if execution gets there.
                let cr2 = c.cr2;
                let pa = c.walk(page, crate::mmu::EX, user);
                c.cr2 = cr2;
                let pa = pa.ok().filter(|p| *p < c.mem.size)?;
                pages.push((page, pa, c.mem.page_gen[(pa / PAGE) as usize]));
                pa
            }
        };
        let off = (at % PAGE) as usize;
        let k = (15 - n).min(PAGE as usize - off);
        buf[n..n + k].copy_from_slice(c.mem.slice(pa + off as u64, k)?);
        n += k;
        match decode(&buf[..n]) {
            Ok(i) => return Some(i),
            Err(DecodeError::NeedMore) => {}
            Err(DecodeError::Invalid) => return None,
        }
    }
    None
}

struct Finder<'a> {
    c: &'a mut Cpu,
    pages: Vec<(u64, u64, u32)>,
    ctxs: Vec<Context>,
    /// Inlined activation started by the call at each site.
    calls: HashMap<Key, u32>,
    code: HashMap<u64, Insn>,
    history: &'a History,
}

impl Finder<'_> {
    fn fetch(&mut self, va: u64) -> Option<Insn> {
        if let Some(i) = self.code.get(&va) {
            return Some(*i);
        }
        let i = fetch(self.c, &mut self.pages, va)?;
        self.code.insert(va, i);
        Some(i)
    }

    fn phys(&mut self, va: u64) -> Option<u64> {
        let page = va & !(PAGE - 1);
        let pa = match self.pages.iter().find(|p| p.0 == page) {
            Some(p) => p.1,
            None => {
                let (user, cr2) = (self.c.user(), self.c.cr2);
                let pa = self.c.walk(page, crate::mmu::EX, user);
                self.c.cr2 = cr2;
                pa.ok()?
            }
        };
        Some(pa | va % PAGE)
    }
    /// Whether the block at `va` has ever run, as far as is known.
    fn has_run(&mut self, va: u64) -> bool {
        self.phys(va).is_some_and(|pa| self.history.ran.contains(&pa))
    }
    /// Recorded destinations of the indirect jump at `at`.
    fn switch(&mut self, at: Key) -> Option<Term> {
        let pa = self.phys(at.1)?;
        let mut seen = self.history.jumps.get(&pa)?.clone();
        seen.sort_by_key(|s| std::cmp::Reverse(s.1));
        let mut to = [0; WAYS];
        to.iter_mut().zip(seen).for_each(|(t, s)| *t = s.0);
        Some(Term::Switch(at.0, to))
    }

    /// Current value of the pointer an indirect jump or call reads from a fixed address,
    /// as with PLT stubs and GOT calls.
    fn predict(&mut self, i: &Insn, next: u64) -> Option<u64> {
        if i.rm_is_reg || i.base != RIP || i.index != NOREG || i.seg != SEG_NONE {
            return None;
        }
        let va = next.wrapping_add(i.disp as u64);
        if va % PAGE > PAGE - 8 {
            return None;
        }
        let (user, cr2) = (self.c.user(), self.c.cr2);
        let pa = self.c.walk(va, crate::mmu::RD, user);
        self.c.cr2 = cr2;
        let pa = pa.ok().filter(|p| *p < self.c.mem.size)?;
        Some(self.c.mem.r64(pa))
    }

    /// Context for inlining a call from `site` to `target`, unless too deep or recursive.
    fn inline(&mut self, site: Key, target: u64, ret: u64) -> Option<u32> {
        if let Some(&n) = self.calls.get(&site) {
            return Some(n);
        }
        let depth = self.ctxs[site.0 as usize].depth + 1;
        if depth > MAX_INLINE_DEPTH {
            return None;
        }
        let mut k = site.0;
        loop {
            if self.ctxs[k as usize].entry == target {
                return None;
            }
            if k == 0 {
                break;
            }
            k = self.ctxs[k as usize].parent;
        }
        // Calls to the next instruction and to unreadable code are not worth following.
        if target == ret || self.fetch(target).is_none() {
            return None;
        }
        self.ctxs.push(Context { parent: site.0, depth, ret, entry: target });
        let n = self.ctxs.len() as u32 - 1;
        self.calls.insert(site, n);
        Some(n)
    }

    /// How control leaves instruction `i` at `at`, or None if it just falls through.
    fn term(&mut self, at: Key, i: &Insn) -> Option<Term> {
        let next = at.1.wrapping_add(i.len as u64);
        let to = next.wrapping_add(i.imm as u64);
        Some(match i.op {
            0xe9 | 0xeb => Term::Goto((at.0, to)),
            0x70..=0x7f | 0x180..=0x18f => Term::Cond(i.op as u8 & 15, (at.0, to), (at.0, next)),
            0xe8 => match self.inline(at, to, next) {
                Some(n) => Term::Goto((n, to)),
                None => Term::Leave,
            },
            0xc2 | 0xc3 if at.0 != 0 => {
                let c = &self.ctxs[at.0 as usize];
                Term::Expect((c.parent, c.ret))
            }
            0xff if i.reg & 7 == 4 => match self.predict(i, next) {
                Some(t) if t != at.1 && self.fetch(t).is_some() => Term::Expect((at.0, t)),
                _ => self.switch(at).unwrap_or(Term::Leave),
            },
            0xff if i.reg & 7 == 2 => match self.predict(i, next) {
                Some(t) => match self.inline(at, t, next) {
                    Some(n) => Term::Expect((n, t)),
                    None => Term::Leave,
                },
                None => Term::Leave,
            },
            _ if crate::run::ends_block(i) => Term::Leave,
            _ => return None,
        })
    }
}

/// Whether the emitter handles this jump entirely through the block terminator.
fn is_plain_jump(i: &Insn) -> bool {
    matches!(i.op, 0xe9 | 0xeb | 0x70..=0x7f | 0x180..=0x18f)
}

/// Collect the code reachable from `entry`, leaving out branches that have not been taken so far:
/// most are error paths, and compact code matters more than anything else in the kernel.
pub fn discover(c: &mut Cpu, entry: u64, history: &History) -> Option<Region> {
    let mut f = Finder {
        c,
        pages: vec![],
        ctxs: vec![Context { parent: 0, depth: 0, ret: 0, entry }],
        calls: HashMap::new(),
        code: HashMap::new(),
        history,
    };
    let mut leaders: BTreeMap<Key, ()> = BTreeMap::new();
    let mut seen: HashSet<Key> = HashSet::new();
    let mut terms: HashMap<Key, Term> = HashMap::new();
    // One queue per inline depth: outer code gets the size budget first.
    let mut work: Vec<VecDeque<Key>> = vec![VecDeque::new(); MAX_INLINE_DEPTH as usize + 1];
    work[0].push_back((0, entry));
    while let Some(start) = work.iter_mut().find_map(|q| q.pop_front()) {
        if leaders.contains_key(&start) || leaders.len() >= MAX_BLOCKS {
            continue;
        }
        leaders.insert(start, ());
        let mut at = start;
        while seen.len() < MAX_INSNS && !seen.contains(&at) {
            let Some(i) = f.fetch(at.1) else { break };
            seen.insert(at);
            if let Some(t) = f.term(at, &i) {
                terms.insert(at, t);
                let (ta, tb) = match t {
                    Term::Cond(_, a, b) => (f.has_run(a.1), f.has_run(b.1)),
                    _ => (true, true),
                };
                let mut push = |k: Key| work[f.ctxs[k.0 as usize].depth as usize].push_back(k);
                match t {
                    Term::Goto(a) | Term::Expect(a) => push(a),
                    Term::Cond(_, a, b) => {
                        if tb || !ta {
                            push(b);
                        }
                        if ta || !tb {
                            push(a);
                        }
                    }
                    Term::Switch(ctx, to) => to.iter().filter(|t| **t != 0).for_each(|t| push((ctx, *t))),
                    Term::Leave => {}
                }
                break;
            }
            at.1 = at.1.wrapping_add(i.len as u64);
        }
    }
    seen.get(&(0, entry))?;
    let mut blocks = vec![];
    let mut index = HashMap::new();
    for &start in leaders.keys() {
        let mut insns = vec![];
        let mut at = start;
        let term = loop {
            if !seen.contains(&at) || (at != start && leaders.contains_key(&at)) {
                break Term::Goto(at);
            }
            let i = f.code[&at.1];
            let t = terms.get(&at);
            if t.is_none() || !is_plain_jump(&i) {
                insns.push((at.1, i));
            }
            if let Some(t) = t {
                break *t;
            }
            at.1 = at.1.wrapping_add(i.len as u64);
        };
        // A leader whose first instruction was never decoded is simply an exit.
        if insns.is_empty() && term == Term::Goto(start) {
            continue;
        }
        index.insert(start, blocks.len());
        blocks.push(Block { key: start, insns, term });
    }
    let e = *index.get(&(0, entry))?;
    let mut r = Region {
        rpo: vec![usize::MAX; blocks.len()],
        idom: vec![usize::MAX; blocks.len()],
        loop_head: vec![false; blocks.len()],
        merge: vec![false; blocks.len()],
        order: vec![],
        blocks,
        index,
        pages: f.pages,
    };
    r.analyse(e);
    Some(r)
}

impl Region {
    pub fn target(&self, k: Key) -> Option<usize> {
        self.index.get(&k).copied()
    }
    fn dominates(&self, a: usize, mut b: usize) -> bool {
        while self.rpo[b] > self.rpo[a] {
            b = self.idom[b];
        }
        a == b
    }
    /// Whether the edge stays in the region. Irreducible back edges are cut and re-enter
    /// through the dispatcher instead.
    pub fn internal(&self, from: usize, to: usize) -> bool {
        self.rpo[to] > self.rpo[from] || self.dominates(to, from)
    }

    fn analyse(&mut self, entry: usize) {
        // Iterative depth-first search for a postorder.
        let n = self.blocks.len();
        let succ: Vec<Vec<usize>> =
            self.blocks.iter().map(|b| b.succs().filter_map(|s| self.target(s)).collect()).collect();
        let mut seen = vec![false; n];
        let mut post = vec![];
        let mut stack = vec![(entry, 0)];
        seen[entry] = true;
        while let Some((b, k)) = stack.pop() {
            if let Some(&s) = succ[b].get(k) {
                stack.push((b, k + 1));
                if !seen[s] {
                    seen[s] = true;
                    stack.push((s, 0));
                }
            } else {
                post.push(b);
            }
        }
        post.reverse();
        for (k, &b) in post.iter().enumerate() {
            self.rpo[b] = k;
        }
        self.order = post;
        let mut pred = vec![vec![]; n];
        for &b in &self.order {
            for &s in &succ[b] {
                pred[s].push(b);
            }
        }
        self.idom[entry] = entry;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &self.order[1..] {
                let mut d = usize::MAX;
                for &p in pred[b].iter().filter(|&&p| self.idom[p] != usize::MAX) {
                    if d == usize::MAX {
                        d = p;
                        continue;
                    }
                    let mut q = p;
                    while d != q {
                        while self.rpo[d] > self.rpo[q] {
                            d = self.idom[d];
                        }
                        while self.rpo[q] > self.rpo[d] {
                            q = self.idom[q];
                        }
                    }
                }
                if self.idom[b] != d {
                    self.idom[b] = d;
                    changed = true;
                }
            }
        }
        for &b in &self.order {
            let fwd = pred[b].iter().filter(|&&p| self.rpo[p] < self.rpo[b]).count();
            self.merge[b] = fwd > 1;
            self.loop_head[b] =
                pred[b].iter().any(|&p| self.rpo[p] >= self.rpo[b] && self.dominates(b, p));
        }
    }
}
