//! Discovers the control-flow graph of a compilation region and orders it for structured
//! code generation.

use crate::cpu::Cpu;
use crate::decode::*;
use crate::mem::PAGE;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

const MAX_INSNS: usize = 700;
const MAX_BLOCKS: usize = 140;
/// Calls in programs are not inlined: measured on bash, awk and xz it cut region crossings by
/// more than half but ran slower, since every crossing then saves and reloads the registers
/// of all the merged functions, and V8 takes far longer to optimise the larger bodies.
const INLINE_USER: u32 = 0;
/// Kernel functions are small, and even smaller without the branches that never run.
const INLINE_KERNEL: u32 = 2;

/// Destinations of an indirect jump that can stay in the region.
pub const WAYS: usize = 16;
/// Limits on instructions, blocks, inlined calls and jump targets. More of everything makes the
/// kernel slightly faster but tripled the code generated while it starts, and the time for that.
/// It pays where all system calls come in: a simple one then stays in one region.
const LIMITS: (usize, usize, u32, usize) = (MAX_INSNS, MAX_BLOCKS, INLINE_KERNEL, WAYS);
const LIMITS_SYSCALL: (usize, usize, u32, usize) = (3600, 800, 4, 12);
/// Larger functions are shared by their callers instead of being copied into them, counting only
/// what has run.
const MAX_CALLEE: usize = 48;
/// Longest jump table looked at.
const TABLE: u64 = 600;

/// What the interpreter has seen of the code, by physical address.
#[derive(Default)]
pub struct History {
    /// Blocks that have run, in the kernel and in programs.
    pub ran: [HashSet<u64>; 2],
    /// Where indirect jumps went, and how often.
    /// Also kept apart for the kernel and programs.
    pub jumps: [HashMap<u64, Vec<(u64, u32)>>; 2],
    /// The lowest numbered kernel area each memory operand of the kernel was in, or `AREAS`.
    pub areas: HashMap<u64, u8>,
    /// Kernel instructions that have run on a stack outside RAM: the kernel's way in and out.
    pub odd_stack: HashSet<u64>,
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
    /// Call a function outside the region, then go on at the return address.
    Call(Key),
    /// Start of a region with several entries: go to the one asked for.
    Enter,
    /// Control leaves through the final instruction.
    Leave,
}

pub struct Block {
    pub key: Key,
    /// Instructions with their addresses. A Goto/Cond jump instruction is not included.
    pub insns: Vec<(u64, Insn)>,
    pub term: Term,
    /// Destinations of `Term::Enter`.
    pub entries: Vec<Key>,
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
    /// Addresses where the region can be entered, by entry number. Besides the start these are
    /// return addresses, so that a function is not compiled again from each of its calls on.
    pub entries: Vec<u64>,
    /// Physical addresses of jump table targets left out, each with that of the jump.
    pub cuts: Vec<(u64, u64)>,
    /// Functions that replace all arithmetic flags before reading any.
    pub quiet: HashSet<u64>,
}

