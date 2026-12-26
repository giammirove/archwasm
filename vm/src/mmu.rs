//! Four-level paging with a software TLB that compiled wasm code probes inline.
//!
//! An access hits when `tag == (va + size - 1) & !0xfff` for the slot indexed by `va`, so
//! page-crossing accesses always miss. The host address is then `va + addend`.

use crate::cpu::{Cpu, Exc, Res, PF_VEC};
use crate::jit::JumpEnt;
use crate::mem::PAGE;

pub const TLB_BITS: u32 = 10;
pub const TLB_SIZE: usize = 1 << TLB_BITS;
pub const ITLB_SIZE: usize = 256;
const BAD: u64 = !0;

#[derive(Clone, Copy)]
#[repr(C)]
pub struct TlbEnt {
    pub tag: u64,
    pub addend: u64,
}

pub const RD: usize = 0;
pub const WR: usize = 1;
pub const EX: usize = 2;

/// Set of virtual pages, by page number modulo its size. Large enough that the kernel's
/// thousand-odd code pages rarely collide with its data pages.
/// Which entries of a table have been filled since it was last cleared, so that clearing it,
/// as every switch between processes does, need not touch all of it.
#[repr(C)]
pub struct Filled<const N: usize> {
    slots: [u16; N],
    /// More than `N`: too many to list.
    n: usize,
}
impl<const N: usize> Filled<N> {
    pub const NEW: Self = Filled { slots: [0; N], n: 0 };
    pub fn add(&mut self, slot: usize) {
        if let Some(s) = self.slots.get_mut(self.n) {
            *s = slot as u16;
        }
        self.n = (self.n + 1).min(N + 1);
    }
    /// The filled entries, or None if that may be any. Starts over.
    pub fn take(&mut self) -> Option<&[u16]> {
        let n = std::mem::take(&mut self.n);
        self.slots.get(..n)
    }
}

#[repr(C)]
pub struct PageSet {
    bits: [u64; 1024],
    empty: bool,
    filled: Filled<128>,
}
impl PageSet {
    pub const NEW: PageSet = PageSet { bits: [0; 1024], empty: true, filled: Filled::NEW };
    pub fn clear(&mut self) {
        match self.filled.take() {
            Some(l) => l.iter().for_each(|&w| self.bits[w as usize] = 0),
            None => self.bits = [0; 1024],
        }
        self.empty = true;
    }
    pub fn insert(&mut self, va: u64) {
        let n = (va / PAGE) as usize % (1024 * 64);
        if self.bits[n / 64] == 0 {
            self.filled.add(n / 64);
        }
        self.bits[n / 64] |= 1 << (n % 64);
        self.empty = false;
    }
    fn may_have(&self, va: u64) -> bool {
        let n = (va / PAGE) as usize % (1024 * 64);
        self.bits[n / 64] >> (n % 64) & 1 != 0
    }
}

#[repr(C)]
pub struct Tlb {
    /// `[supervisor, user][read, write][slot]`
    pub data: [[[TlbEnt; TLB_SIZE]; 2]; 2],
    /// Virtual page to physical page, for instruction fetch.
    pub code: [[TlbEnt; ITLB_SIZE]; 2],
    /// Virtual ranges that have been mapped by large pages, as `lo..hi`.
    large: [(u64, u64); LARGE_RANGES],
    /// Which supervisor entries (reads, writes, code) are global: they survive CR3 writes.
    global: [[u64; TLB_SIZE / 64]; 3],
    /// Whether the last page walk ended at a global page.
    walked_global: bool,
    /// Entries that go with a CR3 write: `slot + TLB_SIZE * access`, plus `USER_ENTRY`.
    filled: Filled<1024>,
}
const USER_ENTRY: usize = 1 << 15;

const LARGE_RANGES: usize = 4;
const NO_RANGE: (u64, u64) = (BAD, 0);

