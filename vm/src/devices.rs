//! PC platform devices: PICs, PIT, UART, CMOS clock, and the virtio-mmio windows.

use crate::cpu::Bus;
use crate::mem::Mem;
use crate::net::HttpEvent;
use crate::virtio::Virtio;
use std::collections::VecDeque;

/// Services provided by the embedding host (a native process or JavaScript).
pub trait Host {
    fn now_ns(&mut self) -> u64;
    /// Milliseconds since 1970.
    fn unix_ms(&mut self) -> u64;
    fn random(&mut self) -> u64;
    fn console(&mut self, bytes: &[u8]);
    fn disk_sectors(&mut self) -> u64;
    fn disk_read(&mut self, offset: u64, buf: &mut [u8]) -> bool;
    fn disk_write(&mut self, offset: u64, buf: &[u8]) -> bool;
    /// Whether an access to this range can be served now. If not, the host starts fetching what
    /// is missing, and the request is tried again before the next stretch of execution.
    fn disk_ready(&mut self, _offset: u64, _len: u64, _write: bool) -> bool {
        true
    }
    /// Make completed writes durable. Returns false while that is in progress; the call is then
    /// repeated with the same `id`.
    fn disk_flush(&mut self, _id: u32) -> bool {
        true
    }
    /// Start an HTTP request: `head` holds the method, the URL and then `Name: value` headers,
    /// one per line. Progress is reported through `Bus::http`, never from within this call.
    /// Returns false if there is no network.
    fn http(&mut self, _id: u32, _head: &str, _body: &[u8]) -> bool {
        false
    }
    fn http_abort(&mut self, _id: u32) {}
}

#[derive(Default)]
struct Pic {
    irr: u8,
    isr: u8,
    imr: u8,
    base: u8,
    icw: u8,
    read_isr: bool,
    auto_eoi: bool,
}

impl Pic {
    fn pending(&self) -> Option<u8> {
        let r = self.irr & !self.imr;
        let n = r.trailing_zeros() as u8;
        // Only requests of higher priority than anything in service get through.
        (r != 0 && (self.isr == 0 || n < self.isr.trailing_zeros() as u8)).then_some(n)
    }
    fn ack(&mut self, n: u8) {
        self.irr &= !(1 << n);
        if !self.auto_eoi {
            self.isr |= 1 << n;
        }
    }
    fn write(&mut self, a0: bool, v: u8) {
        if a0 {
            match self.icw {
                2 => { self.base = v & !7; self.icw = 3 }
                3 => self.icw = 4,
                4 => { self.auto_eoi = v & 2 != 0; self.icw = 0 }
                _ => self.imr = v,
            }
        } else if v & 0x10 != 0 {
            *self = Pic { icw: 2, ..Default::default() };
        } else if v & 8 != 0 {
            if v & 2 != 0 {
                self.read_isr = v & 1 != 0;
            }
        } else if v & 0x60 == 0x60 {
            self.isr &= !(1 << (v & 7));
        } else if v & 0x20 != 0 {
            self.isr &= self.isr.wrapping_sub(1); // clear highest priority
        }
    }
    fn read(&self, a0: bool) -> u8 {
        if a0 { self.imr } else if self.read_isr { self.isr } else { self.irr }
    }
}

crate::fields!(Pic: irr isr imr base icw read_isr auto_eoi);
crate::fields!(PitChannel: mode access reload start latch second low armed);
crate::fields!(Uart: ier lcr mcr scr div rx thr_irq);
crate::fields!(Machine: pic pit port61 uart out cmos blk nic);

const PIT_HZ: u64 = 1_193_182;

#[derive(Default)]
struct PitChannel {
    mode: u8,
    access: u8,
    reload: u32,
    start: u64,
    latch: Option<u16>,
    second: bool,
    low: u8,
    armed: bool,
}

