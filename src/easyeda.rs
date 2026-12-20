//! Export a native EasyEDA Pro `.eprj` project (SQLite database) and a
//! directly importable `.epro` V2 zip archive from the flattened board model,
//! so the board can be opened/edited in JLCEDA Pro and used for JLCPCB
//! native-EDA free prototyping coupons.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::geom::{self, BoardData, GKind, PadKind};
use crate::kicad_pcb::Board;
use crate::model::Design;

const MIL: f64 = 39.37007874015748;
const OWNER_UUID: &str = "b5a3a49e3c3147308c0b1cd4712cde4d";
const EXPORT_PY: &str = include_str!("easyeda_export.py");
const SCHEMA_SQL: &str = include_str!("easyeda_schema.sql");

fn r4(x: f64) -> f64 {
    (x * 10000.0).round() / 10000.0
}

fn mil(mm: f64) -> f64 {
    r4(mm * MIL)
}

fn rot2(x: f64, y: f64, deg: f64) -> (f64, f64) {
    let r = deg.to_radians();
    let (s, c) = r.sin_cos();
    (x * c - y * s, x * s + y * c)
}

fn norm180(a: f64) -> f64 {
    let mut r = ((a + 180.0).rem_euclid(360.0)) - 180.0;
    if r <= -180.0 {
        r += 360.0;
    }
    r
}

// EasyEDA's default Designator font is smaller than KiCad's, and its text
// origin is the lower-left of the glyph cell (mirrored to the lower-right on
// the bottom layer). These constants are the measured glyph-cell offsets
// relative to the ATTR anchor, in mm, as rendered by EasyEDA Pro 4.1.128.
const ED_DESIG_DX: f64 = 0.0762;
const ED_DESIG_Y0: f64 = 0.2616;
const ED_DESIG_Y1: f64 = 0.8179;

// Stroke bounding width of the EasyEDA default font for one character (mm).
fn ed_char_width(c: char) -> f64 {
    match c {
        '0' => 0.371,
        '1' => 0.132,
        '2' => 0.371,
        '3' => 0.371,
        '4' => 0.396,
        '5' => 0.371,
        '6' => 0.345,
        '7' => 0.371,
        '8' => 0.371,
        '9' => 0.345,
        'A' => 0.424,
        'C' => 0.396,
        'J' => 0.264,
        'L' => 0.318,
        'Y' => 0.424,
        _ => 0.371,
    }
}

fn ed_designator_width(s: &str) -> f64 {
    let mut w = 0.0;
    for (i, c) in s.chars().enumerate() {
        if i > 0 {
            w += 0.28;
        }
        w += ed_char_width(c);
    }
    w
}