/// An entry for slot `k` that no address matches: its tag is a page that belongs in another
/// slot, so that the distance of any address looked up here from it is at least a page.
const fn empty(k: usize) -> TlbEnt {
    TlbEnt { tag: 0x5a5a << 48 | if k == 0 { PAGE } else { 0 }, addend: 0 }
}
const fn all_empty<const N: usize>() -> [TlbEnt; N] {
    let mut t = [empty(1); N];
    t[0] = empty(0);
    t
}
static NO_DATA: [TlbEnt; TLB_SIZE] = all_empty();
static NO_CODE: [TlbEnt; ITLB_SIZE] = all_empty();

impl Tlb {
    pub const fn new() -> Self {
        Tlb {
            data: [[all_empty(); 2]; 2],
            code: [all_empty(); 2],
            large: [NO_RANGE; LARGE_RANGES],
            global: [[0; TLB_SIZE / 64]; 3],
            walked_global: false,
            filled: Filled::NEW,
        }
    }
    pub fn flush(&mut self) {
        self.data = [[NO_DATA; 2]; 2];
        self.code = [NO_CODE; 2];
        self.large = [NO_RANGE; LARGE_RANGES];
        self.global = [[0; TLB_SIZE / 64]; 3];
        self.filled.n = 0;
    }
    fn note(&mut self, user: bool, acc: usize, slot: usize) {
        if user || !self.walked_global {
            self.filled.add(slot + TLB_SIZE * acc + if user { USER_ENTRY } else { 0 });
        }
    }
    /// Flush everything but global pages, as a CR3 write does.
    pub fn flush_address_space(&mut self) {
        let keep = |set: &[u64; TLB_SIZE / 64], k: usize| set[k / 64] >> (k % 64) & 1 != 0;
        if let Some(filled) = self.filled.take() {
            for &e in filled {
                let e = e as usize;
                let (user, acc, k) = (e & USER_ENTRY != 0, (e & !USER_ENTRY) / TLB_SIZE, e % TLB_SIZE);
                // A global page may have taken the place since.
                if user || !keep(&self.global[acc], k) {
                    if acc == EX {
                        self.code[user as usize][k] = empty(k);
                    } else {
                        self.data[user as usize][acc][k] = empty(k);
                    }
                }
            }
            return;
        }
        self.data[1] = [NO_DATA; 2];
        self.code[1] = NO_CODE;
        for acc in [RD, WR] {
            for (k, e) in self.data[0][acc].iter_mut().enumerate() {
                if !keep(&self.global[acc], k) {
                    *e = empty(k);
                }
            }
        }
        for (k, e) in self.code[0].iter_mut().enumerate() {
            if !keep(&self.global[EX], k) {
                *e = empty(k);
            }
        }
    }
    fn set_global(&mut self, acc: usize, slot: usize) {
        let w = &mut self.global[acc][slot / 64];
        *w = *w & !(1 << (slot % 64)) | (self.walked_global as u64) << (slot % 64);
    }
    /// Remember a large mapping. Nearby ones share a range; distant ones must not, since
    /// invalidating any page between them would then flush everything.
    fn add_large(&mut self, lo: u64, hi: u64) {
        const NEAR: u64 = 1 << 32;
        let near = |r: &(u64, u64)| lo <= r.1.saturating_add(NEAR) && r.0 <= hi.saturating_add(NEAR);
        let k = (0..LARGE_RANGES)
            .find(|&k| self.large[k] != NO_RANGE && near(&self.large[k]))
            .or_else(|| self.large.iter().position(|r| *r == NO_RANGE))
            .unwrap_or(LARGE_RANGES - 1);
        let r = &mut self.large[k];
        *r = (r.0.min(lo), r.1.max(hi));
    }
    pub fn flush_writes(&mut self) {
        self.data[0][WR] = NO_DATA;
        self.data[1][WR] = NO_DATA;
    }
    /// Invalidate one page. Returns true if it may be part of a large page, in which case
    /// everything has been flushed.
    pub fn flush_page(&mut self, va: u64) -> bool {
        if self.large.iter().any(|r| va >= r.0 && va < r.1) {
            self.flush();
            return true;
        }
        let vpn = (va / PAGE) as usize;
        for m in 0..2 {
            self.data[m][RD][vpn % TLB_SIZE] = empty(vpn % TLB_SIZE);
            self.data[m][WR][vpn % TLB_SIZE] = empty(vpn % TLB_SIZE);
            self.code[m][vpn % ITLB_SIZE] = empty(vpn % ITLB_SIZE);
        }
        false
    }
}

