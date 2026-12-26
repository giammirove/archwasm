//! WebAssembly entry points. The embedding JavaScript supplies the `host` imports.

use vm::cpu::Cpu;
use vm::devices::{Host, Machine};
use vm::mem::Mem;
use vm::run::{helpers, BlockCache, Stop};

#[link(wasm_import_module = "host")]
extern "C" {
    fn now_ns() -> f64;
    fn unix_ms() -> f64;
    fn random_u32() -> u32;
    fn console(p: *const u8, n: usize);
    fn log(p: *const u8, n: usize);
    fn disk_read(off: f64, p: *mut u8, n: usize) -> u32;
    fn compile(p: *const u8, n: usize, count: u32) -> u32;
    fn discard_code();
    fn disk_write(off: f64, p: *const u8, n: usize) -> u32;
    fn disk_ready(off: f64, n: f64, write: u32) -> u32;
    fn disk_flush(id: u32) -> u32;
    fn http(id: u32, head: *const u8, hlen: usize, body: *const u8, blen: usize) -> u32;
    fn http_abort(id: u32);
}

struct JsHost {
    sectors: u64,
}

impl Host for JsHost {
    fn now_ns(&mut self) -> u64 {
        unsafe { now_ns() as u64 }
    }
    fn unix_ms(&mut self) -> u64 {
        unsafe { unix_ms() as u64 }
    }
    fn random(&mut self) -> u64 {
        unsafe { (random_u32() as u64) << 32 | random_u32() as u64 }
    }
    fn console(&mut self, b: &[u8]) {
        unsafe { console(b.as_ptr(), b.len()) }
    }
    fn disk_sectors(&mut self) -> u64 {
        self.sectors
    }
    fn disk_read(&mut self, off: u64, b: &mut [u8]) -> bool {
        unsafe { disk_read(off as f64, b.as_mut_ptr(), b.len()) != 0 }
    }
    fn disk_write(&mut self, off: u64, b: &[u8]) -> bool {
        unsafe { disk_write(off as f64, b.as_ptr(), b.len()) != 0 }
    }
    fn disk_ready(&mut self, off: u64, len: u64, write: bool) -> bool {
        unsafe { disk_ready(off as f64, len as f64, write as u32) != 0 }
    }
    fn disk_flush(&mut self, id: u32) -> bool {
        unsafe { disk_flush(id) != 0 }
    }
    fn http(&mut self, id: u32, head: &str, body: &[u8]) -> bool {
        unsafe { http(id, head.as_ptr(), head.len(), body.as_ptr(), body.len()) != 0 }
    }
    fn http_abort(&mut self, id: u32) {
        unsafe { http_abort(id) }
    }
}

/// The CPU that compiled regions operate on; there is one machine per wasm instance.
static mut CPU: *mut Cpu = std::ptr::null_mut();

macro_rules! region_helpers {
    ($($name:ident($($a:ident: $t:ty),*) -> $r:ty = $f:path;)*) => {
        $(
            #[no_mangle]
            extern "C" fn $name($($a: $t),*) -> $r {
                unsafe { $f(CPU, $($a),*) }
            }
        )*
    };
}
region_helpers! {
    jit_ld(va: u64, size: i32) -> u64 = helpers::ld;
    jit_st(va: u64, size: i32, v: u64) -> i32 = helpers::st;
    jit_ld128(va: u64) -> i32 = helpers::ld128;
    jit_st128(va: u64) -> i32 = helpers::st128;
    jit_reach(va: u64, what: i32) -> u64 = helpers::reach;
    jit_tsc() -> u64 = helpers::tsc;
    jit_exec(i: *const vm::decode::Insn, at: u64) -> i32 = helpers::exec;
}
#[no_mangle]
extern "C" fn jit_flags(op: u32, dst: u64, src: u64) -> u64 {
    vm::flags::compute(op, dst, src)
}

pub struct Vm {
    cpu: Box<Cpu>,
    cache: BlockCache,
}

