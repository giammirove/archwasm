//! Loads an uncompressed x86-64 vmlinux and enters it through the 64-bit boot protocol.

use crate::cpu::*;
use crate::mem::Mem;

const BOOT_PARAMS: u64 = 0x1_0000;
const CMDLINE: u64 = 0x2_0000;
const PAGE_TABLES: u64 = 0x3_0000;
const GDT: u64 = 0x4_0000;

pub fn load(c: &mut Cpu, elf: &[u8], cmdline: &str) -> Result<(), String> {
    let get = |o: usize, n: usize| -> Result<u64, String> {
        let b = elf.get(o..o + n).ok_or("truncated ELF")?;
        Ok(b.iter().rev().fold(0, |a, x| a << 8 | *x as u64))
    };
    if elf.get(..5) != Some(b"\x7fELF\x02") || get(18, 2)? != 62 {
        return Err("kernel is not an x86-64 ELF file".into());
    }
    let (entry, ph, n) = (get(24, 8)?, get(32, 8)? as usize, get(56, 2)? as usize);
    for k in 0..n {
        let p = ph + k * 56;
        if get(p, 4)? != 1 {
            continue;
        }
        let (off, pa, fsz) = (get(p + 8, 8)? as usize, get(p + 24, 8)?, get(p + 32, 8)? as usize);
        let src = elf.get(off..off + fsz).ok_or("truncated segment")?;
        c.mem.slice_mut(pa, fsz).ok_or("kernel does not fit in RAM")?.copy_from_slice(src);
    }

    let m: &mut Mem = &mut c.mem;
    let size = m.size;
    // Setup header fields the kernel reads when entered directly.
    m.w16(BOOT_PARAMS + 0x1fe, 0xaa55);
    m.w32(BOOT_PARAMS + 0x202, 0x5372_6448); // "HdrS"
    m.w16(BOOT_PARAMS + 0x206, 0x20f);
    m.w8(BOOT_PARAMS + 0x210, 0xff); // unknown bootloader
    m.w8(BOOT_PARAMS + 0x211, 1); // loaded high
    m.w32(BOOT_PARAMS + 0x228, CMDLINE as u32);
    m.slice_mut(CMDLINE, cmdline.len()).unwrap().copy_from_slice(cmdline.as_bytes());
    let e820 = [(0, 0x9_fc00, 1), (0x9_fc00, 0x6_0400, 2), (0x10_0000, size - 0x10_0000, 1)];
    m.w8(BOOT_PARAMS + 0x1e8, e820.len() as u8);
    for (k, (start, len, kind)) in e820.into_iter().enumerate() {
        let at = BOOT_PARAMS + 0x2d0 + k as u64 * 20;
        m.w64(at, start);
        m.w64(at + 8, len);
        m.w32(at + 16, kind);
    }

    // Identity-map the first 4 GiB with 2 MiB pages.
    m.w64(PAGE_TABLES, (PAGE_TABLES + 0x1000) | 3);
    for g in 0..4 {
        let pd = PAGE_TABLES + 0x2000 + g * 0x1000;
        m.w64(PAGE_TABLES + 0x1000 + g * 8, pd | 3);
        for k in 0..512 {
            m.w64(pd + k * 8, (g << 30 | k << 21) | 0x83);
        }
    }
    m.w64(GDT + 0x10, 0x00af_9b00_0000_ffff);
    m.w64(GDT + 0x18, 0x00cf_9300_0000_ffff);

    c.gdt = (GDT, 0x1f);
    c.idt = (0, 0);
    c.cr3 = PAGE_TABLES;
    c.cr4 = 1 << 5;
    c.cr0 = 0x8000_0011;
    c.efer = 1 << 8 | 1 << 10;
    c.sel = [0x18, 0x10, 0x18, 0x18, 0x18, 0x18];
    c.rflags = 2;
    c.set_arith(0);
    c.regs = [0; 16];
    c.regs[RSI] = BOOT_PARAMS;
    c.rip = entry;
    c.tlb.flush();
    Ok(())
}