const P: u64 = 1;
const RW: u64 = 2;
const US: u64 = 4;
const A: u64 = 0x20;
const D: u64 = 0x40;
const PS: u64 = 0x80;
const G: u64 = 0x100;
const NX: u64 = 1 << 63;
const ADDR: u64 = 0x000f_ffff_ffff_f000;

/// Kernel address ranges that Linux maps to consecutive physical memory once and for all, on
/// x86-64 without address randomisation: all of RAM, its own image, and the page descriptors.
#[derive(Clone, Copy, Default, PartialEq)]
#[repr(C)]
pub struct Area {
    pub va: u64,
    pub pa: u64,
    pub bytes: u64,
}
pub const AREAS: usize = 2;
const AREA_BASES: [u64; AREAS] = [0xffff_8880_0000_0000, 0xffff_ffff_8000_0000];
pub const IMAGE: usize = 1;
const IMAGE_SIZE: u64 = 512 << 20;

impl Cpu {
    /// See whether the kernel has set up its fixed mappings in the usual places. Compiled kernel
    /// code then reaches memory in them without the TLB.
    pub fn find_areas(&mut self) {
        if self.areas[0].bytes != 0 || self.user() || self.rip < AREA_BASES[IMAGE] {
            return;
        }
        let size = self.mem.size;
        if ![0, size - PAGE].into_iter().all(|pa| self.maps_to(AREA_BASES[0] + pa) == Some(pa)) {
            return;
        }
        self.areas[0] = Area { va: AREA_BASES[0], pa: 0, bytes: size };
        if self.maps_to(self.rip) == Some(self.rip - AREA_BASES[IMAGE]) {
            self.areas[IMAGE] = Area { va: AREA_BASES[IMAGE], pa: 0, bytes: size.min(IMAGE_SIZE) };
        }
    }
    fn maps_to(&mut self, va: u64) -> Option<u64> {
        let cr2 = self.cr2;
        let r = self.walk(va, RD, false);
        self.cr2 = cr2;
        r.ok()
    }
    /// The area an address is in, or `AREAS`.
    pub fn area_of(va: u64) -> usize {
        match va {
            0xffff_8880_0000_0000..0xffff_c880_0000_0000 => 0,
            0xffff_ffff_8000_0000..0xffff_ffff_a000_0000 => IMAGE,
            _ => AREAS,
        }
    }
    /// Physical address of a kernel variable.
    pub fn image_pa(&mut self, va: u64, size: u32) -> Option<u64> {
        let pa = va.checked_sub(self.areas[IMAGE].va)?;
        let inside = pa + size as u64 <= self.areas[IMAGE].bytes && pa % PAGE + size as u64 <= PAGE;
        (inside && self.maps_to(va) == Some(pa)).then_some(pa)
    }
    /// Host address of `span` bytes (less than a page) that are consecutive in physical memory
    /// too, ready for reading or writing, or 0 if the interpreter must sort it out.
    pub fn reach(&mut self, va: u64, span: u64, write: bool) -> u64 {
        let last = va.wrapping_add(span - 1);
        let area = self.areas.get(Self::area_of(va)).filter(|a| last.wrapping_sub(a.va) < a.bytes);
        let (a, b) = if let Some(area) = area {
            let pa = area.pa + (va - area.va);
            (pa, pa + span - 1)
        } else {
            let acc = if write { WR } else { RD };
            if let Some(p) = self.tlb_hit(va, span, acc) {
                return p as u64;
            }
            let cr2 = self.cr2;
            let first = self.translate(va, acc);
            let end = match first {
                Ok(pa) if va / PAGE == last / PAGE => Ok(pa + span - 1),
                _ => self.translate(last, acc),
            };
            self.cr2 = cr2;
            let (Ok(a), Ok(b)) = (first, end) else { return 0 };
            (a, b)
        };
        if b != a + span - 1 || b >= self.mem.size {
            return 0;
        }
        if write {
            for p in [a / PAGE, b / PAGE] {
                if self.mem.code_page[p as usize] != 0 {
                    return 0;
                }
                self.mem.dirty[p as usize] = true;
                self.mem.set_open(p as usize, true);
            }
        }
        self.mem.ram as u64 + a
    }
    /// After a successful write by a kernel address: let the next ones go directly.
    pub fn open_page(&mut self, va: u64) {
        let Some(a) = self.areas.get(Self::area_of(va)) else { return };
        let off = va.wrapping_sub(a.va);
        if off < a.bytes {
            let p = ((a.pa + off) / PAGE) as usize;
            if self.mem.code_page[p] == 0 {
                self.mem.dirty[p] = true;
                self.mem.set_open(p, true);
            }
        }
    }