#[no_mangle]
pub extern "C" fn alloc(n: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; n].into_boxed_slice()) as *mut u8
}

/// # Safety
/// Without a kernel the machine waits for `load_state`.
///
/// `kernel` and `cmdline` must come from `alloc` with the given lengths; both are freed.
#[no_mangle]
pub unsafe extern "C" fn create(
    ram_mb: u32,
    sectors: f64,
    kernel: *mut u8,
    klen: usize,
    cmdline: *mut u8,
    clen: usize,
    jit: u32,
) -> *mut Vm {
    std::panic::set_hook(Box::new(|p| {
        let s = p.to_string();
        log(s.as_ptr(), s.len());
    }));
    let take = |p, n| Box::from_raw(std::ptr::slice_from_raw_parts_mut(p, n));
    let (kernel, cmdline): (Box<[u8]>, Box<[u8]>) = (take(kernel, klen), take(cmdline, clen));
    let machine = Machine::new(Box::new(JsHost { sectors: sectors as u64 }));
    let mut cpu = Cpu::new(Mem::new((ram_mb as u64) << 20), Box::new(machine));
    if klen != 0 {
        vm::boot::load(&mut cpu, &kernel, std::str::from_utf8(&cmdline).unwrap()).unwrap();
    }
    CPU = &mut *cpu;
    if jit != 0 {
        cpu.compile = Some(|b, count| compile(b.as_ptr(), b.len(), count));
        cpu.discard = Some(|| discard_code());
    }
    Box::into_raw(Box::new(Vm { cpu, cache: BlockCache::new() }))
}

/// Address of guest RAM.
///
/// # Safety
/// `vm` must come from `create`; the same holds for all functions below.
#[no_mangle]
pub unsafe extern "C" fn ram(vm: *mut Vm) -> *mut u8 {
    (*vm).cpu.mem.ram
}

/// Write the numbers of up to `n` changed RAM pages to `out`, and count them as unchanged from
/// now on. Fewer than `n` means that there are no others.
#[no_mangle]
pub unsafe extern "C" fn take_dirty(vm: *mut Vm, out: *mut u32, n: usize) -> usize {
    let c = &mut (*vm).cpu;
    let n = c.mem.take_dirty(std::slice::from_raw_parts_mut(out, n));
    if n != 0 {
        c.tlb.flush_writes();
    }
    n
}

/// Count a page as changed.
#[no_mangle]
pub unsafe extern "C" fn mark_dirty(vm: *mut Vm, page: usize) {
    let vm = &mut *vm;
    vm.cpu.mem.dirty[page] = true;
}

static mut SAVED: Vec<u8> = Vec::new();

/// Save everything but RAM. Returns the length; the data is at `saved_state` until the next call.
#[no_mangle]
pub unsafe extern "C" fn save_state(vm: *mut Vm) -> usize {
    SAVED = (*vm).cpu.save();
    (*(&raw const SAVED)).len()
}
#[no_mangle]
pub unsafe extern "C" fn saved_state() -> *const u8 {
    (*(&raw const SAVED)).as_ptr()
}

/// Restore what `save_state` returned; `p` from `alloc(n)` is freed. Returns 0 if it is unusable.
#[no_mangle]
pub unsafe extern "C" fn load_state(vm: *mut Vm, p: *mut u8, n: usize) -> u32 {
    let b = Box::from_raw(std::ptr::slice_from_raw_parts_mut(p, n));
    (*vm).cpu.restore(b.into_vec()) as u32
}

/// The machine stood still for a while.
#[no_mangle]
pub unsafe extern "C" fn resumed(vm: *mut Vm) {
    (*vm).cpu.bus.resumed();
}

