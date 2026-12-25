//! Check decoder instruction lengths against `objdump -d -w` output on stdin.
use std::io::BufRead;
use vm::decode::{decode, DecodeError};

fn main() {
    let (mut ok, mut rejected, mut bad) = (0u64, 0u64, 0u64);
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let mut f = line.split('\t');
        let (Some(_), Some(hex), Some(text)) = (f.next(), f.next(), f.next()) else { continue };
        let bytes: Vec<u8> =
            hex.split_whitespace().filter_map(|h| u8::from_str_radix(h, 16).ok()).collect();
        if bytes.is_empty() || text.contains("(bad)") {
            continue;
        }
        match decode(&bytes) {
            Ok(i) if i.len as usize == bytes.len() => ok += 1,
            // objdump prints fwait (9b) merged with the following x87 instruction.
            Ok(_) if bytes[0] == 0x9b => ok += 1,
            Err(DecodeError::Invalid) if text.starts_with('v') || text.starts_with('k')
                || matches!(bytes[0], 0xc4 | 0xc5 | 0x62) => rejected += 1,
            r => {
                bad += 1;
                if bad <= 40 {
                    println!("{line}  => {r:?}");
                }
            }
        }
    }
    println!("ok={ok} avx_rejected={rejected} mismatched={bad}");
}