impl PitChannel {
    fn ticks_to_ns(t: u64) -> u64 {
        (t as u128 * 1_000_000_000 / PIT_HZ as u128) as u64
    }
    fn count(&self, now: u64) -> u16 {
        let t = (now.saturating_sub(self.start) as u128 * PIT_HZ as u128 / 1_000_000_000) as u64;
        let r = self.reload as u64;
        if r == 0 {
            0
        } else if matches!(self.mode, 2 | 3) {
            (r - t % r) as u16
        } else {
            r.wrapping_sub(t) as u16
        }
    }
    fn write(&mut self, v: u8, now: u64) {
        let full = match self.access {
            1 => v as u32,
            2 => (v as u32) << 8,
            _ if !self.second => {
                self.low = v;
                self.second = true;
                return;
            }
            _ => {
                self.second = false;
                self.low as u32 | (v as u32) << 8
            }
        };
        self.reload = if full == 0 { 0x10000 } else { full };
        self.start = now;
        self.armed = true;
    }
    fn read(&mut self, now: u64) -> u8 {
        let v = self.latch.unwrap_or_else(|| self.count(now));
        let hi = match self.access { 1 => false, 2 => true, _ => self.second };
        if self.access == 3 {
            self.second = !self.second;
        }
        if hi || self.access != 3 {
            self.latch = None;
        }
        if hi { (v >> 8) as u8 } else { v as u8 }
    }
}

#[derive(Default)]
struct Uart {
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    div: u16,
    rx: VecDeque<u8>,
    thr_irq: bool,
}

impl Uart {
    fn irq(&self) -> bool {
        (self.ier & 1 != 0 && !self.rx.is_empty()) || (self.ier & 2 != 0 && self.thr_irq)
    }
}

pub const VIRTIO_BASE: u64 = 0xd000_0000;
/// The block device uses this line and the network device, one page up, the next.
pub const VIRTIO_IRQ: u8 = 5;

pub struct Machine {
    pub host: Box<dyn Host>,
    pic: [Pic; 2],
    pit: [PitChannel; 3],
    port61: u8,
    uart: Uart,
    out: Vec<u8>,
    cmos: u8,
    pub blk: Virtio,
    nic: Virtio,
    /// See `Bus::shutdown`.
    pub shutdown: i32,
}

impl Machine {
    pub fn new(mut host: Box<dyn Host>) -> Self {
        let sectors = host.disk_sectors();
        Machine {
            host,
            pic: Default::default(),
            pit: Default::default(),
            port61: 0,
            uart: Uart::default(),
            out: Vec::new(),
            cmos: 0,
            blk: Virtio::block(sectors),
            nic: Virtio::network(),
            shutdown: 0,
        }
    }

    pub fn input(&mut self, bytes: &[u8]) {
        self.uart.rx.extend(bytes);
    }

    /// Device lines are level-triggered: a request persists until the device withdraws it.
    fn set_line(&mut self, n: u8, level: bool) {
        let (pic, bit) = (&mut self.pic[n as usize >> 3], 1 << (n & 7));
        pic.irr = if level { pic.irr | bit } else { pic.irr & !bit };
    }

    /// Re-evaluate every interrupt line and report whether the CPU has work.
    fn update_irqs(&mut self) -> bool {
        self.set_line(4, self.uart.irq());
        self.set_line(VIRTIO_IRQ, self.blk.irq());
        self.set_line(VIRTIO_IRQ + 1, self.nic.irq());
        if self.pic[1].pending().is_some() {
            self.pic[0].irr |= 4;
        } else {
            self.pic[0].irr &= !4;
        }
        self.pic[0].pending().is_some()
    }

    fn timer_deadline(&self) -> u64 {
        let c = &self.pit[0];
        if c.armed { c.start + PitChannel::ticks_to_ns(c.reload as u64).max(1) } else { u64::MAX }
    }

    fn flush_console(&mut self) {
        if !self.out.is_empty() {
            self.host.console(&self.out);
            self.out.clear();
        }
    }