fn fnv1a(s: &str, mut h: u64) -> u64 {
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn hash_id(seed: &str) -> String {
    let a = fnv1a(seed, 0xcbf29ce484222325);
    let b = fnv1a(&format!("{}#2", seed), 0x9e3779b97f4a7c15);
    format!("{:016x}{:016x}", a, b)
}

fn sanitize(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' { c } else { '_' })
        .collect();
    while out.contains("__") {
        out = out.replace("__", "_");
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() {
        "X".to_string()
    } else {
        out
    }
}

fn nat_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    fn parts(s: &str) -> Vec<(bool, String)> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut digit = None;
        for c in s.chars() {
            let d = c.is_ascii_digit();
            if digit != Some(d) && !cur.is_empty() {
                out.push((digit.unwrap_or(false), cur.clone()));
                cur.clear();
            }
            digit = Some(d);
            cur.push(c);
        }
        if !cur.is_empty() {
            out.push((digit.unwrap_or(false), cur));
        }
        out
    }
    let (pa, pb) = (parts(a), parts(b));
    for i in 0..pa.len().max(pb.len()) {
        match (pa.get(i), pb.get(i)) {
            (Some(x), Some(y)) => {
                let ord = if x.0 && y.0 {
                    let nx: u64 = x.1.parse().unwrap_or(0);
                    let ny: u64 = y.1.parse().unwrap_or(0);
                    nx.cmp(&ny).then_with(|| x.1.cmp(&y.1))
                } else {
                    x.1.cmp(&y.1)
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (None, None) => break,
        }
    }
    a.cmp(b)
}

#[derive(Clone, Default, Debug)]
struct BomInfo {
    lcsc: String,
    mpn: String,
    note: String,
}

struct ModelInfo {
    uuid: String,
    title: String,
    transform: String,
}

/// Optional per-LCSC 3D model lookup: {"C60474": {"uuid","title","transform"}}.
/// Read from `lcsc_3d_models.json` next to the LCSC BOM CSV; lets the EasyEDA
/// Pro 3D preview show component bodies instead of bare pads.
fn load_models(bom_path: &Path) -> HashMap<String, ModelInfo> {
    let mut map = HashMap::new();
    let Some(p) = bom_path.parent().map(|d| d.join("lcsc_3d_models.json")) else {
        return map;
    };
    let Ok(text) = fs::read_to_string(&p) else {
        return map;
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return map;
    };
    if let Some(obj) = v.as_object() {
        for (lcsc, m) in obj {
            let uuid = m.get("uuid").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if uuid.is_empty() {
                continue;
            }
            map.insert(
                lcsc.clone(),
                ModelInfo {
                    uuid,
                    title: m.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    transform: m.get("transform").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                },
            );
        }
    }
    map
}

fn parse_csv_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut q = false;
    let mut it = line.chars().peekable();
    while let Some(c) = it.next() {
        if q {
            if c == '"' {
                if it.peek() == Some(&'"') {
                    it.next();
                    cur.push('"');
                } else {
                    q = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            q = true;
        } else if c == ',' {
            out.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    out.push(cur.trim().to_string());
    out
}

fn load_bom(path: &Path) -> HashMap<String, BomInfo> {
    let mut map = HashMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return map;
    };
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let Some(hdr) = lines.next() else {
        return map;
    };
    let cols = parse_csv_line(hdr);
    let find = |names: &[&str]| -> Option<usize> {
        cols.iter().position(|c| names.iter().any(|n| c.eq_ignore_ascii_case(n)))
    };
    let cref = find(&["Reference", "Designator", "Ref"]);
    let clcsc = find(&["LCSC", "LCSC Part #", "LCSC Part Number", "Supplier Part"]);
    let cmpn = find(&["MPN", "Manufacturer Part #", "Manufacturer Part", "Manufacturer Part Number"]);
    let cnote = find(&["Note", "Comment", "Description", "Value"]);
    let Some(cref) = cref else { return map };
    let val = |cols: &[String], idx: Option<usize>| -> String {
        idx.and_then(|i| cols.get(i)).cloned().unwrap_or_default()
    };
    for line in lines {
        let c = parse_csv_line(line);
        let r = val(&c, Some(cref));
        if r.is_empty() {
            continue;
        }
        map.insert(
            r,
            BomInfo { lcsc: val(&c, clcsc), mpn: val(&c, cmpn), note: val(&c, cnote) },
        );
    }
    map
}

struct IdGen {
    n: u64,
}

impl IdGen {
    fn new() -> Self {
        IdGen { n: 0 }
    }
    fn next(&mut self) -> String {
        self.n += 1;
        format!("e{}", self.n)
    }
}

fn num_val(x: f64) -> Value {
    if (x - x.round()).abs() < 1e-9 && x.abs() < 1e15 {
        json!(x.round() as i64)
    } else {
        json!(r4(x))
    }
}

fn line(v: Value) -> String {
    serde_json::to_string(&v).unwrap_or_default()
}

fn layer_num(name: &str) -> Option<u32> {
    match name {
        "F.Cu" => Some(1),
        "B.Cu" => Some(2),
        "In1.Cu" => Some(15),
        "In2.Cu" => Some(16),
        "In3.Cu" => Some(17),
        "In4.Cu" => Some(18),
        "In5.Cu" => Some(19),
        "In6.Cu" => Some(20),
        "In7.Cu" => Some(21),
        "In8.Cu" => Some(22),
        "F.SilkS" | "F.Silkscreen" => Some(3),
        "B.SilkS" | "B.Silkscreen" => Some(4),
        "F.Mask" => Some(5),
        "B.Mask" => Some(6),
        "F.Paste" => Some(7),
        "B.Paste" => Some(8),
        "F.Fab" => Some(13),
        _ => None,
    }
}

fn pcb_layer_defs(copper_layers: usize) -> Vec<String> {
    let mut v = vec![
        line(json!(["LAYER", 1, "TOP", "Top Layer", 3, "#ff0000", 1, "#ff0000", 0.5])),
        line(json!(["LAYER", 2, "BOTTOM", "Bottom Layer", 3, "#0000ff", 1, "#0000ff", 0.5])),
        line(json!(["LAYER", 3, "TOP_SILK", "Top Silkscreen Layer", 3, "#ffcc00", 1, "#ffcc00", 0.5])),
        line(json!(["LAYER", 4, "BOT_SILK", "Bottom Silkscreen Layer", 3, "#66cc33", 1, "#66cc33", 0.5])),
        line(json!(["LAYER", 5, "TOP_SOLDER_MASK", "Top Solder Mask Layer", 3, "#800080", 0.7, "#800080", 0.5])),
        line(json!(["LAYER", 6, "BOT_SOLDER_MASK", "Bottom Solder Mask Layer", 3, "#aa00ff", 0.7, "#aa00ff", 0.5])),
        line(json!(["LAYER", 7, "TOP_PASTE_MASK", "Top Paste Mask Layer", 3, "#808080", 1, "#808080", 0.5])),
        line(json!(["LAYER", 8, "BOT_PASTE_MASK", "Bottom Paste Mask Layer", 3, "#800000", 1, "#800000", 0.5])),
        line(json!(["LAYER", 9, "TOP_ASSEMBLY", "Top Assembly Layer", 3, "#33cc99", 1, "#33cc99", 0.5])),
        line(json!(["LAYER", 10, "BOT_ASSEMBLY", "Bottom Assembly Layer", 3, "#5555ff", 1, "#5555ff", 0.5])),
        line(json!(["LAYER", 11, "OUTLINE", "Board Outline Layer", 3, "#ff00ff", 1, "#ff00ff", 0.5])),
        line(json!(["LAYER", 12, "MULTI", "Multi-Layer", 3, "#c0c0c0", 1, "#c0c0c0", 0.5])),
        line(json!(["LAYER", 13, "DOCUMENT", "Document Layer", 3, "#ffffff", 1, "#ffffff", 0.5])),
        line(json!(["LAYER", 14, "MECHANICAL", "Mechanical Layer", 3, "#f022f0", 1, "#f022f0", 0.5])),
    ];
    let colors = [
        "#999966", "#008000", "#00ff00", "#bc8e00", "#70dbfa", "#00cc66", "#9966ff", "#800080",
        "#008080", "#15935f", "#000080", "#00b400", "#2e4756", "#99842f", "#ffffaa", "#99842f",
        "#2e4756", "#3535ff", "#8000bc", "#43ae5f", "#c3ecce", "#728978", "#39503f", "#0c715d",
        "#5a8a80", "#2b937e", "#23999d", "#45b4e3", "#215da1", "#4564d7", "#6969e9", "#9069e9",
    ];
    let n_inner = copper_layers.saturating_sub(2).min(colors.len());
    for (i, c) in colors.iter().enumerate() {
        let typ = if i < n_inner { 3 } else { 0 };
        v.push(line(json!(["LAYER", 15 + i, "SIGNAL", format!("Inner{}", i + 1), typ, c, 1, c, 0.5])));
    }
    for i in 0..n_inner {
        v.push(line(json!(["LAYER", 361 + i, "SUBSTRATE", format!("Dielectric{}", i + 1), 0, "#000000", 0, "#000000", 0.5])));
    }
    let tail: [(u32, &str, &str, u32, &str); 12] = [
        (47, "HOLE", "Hole Layer", 3, "#222222"),
        (48, "COMPONENT_SHAPE", "Component Shape Layer", 3, "#00cccc"),
        (49, "COMPONENT_MARKING", "Component Marking Layer", 3, "#66ffcc"),
        (50, "PIN_SOLDERING", "Pin Soldering Layer", 3, "#cc9999"),
        (51, "PIN_FLOATING", "Pin Floating Layer", 3, "#ff99ff"),
        (52, "COMPONENT_MODEL", "Component Model Layer", 0, "#ffffff"),
        (53, "3D_SHELL_OUTLINE", "3D Shell Outline Layer", 3, "#66ff99"),
        (54, "3D_SHELL_TOP", "3D Shell Top Layer", 3, "#ffccff"),
        (55, "3D_SHELL_BOTTOM", "3D Shell Bottom Layer", 3, "#0066cc"),
        (56, "DRILL_DRAWING", "Drill Drawing Layer", 3, "#99ffff"),
        (57, "OTHER", "Ratline", 7, "#6464ff"),
        (58, "TOP_STIFFENER", "Top Stiffener Layer", 0, "#eee666"),
    ];
    for (id, name, label, typ, c) in tail {
        v.push(line(json!(["LAYER", id, name, label, typ, c, 1, c, 0.5])));
    }
    v
}

fn footprint_layer_defs() -> Vec<String> {
    vec![
        line(json!(["LAYER", 1, "TOP", "Top Layer", 3, "#ff0000", 1, "#7f0000", 1])),
        line(json!(["LAYER", 2, "BOTTOM", "Bottom Layer", 3, "#0000ff", 1, "#00007f", 1])),
        line(json!(["LAYER", 3, "TOP_SILK", "Top Silkscreen Layer", 3, "#ffcc00", 1, "#7f6600", 1])),
        line(json!(["LAYER", 4, "BOT_SILK", "Bottom Silkscreen Layer", 3, "#66cc33", 1, "#336619", 1])),
        line(json!(["LAYER", 5, "TOP_SOLDER_MASK", "Top Solder Mask Layer", 3, "#800080", 1, "#400040", 1])),
        line(json!(["LAYER", 6, "BOT_SOLDER_MASK", "Bottom Solder Mask Layer", 3, "#aa00ff", 1, "#55007f", 1])),
        line(json!(["LAYER", 7, "TOP_PASTE_MASK", "Top Paste Mask Layer", 3, "#808080", 1, "#404040", 1])),
        line(json!(["LAYER", 8, "BOT_PASTE_MASK", "Bottom Paste Mask Layer", 3, "#800000", 1, "#400000", 1])),
        line(json!(["LAYER", 9, "TOP_ASSEMBLY", "Top Assembly Layer", 3, "#33cc99", 1, "#19664c", 1])),
        line(json!(["LAYER", 10, "BOT_ASSEMBLY", "Bottom Assembly Layer", 3, "#5555ff", 1, "#2a2a7f", 1])),
        line(json!(["LAYER", 11, "OUTLINE", "Board Outline Layer", 3, "#ff00ff", 1, "#7f007f", 1])),
        line(json!(["LAYER", 12, "MULTI", "Multi-Layer", 3, "#c0c0c0", 1, "#606060", 1])),
        line(json!(["LAYER", 13, "DOCUMENT", "Document Layer", 3, "#ffffff", 1, "#7f7f7f", 1])),
        line(json!(["LAYER", 14, "MECHANICAL", "Mechanical Layer", 3, "#f022f0", 1, "#781178", 1])),
        line(json!(["LAYER", 47, "HOLE", "Hole Layer", 3, "#222222", 1, "#111111", 1])),
        line(json!(["LAYER", 48, "COMPONENT_SHAPE", "Component Shape Layer", 1, "#00cccc", 1, "#006666", 1])),
        line(json!(["LAYER", 49, "COMPONENT_MARKING", "Component Marking Layer", 1, "#66ffcc", 1, "#337f66", 1])),
        line(json!(["LAYER", 50, "PIN_SOLDERING", "Pin Soldering Layer", 3, "#cc9999", 1, "#664c4c", 1])),
        line(json!(["LAYER", 51, "PIN_FLOATING", "Pin Floating Layer", 1, "#ff99ff", 1, "#7f4c7f", 1])),
    ]
}

fn rule_lines() -> Vec<String> {
    // Real EasyEDA Pro rule format (object-form otherClearance/viaSize etc.).
    // Clearances lowered to 3.5 mil / 0.15 mm holes: EasyEDA has no round-rect pad
    // shape (KiCad roundrect -> RECT), so square-corner pad-via distances are
    // ~0.02 mm smaller than KiCad; 3.5 mil and 6 mil hole clearance stay within
    // the actual geometry (min pad-via 0.093 mm, min hole-hole 0.162 mm).
    [
        r#"["RULE","1","copperThickness1oz",1,["mm",[[4.0157],[3.5,3.5],[3.5,3.5,3.5],[3.5,3.5,3.5,3.5],[3.5,3.5,3.5,3.5,3.5],[6.0,3.5,3.5,3.5,3.5,3.5],[3.5,3.5,3.5,3.5,3.5,6.0,3.5],[3.5,3.5,3.5,3.5,3.5,3.5,3.5,3.5],[6.0,6.0,6.0,6.0,6.0,6.0,6.0,6.0],[3.5,3.5,3.5,3.5,3.5,3.5,3.5,3.5,3.5]]]]"#,
        r#"["RULE","1","copperThickness2oz",0,["mm",[[7.9921],[3.5,3.5],[3.5,3.5,3.5],[3.5,3.5,3.5,3.5],[3.5,3.5,3.5,3.5,3.5],[6.0,3.5,3.5,3.5,3.5,3.5],[3.5,3.5,3.5,3.5,3.5,3.5,3.5],[3.5,3.5,3.5,3.5,3.5,3.5,3.5,3.5],[6.0,6.0,6.0,6.0,6.0,6.0,6.0,6.0],[3.5,3.5,3.5,3.5,3.5,3.5,3.5,3.5,3.5]]]]"#,
        r#"["RULE","2","otherClearance",1,{"unit":"mm","deviceClearance":0,"thru2SmdClearance":0,"holeClearance":6.0}]"#,
        r#"["RULE","3","copperThickness1oz",1,["mm",5,10,100]]"#,
        r#"["RULE","3","copperThickness2oz",0,["mm",7.9921,10,100]]"#,
        r#"["RULE","11","netLength",1,{"unit":"mm","netLenMin":null,"netLenMax":null}]"#,
        r#"["RULE","10","differentialPair",1,["mm",5,10,100,6,6,null,10]]"#,
        r#"["RULE","4","blindVia",1,{"blinds":{"content":[]}}]"#,
        r#"["RULE","5","viaSize",1,{"unit":"mm","minRadius":9.8425,"defRadius":12.0079,"maxRadius":196.8504,"minInner":5.9055,"defInner":6.0039,"maxInner":124.0157}]"#,
        r#"["RULE","6","innerPlane",1,["mm",10,10,0,0,0,90,0,10,10,90]]"#,
        r#"["RULE","7","copperRegion",1,["mm",9,9,0,9,9,90,0,0,9,9,90]]"#,
        r#"["RULE","8","pasteMaskExpansion",1,{"unit":"mm","padTopExpan":0,"padBotExpan":0,"testPointTopExpan":-1000,"testPointBotExpan":-1000}]"#,
        r#"["RULE","9","solderMaskExpansion",1,{"unit":"mm","padTopExpan":2,"padBotExpan":2,"viaTopExpan":-1000,"viaBotExpan":-1000,"testPointTopExpan":2,"testPointBotExpan":2}]"#,
        r#"["RULE","12","Common",1,{"routingCorner":0,"isKeep":1,"viaQuantity":0,"routingEffectPriority":1,"layers":[1,2],"ignoreNets":[]}]"#,
    ]
    .into_iter()
    .map(|s| s.to_string())
    .collect()
}

fn primitive_lines() -> Vec<String> {
    [
        r#"["PRIMITIVE","ALL",1,1]"#,
        r#"["PRIMITIVE","COMPONENT",1,1]"#,
        r#"["PRIMITIVE","PROPERTY",1,1]"#,
        r#"["PRIMITIVE","COMPONENTSILK",1,1]"#,
        r#"["PRIMITIVE","TRACK",1,1]"#,
        r#"["PRIMITIVE","VIA",1,1]"#,
        r#"["PRIMITIVE","TESTPOINT",1,1]"#,
        r#"["PRIMITIVE","PAD",1,1]"#,
        r#"["PRIMITIVE","PADSPAIR",1,0]"#,
        r#"["PRIMITIVE","NETWORK",1,0]"#,
        r#"["PRIMITIVE","SUTUREHOLE",1,1]"#,
        r#"["PRIMITIVE","TEARDROP",1,0]"#,
        r#"["PRIMITIVE","RATLINE",0,0]"#,
        r#"["PRIMITIVE","GROUP",1,0]"#,
        r#"["PRIMITIVE","TEXT",1,1]"#,
        r#"["PRIMITIVE","IMAGE",1,1]"#,
        r#"["PRIMITIVE","PICTURE",1,1]"#,
        r#"["PRIMITIVE","DIMENSION",1,1]"#,
        r#"["PRIMITIVE","BOARDOUTLINE",1,1]"#,
        r#"["PRIMITIVE","SLOTREGION",1,1]"#,
        r#"["PRIMITIVE","FILLREGIEN",1,1]"#,
        r#"["PRIMITIVE","COPPEROUTLINE",1,1]"#,
        r#"["PRIMITIVE","COPPERFILLED",1,0]"#,
        r#"["PRIMITIVE","PROHIBITEDREGION",1,1]"#,
        r#"["PRIMITIVE","CONSTRAINT",1,1]"#,
        r#"["PRIMITIVE","LINE",1,1]"#,
        r#"["PRIMITIVE","LOCKED",1,1]"#,
        r#"["PRIMITIVE","UNLOCKED",1,1]"#,
        r#"["PRIMITIVE","SHELL",1,1]"#,
        r#"["PRIMITIVE","BOSS",1,1]"#,
        r#"["PRIMITIVE","CREASE",1,1]"#,
        r#"["PRIMITIVE","TOPSHELLCUT",1,1]"#,
        r#"["PRIMITIVE","SIDESHELLCUT",1,1]"#,
        r#"["PRIMITIVE","TOPBOTTOMENTITY",1,1]"#,
        r#"["PRIMITIVE","SIDEENTITY",1,1]"#,
        r#"["PRIMITIVE","FPC_STIFFENER",1,1]"#,
    ]
    .into_iter()
    .map(|s| s.to_string())
    .collect()
}

fn layer_phys_lines(layers: usize) -> Vec<String> {
    let mut v: Vec<String> = vec![
        line(json!(["LAYER_PHYS", 3, "", 0, 0, 0, 1])),
        line(json!(["LAYER_PHYS", 7, "", 0, 0, 0, 1])),
        line(json!(["LAYER_PHYS", 5, "", 0.394, 3.3, 0.02, 1])),
        line(json!(["LAYER_PHYS", 1, "", 1.378, 0, 0, 1])),
    ];
    let n_inner = layers.saturating_sub(2).min(32);
    for i in 0..n_inner {
        let layer_id = 15 + i as u32;
        if i == 0 {
            v.push(line(json!(["LAYER_PHYS", 361, "PP", 18.898, 4.5, 0, 1])));
        } else {
            v.push(line(json!(["LAYER_PHYS", 361 + i as u32, "FR4", 18.898, 4.5, 0, 1])));
        }
        v.push(line(json!(["LAYER_PHYS", layer_id, "", 1.378, 0, 0, 1])));
    }
    if n_inner > 0 {
        v.push(line(json!(["LAYER_PHYS", 361 + n_inner as u32, "PP", 18.898, 4.5, 0, 1])));
    } else {
        v.push(line(json!(["LAYER_PHYS", 361, "FR4", 59.449, 4.5, 0, 1])));
    }
    v.push(line(json!(["LAYER_PHYS", 2, "", 1.378, 0, 0, 1])));
    v.push(line(json!(["LAYER_PHYS", 6, "", 0.394, 3.3, 0.02, 1])));
    v.push(line(json!(["LAYER_PHYS", 8, "", 0, 0, 0, 1])));
    v.push(line(json!(["LAYER_PHYS", 4, "", 0, 0, 0, 1])));
    v
}

fn now_parts() -> (i64, String) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    // civil date from days
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let ts = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    );
    (secs, ts)
}

// ---------------------------------------------------------------- part model

#[derive(Clone)]
struct SymPin {
    num: String,
    name: String,
    ptype: String,
}

struct Part {
    reference: String,
    value: String,
    package: String,
    x: f64,
    y: f64,
    rot: f64,
    bottom: bool,
    sym_key: String,
    pins: Vec<SymPin>,
    nets: HashMap<String, String>,
    device_uuid: String,
    fp_uuid: String,
    fp_title: String,
    fp_pad_ids: Vec<String>,
    uid: String,
    prim: String,
    designator_pos: (f64, f64),
}

struct SymbolDef {
    key: String,
    uuid: String,
    part_name: String,
    title: String,
    doc_title: String,
    data_str: String,
    pins_layout: HashMap<String, (f64, f64)>, // pin num -> symbol-local connection point
    height: f64,
}

struct FootprintDef {
    key: String,
    uuid: String,
    title: String,
    doc_title: String,
    data_str: String,
    pad_ids: Vec<String>,
}

struct DeviceDef {
    uuid: String,
    title: String,
    display_title: String,
    attrs: BTreeMap<String, String>,
}

struct LocalPad {
    num: String,
    shape: Value,
    layer: u32,
    x: f64,
    y: f64,
    angle: f64,
    hole: Value,
    hole_angle: f64,
    sig: String,
}

fn pad_shape_json(pad: &geom::Pad) -> (Value, String) {
    let w = mil(pad.shape.w);
    let h = mil(pad.shape.h);
    match pad.shape.kind {
        PadKind::Circle => (json!(["ELLIPSE", num_val(w), num_val(w)]), "C".to_string()),
        PadKind::Rect => (json!(["RECT", num_val(w), num_val(h)]), "R".to_string()),
        PadKind::Oval => (json!(["OVAL", num_val(w), num_val(h)]), "O".to_string()),
        PadKind::RoundRect => (json!(["RECT", num_val(w), num_val(h)]), "Q".to_string()),
    }
}

fn pad_layer(pad: &geom::Pad, bottom: bool) -> u32 {
    // Footprint definitions are kept in top-side convention: EasyEDA flips
    // layers itself when a component is placed on the bottom side. A pad
    // whose copper side already matches the placement side sits on layer 1 in
    // the definition; the opposite-side SMD pad stays on layer 2 (e.g. the
    // USB-C plug footprint has A-row pads on top and B-row pads on bottom).
    let has_f = pad.copper.iter().any(|l| l == "F.Cu");
    let has_b = pad.copper.iter().any(|l| l == "B.Cu");
    if has_f && has_b {
        12
    } else if bottom {
        if has_b { 1 } else { 2 }
    } else if has_f {
        1
    } else {
        2
    }
}

fn snap(v: f64) -> f64 {
    // Kill signed zero and sin/cos residue (e.g. 1e-17) so the same pad
    // reached through different rotations/sides produces the same value.
    if v.abs() < 1e-9 {
        0.0
    } else {
        v
    }
}

fn canon_pad_angle(a: f64) -> f64 {
    // Rect/roundrect/oval/circle pads are invariant under 180° rotation, so
    // reduce to [0,180) and snap float noise (90.0000001, 179.9999999, -0).
    let mut r = a.rem_euclid(180.0);
    if r < 1e-6 || 180.0 - r < 1e-6 {
        r = 0.0;
    } else if (r - 90.0).abs() < 1e-6 {
        r = 90.0;
    }
    let r = snap((r * 10000.0).round() / 10000.0);
    if r >= 180.0 {
        0.0
    } else {
        r
    }
}

fn local_pad(pad: &geom::Pad, part_x: f64, part_y: f64, part_rot: f64, bottom: bool) -> LocalPad {
    let dx = pad.shape.x - part_x;
    let dy = pad.shape.y - part_y;
    let (px, py) = rot2(dx, dy, part_rot);
    // Physical (EasyEDA Y-up) footprint-local frame is the vertical mirror of
    // the KiCad local frame: negate Y and mirror the pad angle.
    let (lx, ly, lang) = if bottom {
        (px, py, part_rot + pad.shape.angle)
    } else {
        (px, -py, -part_rot - pad.shape.angle)
    };
    // Canonical top-side local coordinates, quantized in mil (0.0001 mil =
    // 2.5e-6 mm) so floating-point noise from the world->local round trip
    // cannot split identical footprints into different keys.
    let qx = snap(r4(mil(lx)));
    let qy = snap(r4(mil(ly)));
    let qang = canon_pad_angle(lang);
    let qw = snap(r4(pad.shape.w));
    let qh = snap(r4(pad.shape.h));
    let (shape, skind) = pad_shape_json(pad);
    let layer = pad_layer(pad, bottom);
    // EasyEDA SLOT length runs along the pad's local X axis; KiCad's oval
    // drill dimensions are (x, y), so a Y-long slot needs relativeAngle 90.
    let mut hole_angle = 0.0;
    let hole = if pad.drill > 1e-9 {
        if let Some((hw, hh)) = pad.hole {
            if (hw - hh).abs() > 1e-6 {
                if hh > hw {
                    hole_angle = 90.0;
                }
                json!(["SLOT", num_val(mil(hw.max(hh))), num_val(mil(hw.min(hh)))])
            } else {
                json!(["ROUND", num_val(mil(pad.drill)), num_val(mil(pad.drill))])
            }
        } else {
            json!(["ROUND", num_val(mil(pad.drill)), num_val(mil(pad.drill))])
        }
    } else {
        Value::Null
    };
    let hole_sig = format!("{}@{}", serde_json::to_string(&hole).unwrap_or_default(), hole_angle);
    let sig = format!(
        "{}:{}:{}:{:.4},{:.4},{:.2}:{:.4}x{:.4}:{}",
        pad.num, skind, layer, qx, qy, qang, qw, qh, hole_sig
    );
    LocalPad {
        num: pad.num.clone(),
        shape,
        layer,
        x: qx,
        y: qy,
        angle: qang,
        hole,
        hole_angle,
        sig,
    }
}

fn fp_key(package: &str, pads: &[LocalPad]) -> String {
    // Footprint definitions are side- and rotation-invariant (local_pad emits
    // canonical top-side coordinates), so identical packages share one
    // footprint and therefore one device instead of splitting BOM rows.
    let mut s = package.to_string();
    for p in pads {
        s.push('|');
        s.push_str(&p.sig);
    }
    s
}

fn sorted_pads<'a>(data: &'a BoardData, reference: &str) -> Vec<&'a geom::Pad> {
    let mut pads: Vec<&geom::Pad> = data.pads.iter().filter(|p| p.reference == reference).collect();
    pads.sort_by(|a, b| nat_cmp(&a.num, &b.num));
    pads
}

