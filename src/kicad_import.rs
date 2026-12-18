//! Import an existing KiCad PCB into sculta's placement DSL + embedded
//! footprint library. Used to mine real open-source layouts as placement
//! models/datasets without needing schematic symbols or a project library.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::json;

use crate::kicad_pcb::{self, Board};
use crate::sexpr::{self, atom, string, Sexp};
use crate::util;

fn sanitize(s: &str, allow_dot: bool) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+') || (allow_dot && c == '.') {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() { "X".to_string() } else { out }
}

fn layer_of(node: &Sexp) -> Option<String> {
    node.get("layer")?
        .as_list()?
        .get(1)?
        .as_str()
        .map(|s| s.to_string())
}

fn at_xy_rot(node: &Sexp) -> (f64, f64, f64) {
    if let Some(a) = node.get("at").map(|x| x.args_f64()) {
        if a.len() >= 2 {
            return (a[0], a[1], a.get(2).copied().unwrap_or(0.0));
        }
    }
    (0.0, 0.0, 0.0)
}

fn fp_ref(fp: &Sexp) -> Option<String> {
    if let Some(r) = kicad_pcb::footprint_ref(fp) {
        return Some(r);
    }
    None
}

fn fp_value(fp: &Sexp) -> Option<String> {
    kicad_pcb::footprint_value(fp)
}

fn pad_net_name(pad: &Sexp, table: &HashMap<i32, String>) -> Option<String> {
    let n = pad.get("net")?;
    let l = n.as_list()?;
    let code = l.get(1).and_then(|x| x.as_f64()).map(|v| v as i32);
    if code == Some(0) {
        return None;
    }
    // KiCad <=9: (net <code> "name"); KiCad 10+: (net "name").
    let direct = if l.len() >= 3 { l.get(2).and_then(|x| x.as_str()) } else { l.get(1).and_then(|x| x.as_str()) };
    let name = direct
        .map(|s| s.to_string())
        .or_else(|| code.and_then(|c| table.get(&c).cloned()));
    match name {
        Some(s) if !s.trim().is_empty() => Some(s),
        _ => None,
    }
}

fn add_edge_points(it: &Sexp, pts: &mut Vec<(f64, f64)>) {
    let mut push_xy = |n: &Sexp| {
        let a = n.args_f64();
        if a.len() >= 2 {
            pts.push((a[0], a[1]));
        }
    };
    for key in ["start", "end", "mid", "center"] {
        if let Some(n) = it.get(key) {
            push_xy(n);
        }
    }
    if let Some(pts_node) = it.get("pts") {
        for xy in pts_node.get_all("xy") {
            push_xy(xy);
        }
    }
    if it.head() == Some("gr_circle") {
        if let (Some(c), Some(e)) = (it.get("center").map(|x| x.args_f64()), it.get("end").map(|x| x.args_f64())) {
            if c.len() >= 2 && e.len() >= 2 {
                let r = ((c[0] - e[0]).powi(2) + (c[1] - e[1]).powi(2)).sqrt();
                pts.push((c[0] - r, c[1] - r));
                pts.push((c[0] + r, c[1] + r));
            }
        }
    }
}

fn derotate_child(it: &mut Sexp, rot: f64) {
    if rot.abs() < 1e-9 {
        return;
    }
    let Some(at) = it.get_mut("at") else { return };
    let Some(v) = at.as_list_mut() else { return };
    if v.len() >= 4 {
        if let Some(a) = v[3].as_f64() {
            v[3] = atom(util::f(kicad_pcb::norm_360(a - rot)));
        }
    }
}

/// Convert an embedded board footprint into a local `.kicad_mod` block:
/// strip placement/net/uuid fields and undo the footprint rotation on child
/// angles (KiCad stores rotated child angles in board files; the library
/// footprint and our board builder use unrotated child angles).
fn is_inner_cu(name: &str) -> bool {
    name.ends_with(".Cu") && name != "F.Cu" && name != "B.Cu" && name != "*.Cu"
}

/// Drop explicit inner-copper layers from a pad's `(layers ...)` list so a
/// multi-layer source board can be flattened onto the 2-layer native stack.
fn strip_inner_pad_layers(pad: &mut Sexp) {
    if let Some(v) = pad.as_list_mut() {
        for c in v.iter_mut() {
            if c.head() == Some("layers") {
                if let Some(l) = c.as_list_mut() {
                    l.retain(|x| x.as_str().map(|s| !is_inner_cu(s)).unwrap_or(true));
                    if l.len() <= 1 {
                        l.push(string("*.Cu"));
                    }
                }
            }
        }
    }
}