    fn uart_read(&mut self, r: u16) -> u8 {
        let u = &mut self.uart;
        match r {
            0 if u.lcr & 0x80 != 0 => u.div as u8,
            1 if u.lcr & 0x80 != 0 => (u.div >> 8) as u8,
            0 => u.rx.pop_front().unwrap_or(0),
            1 => u.ier,
            2 => {
                if u.ier & 1 != 0 && !u.rx.is_empty() {
                    0xc4
                } else if u.ier & 2 != 0 && u.thr_irq {
                    u.thr_irq = false;
                    0xc2
                } else {
                    0xc1
                }
            }
            3 => u.lcr,
            4 => u.mcr,
            5 => 0x60 | !u.rx.is_empty() as u8,
            // In loopback mode the modem outputs appear on the inputs; the 8250 probe checks it.
            6 if u.mcr & 0x10 != 0 => (u.mcr & 1) << 5 | (u.mcr & 2) << 3 | (u.mcr & 0xc) << 4,
            6 => 0xb0,
            _ => u.scr,
        }
    }

    fn uart_write(&mut self, r: u16, v: u8) {
        let u = &mut self.uart;
        match r {
            0 if u.lcr & 0x80 != 0 => u.div = u.div & 0xff00 | v as u16,
            1 if u.lcr & 0x80 != 0 => u.div = u.div & 0xff | (v as u16) << 8,
            0 => {
                if u.mcr & 0x10 != 0 {
                    u.rx.push_back(v);
                    return;
                }
                u.thr_irq = true;
                self.out.push(v);
                if v == b'\n' || self.out.len() > 512 {
                    self.flush_console();
                }
            }
            1 => {
                if v & 2 != 0 && u.ier & 2 == 0 {
                    u.thr_irq = true;
                }
                u.ier = v & 0xf;
            }
            3 => u.lcr = v,
            4 => u.mcr = v,
            7 => u.scr = v,
            _ => {}
        }
    }

    fn cmos_read(&mut self) -> u8 {
        let t = self.host.unix_ms() / 1000;
        let days = (t / 86400) as i64;
        // Civil-from-days (Howard Hinnant's algorithm).
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + (month <= 2) as i64;
        let v = match self.cmos & 0x7f {
            0 => t % 60,
            2 => t / 60 % 60,
            4 => t / 3600 % 24,
            6 => (days + 4) as u64 % 7 + 1,
            7 => day as u64,
            8 => month as u64,
            9 => (year % 100) as u64,
            0x32 => (year / 100) as u64,
            0xa..=0x31 => return match self.cmos & 0x7f { 0xa => 0x26, 0xb => 2, 0xd => 0x80, _ => 0 },
            _ => 0,
        };
        (v / 10 << 4 | v % 10) as u8 // BCD, 24-hour
    }
}

impl Bus for Machine {
    fn mmio_read(&mut self, _: &mut Mem, pa: u64, size: u32) -> u64 {
        match pa.wrapping_sub(VIRTIO_BASE) {
            off @ 0..0x1000 => self.blk.read(off, size),
            off @ 0x1000..0x2000 => self.nic.read(off - 0x1000, size),
            _ => !0,
        }
    }
    fn mmio_write(&mut self, mem: &mut Mem, pa: u64, _: u32, v: u64) {
        match pa.wrapping_sub(VIRTIO_BASE) {
            off @ 0..0x1000 => self.blk.write(off, v as u32, mem, &mut *self.host),
            off @ 0x1000..0x2000 => self.nic.write(off - 0x1000, v as u32, mem, &mut *self.host),
            _ => {}
        }
    }

    fn io_read(&mut self, port: u16, size: u32) -> u32 {
        let now = self.host.now_ns();
        let b = match port {
            0x20 | 0x21 => self.pic[0].read(port & 1 != 0),
            0xa0 | 0xa1 => self.pic[1].read(port & 1 != 0),
            0x40..=0x42 => self.pit[port as usize & 3].read(now),
            0x61 => {
                let c = &self.pit[2];
                let done = c.armed && now >= c.start + PitChannel::ticks_to_ns(c.reload as u64);
                self.port61 & 0xf | (done as u8) << 5
            }
            0x71 => self.cmos_read(),
            0x3f8..=0x3ff => self.uart_read(port & 7),
            _ => return !0u32 >> (32 - size * 8),
        };
        b as u32
    }

