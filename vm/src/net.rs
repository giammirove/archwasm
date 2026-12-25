//! The network the guest sees: a virtual router that answers ARP, DNS and ping itself, and
//! turns plain HTTP requests into requests made by the embedding host. A web page cannot open
//! raw connections, so everything else is refused at once rather than left to time out.
//!
//! The link to the guest is memory: frames arrive in order and undamaged, but the guest may
//! still drop them when it is short of buffers, so data is resent if not acknowledged.

use crate::devices::Host;
use std::collections::{HashMap, VecDeque};

const GUEST: [u8; 4] = [10, 0, 2, 15];
const ROUTER: [u8; 4] = [10, 0, 2, 2];
/// Every host name resolves to this address; the HTTP `Host` header says which site is meant.
const WEB: [u8; 4] = [10, 0, 2, 4];
const ROUTER_MAC: [u8; 6] = [0x52, 0x55, 10, 0, 2, 2];
pub const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];

/// Payload of one frame when the guest accepts segments larger than the MTU.
const MAX_SEGMENTS: usize = 44;
const RESEND_NS: u64 = 300_000_000;
const MAX_REQUEST: usize = 64 << 20;
const MAX_HEAD: usize = 64 << 10;
/// Our receive window: 512 << 7 = 64 KiB. Requests are consumed as they arrive.
const WINDOW_SHIFT: u8 = 7;

const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const PSH: u8 = 8;
const ACK: u8 = 16;

/// A frame for the guest. `mss` is nonzero if it must count as several segments.
pub struct Frame {
    pub bytes: Vec<u8>,
    pub mss: u16,
}

