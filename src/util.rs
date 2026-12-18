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

// ---------------------------------------------------------------------------
// Runtime data directories (bundled distribution + environment + system KiCad)
// ---------------------------------------------------------------------------

fn exe_dir() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    exe.parent().map(|p| p.to_path_buf())
}

fn bundled_dirs(name: &str) -> Vec<std::path::PathBuf> {
    let mut v = Vec::new();
    if let Some(dir) = exe_dir() {
        v.push(dir.join("libs").join(name));
        v.push(dir.join("kicad").join(name));
        if let Some(parent) = dir.parent() {
            v.push(parent.join("libs").join(name));
            v.push(parent.join("share").join("kicad").join(name));
        }
    }
    v
}

/// KiCad symbol library directory: env KICAD_SYMBOL_DIR, then bundled
/// `libs/symbols` next to the executable, then `/usr/share/kicad/symbols`.
pub fn symbol_dir() -> String {
    if let Ok(v) = std::env::var("KICAD_SYMBOL_DIR") {
        if !v.is_empty() {
            return v;
        }
    }
    for c in bundled_dirs("symbols") {
        if c.is_dir() {
            return c.to_string_lossy().to_string();
        }
    }
    "/usr/share/kicad/symbols".to_string()
}

/// KiCad footprint library directory: env KICAD_FOOTPRINT_DIR, then bundled
/// `libs/footprints`, then `/usr/share/kicad/footprints`.
pub fn footprint_dir() -> std::path::PathBuf {
    if let Ok(v) = std::env::var("KICAD_FOOTPRINT_DIR") {
        if !v.is_empty() {
            return std::path::PathBuf::from(v);
        }
    }
    for c in bundled_dirs("footprints") {
        if c.is_dir() {
            return c;
        }
    }
    std::path::PathBuf::from("/usr/share/kicad/footprints")
}

/// Candidate 3D model roots in priority order (env vars first, then bundled
/// `libs/3dmodels`, then per-user and system KiCad paths).
pub fn model_root_dirs() -> Vec<std::path::PathBuf> {
    let mut roots = Vec::new();
    for k in [
        "KICAD9_3DMODEL_DIR",
        "KICAD8_3DMODEL_DIR",
        "KICAD7_3DMODEL_DIR",
        "KICAD_3DMODEL_DIR",
        "KICAD6_3DMODEL_DIR",
        "KICAD5_3DMODEL_DIR",
    ] {
        if let Ok(v) = std::env::var(k) {
            for p in v.split(':') {
                if !p.is_empty() {
                    roots.push(std::path::PathBuf::from(p));
                }
            }
        }
    }
    for c in bundled_dirs("3dmodels") {
        roots.push(c);
    }
    if let Ok(home) = std::env::var("HOME") {
        roots.push(std::path::PathBuf::from(format!("{}/.local/share/kicad/3dmodels", home)));
    }
    for p in [
        "/usr/share/kicad/3dmodels",
        "/usr/share/kicad/packages3d",
        "/usr/share/kicad/share/kicad/3dmodels",
    ] {
        roots.push(std::path::PathBuf::from(p));
    }
    roots
}
