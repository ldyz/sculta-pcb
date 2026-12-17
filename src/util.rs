use std::io::Read;

/// Random UUIDv4 (from /dev/urandom; no external crate).
pub fn uuid4() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut b);
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// FNV-1a 64-bit hash (hex) of text with UUID strings stripped, so files that
/// were re-rendered with fresh random uuids hash identically (cache keys).
pub fn content_hash(s: &str) -> String {
    fn is_hex(b: u8) -> bool {
        b.is_ascii_hexdigit()
    }
    fn uuid_at(b: &[u8], i: usize) -> bool {
        // 8-4-4-4-12 hex digits
        if i + 36 > b.len() {
            return false;
        }
        for (k, &c) in b[i..i + 36].iter().enumerate() {
            let dash = matches!(k, 8 | 13 | 18 | 23);
            if dash {
                if c != b'-' {
                    return false;
                }
            } else if !is_hex(c) {
                return false;
            }
        }
        true
    }
    let b = s.as_bytes();
    let mut h: u64 = 0xcbf29ce484222325;
    let mut i = 0;
    while i < b.len() {
        if uuid_at(b, i) {
            i += 36;
            continue;
        }
        h ^= b[i] as u64;
        h = h.wrapping_mul(0x100000001b3);
        i += 1;
    }
    format!("{:016x}", h)
}

/// Format an f64 without trailing zeros (KiCad tolerates plain decimals).
pub fn f(v: f64) -> String {
    let r = (v * 1e6).round() / 1e6;
    if r == r.trunc() {
        format!("{}", r as i64)
    } else {
        let s = format!("{:.6}", r);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}
