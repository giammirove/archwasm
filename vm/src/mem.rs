//! Guest physical RAM plus the bookkeeping that keeps translated code coherent with it.

pub const PAGE: u64 = 4096;

pub struct Mem {
    pub ram: *mut u8,
    pub size: u64,
    /// Bumped when a page holding translated code is modified; stale blocks compare unequal.
    pub page_gen: Vec<u32>,
    /// Nonzero for pages that translated code was read from.
    pub code_page: Vec<u8>,
    /// Set when translated code was invalidated and region lookups must be flushed.
    pub code_dirty: bool,
    /// Pages written since `take_dirty` returned them. Writes that hit the TLB are not seen, so
    /// a page counts as written once it gets a write entry.
    pub dirty: Vec<bool>,
    /// Bit 0: compiled kernel code may write to the page without telling anybody, as it is dirty
    /// already and has no translated code. Bit 1: the same for the next page, so that one look
    /// is enough for an access that may reach into it.
    pub open: Vec<u8>,
}

macro_rules! rw {
    ($r:ident, $w:ident, $t:ty) => {
        #[inline]
        pub fn $r(&self, pa: u64) -> $t {
            if pa.checked_add(size_of::<$t>() as u64).is_none_or(|e| e > self.size) {
                return !0;
            }
            unsafe { (self.ram.add(pa as usize) as *const $t).read_unaligned() }
        }
        #[inline]
        pub fn $w(&mut self, pa: u64, v: $t) {
            if pa.checked_add(size_of::<$t>() as u64).is_none_or(|e| e > self.size) {
                return;
            }
            self.touch(pa, size_of::<$t>() as u64);
            unsafe { (self.ram.add(pa as usize) as *mut $t).write_unaligned(v) }
        }
    };
}

impl Mem {
    pub fn new(size: u64) -> Self {
        assert!(size % PAGE == 0);
        let layout = std::alloc::Layout::from_size_align(size as usize, 65536).unwrap();
        let ram = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!ram.is_null(), "cannot allocate guest RAM");
        let pages = (size / PAGE) as usize;
        Mem { ram, size, page_gen: vec![0; pages], code_page: vec![0; pages], code_dirty: false, dirty: vec![false; pages], open: vec![0; pages] }
    }

    rw!(r8, w8, u8);
    rw!(r16, w16, u16);
    rw!(r32, w32, u32);
    rw!(r64, w64, u64);

    /// Invalidate translated code in `[pa, pa + len)` ahead of a write.
    #[inline]
    pub fn touch(&mut self, pa: u64, len: u64) {
        if len == 0 {
            return;
        }
        for p in pa / PAGE..=(pa + len - 1) / PAGE {
            let p = p as usize;
            self.dirty[p] = true;
            if self.code_page[p] != 0 {
                self.code_page[p] = 0;
                self.code_dirty = true;
                self.page_gen[p] = self.page_gen[p].wrapping_add(1);
            }
        }
    }

    /// Let compiled code write to a page directly, or no longer. See `open`.
    pub fn set_open(&mut self, page: usize, open: bool) {
        self.open[page] = self.open[page] & 2 | open as u8;
        if let Some(before) = page.checked_sub(1) {
            self.open[before] = self.open[before] & 1 | (open as u8) << 1;
        }
    }

    /// Note that code was translated from this page. Returns whether that is new, in which case
    /// the TLB's write entries must go.
    pub fn mark_code(&mut self, page: usize) -> bool {
        self.set_open(page, false);
        std::mem::replace(&mut self.code_page[page], 1) == 0
    }

    /// Collect up to `out.len()` written pages and forget that they were. The caller must drop
    /// the TLB's write entries before the guest continues.
    pub fn take_dirty(&mut self, out: &mut [u32]) -> usize {
        let mut n = 0;
        for (p, d) in self.dirty.iter_mut().enumerate() {
            if *d {
                if n == out.len() {
                    break;
                }
                *d = false;
                out[n] = p as u32;
                n += 1;
            }
        }
        out[..n].iter().for_each(|&p| self.set_open(p as usize, false));
        n
    }

    /// Bounds-checked view for device DMA reads.
    pub fn slice(&self, pa: u64, len: usize) -> Option<&[u8]> {
        (pa.checked_add(len as u64)? <= self.size)
            .then(|| unsafe { std::slice::from_raw_parts(self.ram.add(pa as usize), len) })
    }

    /// Bounds-checked view for device DMA writes; invalidates code it covers.
    pub fn slice_mut(&mut self, pa: u64, len: usize) -> Option<&mut [u8]> {
        if pa.checked_add(len as u64)? > self.size {
            return None;
        }
        self.touch(pa, len as u64);
        Some(unsafe { std::slice::from_raw_parts_mut(self.ram.add(pa as usize), len) })
    }
}