fn normalize_footprint(fp: &Sexp, rot: f64) -> Sexp {
    let mut node = fp.clone();
    if let Some(items) = node.as_list_mut() {
        if !items.is_empty() {
            items[0] = atom("footprint");
        }
        items.retain(|it| {
            !matches!(
                it.head(),
                Some("at") | Some("uuid") | Some("tstamp") | Some("tedit") | Some("path")
                    | Some("sheetname") | Some("sheetfile")
            ) && !layer_of(it).as_deref().map(is_inner_cu).unwrap_or(false)
        });
        for it in items.iter_mut().skip(1) {
            match it.head() {
                Some("pad") | Some("fp_text") | Some("property") | Some("dimension") => {
                    if it.head() == Some("pad") {
                        if let Some(v) = it.as_list_mut() {
                            v.retain(|c| !matches!(c.head(), Some("net") | Some("uuid") | Some("tstamp")));
                        }
                        strip_inner_pad_layers(it);
                    }
                    derotate_child(it, rot);
                }
                _ => {}
            }
        }
    }
    node
}

pub fn import_board(src: &Path, spipe_out: &Path, fp_dir: &Path) -> Result<serde_json::Value, String> {
    let board = Board::load(src)?;

    // --- copper layer count: only accept 2-layer boards for the native router
    let mut copper: Vec<String> = Vec::new();
    if let Some(layers) = board.root.get("layers") {
        if let Some(v) = layers.as_list() {
            for it in v.iter().skip(1) {
                if let Some(l) = it.as_list() {
                    if let Some(name) = l.get(1).and_then(|x| x.as_str()) {
                        if name.ends_with(".Cu") {
                            copper.push(name.to_string());
                        }
                    }
                }
            }
        }
    }
    let inner: Vec<String> = copper
        .iter()
        .filter(|n| n.as_str() != "F.Cu" && n.as_str() != "B.Cu")
        .cloned()
        .collect();
    // Multi-layer inputs are flattened to the 2-layer native stack: outer
    // copper/pads are kept, explicit inner-copper layers are dropped.
    let src_copper_layers = copper.len();

    // --- board outline bbox from top-level Edge.Cuts graphics
    let mut epts: Vec<(f64, f64)> = Vec::new();
    for it in board.items() {
        let h = it.head().unwrap_or("");
        if !matches!(h, "gr_line" | "gr_rect" | "gr_arc" | "gr_circle" | "gr_poly") {
            continue;
        }
        if layer_of(it).as_deref() == Some("Edge.Cuts") {
            add_edge_points(it, &mut epts);
        }
    }
    if epts.is_empty() {
        return Err("no Edge.Cuts outline".to_string());
    }
    let minx = epts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let maxx = epts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
    let miny = epts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let maxy = epts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
    let bw = maxx - minx;
    let bh = maxy - miny;
    if !(bw.is_finite() && bh.is_finite()) || bw < 2.0 || bh < 2.0 || bw > 500.0 || bh > 500.0 {
        return Err(format!("bad board outline {:.2}x{:.2}", bw, bh));
    }

    // --- net table
    let mut net_table: HashMap<i32, String> = HashMap::new();
    for (c, n) in board.nets() {
        net_table.insert(c, n);
    }

    struct FpRec {
        out_ref: String,
        value: String,
        lib: String,
        name: String,
        orig_fp: String,
        x: f64,
        y: f64,
        rot: f64,
        block: Sexp,
        pins: Vec<(String, String)>, // (pad num, raw net)
    }
    let mut recs: Vec<FpRec> = Vec::new();
    let mut used_refs: HashSet<String> = HashSet::new();
    let mut bottom = 0usize;
    let mut skipped_no_pads = 0usize;

    for it in board.items() {
        let h = it.head().unwrap_or("");
        if h != "footprint" && h != "module" {
            continue;
        }
        let pads = it.get_all("pad");
        if pads.is_empty() {
            skipped_no_pads += 1;
            continue;
        }
        let fplayer = layer_of(it).unwrap_or_else(|| "F.Cu".to_string());
        let is_back = fplayer == "B.Cu";
        if fplayer != "F.Cu" && !is_back {
            skipped_no_pads += 1;
            continue;
        }
        let orig_ref = fp_ref(it).unwrap_or_default();
        if orig_ref.is_empty() || orig_ref.starts_with("REF**") || orig_ref.starts_with('#') {
            skipped_no_pads += 1;
            continue;
        }
        let mut out_ref = sanitize(&orig_ref, false);
        if !used_refs.insert(out_ref.clone()) {
            let mut k = 2;
            loop {
                let cand = format!("{}_{}", out_ref, k);
                if used_refs.insert(cand.clone()) {
                    out_ref = cand;
                    break;
                }
                k += 1;
            }
        }
        let value = fp_value(it).unwrap_or_else(|| orig_ref.clone());
        let value = sanitize(&value, true);
        let orig_fp = it.as_list().and_then(|l| l.get(1)).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let (lib_raw, name_raw) = match orig_fp.split_once(':') {
            Some((l, n)) => (l.to_string(), n.to_string()),
            None => ("Imported".to_string(), orig_fp.clone()),
        };
        let base_lib = sanitize(&lib_raw, false);
        let lib = if is_back { format!("{}B", base_lib) } else { base_lib };
        let name = sanitize(&name_raw, false);
        let (ax, ay, rot) = at_xy_rot(it);
        let mut pins: Vec<(String, String)> = Vec::new();
        let mut seen_pin_net: HashSet<(String, String)> = HashSet::new();
        for pad in pads {
            let padnum = pad
                .as_list()
                .and_then(|l| l.get(1))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if padnum.is_empty() {
                continue;
            }
            let pn = sanitize(&padnum, true);
            if let Some(raw_net) = pad_net_name(pad, &net_table) {
                if seen_pin_net.insert((pn.clone(), raw_net.clone())) {
                    pins.push((pn, raw_net));
                }
            }
        }
        if is_back {
            bottom += 1;
        }
        let mut block = normalize_footprint(it, rot);
        if is_back {
            if let Some(v) = block.as_list_mut() {
                for c in v.iter_mut().skip(1) {
                    if c.head() == Some("layer") {
                        if let Some(l) = c.as_list_mut() {
                            if l.len() > 1 { l[1] = string("B.Cu"); }
                        }
                    }
                }
            }
        }
        recs.push(FpRec {
            out_ref,
            value,
            lib,
            name,
            orig_fp,
            x: ax - minx,
            y: ay - miny,
            rot,
            block,
            pins,
        });
    }
    if recs.is_empty() {
        return Err("no top-side footprints with pads".to_string());
    }
    if recs.len() > 250 {
        return Err(format!("too many footprints: {}", recs.len()));
    }

    // --- aggregate nets (raw -> pins), keep >=2 pins
    let mut raw_nets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in &recs {
        for (pad, raw_net) in &r.pins {
            raw_nets
                .entry(raw_net.clone())
                .or_default()
                .push(format!("{}.{}", r.out_ref, pad));
        }
    }
    let mut nets: Vec<(String, Vec<String>)> = Vec::new();
    let mut used_net_names: HashSet<String> = HashSet::new();
    for (raw, mut pins) in raw_nets {
        let mut seen = HashSet::new();
        pins.retain(|p| seen.insert(p.clone()));
        if pins.len() < 2 {
            continue;
        }
        let mut name = sanitize(&raw, true);
        if !used_net_names.insert(name.clone()) {
            let mut k = 2;
            loop {
                let cand = format!("{}_{}", name, k);
                if used_net_names.insert(cand.clone()) {
                    name = cand;
                    break;
                }
                k += 1;
            }
        }
        nets.push((name, pins));
    }
    if nets.is_empty() {
        return Err("no multi-pin nets".to_string());
    }

    // --- write embedded footprints to a per-board override library
    fs::create_dir_all(fp_dir).map_err(|e| format!("{}: {}", fp_dir.display(), e))?;
    let mut written = 0usize;
    for r in &recs {
        let dir = fp_dir.join(format!("{}.pretty", r.lib));
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
        let path = dir.join(format!("{}.kicad_mod", r.name));
        let txt = sexpr::write(&r.block);
        // only rewrite if content differs, keeps shared dirs cheap
        let same = fs::read_to_string(&path).map(|old| old == txt).unwrap_or(false);
        if !same {
            fs::write(&path, txt).map_err(|e| format!("{}: {}", path.display(), e))?;
        }
        written += 1;
    }

    // --- emit placement DSL
    let mut out = String::new();
    out.push_str(&format!("# imported from {} (license: see source repo)\n", src.display()));
    for r in &recs {
        out.push_str(&format!("part {} {} fp={}:{}\n", r.out_ref, r.value, r.lib, r.name));
    }
    for (name, pins) in &nets {
        out.push_str(&format!("net {}: {}\n", name, pins.join(", ")));
    }
    out.push_str(&format!("board {}x{}\n", util::f(bw), util::f(bh)));
    for r in &recs {
        out.push_str(&format!(
            "place {} {} {} {}\n",
            r.out_ref,
            util::f(r.x),
            util::f(r.y),
            util::f(kicad_pcb::norm_180(r.rot))
        ));
    }
    if let Some(parent) = spipe_out.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {}", parent.display(), e))?;
    }
    fs::write(spipe_out, out).map_err(|e| format!("{}: {}", spipe_out.display(), e))?;

    Ok(json!({
        "ok": true,
        "parts": recs.len(),
        "nets": nets.len(),
        "pins": nets.iter().map(|n| n.1.len()).sum::<usize>(),
        "board_w": (bw * 1000.0).round() / 1000.0,
        "board_h": (bh * 1000.0).round() / 1000.0,
        "copper_layers": copper,
        "src_copper_layers": src_copper_layers,
        "flattened_inner_layers": inner.len(),
        "skipped_no_pads": skipped_no_pads,
        "back_parts": bottom,
        "footprints_written": written,
        "spipe": spipe_out.display().to_string(),
        "fp_dir": fp_dir.display().to_string(),
    }))
}