    fn io_write(&mut self, port: u16, _: u32, v: u32) {
        let now = self.host.now_ns();
        let v = v as u8;
        match port {
            0x20 | 0x21 => self.pic[0].write(port & 1 != 0, v),
            0xa0 | 0xa1 => self.pic[1].write(port & 1 != 0, v),
            0x40..=0x42 => self.pit[port as usize & 3].write(v, now),
            0x43 => {
                let ch = v >> 6;
                if ch == 3 {
                    for k in 0..3 {
                        if v >> (k + 1) & 1 != 0 && v & 0x20 == 0 {
                            self.pit[k].latch = Some(self.pit[k].count(now));
                        }
                    }
                } else if v & 0x30 == 0 {
                    let c = &mut self.pit[ch as usize];
                    c.latch = Some(c.count(now));
                } else {
                    let mode = v >> 1 & 7;
                    self.pit[ch as usize] = PitChannel {
                        mode: if mode > 5 { mode & 3 } else { mode },
                        access: v >> 4 & 3,
                        ..Default::default()
                    };
                }
            }
            0x61 => {
                if v & 1 != 0 && self.port61 & 1 == 0 {
                    self.pit[2].start = now;
                }
                self.port61 = v;
            }
            0x64 if v == 0xfe => self.shutdown = 2,
            0x70 => self.cmos = v,
            0x3f8..=0x3ff => self.uart_write(port & 7, v),
            // Exit port used by the init script's poweroff path.
            0xf4 => self.shutdown = 1,
            _ => {}
        }
    }

    fn irq_ack(&mut self) -> Option<u8> {
        self.update_irqs();
        let n = self.pic[0].pending()?;
        self.pic[0].ack(n);
        if n == 2 {
            let m = self.pic[1].pending().unwrap_or(7);
            self.pic[1].ack(m);
            return Some(self.pic[1].base + m);
        }
        Some(self.pic[0].base + n)
    }

    fn poll(&mut self) -> bool {
        let deadline = self.timer_deadline();
        if deadline != u64::MAX {
            let now = self.host.now_ns();
            if now >= deadline {
                self.pic[0].irr |= 1;
                let c = &mut self.pit[0];
                if matches!(c.mode, 2 | 3) {
                    // Skip missed periods rather than replaying them in a burst.
                    let period = PitChannel::ticks_to_ns(c.reload as u64).max(1);
                    c.start += (now - c.start) / period * period;
                } else {
                    c.armed = false;
                }
                self.flush_console();
            }
        }
        self.update_irqs()
    }

    fn next_event_ns(&mut self) -> u64 {
        self.flush_console();
        self.timer_deadline().min(self.nic.deadline())
    }

    fn now_ns(&mut self) -> u64 {
        self.host.now_ns()
    }
    fn random(&mut self) -> u64 {
        self.host.random()
    }
    fn input(&mut self, bytes: &[u8]) {
        Machine::input(self, bytes)
    }
    fn state(&mut self, s: &mut crate::state::Stream) {
        // Open network connections are not saved; the guest finds them reset.
        crate::state::Field::io(self, s);
    }
    fn resumed(&mut self) {
        let now = self.host.now_ns();
        self.nic.replug(now);
    }
    fn service(&mut self, mem: &mut Mem) {
        let now = self.host.now_ns();
        self.nic.tick(now);
        if let Some(n) = &mut self.nic.net {
            n.tick(now, &mut *self.host);
        }
        self.nic.run_network(false, mem, &mut *self.host);
        self.blk.run_block(mem, &mut *self.host);
    }
    fn http(&mut self, id: u32, ev: Option<HttpEvent>) -> usize {
        let now = self.host.now_ns();
        match (&mut self.nic.net, ev) {
            (Some(n), Some(ev)) => n.http(id, ev, now, &mut *self.host),
            (Some(n), None) => n.waiting(id),
            _ => usize::MAX,
        }
    }
    fn shutdown(&self) -> i32 {
        self.shutdown
    }
}