    fn page_fault(&mut self, va: u64, acc: usize, user: bool, present: bool) -> Exc {
        self.cr2 = va;
        let err = present as u32
            | ((acc == WR) as u32) << 1
            | (user as u32) << 2
            | ((acc == EX) as u32) << 4;
        Exc { vec: PF_VEC, err: Some(err) }
    }

    /// Walk the page tables, updating accessed/dirty bits. Returns the physical address.
    pub fn walk(&mut self, va: u64, acc: usize, user: bool) -> Res<u64> {
        if (va as i64) << 16 >> 16 != va as i64 {
            return Err(Exc::gp(0));
        }
        let mut table = self.cr3 & ADDR;
        let mut perms = RW | US;
        let mut nx = 0;
        let mut level = 3;
        loop {
            let slot = table + (va >> (12 + 9 * level) & 511) * 8;
            let e = self.mem.r64(slot);
            if e & P == 0 || slot >= self.mem.size {
                return Err(self.page_fault(va, acc, user, false));
            }
            perms &= e;
            nx |= e & NX;
            if level > 0 && (e & PS == 0 || level == 3) {
                if e & A == 0 {
                    self.mem.w64(slot, e | A);
                }
                table = e & ADDR;
                level -= 1;
                continue;
            }
            let denied = (user && perms & US == 0)
                || (acc == WR && perms & RW == 0 && (user || self.cr0 & 1 << 16 != 0))
                || (acc == EX && nx != 0);
            if denied {
                return Err(self.page_fault(va, acc, user, true));
            }
            let want = e | A | if acc == WR { D } else { 0 };
            if want != e {
                self.mem.w64(slot, want);
            }
            let span = PAGE << (9 * level);
            if level > 0 {
                let lo = va & !(span - 1);
                self.tlb.add_large(lo, lo.saturating_add(span));
            }
            self.tlb.walked_global = e & G != 0 && self.cr4 & 1 << 7 != 0;
            return Ok((e & ADDR & !(span - 1)) | (va & (span - 1)));
        }
    }

    /// Translate a data access that stays inside one page, filling the TLB for RAM.
    pub fn translate(&mut self, va: u64, acc: usize) -> Res<u64> {
        let user = self.user();
        let pa = self.walk(va, acc, user)?;
        if pa < self.mem.size {
            let pfn = (pa / PAGE) as usize;
            // Pages holding translated code stay on the slow path so writes are noticed.
            if acc == RD || self.mem.code_page[pfn] == 0 {
                self.mem.dirty[pfn] |= acc == WR;
                let host = self.mem.ram as u64 + (pa & !(PAGE - 1));
                let page = va & !(PAGE - 1);
                let slot = (va / PAGE) as usize % TLB_SIZE;
                self.tlb.data[user as usize][acc][slot] =
                    TlbEnt { tag: page, addend: host.wrapping_sub(page) };
                if !user {
                    self.tlb.set_global(acc, slot);
                }
                self.tlb.note(user, acc, slot);
            }
        }
        Ok(pa)
    }

