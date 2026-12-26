//! Interpreter run loop with a cache of decoded basic blocks keyed by physical address.

use crate::cpu::*;
use crate::decode::*;
use crate::flags::*;
use crate::jit::*;
use crate::mem::PAGE;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

/// Multiplicative hash for the region table, which is consulted on every lookup miss.
#[derive(Default)]
struct FastHash(u64);
impl Hasher for FastHash {
    fn finish(&self) -> u64 {
        self.0 ^ self.0 >> 32
    }
    fn write(&mut self, bytes: &[u8]) {
        bytes.iter().for_each(|b| self.write_u64(*b as u64));
    }
    fn write_u8(&mut self, v: u8) {
        self.write_u64(v as u64);
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

const CACHE: usize = 1 << 15;
const MAX_BLOCK: usize = 64;

struct Slot {
    pa: u64,
    gen: u32,
    /// Interpreted executions, until the block is hot enough to compile.
    heat: u32,
    code: Box<[Insn]>,
}

/// Interpreted executions of a block before it is compiled.
const HOT: u32 = 40;
const FUEL: i32 = 5000;
/// How often a region may be compiled again to include targets of a jump table that became hot
/// later, such as system calls. For ordinary branches this only made more code.
const AGAIN: u32 = 32;

/// Regions that share a wasm module. Every module costs the browser time and address space
/// beyond its code (Firefox runs out after some 12,000), so regions wait for company, but not
/// for long if they keep running in the interpreter.
const BATCH: usize = 16;
/// Start over with an empty code cache beyond this much generated code, or this many modules.
const MAX_CODE: u64 = 256 << 20;
const MAX_MODULES: u32 = 6000;

type RegionKey = (u64, u64, bool); // physical entry address, RIP, privilege

/// A region waiting to be loaded.
struct Pending {
    key: RegionKey,
    /// Addresses of the blocks it covers.
    covers: Vec<u64>,
    /// How often one of them became hot in the meantime.
    hits: u32,
    func: crate::wasm::Code,
    pages: Vec<(u64, u64, u32)>,
    keep: Vec<Box<Insn>>,
    /// Physical address and RIP of every entry.
    entries: Vec<(u64, u64)>,
    cuts: Vec<(u64, u64)>,
    /// An earlier version of the region is to be dropped.
    again: bool,
}

struct Compiled {
    func: u32,
    pages: Vec<(u64, u64, u32)>,
    /// Instructions the generated code refers to by address.
    _keep: Vec<Box<Insn>>,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct Stats {
    pub regions: u32,
    pub modules: u32,
    pub discards: u32,
    pub renewals: u32,
    pub wasm_bytes: u64,
    pub compile_ns: u64,
    pub entries: u64,
    pub interpreted_blocks: u64,
}

/// The jump cache entries of one address space, to be put back when it runs again: switching
/// clears the user half, since page tables may have changed meanwhile.
#[derive(Default, Clone)]
struct Space {
    cr3: u64,
    /// Virtual and physical address and generation of the pages the entries depend on.
    pages: Vec<(u64, u64, u32)>,
    /// RIP, function, entry, and a bit for each page.
    jumps: Vec<(u64, u32, u32, u64)>,
    /// The working set: those of `jumps` asked for lately. Only they are put back at once.
    active: Vec<u16>,
    /// How often this was put back, and the pages checked the last time.
    turns: u32,
    checked: u64,
}
impl Space {
    /// Find an entry that was not put back, and make it part of the working set.
    fn wanted(&mut self, rip: u64) -> Option<(u64, u32, u32, u64)> {
        let k = self.jumps.iter().position(|j| j.0 == rip)?;
        if !self.active.contains(&(k as u16)) {
            self.active.push(k as u16);
        }
        Some(self.jumps[k])
    }
    fn add(&mut self, rip: u64, func: u32, entry: u32, pages: &[(u64, u64, u32)]) {
        let mut mask = 0;
        for p in pages {
            let k = self.pages.iter().position(|q| q == p).unwrap_or(self.pages.len());
            if k == 64 {
                return;
            }
            if k == self.pages.len() {
                self.pages.push(*p);
            }
            mask |= 1 << k;
        }
        if self.jumps.len() < MAX_JUMPS && !self.jumps.iter().any(|j| j.0 == rip && j.1 == func) {
            self.active.push(self.jumps.len() as u16);
            self.jumps.push((rip, func, entry, mask));
            self.checked |= mask;
        }
    }
}
/// Compile the kernel afresh once this many regions of it were compiled and the guest has then been busy this long
/// (ns) with little to compile; each region compiled counts against that time.
const RENEW: u32 = 500;
const SETTLED: u64 = 500_000_000;
const UNSETTLED: u64 = 10_000_000;
const SPACES: usize = 8;
const MAX_JUMPS: usize = 512;
/// Turns of an address space after which its working set is found afresh.
const TURNS: u32 = 64;

pub struct BlockCache {
    /// Most recently used first; the first is the current one since `epoch`.
    spaces: Vec<Space>,
    epoch: u32,
    slots: Vec<Option<Slot>>,
    /// Heat of blocks that lost their slot to another, by address and page generation.
    evicted: HashMap<(u64, u32), u32>,
    /// Compiled regions by entry physical address, RIP and privilege. Several versions can
    /// coexist when the same entry has been seen with different code behind it.
    /// Each comes with the entry's number.
    regions: HashMap<RegionKey, Vec<(std::rc::Rc<Compiled>, u32)>, BuildHasherDefault<FastHash>>,
    pending: Vec<Pending>,
    history: crate::region::History,
    /// Regions by the jump table targets they left out, with the address of the jump, and how
    /// often each was compiled again.
    cuts: HashMap<u64, Vec<(RegionKey, u64)>>,
    again: HashMap<RegionKey, u32>,
    /// Bytes and modules loaded since the cache was last emptied.
    loaded: (u64, u32),
    /// Regions compiled since starting over, and the ns the guest has been busy without
    /// compiling much.
    added: u32,
    settled: u64,
    /// How many must be added before the next time: as many as were compiled in `total` before.
    /// Compiling the kernel afresh adds hundreds by itself, and must not lead to doing it again.
    enough: u32,
    total: u32,
    pub stats: Stats,
    last_status: i32,
    /// Profiling only: how often the dispatcher entered compiled code at each RIP, and the
    /// status that had returned control to it.
    pub entry_rips: HashMap<(u64, i32), u64>,
}

impl BlockCache {
    pub fn new() -> Self {
        BlockCache {
            slots: (0..CACHE).map(|_| None).collect(),
            spaces: Vec::new(),
            epoch: 0,
            evicted: HashMap::new(),
            regions: HashMap::default(),
            pending: Vec::new(),
            history: Default::default(),
            cuts: HashMap::new(),
            again: HashMap::new(),
            loaded: (0, 0),
            added: 0,
            settled: 0,
            enough: RENEW,
            total: 0,
            stats: Stats::default(),
            last_status: 0,
            entry_rips: HashMap::new(),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Stop {
    Budget,
    Halted,
}

/// Whether control may leave the straight line after this instruction, or later instructions
/// must be refetched or see a pending interrupt.
pub fn ends_block(i: &Insn) -> bool {
    let op = i.op as u8;
    match i.op >> 8 {
        0 => matches!(op, 0x70..=0x7f | 0x8e | 0x9d | 0xc2 | 0xc3 | 0xca..=0xcf | 0xe0..=0xe3
            | 0xe8..=0xeb | 0xf1 | 0xf4) || (op == 0xff && matches!(i.reg & 7, 2..=5)),
        1 => matches!(op, 0x05 | 0x07 | 0x0b | 0x22 | 0x80..=0x8f | 0xb9 | 0xff)
            || (op == 1 && !i.rm_is_reg && i.reg & 7 == 7),
        _ => false,
    }
}

impl Cpu {
    fn decode_block(&mut self, pa: u64) -> Box<[Insn]> {
        let mut v = Vec::with_capacity(16);
        let page = pa & !(PAGE - 1);
        let Some(bytes) = self.mem.slice(page, PAGE as usize) else { return v.into() };
        let mut off = (pa - page) as usize;
        let mut after_sti = false;
        while v.len() < MAX_BLOCK {
            let Ok(i) = decode(&bytes[off..]) else { break };
            off += i.len as usize;
            v.push(i);
            if ends_block(&i) || after_sti {
                break;
            }
            after_sti = i.op == 0xfb;
        }
        v.into()
    }

    /// Fetch and run one instruction that straddles a page or is invalid.
    #[cold]
    fn step_uncached(&mut self) -> Res<()> {
        let start = self.rip;
        let mut buf = [0u8; 15];
        let mut n = 0;
        loop {
            match decode(&buf[..n]) {
                Ok(i) => {
                    self.rip = start.wrapping_add(i.len as u64);
                    return self.exec(&i).inspect_err(|_| self.rip = start);
                }
                Err(DecodeError::Invalid) => return Err(Exc::UD),
                Err(DecodeError::NeedMore) => {
                    let pa = self.fetch_pa(start.wrapping_add(n as u64))?;
                    buf[n] = self.mem.r8(pa);
                    n += 1;
                }
            }
        }
    }

    /// Deliver an exception, escalating to a double fault when delivery itself faults.
    pub fn raise(&mut self, e: Exc) {
        let Err(e2) = self.deliver(e, false) else { return };
        let contributory = |v: u8| matches!(v, 0 | 10..=13);
        let double = (e.vec == PF_VEC && (e2.vec == PF_VEC || contributory(e2.vec)))
            || (contributory(e.vec) && contributory(e2.vec));
        let next = if double { Exc { vec: 8, err: Some(0) } } else { e2 };
        if let Err(e3) = self.deliver(next, false) {
            panic!("triple fault: {e:?} -> {e2:?} -> {e3:?}\n{}", self.dump());
        }
    }

    /// Take a pending interrupt if the CPU can accept one now. Returns whether it did.
    pub fn take_irq(&mut self) -> bool {
        if self.rflags & IF == 0 || self.shadow {
            return false;
        }
        match self.bus.irq_ack() {
            Some(vec) => {
                self.halted = false;
                self.raise(Exc { vec, err: None });
                true
            }
            None => false,
        }
    }

    /// Interpret one basic block. `compiled`: only because compiled code could not go on here,
    /// so there is no point in compiling it again.
    #[inline]
    pub fn step_block(&mut self, cache: &mut BlockCache, compiled: bool) {
        self.shadow = false;
        let user = self.user();
        let pa = match self.fetch_pa(self.rip) {
            Ok(pa) => pa,
            Err(e) => return self.raise(e),
        };
        let slot = &mut cache.slots[(pa ^ pa >> 15) as usize % CACHE];
        let pfn = (pa / PAGE) as usize;
        let gen = self.mem.page_gen.get(pfn).copied().unwrap_or(0);
        if !matches!(slot, Some(s) if s.pa == pa && s.gen == gen) {
            let code = self.decode_block(pa);
            if !code.is_empty() && self.mem.mark_code(pfn) {
                self.tlb.flush_writes();
            }
            cache.history.ran[user as usize].insert(pa);
            // Blocks that keep evicting each other must get hot all the same.
            let heat = cache.evicted.remove(&(pa, gen)).unwrap_or(0);
            if let Some(old) = slot.replace(Slot { pa, gen, heat, code }) {
                if old.heat != 0 && old.pa != pa {
                    cache.evicted.insert((old.pa, old.gen), old.heat);
                }
            }
        }
        let slot = slot.as_mut().unwrap();
        slot.heat += !compiled as u32;
        if slot.heat == HOT && self.compile.is_some() && !compiled {
            // Start over: the same code may turn hot again at another virtual address.
            slot.heat = 0;
            return self.compile_region(cache, pa);
        }
        cache.stats.interpreted_blocks += 1;
        let code = &slot.code;
        if helpers::PROFILE && self.compile.is_none() {
            // Without the compiler: instructions run in each block.
            *cache.entry_rips.entry((self.rip, 0)).or_default() += code.len() as u64;
        }
        if code.is_empty() {
            if let Err(e) = self.step_uncached() {
                self.raise(e);
            }
            return;
        }
        let mut start = 0;
        let kernel = self.compile.is_some() && !self.user();
        for i in code.iter() {
            start = self.rip;
            if kernel {
                let at = pa & !(PAGE - 1) | start % PAGE;
                if i.has_mem() {
                    let area = Cpu::area_of(self.ea(i)) as u8;
                    let known = cache.history.areas.entry(at).or_insert(area);
                    *known = area.min(*known);
                }
                if Cpu::area_of(self.regs[4]) == crate::mmu::AREAS {
                    cache.history.odd_stack.insert(at);
                }
            }
            self.rip = start.wrapping_add(i.len as u64);
            if let Err(e) = self.exec(i) {
                self.rip = start;
                return self.raise(e);
            }
        }
        if matches!(code.last(), Some(i) if i.op == 0xff && i.reg & 7 == 4) {
            let seen = cache.history.jumps[user as usize].entry(pa & !(PAGE - 1) | start % PAGE).or_default();
            if let Some(s) = seen.iter_mut().find(|s| s.0 == self.rip) {
                s.1 += 1;
            } else if seen.len() < 4 * crate::region::WAYS {
                seen.push((self.rip, 1));
            }
        }
    }

    fn compile_region(&mut self, cache: &mut BlockCache, pa: u64) {
        let user = self.user();
        // Low addresses in supervisor mode are the boot identity map; not worth compiling.
        if !user && self.rip >> 63 == 0 {
            return;
        }
        let rip = self.rip;
        for (key, site) in cache.cuts.remove(&pa).unwrap_or_default() {
            if let Some(seen) = cache.history.jumps[user as usize].get_mut(&site) {
                // The most recent target comes first.
                let top = seen.iter().map(|s| s.1).max().unwrap_or(0) + 1;
                seen.retain(|s| s.0 != rip);
                seen.push((rip, top));
            }
            let n = cache.again.entry(key).or_default();
            if *n < AGAIN && key.2 == user && !cache.pending.iter().any(|p| p.key == key) {
                *n += 1;
                if self.fetch_pa(key.1).is_ok_and(|pa| pa == key.0) {
                    self.compile_entry(cache, key, true);
                }
            }
        }
        let key = (pa, rip, user);
        if let Some(p) = cache.pending.iter_mut().find(|p| p.key.2 == user && p.covers.contains(&rip)) {
            p.hits += 1;
            if p.key == key || p.hits == 4 {
                self.load_regions(cache);
            }
            return;
        }
        self.compile_entry(cache, key, false);
    }

    fn compile_entry(&mut self, cache: &mut BlockCache, key: RegionKey, again: bool) {
        let (pa, rip, user) = key;
        let t0 = self.bus.now_ns();
        let Some(r) = crate::region::discover(self, rip, &cache.history) else { return };
        let mut fresh = false;
        for p in &r.pages {
            fresh |= self.mem.mark_code((p.1 / PAGE) as usize);
        }
        if fresh {
            self.tlb.flush_writes();
        }
        if helpers::PROFILE {
            helpers::event(match cache.regions.get(&(pa, rip, user)) {
                Some(l) if l.iter().all(|c| c.0.pages.iter().any(|&(_, p, g)| self.mem.page_gen[(p / PAGE) as usize] != g)) => 0,
                Some(_) => 1,
                None if cache.regions.keys().any(|k| k.0 == pa && k.2 == user) => 2,
                None if user => 3,
                None => 4,
            });
        }
        let entries = r.entries.iter().map(|&va| {
            let page = r.pages.iter().find(|p| p.0 == va & !(PAGE - 1)).unwrap();
            (page.1 | va % PAGE, va)
        });
        let entries = entries.collect();
        self.find_areas();
        let out = crate::jit::compile(&r, self, user, &cache.history);
        cache.pending.push(Pending {
            key,
            covers: r.blocks.iter().map(|b| b.key.1).collect(),
            hits: 0,
            func: out.func,
            entries,
            pages: r.pages,
            keep: out.keep,
            cuts: r.cuts,
            again,
        });
        cache.stats.compile_ns += self.bus.now_ns() - t0;
        if !user {
            cache.added += 1;
            cache.settled = cache.settled.saturating_sub(UNSETTLED);
        }
        if cache.pending.len() >= BATCH {
            self.load_regions(cache);
        }
    }

    /// Load the waiting regions as one module.
    fn load_regions(&mut self, cache: &mut BlockCache) {
        let t0 = self.bus.now_ns();
        let funcs: Vec<&crate::wasm::Code> = cache.pending.iter().map(|p| &p.func).collect();
        let wasm = crate::jit::link(&funcs);
        let count = funcs.len() as u32;
        let mut first = 0;
        if cache.loaded.0 < MAX_CODE && cache.loaded.1 < MAX_MODULES {
            first = self.compile.unwrap()(&wasm, count);
        }
        if first == 0 {
            return self.discard_all(cache);
        }
        cache.loaded.0 += wasm.len() as u64;
        cache.loaded.1 += 1;
        cache.stats.regions += count;
        cache.stats.modules += 1;
        cache.stats.wasm_bytes += wasm.len() as u64;
        for (p, func) in cache.pending.drain(..).zip(first..) {
            if p.again {
                let old = cache.regions.get(&p.key).and_then(|l| l.iter().rev().find(|e| e.1 == 0)).map(|e| e.0.clone());
                if let Some(old) = old {
                    cache.regions.values_mut().for_each(|l| l.retain(|e| !std::rc::Rc::ptr_eq(&e.0, &old)));
                    cache.spaces.clear();
                    self.flush_regions(!p.key.2, p.key.2);
                }
            }
            for (pa, site) in p.cuts {
                let l = cache.cuts.entry(pa).or_default();
                if !l.contains(&(p.key, site)) {
                    l.push((p.key, site));
                }
            }
            let r = std::rc::Rc::new(Compiled { func, pages: p.pages, _keep: p.keep });
            for (n, (pa, rip)) in p.entries.into_iter().enumerate() {
                let list = cache.regions.entry((pa, rip, p.key.2)).or_default();
                // Prefer code that starts here: it was compiled because this is hot.
                let at = if n == 0 { list.len() } else { 0 };
                list.insert(at, (r.clone(), n as u32));
            }
        }
        cache.stats.compile_ns += self.bus.now_ns() - t0;
    }

    /// Drop all compiled code. Nothing refers to it except these tables. Whatever is still in use
    /// soon gets hot again.
    fn discard_all(&mut self, cache: &mut BlockCache) {
        cache.regions.clear();
        cache.spaces.clear();
        cache.pending.clear();
        cache.cuts.clear();
        cache.again.clear();
        cache.loaded = (0, 0);
        cache.stats.discards += 1;
        cache.added = 0;
        cache.settled = 0;
        self.flush_regions(true, true);
        self.discard.unwrap()();
    }

    /// The guest was busy for `ns`. Regions hold all code that had run when they were compiled, much
    /// of it for work that is long done, such as booting. So when the guest has settled on
    /// something, forget what has run in the kernel and compile it afresh. Programs keep theirs:
    /// it is seldom older than they are, and starting over took them 0.1 to 0.25 s. The
    /// functions dropped here stay loaded until `discard_all`.
    fn renew(&mut self, cache: &mut BlockCache, ns: u64) {
        cache.settled += ns;
        if cache.settled > SETTLED && cache.added > cache.enough {
            cache.history.ran[0].clear();
            cache.history.jumps[0].clear();
            cache.evicted.clear();
            cache.slots.iter_mut().for_each(|s| *s = None);
            cache.regions.retain(|k, _| k.2);
            cache.pending.retain(|p| p.key.2);
            cache.cuts.values_mut().for_each(|l| l.retain(|c| c.0 .2));
            cache.again.retain(|k, _| k.2);
            cache.stats.renewals += 1;
            cache.total += cache.added;
            cache.enough = cache.total;
            cache.added = 0;
            cache.settled = 0;
            self.flush_regions(true, false);
        }
    }

    fn cache_jump(&mut self, rip: u64, func: u32, entry: u32, pages: &[(u64, u64, u32)]) {
        let user = self.sel[CS] & 2 != 0;
        for p in pages {
            self.jc_pages[user as usize].insert(p.0);
        }
        let set = self.jc.half(user);
        let k = jc_slot(rip, user);
        // Two-way: the previous occupant moves to the neighbouring slot.
        if set[k].rip != !0 {
            set[k ^ 1] = set[k];
        }
        set[k] = JumpEnt::new(rip, func, entry);
        self.jc_filled[user as usize].add(k);
        self.jc_filled[user as usize].add(k ^ 1);
    }

    /// Find a compiled region for the current RIP whose code is still mapped and unchanged.
    fn find_region(&mut self, cache: &mut BlockCache) -> Option<(u32, u32)> {
        let (rip, user) = (self.rip, self.user());
        let k = jc_slot(rip, user);
        let set = self.jc.half(user);
        for e in [set[k], set[k ^ 1]] {
            if e.rip == rip {
                return Some((e.func, e.entry));
            }
        }
        let pa = self.fetch_pa(rip).ok()?;
        if user && (cache.epoch != self.jc_epoch || cache.spaces.first().is_none_or(|s| s.cr3 != self.cr3)) {
            self.restore_jumps(cache);
            let set = self.jc.half(true);
            for e in [set[k], set[k ^ 1]] {
                if e.rip == rip {
                    return Some((e.func, e.entry));
                }
            }
        }
        if user {
            let mut space = std::mem::take(&mut cache.spaces[0]);
            let found = space.wanted(rip).filter(|j| self.check_pages(&mut space, j.3));
            cache.spaces[0] = space;
            if let Some((_, func, entry, _)) = found {
                self.cache_jump(rip, func, entry, &[]);
                return Some((func, entry));
            }
        }
        helpers::event(5);
        let list = cache.regions.get(&(pa, rip, user))?;
        helpers::event(6);
        let (r, n) = list.iter().rev().find(|(r, _)| {
            r.pages
                .iter()
                .all(|&(va, pa, gen)| {
                    self.mem.page_gen[(pa / PAGE) as usize] == gen
                        && self.fetch_pa(va).is_ok_and(|p| p == pa)
                })
        })?;
        self.cache_jump(rip, r.func, n << 16, &r.pages);
        if user {
            cache.spaces[0].add(rip, r.func, n << 16, &r.pages);
        }
        Some((r.func, n << 16))
    }

    /// Check that the pages `need` of `space` are still mapped and unchanged, unless that is known.
    fn check_pages(&mut self, space: &mut Space, need: u64) -> bool {
        let cr2 = self.cr2;
        for (k, &(va, pa, gen)) in space.pages.iter().enumerate() {
            if need & !space.checked & 1 << k != 0
                && self.mem.page_gen[(pa / PAGE) as usize] == gen
                && self.fetch_pa(va).is_ok_and(|p| p == pa)
            {
                space.checked |= 1 << k;
                self.jc_pages[1].insert(va);
            }
        }
        self.cr2 = cr2;
        let all = if space.pages.len() == 64 { !0 } else { (1 << space.pages.len()) - 1 };
        need & all & !space.checked == 0
    }

    /// The user half of the jump cache was cleared: put back what this address space, or else
    /// the one before it, last used, as far as the code is still mapped and unchanged.
    fn restore_jumps(&mut self, cache: &mut BlockCache) {
        cache.epoch = self.jc_epoch;
        let known = cache.spaces.iter().position(|s| s.cr3 == self.cr3);
        let mut space = match known {
            Some(k) => cache.spaces.remove(k),
            // After a fork the child runs the same code.
            None => cache.spaces.first().map(|s| Space { cr3: self.cr3, ..s.clone() }).unwrap_or(Space { cr3: self.cr3, ..Default::default() }),
        };
        space.turns += 1;
        if space.turns % TURNS == 0 {
            space.active.clear();
        }
        space.checked = 0;
        let need = space.active.iter().fold(0, |n, k| n | space.jumps[*k as usize].3);
        if !self.check_pages(&mut space, need) {
            // Start over with what is left, or changed pages would pile up.
            self.check_pages(&mut space, !0);
            let old = std::mem::take(&mut space);
            space = Space { cr3: old.cr3, turns: old.turns, ..Default::default() };
            for (n, j) in old.jumps.iter().enumerate() {
                if j.3 & !old.checked == 0 {
                    let pages: Vec<_> = (0..old.pages.len()).filter(|k| j.3 >> k & 1 != 0).map(|k| old.pages[k]).collect();
                    space.add(j.0, j.1, j.2, &pages);
                    if !old.active.contains(&(n as u16)) {
                        space.active.pop();
                    }
                }
            }
        }
        for k in &space.active {
            let (rip, func, entry, _) = space.jumps[*k as usize];
            self.cache_jump(rip, func, entry, &[]);
        }
        cache.spaces.insert(0, space);
        cache.spaces.truncate(SPACES);
    }

    /// Run for up to `blocks` units of work, polling devices every so often.
    pub fn run(&mut self, cache: &mut BlockCache, blocks: u32) -> Stop {
        let mut left = blocks as i32;
        let t0 = if self.compile.is_some() { self.bus.now_ns() } else { 0 };
        loop {
            let mut pending = self.bus.poll();
            if pending && self.take_irq() {
                pending = false;
            }
            if self.halted {
                return Stop::Halted;
            }
            if left <= 0 {
                if self.compile.is_some() {
                    let ns = self.bus.now_ns() - t0;
                    self.renew(cache, ns);
                }
                return Stop::Budget;
            }
            left -= 256;
            let mut credit = FUEL;
            while credit > 0 && !self.halted {
                if pending && self.take_irq() {
                    pending = false;
                }
                self.shadow = false;
                let func = if self.compile.is_none() { None } else { self.find_region(cache) };
                let Some((func, entry)) = func else {
                    self.step_block(cache, false);
                    credit -= 20;
                    continue;
                };
                cache.stats.entries += 1;
                if helpers::PROFILE {
                    let from = (self.rip, cache.last_status);
                    *cache.entry_rips.entry(from).or_default() += 1;
                }
                // Come back soon when an interrupt is waiting for the guest to enable them.
                let fuel = if pending { credit.min(100) } else { credit };
                (self.calls, self.expect) = (0, !0);
                let status = enter(func, fuel | entry as i32, &self.regs);
                credit -= fuel - self.fuel;
                cache.last_status = status;
                credit -= 1;
                if status == ST_FAULT {
                    self.jit_fault = 0;
                    self.raise(self.jit_exc);
                }
                if status == ST_MISS {
                    self.step_block(cache, true);
                    credit -= 20;
                }
            }
        }
    }

    pub fn dump(&self) -> String {
        let mut s = format!(
            "rip={:016x} cs={:x} flags={:x} cr0={:x} cr2={:x} cr3={:x} cr4={:x}\n",
            self.rip, self.sel[CS], self.eflags(), self.cr0, self.cr2, self.cr3, self.cr4
        );
        for (k, v) in self.regs.iter().enumerate() {
            s += &format!("r{k:<2}={v:016x}{}", if k % 4 == 3 { "\n" } else { " " });
        }
        s
    }
}

#[cfg(target_arch = "wasm32")]
pub fn enter(func: u32, fuel: i32, regs: &[u64; 16]) -> i32 {
    // On wasm32 a function pointer is an index into the table the regions are added to.
    let f: extern "C" fn(i32, u64, u64, u64, u64) -> i32 = unsafe { std::mem::transmute(func as usize) };
    let [a, b, c, d] = crate::jit::ARG_REGS.map(|r| regs[r]);
    f(fuel, a, b, c, d)
}
#[cfg(not(target_arch = "wasm32"))]
pub fn enter(_: u32, _: i32, _: &[u64; 16]) -> i32 {
    unreachable!("compiled regions only run on wasm")
}

/// Memory and interpreter entry points called by compiled code.
#[allow(clippy::missing_safety_doc)]
pub mod helpers {
    use super::*;

    pub const PROFILE: bool = cfg!(feature = "profile");
    /// Fallback executions by opcode, for finding instructions worth inlining.
    pub static mut FALLBACKS: [u64; 0x400] = [0; 0x400];
    pub static mut SLOW_MEM: u64 = 0;
    /// Counters for performance investigations; see `web/machine.mjs` for their names.
    pub static mut EVENTS: [u64; 16] = [0; 16];
    pub fn event(n: usize) {
        if PROFILE {
            unsafe { EVENTS[n] += 1 }
        }
    }
    /// Stop at faults instead of delivering them; for tests without exception handlers.
    pub static mut HOLD_FAULTS: bool = false;

    /// # Safety
    /// `c` must be the live CPU; the same holds for every function here.
    pub unsafe fn ld(c: *mut Cpu, va: u64, size: i32) -> u64 {
        SLOW_MEM += PROFILE as u64;
        (*c).ld(va, size as u32).unwrap_or_else(|e| {
            (*c).jit_exc = e;
            (*c).jit_fault = 1;
            0
        })
    }
    pub unsafe fn tsc(c: *mut Cpu) -> u64 {
        (*c).tsc()
    }
    /// See `Cpu::reach`; `what` is the length, plus 0x10000 for writing.
    pub unsafe fn reach(c: *mut Cpu, va: u64, what: i32) -> u64 {
        (*c).reach(va, what as u64 & 0xffff, what >> 16 != 0)
    }
    unsafe fn status(c: *mut Cpu, r: Res<()>) -> i32 {
        if let Err(e) = r {
            (*c).jit_exc = e;
            return 1;
        }
        0
    }
    pub unsafe fn st(c: *mut Cpu, va: u64, size: i32, v: u64) -> i32 {
        SLOW_MEM += PROFILE as u64;
        let r = (*c).st(va, size as u32, v);
        if r.is_ok() && va >> 63 != 0 {
            (*c).open_page(va);
        }
        status(c, r)
    }
    pub unsafe fn ld128(c: *mut Cpu, va: u64) -> i32 {
        let r = (*c).ld128(va).map(|v| (*c).jit_tmp = v);
        status(c, r)
    }
    pub unsafe fn st128(c: *mut Cpu, va: u64) -> i32 {
        let r = (*c).st128(va, (*c).jit_tmp);
        if r.is_ok() && va >> 63 != 0 {
            (*c).open_page(va);
        }
        status(c, r)
    }
    /// Interpret one instruction; nonzero means it faulted and was redirected to a handler.
    pub unsafe fn exec(c: *mut Cpu, i: *const Insn, at: u64) -> i32 {
        let c = &mut *c;
        c.rip = at.wrapping_add((*i).len as u64);
        if PROFILE {
            let k = (*i).op as usize & 0x3ff;
            FALLBACKS[k] += 1;
        }
        match c.exec(&*i) {
            Ok(()) => 0,
            Err(e) => {
                c.rip = at;
                if !HOLD_FAULTS {
                    c.raise(e);
                }
                1
            }
        }
    }
}