impl Block {
    pub fn succs(&self) -> impl Iterator<Item = Key> {
        match self.term {
            Term::Goto(a) | Term::Expect(a) | Term::Call(a) => vec![a],
            Term::Cond(_, a, b) => vec![a, b],
            Term::Switch(ctx, to) => to.iter().filter(|t| **t != 0).map(|t| (ctx, *t)).collect(),
            Term::Enter => self.entries.clone(),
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
    max_depth: u32,
    max_ways: usize,
    /// Largest function to inline, and the sizes found so far.
    max_callee: usize,
    sizes: HashMap<u64, usize>,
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
    /// Whether the code at `at` replaces all arithmetic flags before reading any or branching.
    fn replaces_flags(&mut self, mut at: u64) -> bool {
        let mut replaced = 0;
        for _ in 0..24 {
            let Some(i) = self.fetch(at) else { return false };
            let (read, written) = crate::jit::flag_effect(&i);
            if read & !replaced != 0 {
                return false;
            }
            replaced |= written;
            if replaced == crate::jit::L_ALL {
                return true;
            }
            at = at.wrapping_add(i.len as u64);
            match i.op {
                0xe9 | 0xeb => at = at.wrapping_add(i.imm as u64),
                _ if crate::run::ends_block(&i) => return false,
                _ => {}
            }
        }
        false
    }
    /// Whether the block at `va` has ever run, as far as is known.
    fn has_run(&mut self, va: u64) -> bool {
        let user = self.c.user() as usize;
        self.phys(va).is_some_and(|pa| self.history.ran[user].contains(&pa))
    }
    /// Recorded destinations of the indirect jump at `at`.
    fn switch(&mut self, at: Key) -> Option<Term> {
        let pa = self.phys(at.1)?;
        let mut seen = self.history.jumps[self.c.user() as usize].get(&pa)?.clone();
        seen.sort_by_key(|s| std::cmp::Reverse(s.1));
        let mut to = [0; WAYS];
        to.iter_mut().take(self.max_ways).zip(seen).for_each(|(t, s)| *t = s.0);
        Some(Term::Switch(at.0, to))
    }

    /// The targets in the jump table used at `at`, except for the `known` ones.
    fn table_cuts(&mut self, at: u64, i: &Insn, known: &[u64; WAYS], cuts: &mut Vec<(u64, u64)>) {
        if i.base != NOREG || i.index == NOREG || i.scale != 3 || i.seg != SEG_NONE || i.addr32 {
            return;
        }
        let Some(site) = self.phys(at) else { return };
        for k in 0..TABLE {
            let entry = (i.disp as u64).wrapping_add(k * 8);
            let cr2 = self.c.cr2;
            let to = self.c.ld(entry, 8);
            self.c.cr2 = cr2;
            // The end of the table is not known, but what follows rarely points close by.
            let Some(to) = to.ok().filter(|to| to.abs_diff(at) < 1 << 14) else { break };
            if !known.contains(&to) {
                cuts.extend(self.phys(to).map(|pa| (pa, site)));
            }
        }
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

    /// Instructions of the function at `entry` that are on paths taken so far, without those of
    /// the functions it calls. Stops counting soon after `max_callee`.
    fn size(&mut self, entry: u64) -> usize {
        if self.max_callee == usize::MAX {
            return 0;
        }
        if let Some(&n) = self.sizes.get(&entry) {
            return n;
        }
        // The region must not come to depend on code that is only looked at.
        let pages = self.pages.len();
        let code = std::mem::take(&mut self.code);
        let (mut seen, mut work) = (HashSet::new(), vec![entry]);
        while let Some(mut at) = work.pop() {
            while seen.len() <= self.max_callee && seen.insert(at) {
                let Some(i) = self.fetch(at) else { break };
                let next = at.wrapping_add(i.len as u64);
                let to = next.wrapping_add(i.imm as u64);
                match i.op {
                    0xe9 | 0xeb => work.push(to),
                    0x70..=0x7f | 0x180..=0x18f => {
                        let (a, b) = (self.has_run(to), self.has_run(next));
                        work.extend([(a || !b).then_some(to), (b || !a).then_some(next)].into_iter().flatten());
                    }
                    0xe8 => work.push(next),
                    0xff if i.reg & 7 == 2 => work.push(next),
                    _ if crate::run::ends_block(&i) => {}
                    _ => {
                        at = next;
                        continue;
                    }
                }
                break;
            }
        }
        self.pages.truncate(pages);
        self.code = code;
        self.sizes.insert(entry, seen.len());
        seen.len()
    }

    /// Context for inlining a call from `site` to `target`, unless too deep or recursive.
    fn inline(&mut self, site: Key, target: u64, ret: u64) -> Option<u32> {
        if let Some(&n) = self.calls.get(&site) {
            return Some(n);
        }
        let depth = self.ctxs[site.0 as usize].depth + 1;
        if depth > self.max_depth || !self.has_run(target) {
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
        if target == ret || self.size(target) > self.max_callee || self.fetch(target).is_none() {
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
                None => Term::Call((at.0, next)),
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
                    None => Term::Call((at.0, next)),
                },
                None => Term::Call((at.0, next)),
            },
            _ if crate::run::ends_block(i) => Term::Leave,
            _ => return None,
        })
    }
}

const ENTER: Key = (u32::MAX, 0);

/// Whether the emitter handles this jump entirely through the block terminator.
fn is_plain_jump(i: &Insn) -> bool {
    matches!(i.op, 0xe9 | 0xeb | 0x70..=0x7f | 0x180..=0x18f)
}

/// Collect the code reachable from `entry`, leaving out branches that have not been taken so far:
/// most are error paths, and compact code matters more than anything else in the kernel.
pub fn discover(c: &mut Cpu, entry: u64, history: &History) -> Option<Region> {
    let limits = if !c.user() && entry == c.lstar { LIMITS_SYSCALL } else { LIMITS };
    let (max_insns, max_blocks, max_depth, max_ways) = limits;
    let max_depth = if c.user() { INLINE_USER } else { max_depth };
    let (user, lstar) = (c.user(), c.lstar);
    let mut f = Finder {
        c,
        pages: vec![],
        ctxs: vec![Context { parent: 0, depth: 0, ret: 0, entry }],
        calls: HashMap::new(),
        code: HashMap::new(),
        history,
        max_depth,
        max_ways,
        max_callee: if !user && entry != lstar { MAX_CALLEE } else { usize::MAX },
        sizes: HashMap::new(),
    };
    let mut leaders: BTreeMap<Key, ()> = BTreeMap::new();
    let mut seen: HashSet<Key> = HashSet::new();
    let mut terms: HashMap<Key, Term> = HashMap::new();
    let mut entries = vec![(0, entry)];
    let mut cuts = vec![];
    // One queue per inline depth: outer code gets the size budget first.
    let mut work: Vec<VecDeque<Key>> = vec![VecDeque::new(); max_depth as usize + 1];
    work[0].push_back((0, entry));
    while let Some(start) = work.iter_mut().find_map(|q| q.pop_front()) {
        if leaders.contains_key(&start) || leaders.len() >= max_blocks {
            continue;
        }
        leaders.insert(start, ());
        let mut at = start;
        while seen.len() < max_insns && !seen.contains(&at) {
            let Some(i) = f.fetch(at.1) else { break };
            seen.insert(at);
            if let Some(t) = f.term(at, &i) {
                terms.insert(at, t);
                let returns = matches!(i.op, 0xe8 | 0x105) || i.op == 0xff && i.reg & 7 == 2;
                let back = (at.0, at.1.wrapping_add(i.len as u64));
                let back = (matches!(t, Term::Leave | Term::Call(_)) && returns && at.0 == 0 && !f.c.user() && f.has_run(back.1)).then_some(back);
                let (ta, tb) = match t {
                    Term::Cond(_, a, b) => (f.has_run(a.1), f.has_run(b.1)),
                    _ => (true, true),
                };
                let ran = matches!(t, Term::Call(a) if f.has_run(a.1));
                if let Term::Switch(_, known) = t {
                    f.table_cuts(at.1, &i, &known, &mut cuts);
                }
                let mut push = |k: Key| work[f.ctxs[k.0 as usize].depth as usize].push_back(k);
                match t {
                    Term::Goto(a) | Term::Expect(a) => push(a),
                    Term::Call(a) if ran => push(a),
                    Term::Call(_) => {}
                    Term::Cond(_, a, b) => {
                        if tb || !ta {
                            push(b);
                        }
                        if ta || !tb {
                            push(a);
                        }
                    }
                    Term::Switch(ctx, to) => to.iter().filter(|t| **t != 0).for_each(|t| push((ctx, *t))),
                    Term::Leave | Term::Enter => {}
                }
                if let Some(back) = back {
                    push(back);
                    if !entries.contains(&back) {
                        entries.push(back);
                    }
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
        blocks.push(Block { key: start, insns, term, entries: vec![] });
    }
    let e = *index.get(&(0, entry))?;
    entries.retain(|k| index.contains_key(k));
    let mut quiet = HashSet::new();
    for b in &blocks {
        if let (Term::Call(_), Some((at, i))) = (b.term, b.insns.last()) {
            let to = at.wrapping_add(i.len as u64).wrapping_add(i.imm as u64);
            if i.op == 0xe8 && !quiet.contains(&to) && f.replaces_flags(to) {
                quiet.insert(to);
            }
        }
    }
    let mut r = Region {
        rpo: vec![],
        idom: vec![],
        loop_head: vec![],
        merge: vec![],
        order: vec![],
        blocks,
        index,
        pages: f.pages,
        entries: vec![],
        cuts,
        quiet,
    };
    loop {
        if entries.len() == 1 {
            r.analyse(e);
        } else {
            if r.blocks.last().unwrap().term != Term::Enter {
                r.blocks.push(Block { key: ENTER, insns: vec![], term: Term::Enter, entries: vec![] });
            }
            let root = r.blocks.len() - 1;
            r.blocks[root].entries = entries.clone();
            r.analyse(root);
        }
        // Edges that structured code cannot follow go through the dispatcher, so what they
        // lead to must be an entry.
        let n = entries.len();
        for &b in &r.order {
            for k in r.blocks[b].succs() {
                if r.target(k).is_some_and(|t| !r.internal(b, t)) && !entries.contains(&k) {
                    entries.push(k);
                }
            }
        }
        if entries.len() == n {
            break;
        }
    }
    r.entries = entries.iter().map(|k| k.1).collect();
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
        self.rpo = vec![usize::MAX; n];
        self.idom = vec![usize::MAX; n];
        self.loop_head = vec![false; n];
        self.merge = vec![false; n];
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
            // Entries are reached by a jump table, which needs a label for each.
            self.merge[b] = fwd > 1 || pred[b].iter().any(|&p| self.blocks[p].term == Term::Enter);
            self.loop_head[b] =
                pred[b].iter().any(|&p| self.rpo[p] >= self.rpo[b] && self.dominates(b, p));
        }
    }
}