    #[inline(always)]
    pub fn tlb_hit(&self, va: u64, size: u64, acc: usize) -> Option<*mut u8> {
        let e = &self.tlb.data[self.user() as usize][acc][(va / PAGE) as usize % TLB_SIZE];
        (e.tag == va.wrapping_add(size - 1) & !(PAGE - 1))
            .then(|| va.wrapping_add(e.addend) as *mut u8)
    }

    #[inline(always)]
    pub fn ld(&mut self, va: u64, size: u32) -> Res<u64> {
        if let Some(p) = self.tlb_hit(va, size as u64, RD) {
            return Ok(unsafe {
                match size {
                    1 => *p as u64,
                    2 => (p as *const u16).read_unaligned() as u64,
                    4 => (p as *const u32).read_unaligned() as u64,
                    _ => (p as *const u64).read_unaligned(),
                }
            });
        }
        self.ld_slow(va, size)
    }

    #[inline(always)]
    pub fn st(&mut self, va: u64, size: u32, v: u64) -> Res<()> {
        if let Some(p) = self.tlb_hit(va, size as u64, WR) {
            unsafe {
                match size {
                    1 => *p = v as u8,
                    2 => (p as *mut u16).write_unaligned(v as u16),
                    4 => (p as *mut u32).write_unaligned(v as u32),
                    _ => (p as *mut u64).write_unaligned(v),
                }
            }
            return Ok(());
        }
        self.st_slow(va, size, v)
    }

    #[cold]
    #[inline(never)]
    pub fn ld_slow(&mut self, va: u64, size: u32) -> Res<u64> {
        let room = PAGE - va % PAGE;
        if room < size as u64 {
            let first = room as u32;
            let pa = self.translate(va, RD)?;
            let pb = self.translate(va.wrapping_add(room), RD)?;
            let lo = self.phys_read(pa, first);
            let hi = self.phys_read(pb, size - first);
            return Ok(lo | hi << (first * 8));
        }
        let pa = self.translate(va, RD)?;
        Ok(self.phys_read(pa, size))
    }

    #[cold]
    #[inline(never)]
    pub fn st_slow(&mut self, va: u64, size: u32, v: u64) -> Res<()> {
        let room = PAGE - va % PAGE;
        if room < size as u64 {
            let first = room as u32;
            // Both pages must be writable before either is modified.
            let pa = self.translate(va, WR)?;
            let pb = self.translate(va.wrapping_add(room), WR)?;
            self.phys_write(pa, first, v);
            self.phys_write(pb, size - first, v >> (first * 8));
            return Ok(());
        }
        let pa = self.translate(va, WR)?;
        self.phys_write(pa, size, v);
        Ok(())
    }

    fn phys_read(&mut self, pa: u64, size: u32) -> u64 {
        if pa >= self.mem.size {
            return self.mmio_read(pa, size);
        }
        let mut v = 0;
        for i in (0..size as u64).rev() {
            v = v << 8 | self.mem.r8(pa + i) as u64;
        }
        v
    }

    fn phys_write(&mut self, pa: u64, size: u32, v: u64) {
        if pa >= self.mem.size {
            self.mmio_write(pa, size, v);
        } else {
            for i in 0..size as u64 {
                self.mem.w8(pa + i, (v >> (i * 8)) as u8);
            }
        }
        if self.mem.code_dirty {
            self.mem.code_dirty = false;
            crate::run::helpers::event(10);
            self.flush_regions(true, true);
        }
    }

    /// Forget which compiled regions correspond to which RIPs; they are revalidated on reuse.
    pub fn flush_regions(&mut self, kernel: bool, user: bool) {
        if kernel || user {
            // No return matches this, so waiting calls never go on.
            self.expect = !0;
        }
        for (k, flush) in [kernel, user].into_iter().enumerate() {
            if flush && !self.jc_pages[k].empty {
                crate::run::helpers::event(11 + k);
                self.jc_epoch = self.jc_epoch.wrapping_add((k == 1) as u32);
                let half = self.jc.half(k == 1);
                match self.jc_filled[k].take() {
                    Some(l) => l.iter().for_each(|&s| half[s as usize] = JumpEnt::EMPTY),
                    None => half.fill(JumpEnt::EMPTY),
                }
                self.jc_pages[k].clear();
            }
        }
    }