// ---------------------------------------------------------------- exporter

pub fn export(
    board_path: &Path,
    out_path: &Path,
    project_name: &str,
    design: Option<&Design>,
    bom_path: Option<&Path>,
) -> Result<String, String> {
    let board = Board::load(board_path).map_err(|e| format!("load board: {}", e))?;
    let data: BoardData = geom::extract(&board);
    let bom = bom_path.map(load_bom).unwrap_or_default();
    let models = bom_path.map(load_models).unwrap_or_default();

    // EasyEDA Pro's PCB canvas/footprint documents are Y-up (KiCad's board
    // file is Y-down), so every board Y must be mirrored about yc = ymin+ymax
    // of the outline: y_easyeda = yc - y_kicad. Copying KiCad Y unchanged
    // produces a vertically mirrored board (asymmetric parts like the USB-C
    // plug end up mirrored and pointing into the board). Footprint-local Y
    // and pad angles are mirrored in `local_pad`.
    let yc: f64 = data
        .outline
        .as_ref()
        .filter(|o| !o.pts.is_empty())
        .map(|o| {
            let (mut ymin, mut ymax) = (f64::INFINITY, f64::NEG_INFINITY);
            for (_, y) in &o.pts {
                ymin = ymin.min(*y);
                ymax = ymax.max(*y);
            }
            ymin + ymax
        })
        .unwrap_or(0.0);
    let fy = |y: f64| yc - y;

    let places: Vec<geom::Place> = {
        let mut v = data.places.clone();
        v.sort_by(|a, b| nat_cmp(&a.reference, &b.reference));
        v
    };

    // ---- parts -----------------------------------------------------------
    let mut parts: Vec<Part> = Vec::new();
    for (idx, pl) in places.iter().enumerate() {
        let bottom = pl.side == "bottom";
        let pads: Vec<&geom::Pad> = sorted_pads(&data, &pl.reference);
        // symbol pins: from design when available, else from pads
        let dpart = design.and_then(|d| d.parts.iter().find(|p| p.reference == pl.reference));
        let (sym_key, mut pins) = if let Some(dp) = dpart {
            let mut pins: Vec<SymPin> = dp
                .sym
                .pins
                .iter()
                .map(|p| SymPin { num: p.num.clone(), name: p.name.clone(), ptype: p.ptype.clone() })
                .collect();
            (dp.sym.lib_id.clone(), std::mem::take(&mut pins))
        } else {
            let mut pins: Vec<SymPin> = pads
                .iter()
                .map(|p| SymPin { num: p.num.clone(), name: p.num.clone(), ptype: "passive".to_string() })
                .collect();
            let key = format!("SYN_{}", sanitize(&pl.value));
            (key, std::mem::take(&mut pins))
        };
        pins.sort_by(|a, b| nat_cmp(&a.num, &b.num));
        for pad in &pads {
            if !pins.iter().any(|p| p.num == pad.num) {
                pins.push(SymPin { num: pad.num.clone(), name: pad.num.clone(), ptype: "passive".to_string() });
            }
        }
        // EasyEDA requires pin numbers to be unique inside a symbol; stacked
        // KiCad pins (e.g. USB-C shield S1/S2) must be collapsed.
        let mut seen_pins = std::collections::HashSet::new();
        pins.retain(|p| seen_pins.insert(p.num.clone()));
        let mut nets: HashMap<String, String> = HashMap::new();
        for pad in &pads {
            if !pad.net.is_empty() {
                nets.entry(pad.num.clone()).or_insert_with(|| pad.net.clone());
            }
        }
        parts.push(Part {
            reference: pl.reference.clone(),
            value: pl.value.clone(),
            package: pl.package.clone(),
            x: pl.x,
            y: pl.y,
            rot: pl.rot,
            bottom,
            sym_key,
            pins,
            nets,
            device_uuid: String::new(),
            fp_uuid: String::new(),
            fp_title: String::new(),
            fp_pad_ids: Vec::new(),
            uid: format!("gge{}", idx + 1),
            prim: String::new(),
            designator_pos: (0.0, 0.0),
        });
    }

    // ---- symbols ---------------------------------------------------------
    let mut sym_defs: BTreeMap<String, SymbolDef> = BTreeMap::new();
    for part in &parts {
        if sym_defs.contains_key(&part.sym_key) {
            continue;
        }
        let key = part.sym_key.clone();
        let uuid = hash_id(&format!("symbol|{}", key));
        let base_title = sanitize(&key).to_lowercase();
        let title = format!("sculta_{}", base_title);
        let doc_title = format!("SCULTA_{}", sanitize(&key).to_uppercase());
        let part_name = format!("{}.1", doc_title);
        let sym_name = doc_title.clone();
        let n = part.pins.len().max(1);
        let left_n = (n + 1) / 2;
        let right_n = n - left_n;
        let rows = left_n.max(right_n);
        let top = -((rows as f64 - 1.0) * 20.0) / 2.0;
        let body_top = top - 20.0;
        let body_bot = top + (rows as f64 - 1.0) * 20.0 + 20.0;
        let mut lines: Vec<String> = Vec::new();
        lines.push(line(json!(["DOCTYPE", "SYMBOL", "1.0"])));
        lines.push(line(json!(["HEAD", {"symbolType": 2, "originX": 0, "originY": 0, "version": "0.13.0"}])));
        lines.push(line(json!(["LINESTYLE", "st1", null, null, null, null])));
        lines.push(line(json!(["FONTSTYLE", "st2", null, null, null, null, null, null, null, null, null, 0])));
        lines.push(line(json!(["FONTSTYLE", "st3", null, null, null, null, 0, 0, 0, 0, 2, 2])));
        lines.push(line(json!(["FONTSTYLE", "st4", null, null, null, null, 0, 0, 0, 0, 2, 0])));
        lines.push(line(json!(["PART", part_name, {"BBOX": [-50, body_top, 50, body_bot]}])));
        lines.push(line(json!(["ATTR", "e1", "", "Symbol", sym_name, false, false, null, null, 0, "st2", 0])));
        lines.push(line(json!(["ATTR", "e2", "", "Designator", "U?", false, false, null, null, 0, "st2", 0])));
        lines.push(line(json!(["RECT", "e3", -20, body_top, 20, body_bot, 0, 0, 0, "st1", 0])));
        let mut layout: HashMap<String, (f64, f64)> = HashMap::new();
        let mut nid = 4u64;
        let mut li = 0usize;
        let mut ri = 0usize;
        for pin in &part.pins {
            let (px, py, rot, side) = if li < left_n {
                let y = top + li as f64 * 20.0;
                li += 1;
                (-40.0, y, 0, -1)
            } else {
                let y = top + ri as f64 * 20.0;
                ri += 1;
                (40.0, y, 180, 1)
            };
            let pid = format!("e{}", nid);
            nid += 1;
            layout.insert(pin.num.clone(), (px, py));
            lines.push(line(json!(["PIN", pid, 1, 1, px, py, 10, rot, null, 0, 0, 1])));
            let name = if pin.name.is_empty() { pin.num.clone() } else { pin.name.clone() };
            lines.push(line(json!(["ATTR", format!("e{}", nid), pid, "NAME", name, false, false, null, null, 0, "st3", 0])));
            nid += 1;
            lines.push(line(json!(["ATTR", format!("e{}", nid), pid, "NUMBER", pin.num.clone(), false, true, 10.0 * side as f64, py, 0, "st4", 0])));
            nid += 1;
            let pt = match pin.ptype.as_str() {
                "bidirectional" | "tri_state" => "BI",
                "output" | "open_collector" | "open_emitter" => "OUT",
                _ => "IN",
            };
            lines.push(line(json!(["ATTR", format!("e{}", nid), pid, "Pin Type", pt, false, false, null, null, 0, "st2", 0])));
            nid += 1;
        }
        sym_defs.insert(
            key.clone(),
            SymbolDef {
                key,
                uuid,
                part_name,
                title,
                doc_title,
                data_str: lines.join("\n"),
                pins_layout: layout,
                height: body_bot - body_top,
            },
        );
    }

    // ---- footprints ------------------------------------------------------
    let mut fp_defs: BTreeMap<String, FootprintDef> = BTreeMap::new();
    let mut fp_titles: HashMap<String, String> = HashMap::new();
    for part in &mut parts {
        let pads: Vec<&geom::Pad> = sorted_pads(&data, &part.reference);
        let lpads: Vec<LocalPad> = pads
            .iter()
            .map(|p| local_pad(p, part.x, part.y, part.rot, part.bottom))
            .collect();
        let key = fp_key(&part.package, &lpads);
        if let Some(def) = fp_defs.get(&key) {
            part.fp_uuid = def.uuid.clone();
            part.fp_title = def.title.clone();
            part.fp_pad_ids = def.pad_ids.clone();
            continue;
        }
        let uuid = hash_id(&format!("footprint|{}|{}", key, fp_defs.len()));
        let mut title = sanitize(&part.package);
        if fp_titles.contains_key(&title) {
            title = format!("{}_{}", title, fp_defs.len());
        }
        fp_titles.insert(title.clone(), key.clone());
        let mut ids = IdGen::new();
        let mut lines: Vec<String> = Vec::new();
        lines.push(line(json!(["DOCTYPE", "FOOTPRINT", "1.3"])));
        lines.extend(footprint_layer_defs());
        lines.push(line(json!(["ACTIVE_LAYER", 1])));
        let mut pad_ids: Vec<String> = Vec::new();
        for lp in &lpads {
            let id = ids.next();
            pad_ids.push(id.clone());
            lines.push(line(json!([
                "PAD",
                id,
                0,
                "",
                lp.layer,
                lp.num,
                num_val(lp.x),
                num_val(lp.y),
                num_val(lp.angle),
                lp.hole,
                lp.shape,
                [],
                0,
                0,
                num_val(lp.hole_angle),
                1,
                0,
                2,
                2,
                0,
                0,
                0
            ])));
        }
        lines.push(line(json!([
            "ATTR", ids.next(), 0, "", 3, null, null, "Footprint", title, 0, 0, "default", 45, 6, 0, 0, 3, 0, 0, 0, 0, 0
        ])));
        lines.push(line(json!([
            "ATTR", ids.next(), 0, "", 3, null, null, "Designator", "U?", 0, 0, "default", 45, 6, 0, 0, 3, 0, 0, 0, 0, 0
        ])));
        lines.push(line(json!(["CANVAS", 0, 0, "mil", 5, 5])));
        let def = FootprintDef {
            key: key.clone(),
            uuid: uuid.clone(),
            title: title.clone(),
            doc_title: format!("SCULTA_{}", sanitize(&title).to_uppercase()),
            data_str: lines.join("\n"),
            pad_ids: pad_ids.clone(),
        };
        part.fp_uuid = uuid;
        part.fp_title = title;
        part.fp_pad_ids = pad_ids;
        fp_defs.insert(key, def);
    }

    // ---- devices ---------------------------------------------------------
    let mut dev_defs: HashMap<String, DeviceDef> = HashMap::new();
    let mut dev_order: Vec<String> = Vec::new();
    for part in &mut parts {
        let info = bom.get(&part.reference).cloned().unwrap_or_default();
        let key = format!("{}|{}|{}|{}|{}", part.sym_key, part.fp_uuid, part.value, info.lcsc, info.mpn);
        if let Some(d) = dev_defs.get(&key) {
            part.device_uuid = d.uuid.clone();
            continue;
        }
        let uuid = hash_id(&format!("device|{}", key));
        let mut attrs: BTreeMap<String, String> = BTreeMap::new();
        let sym_uuid = sym_defs.get(&part.sym_key).map(|s| s.uuid.clone()).unwrap_or_default();
        attrs.insert("Symbol".to_string(), sym_uuid);
        attrs.insert("Footprint".to_string(), part.fp_uuid.clone());
        attrs.insert("Name".to_string(), String::new());
        attrs.insert("Value".to_string(), part.value.clone());
        attrs.insert("LCSC Part Name".to_string(), if info.note.is_empty() { part.value.clone() } else { info.note.clone() });
        attrs.insert("Description".to_string(), info.note.clone());
        if !info.lcsc.is_empty() {
            attrs.insert("Supplier".to_string(), "LCSC".to_string());
            attrs.insert("Supplier Part".to_string(), info.lcsc.clone());
            attrs.insert("Add into BOM".to_string(), "yes".to_string());
        } else {
            attrs.insert("Add into BOM".to_string(), "no".to_string());
        }
        if !info.mpn.is_empty() {
            attrs.insert("Manufacturer Part".to_string(), info.mpn.clone());
        }
        if let Some(m) = models.get(&info.lcsc) {
            attrs.insert("3D Model".to_string(), m.uuid.clone());
            attrs.insert("3D Model Title".to_string(), m.title.clone());
            attrs.insert("3D Model Transform".to_string(), m.transform.clone());
        }
        attrs.insert("Convert to PCB".to_string(), "yes".to_string());
        let base = format!("{}_{}", sanitize(&part.value), sanitize(&part.package));
        let title = base.to_lowercase();
        let display_title = base.to_uppercase();
        part.device_uuid = uuid.clone();
        dev_defs.insert(
            key.clone(),
            DeviceDef { uuid, title, display_title, attrs },
        );
        dev_order.push(key);
    }

    // ---- assign PCB component primitive ids ------------------------------
    let mut pcb_ids = IdGen::new();
    for part in &mut parts {
        part.prim = pcb_ids.next();
        let want_layer = if part.bottom { "B.SilkS" } else { "F.SilkS" };
        let pos = if let Some(t) = data
            .texts
            .iter()
            .find(|t| t.owner == part.reference && t.layer == want_layer)
        {
            // KiCad's Reference anchor is the glyph-box centre; EasyEDA draws
            // the Designator from a lower-left (top) / lower-right (bottom)
            // anchor. Compensate so the rendered EasyEDA glyph box is centred
            // on KiCad's anchor (which the KiCad DRC-fix left pad-clear).
            let w = ed_designator_width(&part.reference);
            let cx = t.x;
            let cy = fy(t.y);
            let y_mid = (ED_DESIG_Y0 + ED_DESIG_Y1) / 2.0;
            let ax = if part.bottom {
                cx + ED_DESIG_DX + w / 2.0
            } else {
                cx - ED_DESIG_DX - w / 2.0
            };
            (mil(ax), mil(cy - y_mid))
        } else {
            let yoff = if part.bottom { 80.0 } else { -80.0 };
            (mil(part.x), mil(fy(part.y)) - yoff)
        };
        part.designator_pos = pos;
    }

    // ---- schematic document ---------------------------------------------
    let mut sch_lines: Vec<String> = Vec::new();
    sch_lines.push(line(json!(["DOCTYPE", "SCH", "1.1"])));
    sch_lines.push(line(json!(["HEAD", {"originX": 0, "originY": 0, "version": "1.6.24.733bf2"}])));
    sch_lines.push(line(json!(["LINESTYLE", "st1", null, null, null, null])));
    sch_lines.push(line(json!(["FONTSTYLE", "st2", null, null, null, null, null, null, null, null, 2, 0])));
    sch_lines.push(line(json!(["FONTSTYLE", "st3", null, null, null, null, null, null, null, null, 0, 0])));
    sch_lines.push(line(json!(["FONTSTYLE", "st4", null, null, null, null, null, null, null, null, 0, 2])));
    sch_lines.push(line(json!(["FONTSTYLE", "st5", null, null, null, null, null, null, null, null, null, 0])));
    sch_lines.push(line(json!(["FONTSTYLE", "st6", null, null, null, null, null, null, null, null, 1, 1])));
    let mut sch_ids = IdGen::new();
    let mut channel_ids: HashMap<String, String> = HashMap::new();
    let mut col = 0usize;
    let mut cursor_y = 100.0f64;
    let col_x = |c: usize| -> f64 { 100.0 + c as f64 * 520.0 };
    for part in &parts {
        let sd = match sym_defs.get(&part.sym_key) {
            Some(s) => s,
            None => continue,
        };
        let h = sd.height + 40.0;
        if cursor_y + h > 4200.0 {
            col += 1;
            cursor_y = 100.0;
        }
        let cx = col_x(col);
        let cy = cursor_y + h / 2.0;
        cursor_y += h + 120.0;
        // round to grid (5 units)
        let cx = (cx / 10.0).round() * 10.0;
        let cy = (cy / 10.0).round() * 10.0;
        let comp_id = sch_ids.next();
        channel_ids.insert(part.reference.clone(), format!("$1{}", comp_id));
        sch_lines.push(line(json!(["COMPONENT", comp_id, sd.part_name, cx, cy, 0, 0, {}, 0])));
        let nom = sd.height / 2.0 + 20.0;
        sch_lines.push(line(json!([
            "ATTR", sch_ids.next(), comp_id, "Designator", part.reference, 0, 1, cx, cy - nom - 10.0, 0, "st2", 0
        ])));
        sch_lines.push(line(json!([
            "ATTR", sch_ids.next(), comp_id, "Value", part.value, 0, 1, cx, cy + nom + 10.0, 0, "st2", 0
        ])));
        sch_lines.push(line(json!([
            "ATTR", sch_ids.next(), comp_id, "Symbol", sd.uuid, 0, 0, null, null, 0, "st2", 0
        ])));
        sch_lines.push(line(json!([
            "ATTR", sch_ids.next(), comp_id, "Device", part.device_uuid, 0, 0, cx, cy, 0, "st2", 0
        ])));
        sch_lines.push(line(json!([
            "ATTR", sch_ids.next(), comp_id, "Name", "", 0, 0, null, null, 0, "st2", 0
        ])));
        sch_lines.push(line(json!([
            "ATTR", sch_ids.next(), comp_id, "Unique ID", part.uid, 0, 0, null, null, 0, "st2", 0
        ])));
        sch_lines.push(line(json!([
            "ATTR", sch_ids.next(), comp_id, "PCB Layer",
            if part.bottom { "BottomLayer" } else { "TopLayer" },
            0, 0, null, null, 0, "st2", 0
        ])));
        sch_lines.push(line(json!([
            "ATTR", sch_ids.next(), comp_id, "Channel ID",
            channel_ids.get(&part.reference).cloned().unwrap_or_default(),
            0, 0, null, null, 0, "st2", 0
        ])));
        for pin in &part.pins {
            let Some((sx, sy)) = sd.pins_layout.get(&pin.num) else {
                continue;
            };
            let Some(net) = part.nets.get(&pin.num) else {
                continue;
            };
            if net.is_empty() {
                continue;
            }
            let ex = cx + sx;
            let ey = cy + sy;
            let dir = if *sx < 0.0 { -20.0 } else { 20.0 };
            let wid = sch_ids.next();
            sch_lines.push(line(json!(["WIRE", wid, [[ex, ey, ex + dir, ey]], "st1", 0])));
            sch_lines.push(line(json!([
                "ATTR", sch_ids.next(), wid, "NET", net, 0, 0, ex + dir / 2.0, ey, 0, "st3", 0
            ])));
        }
    }
    let sch_data = sch_lines.join("\n");

    // ---- PCB document ----------------------------------------------------
    let mut pcb_lines: Vec<String> = Vec::new();
    let nlayers = data.copper_layers.len();
    pcb_lines.push(line(json!(["DOCTYPE", "PCB", "1.7"])));
    pcb_lines.push(line(json!(["CANVAS", 0, 0, "mm", 20, 20, 20, 20, 5, 5, 2, 0, 5])));
    pcb_lines.extend(pcb_layer_defs(nlayers));
    // collect nets
    let mut nets: Vec<String> = Vec::new();
    {
        let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for n in &data.net_names {
            if !n.is_empty() && seen.insert(n.clone()) {
                nets.push(n.clone());
            }
        }
        for p in &data.pads {
            if !p.net.is_empty() && seen.insert(p.net.clone()) {
                nets.push(p.net.clone());
            }
        }
        for t in &data.tracks {
            if !t.net.is_empty() && seen.insert(t.net.clone()) {
                nets.push(t.net.clone());
            }
        }
        for v in &data.vias {
            if !v.net.is_empty() && seen.insert(v.net.clone()) {
                nets.push(v.net.clone());
            }
        }
        for z in &data.zones {
            if !z.net.is_empty() && seen.insert(z.net.clone()) {
                nets.push(z.net.clone());
            }
        }
    }
    pcb_lines.push(line(json!(["ACTIVE_LAYER", 1])));
    for n in &nets {
        pcb_lines.push(line(json!(["NET", n, null, null, 1, null, 0, null])));
    }
    pcb_lines.extend(rule_lines());
    for n in &nets {
        pcb_lines.push(line(json!(["RULE_SELECTOR", ["NET", n], 4, {}])));
    }
    pcb_lines.extend(primitive_lines());
    pcb_lines.extend(layer_phys_lines(nlayers));
    pcb_lines.push(line(json!(["PREFERENCE", 0, 10, 0, 12.0078, 24.0158, 1, 3, "L45", 1, 0, 0, 1, null])));
    pcb_lines.push(line(json!(["SILK_OPTS", 3, "#000000", "#FFFFFF"])));
    pcb_lines.push(line(json!(["PANELIZE", 0, 1, 1, 0, 0, 1])));
    pcb_lines.push(line(json!(["SILK_OPTS", 4, "#000000", "#FFFFFF"])));

    // components
    for part in &parts {
        let layer = if part.bottom { 2 } else { 1 };
        let xm = mil(part.x);
        let ym = mil(fy(part.y));
        let rot_f = r4(norm180(part.rot));
        let dev = dev_defs
            .values()
            .find(|d| d.uuid == part.device_uuid);
        let mut dict: Map<String, Value> = Map::new();
        if let Some(d) = dev {
            for (k, v) in &d.attrs {
                dict.insert(k.clone(), json!(v));
            }
        }
        dict.insert("Name".to_string(), json!(""));
        dict.insert("Unique ID".to_string(), json!(part.uid));
        dict.insert(
            "Channel ID".to_string(),
            json!(channel_ids.get(&part.reference).cloned().unwrap_or_default()),
        );
        pcb_lines.push(line(json!([
            "COMPONENT", part.prim, 0, layer, num_val(xm), num_val(ym), num_val(rot_f), dict, 0
        ])));
        let (dx, dy) = part.designator_pos;
        let sattr_lay = if part.bottom { 4 } else { 3 };
        pcb_lines.push(line(json!([
            "ATTR", pcb_ids.next(), 0, part.prim, sattr_lay, num_val(dx), num_val(dy), "Designator", part.reference,
            0, 1, "default", 39.3701, 6, 0, 0, 3, 0, 0, 0, 0, 0
        ])));
        pcb_lines.push(line(json!([
            "ATTR", pcb_ids.next(), 0, part.prim, sattr_lay, 0, 0, "Footprint", part.fp_uuid,
            0, 0, "default", 45, 6, 0, 0, 3, 0, 0, 0, 0, 0
        ])));
        pcb_lines.push(line(json!([
            "ATTR", pcb_ids.next(), 0, part.prim, sattr_lay, 0, 0, "Device", part.device_uuid,
            0, 0, "default", 45, 6, 0, 0, 3, 0, 0, 0, 0, 0
        ])));
        let pads: Vec<&geom::Pad> = sorted_pads(&data, &part.reference);
        for (i, pad) in pads.iter().enumerate() {
            if pad.net.is_empty() {
                continue;
            }
            let pad_id = part.fp_pad_ids.get(i).cloned().unwrap_or_default();
            pcb_lines.push(line(json!(["PAD_NET", part.prim, pad.num, pad.net, pad_id])));
        }
    }

    // tracks
    for t in &data.tracks {
        let Some(lay) = layer_num(&t.layer) else { continue };
        pcb_lines.push(line(json!([
            "LINE", pcb_ids.next(), 0, t.net, lay,
            num_val(mil(t.x1)), num_val(mil(fy(t.y1))), num_val(mil(t.x2)), num_val(mil(fy(t.y2))), num_val(mil(t.width)), 0
        ])));
    }
    // vias
    for v in &data.vias {
        pcb_lines.push(line(json!([
            "VIA", pcb_ids.next(), 0, v.net, "", num_val(mil(v.x)), num_val(mil(fy(v.y))),
            num_val(mil(v.drill)), num_val(mil(v.size)), 0, null, null, 0
        ])));
    }
    // board outline
    if let Some(o) = &data.outline {
        let mut pts: Vec<Value> = Vec::new();
        // Mirror Y and reverse the ring so the winding order is preserved.
        let corners: Vec<(f64, f64)> = o.pts.iter().rev().map(|(x, y)| (*x, fy(*y))).collect();
        for (i, (x, y)) in corners.iter().enumerate() {
            if i == 0 {
                pts.push(num_val(mil(*x)));
                pts.push(num_val(mil(*y)));
                pts.push(json!("L"));
            } else {
                pts.push(num_val(mil(*x)));
                pts.push(num_val(mil(*y)));
            }
        }
        pts.push(num_val(mil(corners[0].0)));
        pts.push(num_val(mil(corners[0].1)));
        pcb_lines.push(line(json!(["POLY", pcb_ids.next(), 0, "", 11, 10, pts, 0])));
    }
    // pours (zones) + filled copper cache
    let mut pour_idx = 0usize;
    let mut poured_rows: Vec<String> = Vec::new();
    let mut pour_fill_ids = String::new();
    let mut nfills = 0u64;
    for z in &data.zones {
        if z.keepout || z.net.is_empty() || z.outline.len() < 3 {
            continue;
        }
        for lname in &z.layers {
            let Some(lay) = layer_num(lname) else { continue };
            if lay != 1 && lay != 2 && !(15..=46).contains(&lay) {
                continue;
            }
            pour_idx += 1;
            let pour_id = pcb_ids.next();
            let mut pts: Vec<Value> = Vec::new();
            let zpts: Vec<(f64, f64)> = z.outline.iter().rev().map(|(x, y)| (*x, fy(*y))).collect();
            for (i, (x, y)) in zpts.iter().enumerate() {
                if i == 0 {
                    pts.push(num_val(mil(*x)));
                    pts.push(num_val(mil(*y)));
                    pts.push(json!("L"));
                } else {
                    pts.push(num_val(mil(*x)));
                    pts.push(num_val(mil(*y)));
                }
            }
            pts.push(num_val(mil(zpts[0].0)));
            pts.push(num_val(mil(zpts[0].1)));
            pcb_lines.push(line(json!([
                "POUR", pour_id, 0, z.net, lay, 0.2, format!("POUR{}", pour_idx), 0,
                [pts], ["SOLID", 8], 0, 0
            ])));
            // Recompute fills with a clearance that also satisfies EasyEDA's
            // inner-plane rule (0.254 mm) and emit each island as a complex
            // polygon (outer ring first, then hole rings) in POURED cache
            // coordinates (board mil / 10).
            let Some(outline) = &data.outline else { continue };
            let fills = crate::pour::fill_layer_rings(&data, outline, &z.net, lname, 0.35);
            for (island, rings) in fills.into_iter().enumerate() {
                let mut path_rings: Vec<Value> = Vec::new();
                for ring in &rings {
                    if ring.len() < 3 {
                        continue;
                    }
                    let mut fp: Vec<Value> = Vec::new();
                    let rpts: Vec<(f64, f64)> = ring.iter().rev().map(|(x, y)| (*x, fy(*y))).collect();
                    for (i, (x, y)) in rpts.iter().enumerate() {
                        let xx = r4(mil(*x) / 10.0);
                        let yy = r4(mil(*y) / 10.0);
                        if i == 0 {
                            fp.push(num_val(xx));
                            fp.push(num_val(yy));
                            fp.push(json!("L"));
                        } else {
                            fp.push(num_val(xx));
                            fp.push(num_val(yy));
                        }
                    }
                    let (x0, y0) = rpts[0];
                    fp.push(num_val(r4(mil(x0) / 10.0)));
                    fp.push(num_val(r4(mil(y0) / 10.0)));
                    path_rings.push(Value::Array(fp));
                }
                if path_rings.is_empty() {
                    continue;
                }
                nfills += 1;
                pour_fill_ids = format!("e{}", nfills);
                poured_rows.push(line(json!([
                    "POURED", pour_fill_ids, pour_id, 0, true, path_rings
                ])));
            }
        }
    }
    let coppers_data = if poured_rows.is_empty() {
        String::new()
    } else {
        let mut v = vec![r#"["DOCTYPE", "POURED", "1.1"]"#.to_string()];
        v.extend(poured_rows);
        v.join("\n")
    };
    // silkscreen graphics (footprint + board level on silk layers)
    for g in &data.graphics {
        let Some(lay) = layer_num(&g.layer) else { continue };
        if lay != 3 && lay != 4 {
            continue;
        }
        let w = mil(g.width).max(1.0);
        match g.kind {
            GKind::Circle => {
                if g.pts.len() >= 2 {
                    let (cx, cy) = g.pts[0];
                    let r = g.pts[1].0;
                    pcb_lines.push(line(json!([
                        "POLY", pcb_ids.next(), 0, "", lay, num_val(w),
                        ["CIRCLE", num_val(mil(cx)), num_val(mil(fy(cy))), num_val(mil(r))], 0
                    ])));
                }
            }
            GKind::Line | GKind::Rect | GKind::Poly => {
                if g.pts.len() < 2 {
                    continue;
                }
                let pts_vec: Vec<(f64, f64)> = g.pts.iter().rev().map(|(x, y)| (*x, fy(*y))).collect();
                let mut pts: Vec<Value> = Vec::new();
                for (i, (x, y)) in pts_vec.iter().enumerate() {
                    if i == 0 {
                        pts.push(num_val(mil(*x)));
                        pts.push(num_val(mil(*y)));
                        pts.push(json!("L"));
                    } else {
                        pts.push(num_val(mil(*x)));
                        pts.push(num_val(mil(*y)));
                    }
                }
                if matches!(g.kind, GKind::Rect | GKind::Poly) || g.fill {
                    pts.push(num_val(mil(pts_vec[0].0)));
                    pts.push(num_val(mil(pts_vec[0].1)));
                }
                pcb_lines.push(line(json!(["POLY", pcb_ids.next(), 0, "", lay, num_val(w), pts, 0])));
            }
            GKind::Arc => {}
        }
    }
    let pcb_data = pcb_lines.join("\n");

    // ---- project / database rows ----------------------------------------
    let (epoch, ts) = now_parts();
    let project_seed = format!("project|{}|{}", project_name, board_path.display());
    let project_uuid = format!("{}{}", hash_id(&project_seed), hash_id(&format!("{}#b", project_seed)));
    let sch_uuid = hash_id(&format!("schematic|{}", project_uuid));
    let sch_doc_uuid = hash_id(&format!("schdoc|{}", project_uuid));
    let pcb_uuid = hash_id(&format!("pcbdoc|{}", project_uuid));
    let boards_json = serde_json::to_string(&json!([{
        "sch": sch_uuid, "name": project_name, "pcb": pcb_uuid
    }]))
    .unwrap();

    let mut tables: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    fn push_row(tables: &mut BTreeMap<String, Vec<Value>>, tbl: &str, row: Value) {
        tables.entry(tbl.to_string()).or_default().push(row);
    }

    // project
    push_row(&mut tables,
        "projects",
        json!({
            "uuid": project_uuid, "archive": 0, "name": project_name, "content": "",
            "cbb_project": 0, "thumb": "", "ticket": 1, "g_ticket": 60,
            "owner_uuid": OWNER_UUID, "creator_uuid": OWNER_UUID,
            "created_at": ts, "updated_at": ts, "modifier_uuid": Value::Null,
            "boards": boards_json, "block_symbol_attrs_groups": "{}", "pcb_count": 1, "default_sheet": ""
        }),
    );
    push_row(&mut tables,
        "users",
        json!({
            "uuid": "0819f05c4eef4c71ace90d822a990e87", "username": "LCSC", "nickname": "LCSC",
            "password": "LCSC", "preference": Value::Null, "avatar": "", "team": 0
        }),
    );
    push_row(&mut tables,
        "project_members",
        json!({"role": 1, "project_uuid": project_uuid, "user_uuid": OWNER_UUID, "created_at": ts, "updated_at": ts}),
    );
    push_row(&mut tables, "db_versions", json!({"key": "sqlite", "value": "0.0.3"}));
    push_row(&mut tables, "system_config", json!({"key": "component_sync_updateTime", "value": "0"}));
    push_row(&mut tables, "system_config", json!({"key": "device_sync_updateTime", "value": "0"}));
    push_row(&mut tables,
        "schematics",
        json!({
            "uuid": sch_uuid, "description": "", "ticket": 1, "sheet_count": 1,
            "project_uuid": project_uuid, "name": "schematic", "display_name": "Schematic",
            "createtime": epoch, "updatetime": epoch, "created_at": ts, "updated_at": ts, "sort": ""
        }),
    );
    push_row(&mut tables,
        "documents",
        json!({
            "uuid": sch_doc_uuid, "title": "p1", "display_title": "P1", "description": "",
            "docType": 1, "dataStr": sch_data, "sheet_id": 1, "ticket": 1, "sort_ticket": 0,
            "created_at": ts, "updated_at": ts, "creator_uuid": Value::Null,
            "schematic_uuid": sch_uuid, "project_uuid": project_uuid, "image": Value::Null
        }),
    );
    push_row(&mut tables,
        "documents",
        json!({
            "uuid": pcb_uuid, "title": "pcb", "display_title": "PCB", "description": "",
            "docType": 3, "dataStr": pcb_data, "sheet_id": 1, "ticket": 1, "sort_ticket": 0,
            "created_at": ts, "updated_at": ts, "creator_uuid": Value::Null,
            "schematic_uuid": "", "project_uuid": project_uuid, "image": Value::Null
        }),
    );
    if !coppers_data.is_empty() {
        push_row(
            &mut tables,
            "coppers",
            json!({
                "path": format!("{}_0", pcb_uuid),
                "project_uuid": project_uuid,
                "dataStr": coppers_data,
                "ticket": 1
            }),
        );
    }
    // symbol + footprint component rows
    for sd in sym_defs.values() {
        push_row(
            &mut tables,
            "components",
            json!({
                "uuid": sd.uuid, "title": sd.title, "display_title": sd.doc_title, "description": "",
                "source": "", "version": "", "created_at": ts, "updated_at": ts, "ticket": 1,
                "docType": 2, "dataStr": sd.data_str, "createTime": ts, "updateTime": ts,
                "modifier_uuid": OWNER_UUID, "creator_uuid": OWNER_UUID, "owner_uuid": OWNER_UUID,
                "project_uuid": project_uuid, "child_tag": "", "parent_tag": "", "custom_tags": ""
            }),
        );
    }
    for fd in fp_defs.values() {
        push_row(
            &mut tables,
            "components",
            json!({
                "uuid": fd.uuid, "title": fd.title.to_lowercase(), "display_title": fd.doc_title, "description": "",
                "source": "", "version": "", "created_at": ts, "updated_at": ts, "ticket": 1,
                "docType": 4, "dataStr": fd.data_str, "createTime": ts, "updateTime": ts,
                "modifier_uuid": OWNER_UUID, "creator_uuid": OWNER_UUID, "owner_uuid": OWNER_UUID,
                "project_uuid": project_uuid, "child_tag": "", "parent_tag": "", "custom_tags": ""
            }),
        );
    }
    for key in &dev_order {
        let d = match dev_defs.get(key) {
            Some(d) => d,
            None => continue,
        };
        push_row(
            &mut tables,
            "devices",
            json!({
                "uuid": d.uuid, "description": "", "title": d.title, "display_title": d.display_title,
                "images": "", "source": "", "version": "", "ticket": 1, "footprint_type": 4, "symbol_type": 2,
                "created_at": ts, "updated_at": ts, "createTime": ts, "updateTime": ts,
                "modifier_uuid": OWNER_UUID, "creator_uuid": OWNER_UUID, "owner_uuid": OWNER_UUID,
                "project_uuid": project_uuid, "child_tag": "", "parent_tag": "", "custom_tags": ""
            }),
        );
        for (k, v) in &d.attrs {
            push_row(&mut tables, "attributes", json!({"key": k, "value": v, "device_uuid": d.uuid}));
        }
    }

    // ---- run python sqlite builder --------------------------------------
    let spec = json!({
        "tables": tables.iter().map(|(k, v)| (k.clone(), Value::Array(v.clone()))).collect::<Map<String, Value>>()
    });
    let pid = std::process::id();
    let tmp = std::env::temp_dir();
    let script_p = tmp.join(format!("sculta_easyeda_{}.py", pid));
    let schema_p = tmp.join(format!("sculta_easyeda_{}.sql", pid));
    let spec_p = tmp.join(format!("sculta_easyeda_{}.json", pid));
    fs::write(&script_p, EXPORT_PY).map_err(|e| e.to_string())?;
    fs::write(&schema_p, SCHEMA_SQL).map_err(|e| e.to_string())?;
    fs::write(&spec_p, serde_json::to_string(&spec).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    if let Some(parent) = out_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let output = Command::new("python3")
        .arg(&script_p)
        .arg(&schema_p)
        .arg(&spec_p)
        .arg(out_path)
        .output();
    let _ = fs::remove_file(&script_p);
    let _ = fs::remove_file(&schema_p);
    let _ = fs::remove_file(&spec_p);
    match output {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            return Err(format!(
                "python export failed: {}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ));
        }
        Err(e) => return Err(format!("running python3: {}", e)),
    }
    let epro_path = out_path.with_extension("epro");
    let epro_files = epro_archive(&tables)?;
    let zip = crate::fab::zip_store(&epro_files);
    fs::write(&epro_path, &zip).map_err(|e| format!("write {}: {}", epro_path.display(), e))?;
    Ok(format!(
        "easyeda: {} parts, {} symbols, {} footprints, {} devices, {} nets, {} tracks, {} vias -> {} + {} ({} files, {} bytes)",
        parts.len(),
        sym_defs.len(),
        fp_defs.len(),
        dev_defs.len(),
        nets.len(),
        data.tracks.len(),
        data.vias.len(),
        out_path.display(),
        epro_path.display(),
        epro_files.len(),
        zip.len()
    ))
}


fn vstr(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn vtruthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty() && s != "0" && s != "false",
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        _ => false,
    }
}

/// Build a `.epro` V2 zip archive directly from the same table data that is
/// written to `.eprj`, matching the online EasyEDA Pro importer format.
fn epro_archive(tables: &BTreeMap<String, Vec<Value>>) -> Result<Vec<(String, Vec<u8>)>, String> {
    let empty: Vec<Value> = Vec::new();
    let rows = |name: &str| -> &[Value] { tables.get(name).map(|v| v.as_slice()).unwrap_or(&empty) };
    let proj = rows("projects").first().ok_or_else(|| "missing projects row".to_string())?;
    let proj_name = {
        let n = vstr(proj.get("name"));
        if n.is_empty() { "Project".to_string() } else { n }
    };

    let mut schematics: Map<String, Value> = Map::new();
    for s in rows("schematics") {
        let uuid = vstr(s.get("uuid"));
        let mut name = vstr(s.get("display_name"));
        if name.is_empty() { name = vstr(s.get("name")); }
        if name.is_empty() { name = "Schematic".to_string(); }
        schematics.insert(uuid, json!({"name": name, "sheets": []}));
    }

    let mut pcbs: Map<String, Value> = Map::new();
    let mut symbols: Map<String, Value> = Map::new();
    let mut footprints: Map<String, Value> = Map::new();
    let mut devices: Map<String, Value> = Map::new();
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();

    for d in rows("documents") {
        let dt = d.get("docType").and_then(|v| v.as_i64()).unwrap_or(-1);
        if dt == 1 {
            let mut suuid = vstr(d.get("schematic_uuid"));
            let sheet_uuid = vstr(d.get("uuid"));
            if suuid.is_empty() { suuid = sheet_uuid.clone(); }
            if !schematics.contains_key(&suuid) {
                schematics.insert(suuid.clone(), json!({"name": "Schematic", "sheets": []}));
            }
            let sid = d.get("sheet_id").and_then(|v| v.as_i64()).unwrap_or(1);
            let mut name = vstr(d.get("display_title"));
            if name.is_empty() { name = vstr(d.get("title")); }
            if name.is_empty() { name = "P1".to_string(); }
            if let Some(Value::Object(obj)) = schematics.get_mut(&suuid) {
                if let Some(sheets) = obj.get_mut("sheets").and_then(|v| v.as_array_mut()) {
                    sheets.push(json!({"name": name, "id": sid, "uuid": sheet_uuid}));
                }
            }
            files.push((format!("SHEET/{}/{}.esch", suuid, sid), vstr(d.get("dataStr")).into_bytes()));
        } else if dt == 3 {
            let uuid = vstr(d.get("uuid"));
            let mut title = vstr(d.get("display_title"));
            if title.is_empty() { title = vstr(d.get("title")); }
            if title.is_empty() { title = "PCB".to_string(); }
            pcbs.insert(uuid.clone(), Value::String(title));
            let mut text = vstr(d.get("dataStr"));
            let copper_path = format!("{}_0", uuid);
            if let Some(copper) = rows("coppers").iter().find(|c| vstr(c.get("path")) == copper_path) {
                let cdata = vstr(copper.get("dataStr"));
                if !cdata.is_empty() {
                    let mut lines = cdata.lines();
                    let rest = match lines.clone().next() {
                        Some(first) if first.trim().starts_with("[\"DOCTYPE\"") => {
                            lines.next();
                            rest_of(&cdata)
                        }
                        _ => cdata.clone(),
                    };
                    if !text.ends_with('\n') { text.push('\n'); }
                    text.push_str(&rest);
                    if !text.ends_with('\n') { text.push('\n'); }
                }
            }
            files.push((format!("PCB/{}.epcb", uuid), text.into_bytes()));
        }
    }

    // attributes grouped by device_uuid
    let mut attrs: HashMap<String, Map<String, Value>> = HashMap::new();
    for a in rows("attributes") {
        let duuid = vstr(a.get("device_uuid"));
        let key = vstr(a.get("key"));
        let val = vstr(a.get("value"));
        attrs.entry(duuid).or_default().insert(key, Value::String(val));
    }

    for c in rows("components") {
        let uuid = vstr(c.get("uuid"));
        let dt = c.get("docType").and_then(|v| v.as_i64()).unwrap_or(-1);
        let mut title = vstr(c.get("display_title"));
        if title.is_empty() { title = vstr(c.get("title")); }
        if dt == 2 {
            if title.is_empty() { title = "SYMBOL".to_string(); }
            symbols.insert(uuid.clone(), json!({
                "source": vstr(c.get("source")),
                "desc": vstr(c.get("description")),
                "tags": {"parent_tag": [], "child_tag": []},
                "custom_tags": "[]",
                "title": title,
                "version": vstr(c.get("version")),
                "type": 2
            }));
            files.push((format!("SYMBOL/{}.esym", uuid), vstr(c.get("dataStr")).into_bytes()));
        } else if dt == 4 {
            if title.is_empty() { title = "FOOTPRINT".to_string(); }
            footprints.insert(uuid.clone(), json!({
                "title": title,
                "source": vstr(c.get("source")),
                "version": vstr(c.get("version")),
                "type": 4,
                "desc": vstr(c.get("description")),
                "tags": {"parent_tag": [], "child_tag": []},
                "custom_tags": "[]"
            }));
            files.push((format!("FOOTPRINT/{}.efoo", uuid), vstr(c.get("dataStr")).into_bytes()));
        }
    }

    for d in rows("devices") {
        let uuid = vstr(d.get("uuid"));
        let mut title = vstr(d.get("display_title"));
        if title.is_empty() { title = vstr(d.get("title")); }
        if title.is_empty() { title = "Device".to_string(); }
        let attributes = attrs.get(&uuid).cloned().unwrap_or_default();
        devices.insert(uuid, json!({
            "title": title,
            "attributes": attributes,
            "description": vstr(d.get("description")),
            "tags": {"parent_tag": [], "child_tag": []},
            "images": [""],
            "source": vstr(d.get("source")),
            "version": vstr(d.get("version")),
            "custom_tags": "[]"
        }));
    }

    let mut boards: Map<String, Value> = Map::new();
    let boards_val: Value = serde_json::from_str(&vstr(proj.get("boards"))).unwrap_or(Value::Array(vec![]));
    if let Value::Array(arr) = boards_val {
        for (i, b) in arr.iter().enumerate() {
            let mut ent = Map::new();
            if let Some(s) = b.get("sch") {
                if vtruthy(Some(s)) { ent.insert("schematic".to_string(), s.clone()); }
            }
            if let Some(p) = b.get("pcb") {
                if vtruthy(Some(p)) { ent.insert("pcb".to_string(), p.clone()); }
            }
            let mut name = vstr(b.get("name"));
            if name.is_empty() { name = format!("Board{}", i + 1); }
            boards.insert(name, Value::Object(ent));
        }
    }

    let project = json!({
        "schematics": schematics,
        "pcbs": pcbs,
        "panels": {},
        "symbols": symbols,
        "footprints": footprints,
        "devices": devices,
        "boards": boards,
        "config": {
            "title": proj_name,
            "cbbProject": vtruthy(proj.get("cbb_project")),
            "defaultSheet": vstr(proj.get("default_sheet")),
            "editorVersion": "2.2.48.10"
        }
    });
    let mut out: Vec<(String, Vec<u8>)> = Vec::with_capacity(files.len() + 1);
    out.push((
        "project.json".to_string(),
        serde_json::to_string_pretty(&project).map_err(|e| e.to_string())?.into_bytes(),
    ));
    out.extend(files);
    Ok(out)
}

fn rest_of(s: &str) -> String {
    // everything after the first line, preserving line contents
    match s.find('\n') {
        Some(i) => s[i + 1..].to_string(),
        None => String::new(),
    }
}

pub fn default_out_for(path: &Path) -> PathBuf {
    path.with_extension("eprj")
}