/// Run for a while. Returns -1 after power-off, 0 if more work is ready immediately, or the
/// number of microseconds until the next timer event if the CPU is idle.
///
/// # Safety
/// `vm` must come from `create`.
#[no_mangle]
pub unsafe extern "C" fn run(vm: *mut Vm, blocks: u32) -> i32 {
    let vm = &mut *vm;
    let cpu = &mut *vm.cpu;
    cpu.bus.service(&mut cpu.mem);
    let stop = vm.cpu.run(&mut vm.cache, blocks);
    if vm.cpu.bus.shutdown() != 0 {
        return -vm.cpu.bus.shutdown();
    }
    if stop == Stop::Halted {
        // Halted with interrupts off: nothing can wake the CPU, so the guest has shut down.
        if vm.cpu.rflags & ::vm::flags::IF == 0 {
            return -1;
        }
        let next = vm.cpu.bus.next_event_ns();
        let now = vm.cpu.bus.now_ns();
        return (next.saturating_sub(now) / 1000).clamp(1, 1_000_000) as i32;
    }
    0
}

/// # Safety
/// `vm` must come from `create`, `p` from `alloc(n)`; `p` is freed.
#[no_mangle]
pub unsafe extern "C" fn input(vm: *mut Vm, p: *mut u8, n: usize) {
    let b = Box::from_raw(std::ptr::slice_from_raw_parts_mut(p, n));
    (*vm).cpu.bus.input(&b);
}

/// Report progress of HTTP request `id`. `kind` 0 is the response head (`status` and header
/// lines), 1 body data, 2 the end, 3 a failure (with a message), 4 only asks. Returns the bytes
/// still waiting for the guest, or -1 if it no longer wants the response.
///
/// # Safety
/// `vm` must come from `create`, `p` from `alloc(n)`; `p` is freed.
#[no_mangle]
pub unsafe extern "C" fn http_event(vm: *mut Vm, id: u32, kind: u32, status: u32, p: *mut u8, n: usize) -> i32 {
    use vm::net::HttpEvent::*;
    let b = Box::from_raw(std::ptr::slice_from_raw_parts_mut(p, n));
    let text = String::from_utf8_lossy(if kind == 1 { &[] } else { &b });
    let ev = match kind {
        0 => Some(Head(status as u16, &text)),
        1 => Some(Data(&b)),
        2 => Some(End),
        3 => Some(Failed(&text)),
        _ => None,
    };
    i32::try_from((*vm).cpu.bus.http(id, ev)).unwrap_or(-1)
}

/// Statistic `n`: regions, wasm bytes, compile ms, region entries, interpreted blocks.
///
/// # Safety
/// `vm` must come from `create`.
#[no_mangle]
pub unsafe extern "C" fn stat(vm: *mut Vm, n: u32) -> f64 {
    let s = &(*vm).cache.stats;
    match n {
        0 => s.regions as f64,
        1 => s.wasm_bytes as f64,
        2 => s.compile_ns as f64 / 1e6,
        3 => s.entries as f64,
        4 => s.interpreted_blocks as f64,
        5 => helpers::SLOW_MEM as f64,
        0x2000..=0x200f => helpers::EVENTS[n as usize - 0x2000] as f64,
        6 => (*vm).cpu.jit_runs as f64,
        7 => s.modules as f64,
        8 => s.discards as f64,
        9 => s.renewals as f64,
        _ => helpers::FALLBACKS[(n - 0x1000) as usize & 0x3ff] as f64,
    }
}

/// Log the most frequent dispatcher entries and reset the counts (profile builds only).
///
/// # Safety
/// `vm` must come from `create`.
#[no_mangle]
pub unsafe extern "C" fn log_entries(vm: *mut Vm) {
    let c = &mut (*vm).cache;
    let mut v: Vec<_> = std::mem::take(&mut c.entry_rips).into_iter().collect();
    v.sort_by_key(|e| std::cmp::Reverse(e.1));
    for ((rip, st), n) in v.into_iter().take(12) {
        let s = format!("      entry {rip:x} after status {st}: {n}");
        log(s.as_ptr(), s.len());
    }
}

mod selftest;