    /// INVLPG. Jump cache entries only go if they may have code in the page.
    pub fn invalidate_page(&mut self, va: u64) {
        if self.tlb.flush_page(va) {
            return self.flush_regions(true, true);
        }
        self.flush_regions(self.jc_pages[0].may_have(va), self.jc_pages[1].may_have(va));
    }

    pub fn ld128(&mut self, va: u64) -> Res<u128> {
        if let Some(p) = self.tlb_hit(va, 16, RD) {
            return Ok(unsafe { (p as *const u128).read_unaligned() });
        }
        let lo = self.ld(va, 8)?;
        Ok(lo as u128 | (self.ld(va.wrapping_add(8), 8)? as u128) << 64)
    }

    pub fn st128(&mut self, va: u64, v: u128) -> Res<()> {
        if let Some(p) = self.tlb_hit(va, 16, WR) {
            unsafe { (p as *mut u128).write_unaligned(v) };
            return Ok(());
        }
        // Fault on either half before writing anything.
        self.translate(va.wrapping_add(15), WR)?;
        self.st(va, 8, v as u64)?;
        self.st(va.wrapping_add(8), 8, (v >> 64) as u64)
    }

    /// Physical address of the instruction at `va`.
    #[inline(always)]
    pub fn fetch_pa(&mut self, va: u64) -> Res<u64> {
        let user = self.user();
        let slot = (va / PAGE) as usize % ITLB_SIZE;
        let e = self.tlb.code[user as usize][slot];
        if e.tag == va & !(PAGE - 1) {
            return Ok(e.addend | va % PAGE);
        }
        let pa = self.walk(va, EX, user)?;
        self.tlb.code[user as usize][slot] =
            TlbEnt { tag: va & !(PAGE - 1), addend: pa & !(PAGE - 1) };
        if !user {
            self.tlb.set_global(EX, slot);
        }
        self.tlb.note(user, EX, slot);
        Ok(pa)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compiled code takes an address for a hit if it is less than a page above the tag.
    #[test]
    fn nothing_matches_an_empty_entry() {
        fn check(t: &[TlbEnt]) {
            for (k, e) in t.iter().enumerate() {
                for va in [e.tag, e.tag + PAGE - 1] {
                    assert_ne!((va / PAGE) as usize % t.len(), k);
                }
            }
        }
        check(&NO_DATA);
        check(&NO_CODE);
    }

    /// Clearing only what was filled must leave the same table as looking at all of it.
    #[test]
    fn flush_address_space_clears_everything_not_global() {
        let mut seed = 1u64;
        for fills in [0, 1, 50, 1000, 1024, 1025, 5000] {
            let mut t = Box::new(Tlb::new());
            for _ in 0..2 {
                for _ in 0..fills {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let r = (seed >> 33) as usize;
                    let (user, acc) = (r & 1 != 0, (r >> 1) % 3);
                    t.walked_global = r >> 4 & 1 != 0;
                    let slot = (r >> 5) % if acc == EX { ITLB_SIZE } else { TLB_SIZE };
                    let e = TlbEnt { tag: r as u64 & !1 | t.walked_global as u64, addend: 7 };
                    if acc == EX { t.code[user as usize][slot] = e } else { t.data[user as usize][acc][slot] = e }
                    if !user {
                        t.set_global(acc, slot);
                    }
                    t.note(user, acc, slot);
                }
                let global: usize = t.data[0].iter().flatten().chain(&t.code[0]).filter(|e| e.addend == 7 && e.tag & 1 != 0).count();
                t.flush_address_space();
                assert!(t.data[1].iter().flatten().chain(&t.code[1]).all(|e| e.addend == 0));
                let left: Vec<_> = t.data[0].iter().flatten().chain(&t.code[0]).filter(|e| e.addend == 7).collect();
                assert!(left.iter().all(|e| e.tag & 1 != 0));
                assert_eq!(left.len(), global);
            }
        }
    }
}