/// Progress of a request, reported by the host.
pub enum HttpEvent<'a> {
    /// Status code and `Name: value` lines. `Content-Length` must be exact if present.
    Head(u16, &'a str),
    Data(&'a [u8]),
    End,
    Failed(&'a str),
}

struct Exchange {
    id: u32,
    http11: bool,
    close: bool,
    no_body: bool,
    started: bool,
    /// Body bytes still owed to the guest, when the length was announced.
    left: Option<u64>,
}

type Key = (u16, [u8; 4], u16); // guest port, remote address, remote port

struct Conn {
    /// Unacknowledged and unsent data; the first byte has sequence number `una`.
    tx: VecDeque<u8>,
    una: u32,
    nxt: u32,
    /// Highest sequence number ever sent; `nxt` moves back below it to resend.
    max: u32,
    window: u32,
    shift: u8,
    scaling: bool,
    mss: u16,
    rcv: u32,
    guest_iss: u32,
    closing: bool,
    guest_closed: bool,
    fin_acked: bool,
    resend_at: Option<u64>,
    tries: u32,
    rx: Vec<u8>,
    exchange: Option<Exchange>,
    continued: bool,
}

#[derive(Default)]
pub struct Net {
    pub frames: VecDeque<Frame>,
    conns: HashMap<Key, Conn>,
    requests: HashMap<u32, Key>,
    next_id: u32,
    ip_id: u16,
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}
fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
fn addr(b: &[u8], at: usize) -> [u8; 4] {
    [b[at], b[at + 1], b[at + 2], b[at + 3]]
}
fn checksum(b: &[u8]) -> u16 {
    let mut s: u32 = b.chunks(2).map(|c| (c[0] as u32) << 8 | *c.get(1).unwrap_or(&0) as u32).sum();
    while s >> 16 != 0 {
        s = (s & 0xffff) + (s >> 16);
    }
    !(s as u16)
}

impl Conn {
    fn unsent(&self) -> usize {
        self.tx.len().saturating_sub(self.nxt.wrapping_sub(self.una) as usize)
    }
    fn say(&mut self, status: &str, text: &str, close: bool) {
        self.closing |= close;
        let connection = if close { "close" } else { "keep-alive" };
        self.tx.extend(format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: {connection}\r\n\r\n{text}\n",
            text.len() + 1
        ).as_bytes());
    }
}

impl Net {
    /// Handle one Ethernet frame sent by the guest.
    pub fn receive(&mut self, f: &[u8], now: u64, host: &mut dyn Host) {
        if f.len() < 34 {
            return;
        }
        match be16(f, 12) {
            0x806 => self.arp(f),
            0x800 => {
                let ip = &f[14..];
                let (head, len) = ((ip[0] & 15) as usize * 4, be16(ip, 2) as usize);
                let fragment = be16(ip, 6) & 0x3fff != 0;
                if ip[0] >> 4 != 4 || head < 20 || len < head || len > ip.len() || fragment {
                    return;
                }
                let (ip, dst, p) = (&ip[..len], addr(ip, 16), &ip[head..len]);
                match ip[9] {
                    1 if dst == ROUTER && p.len() >= 8 && p[0] == 8 => {
                        let mut r = p.to_vec();
                        r[0] = 0;
                        r[2..4].fill(0);
                        let c = checksum(&r);
                        r[2..4].copy_from_slice(&c.to_be_bytes());
                        self.send_ip(1, dst, &r, 0);
                    }
                    6 if p.len() >= 20 => self.tcp(dst, p, now, host),
                    17 if p.len() >= 8 => self.udp(dst, ip, p, host),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn arp(&mut self, f: &[u8]) {
        if f.len() < 42 || be16(f, 20) != 1 {
            return;
        }
        let want = addr(f, 38);
        if want[..3] != GUEST[..3] || want == GUEST {
            return;
        }
        let mut r = Vec::with_capacity(42);
        r.extend(&f[6..12]);
        r.extend(ROUTER_MAC);
        r.extend(&f[12..20]);
        r.extend([0, 2]);
        r.extend(ROUTER_MAC);
        r.extend(want);
        r.extend(&f[22..32]);
        self.frames.push_back(Frame { bytes: r, mss: 0 });
    }

    fn send_ip(&mut self, proto: u8, src: [u8; 4], payload: &[u8], mss: u16) {
        let mut f = Vec::with_capacity(34 + payload.len());
        f.extend(GUEST_MAC);
        f.extend(ROUTER_MAC);
        f.extend([8, 0, 0x45, 0]);
        f.extend((20 + payload.len() as u16).to_be_bytes());
        f.extend(self.ip_id.to_be_bytes());
        self.ip_id = self.ip_id.wrapping_add(1);
        f.extend([0x40, 0, 64, proto, 0, 0]);
        f.extend(src);
        f.extend(GUEST);
        let c = checksum(&f[14..34]);
        f[24..26].copy_from_slice(&c.to_be_bytes());
        f.extend(payload);
        self.frames.push_back(Frame { bytes: f, mss });
    }

    fn udp(&mut self, dst: [u8; 4], ip: &[u8], p: &[u8], host: &mut dyn Host) {
        let port = be16(p, 2);
        let time = port == 123 && dst == ROUTER;
        if port != 53 && !time {
            // Port unreachable, quoting the start of the datagram.
            let mut r = vec![3, 3, 0, 0, 0, 0, 0, 0];
            r.extend(&ip[..ip.len().min(28)]);
            let c = checksum(&r);
            r[2..4].copy_from_slice(&c.to_be_bytes());
            return self.send_ip(1, dst, &r, 0);
        }
        let answer = if time { ntp(&p[8..], host.unix_ms()) } else { dns(&p[8..]) };
        let Some(answer) = answer else { return };
        let mut r = Vec::with_capacity(8 + answer.len());
        r.extend(&p[2..4]);
        r.extend(&p[0..2]);
        r.extend((8 + answer.len() as u16).to_be_bytes());
        r.extend([0, 0]); // no checksum
        r.extend(answer);
        self.send_ip(17, dst, &r, 0);
    }

    #[allow(clippy::too_many_arguments)]
    fn send_tcp(&mut self, key: Key, seq: u32, ack: u32, flags: u8, window: u16, opts: &[u8], data: [&[u8]; 2], mss: u16) {
        let mut s = Vec::with_capacity(20 + opts.len() + data[0].len() + data[1].len());
        s.extend(key.2.to_be_bytes());
        s.extend(key.0.to_be_bytes());
        s.extend(seq.to_be_bytes());
        s.extend(ack.to_be_bytes());
        s.extend([(20 + opts.len() as u8) << 2, flags]);
        s.extend(window.to_be_bytes());
        s.extend([0; 4]); // the device marks the checksum as already verified
        s.extend(opts);
        s.extend(data[0]);
        s.extend(data[1]);
        self.send_ip(6, key.1, &s, mss);
    }

    fn ack(&mut self, key: Key) {
        let c = &self.conns[&key];
        let (seq, rcv) = (c.nxt, c.rcv);
        let window = if c.scaling { 512 } else { 65535 };
        self.send_tcp(key, seq, rcv, ACK, window, &[], [&[], &[]], 0);
    }

    fn reset(&mut self, key: Key, host: &mut dyn Host) {
        if let Some(c) = self.conns.get(&key) {
            let (seq, rcv) = (c.nxt, c.rcv);
            self.send_tcp(key, seq, rcv, RST | ACK, 0, &[], [&[], &[]], 0);
        }
        self.forget(key, host);
    }

    fn forget(&mut self, key: Key, host: &mut dyn Host) {
        if let Some(x) = self.conns.remove(&key).and_then(|c| c.exchange) {
            self.requests.remove(&x.id);
            host.http_abort(x.id);
        }
    }

    fn tcp(&mut self, dst: [u8; 4], p: &[u8], now: u64, host: &mut dyn Host) {
        let key = (be16(p, 0), dst, be16(p, 2));
        let (mut seq, ack, flags) = (be32(p, 4), be32(p, 8), p[13]);
        let head = (p[12] >> 4) as usize * 4;
        if head < 20 || head > p.len() {
            return;
        }
        let mut data = &p[head..];
        if flags & RST != 0 {
            return self.forget(key, host);
        }
        if flags & SYN != 0 {
            if key.2 != 80 {
                return self.send_tcp(key, 0, seq.wrapping_add(1), RST | ACK, 0, &[], [&[], &[]], 0);
            }
            if self.conns.get(&key).is_none_or(|c| c.guest_iss != seq) {
                self.forget(key, host);
                self.conns.insert(key, open(p, seq, head, host.random() as u32));
            }
            let c = &self.conns[&key];
            let (iss, rcv) = (c.una.wrapping_sub(1), c.rcv);
            let mut opts = vec![2, 4, 5, 180]; // MSS 1460
            if c.scaling {
                opts.extend([1, 3, 3, WINDOW_SHIFT]);
            }
            return self.send_tcp(key, iss, rcv, SYN | ACK, 65535, &opts, [&[], &[]], 0);
        }
        let Some(c) = self.conns.get_mut(&key) else {
            return self.send_tcp(key, ack, seq, RST | ACK, 0, &[], [&[], &[]], 0);
        };
        if flags & ACK != 0 {
            c.window = (be16(p, 14) as u32) << c.shift;
            let n = ack.wrapping_sub(c.una);
            if n != 0 && n <= c.max.wrapping_sub(c.una) {
                // The FIN takes one number past the data; `tx` is empty once it is acknowledged.
                c.fin_acked |= n as usize > c.tx.len();
                c.tx.drain(..(n as usize).min(c.tx.len()));
                if c.nxt.wrapping_sub(c.una) < n {
                    c.nxt = ack;
                }
                c.una = ack;
                c.tries = 0;
                c.resend_at = (c.max != ack).then_some(now + RESEND_NS);
            }
        }
        let fin = flags & FIN != 0;
        if data.is_empty() && !fin {
            if c.fin_acked && c.guest_closed {
                self.conns.remove(&key);
                return;
            }
            return self.pump(key, now);
        }
        // Skip what was received before.
        let old = c.rcv.wrapping_sub(seq);
        if old != 0 && old < 1 << 30 {
            data = data.get(old as usize..).unwrap_or(&[]);
            seq = c.rcv;
        }
        if seq == c.rcv {
            c.rcv = c.rcv.wrapping_add(data.len() as u32);
            c.rx.extend(data);
            if fin && !c.guest_closed {
                c.guest_closed = true;
                c.rcv = c.rcv.wrapping_add(1);
            }
        }
        let over = c.fin_acked && c.guest_closed;
        self.ack(key);
        if over {
            self.conns.remove(&key);
            return;
        }
        self.next_request(key, now, host);
    }

    /// Start the next request once it has arrived completely.
    fn next_request(&mut self, key: Key, now: u64, host: &mut dyn Host) {
        let Some(c) = self.conns.get_mut(&key) else { return };
        if c.exchange.is_none() && !c.closing {
            match parse(&c.rx) {
                Parsed::Partial { wants_continue } => {
                    if wants_continue && !c.continued {
                        c.continued = true;
                        c.tx.extend(b"HTTP/1.1 100 Continue\r\n\r\n");
                    }
                    c.closing |= c.guest_closed;
                }
                Parsed::Bad(status) => c.say(status, "This request cannot be passed to the browser.", true),
                Parsed::Request { head, body, len, http11, close, no_body } => {
                    self.next_id = self.next_id.wrapping_add(1);
                    let id = self.next_id;
                    if host.http(id, &head, &c.rx[body..len]) {
                        c.exchange = Some(Exchange { id, http11, close, no_body, started: false, left: None });
                        self.requests.insert(id, key);
                    } else {
                        c.say("502 Bad Gateway", "No network access here.", true);
                    }
                    c.rx.drain(..len);
                    c.continued = false;
                }
            }
        }
        self.pump(key, now);
    }

    /// Report progress of request `id`. Returns the number of bytes waiting for the guest, or
    /// `usize::MAX` if it is no longer interested.
    pub fn http(&mut self, id: u32, ev: HttpEvent, now: u64, host: &mut dyn Host) -> usize {
        let Some(&key) = self.requests.get(&id) else { return usize::MAX };
        let c = self.conns.get_mut(&key).unwrap();
        let x = c.exchange.as_mut().unwrap();
        let mut ok = true;
        let mut done = false;
        match ev {
            HttpEvent::Head(status, headers) => {
                let mut h = format!("HTTP/1.1 {status} \r\n");
                let mut length = None;
                for (name, value) in headers.lines().filter_map(|l| l.split_once(": ")) {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.parse().ok();
                    }
                    h += &format!("{name}: {value}\r\n");
                }
                x.no_body |= matches!(status, 204 | 304);
                if !x.no_body && length.is_none() {
                    if x.http11 {
                        h += "Transfer-Encoding: chunked\r\n";
                    } else {
                        x.close = true;
                    }
                }
                x.left = length;
                x.started = true;
                h += if x.close { "Connection: close\r\n\r\n" } else { "Connection: keep-alive\r\n\r\n" };
                c.tx.extend(h.as_bytes());
            }
            HttpEvent::Data(b) if b.is_empty() || x.no_body => {}
            HttpEvent::Data(b) => match &mut x.left {
                Some(left) if *left < b.len() as u64 => ok = false,
                Some(left) => {
                    *left -= b.len() as u64;
                    c.tx.extend(b);
                }
                None if x.http11 => {
                    c.tx.extend(format!("{:x}\r\n", b.len()).as_bytes());
                    c.tx.extend(b);
                    c.tx.extend(b"\r\n");
                }
                None => c.tx.extend(b),
            },
            HttpEvent::End => {
                ok = x.no_body || x.left.unwrap_or(0) == 0;
                if x.left.is_none() && !x.no_body && x.http11 {
                    c.tx.extend(b"0\r\n\r\n");
                }
                c.closing |= x.close;
                done = true;
            }
            HttpEvent::Failed(_) if x.started => ok = false,
            HttpEvent::Failed(why) => {
                let close = x.close || !x.http11;
                c.say("502 Bad Gateway", why, close);
                done = true;
            }
        }
        if !ok {
            // Cutting the connection is the only way left to say that the body is incomplete.
            self.reset(key, host);
            return usize::MAX;
        }
        if done {
            c.exchange = None;
            self.requests.remove(&id);
            self.next_request(key, now, host);
            return 0;
        }
        let waiting = c.tx.len();
        self.pump(key, now);
        waiting
    }

    pub fn waiting(&self, id: u32) -> usize {
        self.requests.get(&id).map_or(usize::MAX, |k| self.conns[k].tx.len())
    }

    /// Send as much as the guest's window allows.
    fn pump(&mut self, key: Key, now: u64) {
        let Some(mut c) = self.conns.remove(&key) else { return };
        let window = if c.scaling { 512 } else { 65535 };
        loop {
            let sent = c.nxt.wrapping_sub(c.una) as usize;
            let n = c.unsent().min((c.window as usize).saturating_sub(sent)).min(c.mss as usize * MAX_SEGMENTS);
            let fin = c.closing && !c.fin_acked && sent + n == c.tx.len();
            if n == 0 && !fin {
                break;
            }
            let (a, b) = c.tx.as_slices();
            let cut = |s: &[u8], from: usize, to: usize| from.min(s.len())..to.min(s.len());
            let parts = [
                &a[cut(a, sent, sent + n)],
                &b[cut(b, sent.saturating_sub(a.len()), (sent + n).saturating_sub(a.len()))],
            ];
            let flags = ACK | if n != 0 { PSH } else { 0 } | if fin { FIN } else { 0 };
            let mss = if n > c.mss as usize { c.mss } else { 0 };
            self.send_tcp(key, c.nxt, c.rcv, flags, window, &[], parts, mss);
            c.nxt = c.nxt.wrapping_add(n as u32 + fin as u32);
            if c.nxt.wrapping_sub(c.una) > c.max.wrapping_sub(c.una) {
                c.max = c.nxt;
            }
            c.resend_at.get_or_insert(now + RESEND_NS);
            if fin {
                break;
            }
        }
        self.conns.insert(key, c);
    }

    /// Resend data the guest has not acknowledged for a while.
    pub fn tick(&mut self, now: u64, host: &mut dyn Host) {
        if self.deadline() > now {
            return;
        }
        let late: Vec<Key> = self.conns.iter().filter(|(_, c)| c.resend_at.is_some_and(|t| t <= now)).map(|e| *e.0).collect();
        for key in late {
            let c = self.conns.get_mut(&key).unwrap();
            c.tries += 1;
            if c.tries > 10 {
                self.reset(key, host);
                continue;
            }
            c.nxt = c.una;
            c.resend_at = Some(now + (RESEND_NS << c.tries.min(4)));
            self.pump(key, now);
        }
    }

    pub fn deadline(&self) -> u64 {
        self.conns.values().filter_map(|c| c.resend_at).min().unwrap_or(u64::MAX)
    }
}

fn open(p: &[u8], seq: u32, head: usize, iss: u32) -> Conn {
    let (mut mss, mut shift, mut o) = (536, None, &p[20..head]);
    while let [kind, rest @ ..] = o {
        match (kind, rest) {
            (0, _) => break,
            (1, _) => o = rest,
            (_, [n, ..]) if *n >= 2 && *n as usize <= o.len() => {
                match (kind, n) {
                    (2, 4) => mss = be16(o, 2).clamp(64, 1460),
                    (3, 3) => shift = Some(o[2].min(14)),
                    _ => {}
                }
                o = &o[*n as usize..];
            }
            _ => break,
        }
    }
    let first = iss.wrapping_add(1);
    Conn {
        tx: VecDeque::new(),
        una: first,
        nxt: first,
        max: first,
        window: be16(p, 14) as u32,
        shift: shift.unwrap_or(0),
        scaling: shift.is_some(),
        mss,
        rcv: seq.wrapping_add(1),
        guest_iss: seq,
        closing: false,
        guest_closed: false,
        fin_acked: false,
        resend_at: None,
        tries: 0,
        rx: Vec::new(),
        exchange: None,
        continued: false,
    }
}

/// Tell the browser's time to an NTP client.
fn ntp(q: &[u8], ms: u64) -> Option<Vec<u8>> {
    if q.len() < 48 || q[0] & 7 != 3 {
        return None;
    }
    // Seconds since 1900 with a 32-bit fraction.
    let now = ((ms / 1000 + 2_208_988_800) << 32 | ((ms % 1000) << 32) / 1000).to_be_bytes();
    let mut r = vec![q[0] & 0x38 | 4, 2, q[2], 0xf6, 0, 0, 0, 0, 0, 0, 0, 64];
    r.extend([127, 0, 0, 1]);
    r.extend(now); // when the clock was last set
    r.extend(&q[40..48]);
    r.extend(now);
    r.extend(now);
    Some(r)
}

/// Answer an address query with `WEB` and any other forward query with "no such record".
fn dns(q: &[u8]) -> Option<Vec<u8>> {
    if q.len() < 12 || q[2] & 0xf8 != 0 || be16(q, 4) != 1 {
        return None;
    }
    let mut at = 12;
    while *q.get(at)? != 0 {
        if q[at] > 63 {
            return None;
        }
        at += q[at] as usize + 1;
    }
    let question = q.get(12..at + 5)?;
    let (kind, class) = (be16(q, at + 1), be16(q, at + 3));
    let address = kind == 1 && class == 1 && question[0] != 0;
    let mut r = q[..2].to_vec();
    let reverse = kind == 12;
    r.extend([0x80 | q[2] & 1, 0x80 | if reverse { 3 } else { 0 }]);
    r.extend([0, 1, 0, address as u8, 0, 0, 0, 0]);
    r.extend(question);
    if address {
        r.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 1, 44, 0, 4]); // five minutes
        r.extend(WEB);
    }
    Some(r)
}

enum Parsed {
    Partial { wants_continue: bool },
    Bad(&'static str),
    /// `head` is the method, the URL and then the headers, one per line.
    Request { head: String, body: usize, len: usize, http11: bool, close: bool, no_body: bool },
}

fn parse(b: &[u8]) -> Parsed {
    let Some(end) = b.windows(4).position(|w| w == b"\r\n\r\n") else {
        return if b.len() > MAX_HEAD { Parsed::Bad("431 Request Header Fields Too Large") } else { Parsed::Partial { wants_continue: false } };
    };
    let bad = Parsed::Bad("400 Bad Request");
    let Ok(text) = std::str::from_utf8(&b[..end]) else { return bad };
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (Some(method), Some(target), Some(version)) = (first.next(), first.next(), first.next()) else { return bad };
    let http11 = version == "HTTP/1.1";
    if text.contains('\n') && text.replace("\r\n", "").contains(['\n', '\r']) {
        return bad;
    }
    let (mut site, mut length, mut close, mut wants_continue, mut headers) = ("", 0usize, !http11, false, String::new());
    for l in lines {
        let Some((name, value)) = l.split_once(':') else { return bad };
        let value = value.trim();
        match &*name.to_ascii_lowercase() {
            "host" => site = value,
            "content-length" => match value.parse() {
                Ok(n) => length = n,
                Err(_) => return bad,
            },
            "connection" => match &*value.to_ascii_lowercase() {
                "close" => close = true,
                "keep-alive" => close = false,
                _ => {}
            },
            "expect" => wants_continue = true,
            "transfer-encoding" => return Parsed::Bad("411 Length Required"),
            _ => headers += &format!("{name}: {value}\n"),
        }
    }
    let url = if target.starts_with("http://") {
        target.to_string()
    } else if target.starts_with('/') && !site.is_empty() {
        format!("http://{site}{target}")
    } else {
        return bad;
    };
    if length > MAX_REQUEST {
        return Parsed::Bad("413 Content Too Large");
    }
    let body = end + 4;
    if b.len() < body + length {
        return Parsed::Partial { wants_continue };
    }
    Parsed::Request {
        head: format!("{method}\n{url}\n{headers}"),
        body,
        len: body + length,
        http11,
        close,
        no_body: method == "HEAD",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        asked: Vec<(u32, String, Vec<u8>)>,
        aborted: Vec<u32>,
    }
    impl Host for Fake {
        fn now_ns(&mut self) -> u64 { 0 }
        fn unix_ms(&mut self) -> u64 { 1_500 }
        fn random(&mut self) -> u64 { 0xffff_fff0 } // sequence numbers wrap early
        fn console(&mut self, _: &[u8]) {}
        fn disk_sectors(&mut self) -> u64 { 0 }
        fn disk_read(&mut self, _: u64, _: &mut [u8]) -> bool { false }
        fn disk_write(&mut self, _: u64, _: &[u8]) -> bool { false }
        fn http(&mut self, id: u32, head: &str, body: &[u8]) -> bool {
            self.asked.push((id, head.into(), body.into()));
            true
        }
        fn http_abort(&mut self, id: u32) { self.aborted.push(id) }
    }

    /// A minimal guest TCP: acknowledges in-order data, and can lose frames.
    struct Guest { net: Net, host: Fake, now: u64, seq: u32, ack: u32, got: Vec<u8>, fin: bool, rst: bool, window: u16 }
    impl Guest {
        fn new() -> Self {
            let mut g = Guest { net: Net::default(), host: Fake::default(), now: 0, seq: 7, ack: 0, got: vec![], fin: false, rst: false, window: 1000 };
            g.send(80, SYN, &[2, 4, 5, 180, 1, 3, 3, 7], b"");
            let f = g.net.frames.pop_front().unwrap().bytes;
            assert_eq!(f[47], SYN | ACK);
            g.ack = be32(&f, 38).wrapping_add(1);
            g.seq += 1;
            g
        }
        fn send(&mut self, port: u16, flags: u8, opts: &[u8], data: &[u8]) {
            let mut p = vec![0x99, 0x99];
            p.extend(port.to_be_bytes());
            p.extend(self.seq.to_be_bytes());
            p.extend(self.ack.to_be_bytes());
            p.extend([(20 + opts.len() as u8) << 2, flags]);
            p.extend(self.window.to_be_bytes());
            p.extend([0; 4]);
            p.extend(opts);
            p.extend(data);
            let mut f = vec![0; 12];
            f.extend([8, 0, 0x45, 0]);
            f.extend((20 + p.len() as u16).to_be_bytes());
            f.extend([0, 0, 0x40, 0, 64, 6, 0, 0]);
            f.extend(GUEST);
            f.extend(WEB);
            f.extend(p);
            self.net.receive(&f, self.now, &mut self.host);
        }
        fn write(&mut self, data: &[u8]) {
            self.send(80, ACK, &[], data);
            self.seq += data.len() as u32;
        }
        /// Process pending frames, dropping those `lose` picks.
        fn settle(&mut self, mut lose: impl FnMut() -> bool) {
            while let Some(f) = self.net.frames.pop_front() {
                let f = f.bytes;
                assert_eq!(checksum(&f[14..34]), 0);
                if lose() { continue }
                let data = &f[34 + (f[46] >> 4) as usize * 4..];
                self.rst |= f[47] & RST != 0;
                if be32(&f, 38) != self.ack { continue }
                self.got.extend(data);
                self.ack = self.ack.wrapping_add(data.len() as u32);
                if f[47] & FIN != 0 { self.fin = true; self.ack = self.ack.wrapping_add(1); }
                if !data.is_empty() || f[47] & FIN != 0 { self.send(80, ACK, &[], b"") }
            }
        }
    }

    #[test]
    fn large_body_survives_loss() {
        let mut g = Guest::new();
        g.write(b"GET /a HTTP/1.1\r\nHo");
        assert!(g.host.asked.is_empty());
        g.write(b"st: x.org\r\nConnection: close\r\nAccept: */*\r\n\r\n");
        let id = g.host.asked[0].0;
        assert_eq!(g.host.asked[0].1, "GET\nhttp://x.org/a\nAccept: */*\n");
        let body: Vec<u8> = (0..3_000_000u32).map(|n| (n * n >> 7) as u8).collect();
        let (now, host) = (g.now, &mut Fake::default());
        g.net.http(id, HttpEvent::Head(200, &format!("Content-Length: {}\n", body.len())), now, host);
        for c in body.chunks(70_001) { g.net.http(id, HttpEvent::Data(c), now, host); }
        g.net.http(id, HttpEvent::End, now, host);
        let mut r = 1u32;
        for _ in 0..2000 {
            g.settle(|| { r = r.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); r >> 28 < 3 });
            if g.fin { break }
            g.now += 10_000_000_000;
            let now = g.now;
            g.net.tick(now, host);
        }
        assert!(g.fin && !g.rst);
        let at = g.got.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert!(g.got[at..] == body);
        g.send(80, FIN | ACK, &[], b"");
        assert!(g.net.conns.is_empty() && g.net.requests.is_empty());
    }

    #[test]
    fn keep_alive_chunked_and_failures() {
        let mut g = Guest::new();
        let get = b"GET / HTTP/1.1\r\nHost: x\r\n\r\n";
        g.write(&[&get[..], b"POST /p HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\n\r\nabc"].concat());
        assert_eq!(g.host.asked.len(), 1);
        let host = &mut Fake::default();
        g.net.http(1, HttpEvent::Head(200, ""), 0, host);
        g.net.http(1, HttpEvent::Data(b"hello"), 0, host);
        g.net.http(1, HttpEvent::End, 0, host);
        assert_eq!(host.asked[0].1.lines().next(), Some("POST"));
        assert_eq!(host.asked[0].2, b"abc");
        g.net.http(2, HttpEvent::Failed("no"), 0, host);
        g.settle(|| false);
        let s = String::from_utf8(g.got.clone()).unwrap();
        assert!(s.contains("chunked") && s.contains("\r\n\r\n5\r\nhello\r\n0\r\n\r\nHTTP/1.1 502"), "{s}");
        assert!(!g.fin);
        // A body shorter than announced must look like a broken connection.
        g.write(get);
        let id = g.host.asked[1].0;
        g.net.http(id, HttpEvent::Head(200, "Content-Length: 9\n"), 0, host);
        g.net.http(id, HttpEvent::End, 0, host);
        g.settle(|| false);
        assert!(g.rst && g.net.conns.is_empty());
    }

    #[test]
    fn guest_reset_aborts_and_other_ports_are_refused() {
        let mut g = Guest::new();
        g.write(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
        g.send(80, RST, &[], b"");
        assert_eq!(g.host.aborted, [1]);
        assert_eq!(g.net.waiting(1), usize::MAX);
        g.net.frames.clear();
        g.send(443, SYN, &[], b"");
        assert_eq!(g.net.frames[0].bytes[47], RST | ACK);
    }

    #[test]
    fn tells_the_time() {
        let mut q = [0u8; 48];
        q[0] = 0x23;
        q[40] = 7;
        let r = ntp(&q, 1_500).unwrap();
        assert_eq!((r.len(), r[24], be32(&r, 40), be32(&r, 44)), (48, 7, 2_208_988_801, 1 << 31));
    }

    #[test]
    fn names_resolve() {
        let q = b"\x12\x34\x01\x00\0\x01\0\0\0\0\0\0\x01a\x03org\0\0\x01\0\x01";
        let r = dns(q).unwrap();
        assert_eq!(r[r.len() - 4..], WEB);
        assert_eq!(be16(&r, 6), 1);
        assert!(dns(&q[..20]).is_none());
    }
}
