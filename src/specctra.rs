//! Native Specctra DSN export and SES import for Freerouting.
//!
//! Replaces pcbnew's `ExportSpecctraDSN` / `ImportSpecctraSES` with direct
//! S-expression emission/parsing over the native `Board`. Conventions match
//! KiCad's DSN writer so Freerouting sees identical geometry:
//! - DSN coordinates are µm (x right, y negated: DSN is y-up)
//! - footprint pins are footprint-local µm, unrotated; place carries the angle
//! - SES coordinates are scaled by the session resolution (`um 10` → 0.1 µm)

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

use crate::kicad_pcb::{self, Board};
use crate::sexpr::{self, Sexp};
use crate::util::f;

const VIA_NAME: &str = "Via[0-1]_600:300_um";

fn fmt_um(v: f64) -> String {
    // 1 nm precision in µm, trailing zeros trimmed
    let r = (v * 1000.0).round() / 1000.0;
    if (r - r.round()).abs() < 1e-9 {
        format!("{}", r.round() as i64)
    } else {
        let s = format!("{:.3}", r);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn q(s: &str) -> String {
    let ok = !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.:/+@".contains(c));
    if ok {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

fn name_um(v: f64) -> String {
    fmt_um(v).replace('.', "p").replace('-', "m")
}

fn norm360(a: f64) -> f64 {
    let r = a.rem_euclid(360.0);
    if (r - 360.0).abs() < 1e-9 || r.abs() < 1e-9 {
        0.0
    } else {
        r
    }
}

fn pad_copper_layers(pad: &Sexp) -> Vec<String> {
    let mut all = false;
    let mut f_cu = false;
    let mut b_cu = false;
    if let Some(ls) = pad.get("layers").and_then(|x| x.as_list()) {
        for x in ls.iter().skip(1) {
            let s = x.as_str().unwrap_or("");
            match s {
                "*.Cu" => all = true,
                "F.Cu" => f_cu = true,
                "B.Cu" => b_cu = true,
                _ => {}
            }
        }
    }
    if all || (f_cu && b_cu) {
        vec!["F.Cu".to_string(), "B.Cu".to_string()]
    } else if f_cu {
        vec!["F.Cu".to_string()]
    } else if b_cu {
        vec!["B.Cu".to_string()]
    } else {
        Vec::new()
    }
}

fn rot2(x: f64, y: f64, deg: f64) -> (f64, f64) {
    if deg == 0.0 {
        return (x, y);
    }
    let a = deg.to_radians();
    let (s, c) = a.sin_cos();
    (x * c - y * s, x * s + y * c)
}

/// Polygon outline (DSN local µm, y up) for a pad shape; used for roundrect
/// and for arbitrary rotated rect/oval pads.
fn shape_polygon(shape: &str, w: f64, h: f64, ang: f64, rratio: f64) -> Vec<(f64, f64)> {
    let wu = w * 1000.0;
    let hu = h * 1000.0;
    let mut pts: Vec<(f64, f64)> = Vec::new();
    if shape == "roundrect" {
        let r = rratio.clamp(0.0, 0.5) * wu.min(hu);
        let cxs = [wu / 2.0 - r, -(wu / 2.0 - r), -(wu / 2.0 - r), wu / 2.0 - r];
        let cys = [hu / 2.0 - r, hu / 2.0 - r, -(hu / 2.0 - r), -(hu / 2.0 - r)];
        let starts = [0.0f64, 90.0, 180.0, 270.0];
        for i in 0..4 {
            for k in 0..=4 {
                let a = (starts[i] + 22.5 * k as f64).to_radians();
                let (px, py) = (cxs[i] + r * a.cos(), cys[i] + r * a.sin());
                pts.push(rot2(px, py, ang));
            }
        }
    } else if shape == "oval" {
        // capsule: centerline along the long axis, diameter = short side
        let (d, half, horiz) = if wu >= hu {
            (hu, (wu - hu) / 2.0, true)
        } else {
            (wu, (hu - wu) / 2.0, false)
        };
        let r = d / 2.0;
        let n = 8;
        if horiz {
            for k in 0..=n {
                let a = (-90.0 + 180.0 * k as f64 / n as f64).to_radians();
                pts.push(rot2(half + r * a.cos(), r * a.sin(), ang));
            }
            for k in 0..=n {
                let a = (90.0 + 180.0 * k as f64 / n as f64).to_radians();
                pts.push(rot2(-half + r * a.cos(), r * a.sin(), ang));
            }
        } else {
            for k in 0..=n {
                let a = (180.0 * k as f64 / n as f64).to_radians();
                pts.push(rot2(r * a.cos(), half + r * a.sin(), ang));
            }
            for k in 0..=n {
                let a = (180.0 + 180.0 * k as f64 / n as f64).to_radians();
                pts.push(rot2(r * a.cos(), -half + r * a.sin(), ang));
            }
        }
    } else {
        // rect / trapezoid / custom fallback: bounding rectangle
        let corners = [
            (wu / 2.0, hu / 2.0),
            (-wu / 2.0, hu / 2.0),
            (-wu / 2.0, -hu / 2.0),
            (wu / 2.0, -hu / 2.0),
        ];
        for (x, y) in corners {
            pts.push(rot2(x, y, ang));
        }
    }
    if let Some(&first) = pts.first() {
        pts.push(first);
    }
    pts
}

fn padstack_name(shape: &str, layers: &[String], w: f64, h: f64, ang: f64, rratio: f64) -> String {
    let l = if layers.len() >= 2 {
        "TB"
    } else if layers.first().map(|s| s.as_str()) == Some("B.Cu") {
        "B"
    } else {
        "F"
    };
    format!(
        "{}_{}_{}x{}_{}_{}",
        shape,
        l,
        name_um(w * 1000.0),
        name_um(h * 1000.0),
        name_um(norm360(ang)),
        name_um(rratio * 1000.0)
    )
}

/// Emit `(shape ...)` body lines (already indented by 6 spaces) for a padstack.
fn padstack_shapes(shape: &str, layers: &[String], w: f64, h: f64, ang: f64, rratio: f64) -> Vec<String> {
    let wu = w * 1000.0;
    let hu = h * 1000.0;
    let a = norm360(ang);
    let axis_aligned = a.abs() < 1e-6 || (a - 180.0).abs() < 1e-6;
    let quarter = (a - 90.0).abs() < 1e-6 || (a - 270.0).abs() < 1e-6;
    let mut out = Vec::new();
    for layer in layers {
        let body = match shape {
            "circle" => {
                let d = wu.max(hu);
                format!("(shape (circle {} {}))", layer, fmt_um(d))
            }
            "rect" if axis_aligned => {
                format!("(shape (rect {} {} {} {} {}))", layer, fmt_um(-wu / 2.0), fmt_um(-hu / 2.0), fmt_um(wu / 2.0), fmt_um(hu / 2.0))
            }
            "rect" if quarter => {
                format!("(shape (rect {} {} {} {} {}))", layer, fmt_um(-hu / 2.0), fmt_um(-wu / 2.0), fmt_um(hu / 2.0), fmt_um(wu / 2.0))
            }
            "roundrect" if axis_aligned => {
                let pts = shape_polygon("roundrect", w, h, 0.0, rratio);
                let mut s = format!("(shape (polygon {} 0", layer);
                for (x, y) in pts {
                    s.push_str(&format!(" {} {}", fmt_um(x), fmt_um(y)));
                }
                s.push_str("))");
                s
            }
            "oval" if axis_aligned => {
                let d = wu.min(hu);
                let half = (wu.max(hu) - d) / 2.0;
                if wu >= hu {
                    format!("(shape (path {} {} {} 0 {} 0))", layer, fmt_um(d), fmt_um(-half), fmt_um(half))
                } else {
                    format!("(shape (path {} {} 0 {} 0 {}))", layer, fmt_um(d), fmt_um(-half), fmt_um(half))
                }
            }
            _ => {
                // rotated rect/oval/roundrect or unknown shape: polygon outline
                let kind = if shape == "roundrect" || shape == "oval" { shape } else { "rect" };
                let pts = shape_polygon(kind, w, h, a, rratio);
                let mut s = format!("(shape (polygon {} 0", layer);
                for (x, y) in pts {
                    s.push_str(&format!(" {} {}", fmt_um(x), fmt_um(y)));
                }
                s.push_str("))");
                s
            }
        };
        out.push(body);
    }
    out
}

struct PadOut {
    pin_id: String,
    x_um: f64,
    y_um: f64,
    padstack: String,
    net_name: String,
}

struct FpOut {
    image: String,
    fpid: String,
    reference: String,
    value: String,
    x: f64,
    y: f64,
    rot: f64,
    side: &'static str,
    pads: Vec<PadOut>,
}

struct ImageDef {
    name: String,
    fpid: String,
    pins: Vec<(String, String, f64, f64)>, // padstack, pin_id, x, y
}

fn at_f64(node: &Sexp) -> Option<(f64, f64, f64)> {
    let a = node.get("at")?.args_f64();
    if a.len() >= 2 {
        Some((a[0], a[1], a.get(2).copied().unwrap_or(0.0)))
    } else {
        None
    }
}

/// Collect Edge.Cuts bounding box (mm).
fn edge_bbox(board: &Board) -> Option<(f64, f64, f64, f64)> {
    let mut bb = (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);
    let mut any = false;
    let mut add = |x: f64, y: f64| {
        any = true;
        bb.0 = bb.0.min(x);
        bb.1 = bb.1.max(x);
        bb.2 = bb.2.min(y);
        bb.3 = bb.3.max(y);
    };
    for it in board.items() {
        let on_edge = it
            .get("layer")
            .and_then(|l| l.as_list())
            .and_then(|l| l.get(1))
            .and_then(|x| x.as_str())
            == Some("Edge.Cuts");
        if !on_edge {
            continue;
        }
        let pts = |key: &str| -> Vec<(f64, f64)> {
            it.get(key)
                .map(|n| {
                    let a = n.args_f64();
                    if a.len() >= 2 { vec![(a[0], a[1])] } else { vec![] }
                })
                .unwrap_or_default()
        };
        match it.head().unwrap_or("") {
            "gr_rect" | "gr_line" => {
                for (x, y) in pts("start").into_iter().chain(pts("end")) {
                    add(x, y);
                }
            }
            "gr_circle" => {
                let c = it.get("center").map(|n| n.args_f64()).unwrap_or_default();
                let e = it.get("end").map(|n| n.args_f64()).unwrap_or_default();
                if c.len() >= 2 && e.len() >= 2 {
                    let r = ((e[0] - c[0]).powi(2) + (e[1] - c[1]).powi(2)).sqrt();
                    add(c[0] - r, c[1] - r);
                    add(c[0] + r, c[1] + r);
                }
            }
            "gr_arc" => {
                for key in ["start", "mid", "end"] {
                    for (x, y) in pts(key) {
                        add(x, y);
                    }
                }
            }
            "gr_poly" => {
                if let Some(pts_node) = it.get("pts") {
                    for xy in pts_node.get_all("xy") {
                        let a = xy.args_f64();
                        if a.len() >= 2 {
                            add(a[0], a[1]);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if any { Some(bb) } else { None }
}

/// Export `board` as a Specctra DSN file compatible with KiCad's writer and
/// Freerouting 2.6.
pub fn export_dsn(board: &Board, dsn_path: &Path) -> Result<(), String> {
    let (minx, maxx, miny, maxy) = edge_bbox(board).ok_or_else(|| "export_dsn: no Edge.Cuts outline on board".to_string())?;

    let mut padstacks: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut images: Vec<ImageDef> = Vec::new();
    let mut image_names: HashMap<(String, String), String> = HashMap::new();
    let mut image_counts: HashMap<String, usize> = HashMap::new();
    let mut fps_out: Vec<FpOut> = Vec::new();

    for it in board.items() {
        if it.head() != Some("footprint") {
            continue;
        }
        let l = it.as_list().unwrap_or(&[]);
        let fpid = l.get(1).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let reference = kicad_pcb::footprint_ref(it).unwrap_or_default();
        let value = kicad_pcb::footprint_value(it).unwrap_or_default();
        let (fx, fy, frot) = at_f64(it).unwrap_or((0.0, 0.0, 0.0));
        let layer = it
            .get("layer")
            .and_then(|x| x.as_list())
            .and_then(|l| l.get(1))
            .and_then(|x| x.as_str())
            .unwrap_or("F.Cu");
        let side = if layer == "B.Cu" { "back" } else { "front" };

        let mut pads = Vec::new();
        let mut occurrences: HashMap<String, usize> = HashMap::new();
        let mut sig = String::new();
        for (idx, pad) in it.get_all("pad").into_iter().enumerate() {
            let layers = pad_copper_layers(pad);
            if layers.is_empty() {
                continue;
            }
            let pl = pad.as_list().unwrap_or(&[]);
            let num = pl.get(1).and_then(|x| x.as_str()).unwrap_or("");
            let shape = pl.get(3).and_then(|x| x.as_str()).unwrap_or("rect").to_lowercase();
            let (px, py, pa) = at_f64(pad).unwrap_or((0.0, 0.0, 0.0));
            let local_ang = norm360(pa - frot);
            let sz = pad.get("size").map(|s| s.args_f64()).unwrap_or_default();
            let w = sz.first().copied().unwrap_or(0.0);
            let h = sz.get(1).copied().unwrap_or(w);
            let rratio = pad
                .get("roundrect_rratio")
                .and_then(|x| x.args_f64().first().copied())
                .unwrap_or(0.25);

            let base = if num.is_empty() { format!("P{}", idx) } else { num.to_string() };
            let occ = occurrences.entry(base.clone()).or_insert(0);
            let pin_id = if *occ == 0 { base.clone() } else { format!("{}@{}", base, *occ) };
            *occ += 1;

            let ps = padstack_name(&shape, &layers, w, h, local_ang, rratio);
            padstacks.entry(ps.clone()).or_insert_with(|| padstack_shapes(&shape, &layers, w, h, local_ang, rratio));

            let net_name = pad
                .get("net")
                .and_then(|n| n.as_list())
                .map(|l| {
                    let code = l.get(1).and_then(|x| x.as_f64()).unwrap_or(0.0) as i32;
                    if code > 0 {
                        board.net_name(code)
                    } else {
                        String::new()
                    }
                })
                .unwrap_or_default();

            sig.push_str(&format!("{}:{}:{}:{}:{};", pin_id, shape, ps, px, py));
            pads.push(PadOut {
                pin_id,
                x_um: px * 1000.0,
                y_um: -py * 1000.0,
                padstack: ps,
                net_name,
            });
        }

        let img_key = (fpid.clone(), sig.clone());
        let image = if let Some(n) = image_names.get(&img_key) {
            n.clone()
        } else {
            let c = image_counts.entry(fpid.clone()).or_insert(0);
            let name = if *c == 0 { fpid.clone() } else { format!("{}::{}", fpid, *c) };
            *c += 1;
            image_names.insert(img_key, name.clone());
            images.push(ImageDef {
                name: name.clone(),
                fpid: fpid.clone(),
                pins: pads.iter().map(|p| (p.padstack.clone(), p.pin_id.clone(), p.x_um, p.y_um)).collect(),
            });
            name
        };

        fps_out.push(FpOut {
            image,
            fpid,
            reference,
            value,
            x: fx * 1000.0,
            y: -fy * 1000.0,
            rot: frot,
            side,
            pads,
        });
    }

    // via padstack
    padstacks.insert(
        VIA_NAME.to_string(),
        vec![
            "(shape (circle F.Cu 600))".to_string(),
            "(shape (circle B.Cu 600))".to_string(),
        ],
    );

    let mut s = String::new();
    s.push_str(&format!("(pcb {}\n", q(&dsn_path.to_string_lossy())));
    s.push_str("  (parser\n    (string_quote \")\n    (space_in_quoted_tokens on)\n    (host_cad \"sculta-pcb\")\n    (host_version \"9.0\")\n  )\n");
    s.push_str("  (resolution um 10)\n  (unit um)\n");
    s.push_str("  (structure\n");
    s.push_str("    (layer F.Cu\n      (type signal)\n      (property\n        (index 0)\n      )\n    )\n");
    s.push_str("    (layer B.Cu\n      (type signal)\n      (property\n        (index 1)\n      )\n    )\n");
    s.push_str(&format!(
        "    (boundary\n      (path pcb 0  {} {}  {} {}  {} {}  {} {}  {} {})\n    )\n",
        fmt_um(maxx * 1000.0),
        fmt_um(-maxy * 1000.0),
        fmt_um(minx * 1000.0),
        fmt_um(-maxy * 1000.0),
        fmt_um(minx * 1000.0),
        fmt_um(-miny * 1000.0),
        fmt_um(maxx * 1000.0),
        fmt_um(-miny * 1000.0),
        fmt_um(maxx * 1000.0),
        fmt_um(-maxy * 1000.0),
    ));
    s.push_str(&format!("    (via \"{}\")\n", VIA_NAME));
    s.push_str("    (rule\n      (width 200)\n      (clearance 200)\n      (clearance 50 (type smd_smd))\n    )\n  )\n");

    // placement grouped by component/image name
    s.push_str("  (placement\n");
    let mut groups: BTreeMap<String, Vec<&FpOut>> = BTreeMap::new();
    for fp in &fps_out {
        groups.entry(fp.image.clone()).or_default().push(fp);
    }
    for (image, list) in &groups {
        s.push_str(&format!("    (component {}\n", q(image)));
        for fp in list {
            s.push_str(&format!(
                "      (place {} {} {} {} {} (PN {}))\n",
                q(&fp.reference),
                fmt_um(fp.x),
                fmt_um(fp.y),
                fp.side,
                f(fp.rot),
                q(&fp.value)
            ));
        }
        s.push_str("    )\n");
    }
    s.push_str("  )\n");

    // library: images then padstacks
    s.push_str("  (library\n");
    for img in &images {
        s.push_str(&format!("    (image {}\n", q(&img.fpid)));
        for (ps, pin, x, y) in &img.pins {
            s.push_str(&format!("      (pin {} {} {} {})\n", q(ps), pin, fmt_um(*x), fmt_um(*y)));
        }
        s.push_str("    )\n");
        // silence unused field warning in case fpid differs from name (kept for debugging)
        let _ = &img.name;
    }
    for (name, shapes) in &padstacks {
        s.push_str(&format!("    (padstack {}\n", q(name)));
        for sh in shapes {
            s.push_str(&format!("      {}\n", sh));
        }
        s.push_str("      (attach off)\n    )\n");
    }
    s.push_str("  )\n");

    // network: nets in board code order, pins per net from footprints
    let mut net_pins: BTreeMap<i32, Vec<String>> = BTreeMap::new();
    for fp in &fps_out {
        for pad in &fp.pads {
            if pad.net_name.is_empty() {
                continue;
            }
            if let Some(code) = board.net_code(&pad.net_name) {
                net_pins
                    .entry(code)
                    .or_default()
                    .push(format!("{}-{}", fp.reference, pad.pin_id));
            }
        }
    }
    let mut net_names: Vec<String> = Vec::new();
    s.push_str("  (network\n");
    for (code, name) in board.nets() {
        if code == 0 || name.is_empty() {
            continue;
        }
        let Some(pins) = net_pins.get(&code) else { continue };
        if pins.is_empty() {
            continue;
        }
        net_names.push(name.clone());
        s.push_str(&format!("    (net {}\n      (pins {})\n    )\n", q(&name), pins.join(" ")));
    }
    net_names.sort();
    s.push_str(&format!("    (class kicad_default {}\n", net_names.iter().map(|n| q(n)).collect::<Vec<_>>().join(" ")));
    s.push_str(&format!("      (circuit\n        (use_via \"{}\")\n      )\n", VIA_NAME));
    s.push_str("      (rule\n        (width 200)\n        (clearance 200)\n      )\n    )\n  )\n");

    // existing wiring is not emitted: sculta-pcb always routes a fresh board
    s.push_str("  (wiring\n  )\n)\n");

    fs::write(dsn_path, s).map_err(|e| format!("{}: {}", dsn_path.display(), e))
}

fn resolution_factor(node: &Sexp) -> Option<f64> {
    // (resolution <unit> <n>) -> mm per raw unit
    let res = match node.get("resolution") {
        Some(r) => r,
        None => return None,
    };
    let l = res.as_list()?;
    let unit = l.get(1)?.as_str()?.to_lowercase();
    let n: f64 = l.get(2)?.as_str()?.parse().ok().unwrap_or(1.0);
    if n <= 0.0 {
        return None;
    }
    let unit_mm = match unit.as_str() {
        "um" | "micron" | "microns" => 0.001,
        "mm" => 1.0,
        "cm" => 10.0,
        "mil" => 0.0254,
        "inch" | "in" => 25.4,
        _ => 0.001,
    };
    Some(unit_mm / n)
}

fn parse_via_drill(name: &str) -> f64 {
    // KiCad style "Via[0-1]_600:300_um" -> 0.3 mm
    if let Some(rest) = name.split(':').nth(1) {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        if let Ok(v) = digits.parse::<f64>() {
            if v > 0.0 {
                return v * 0.001;
            }
        }
    }
    0.3
}

/// Import tracks/vias from a Freerouting SES file into `board`.
pub fn import_ses(board: &mut Board, ses_path: &Path) -> Result<usize, String> {
    let txt = fs::read_to_string(ses_path).map_err(|e| format!("{}: {}", ses_path.display(), e))?;
    let root = sexpr::parse(&txt).map_err(|e| format!("{}: {}", ses_path.display(), e))?;
    let routes = root.get("routes").ok_or_else(|| "import_ses: no (routes ...) in SES".to_string())?;
    let factor = resolution_factor(routes)
        .or_else(|| root.get("placement").and_then(resolution_factor))
        .unwrap_or(0.0001);

    // via padstack diameters / drills from library_out
    let mut via_dims: HashMap<String, (f64, f64)> = HashMap::new();
    if let Some(lib) = routes.get("library_out") {
        for ps in lib.get_all("padstack") {
            let l = ps.as_list().unwrap_or(&[]);
            let name = l.get(1).and_then(|x| x.as_str()).unwrap_or("").to_string();
            let mut diameter = 0.6;
            for sh in ps.get_all("shape") {
                if let Some(c) = sh.get("circle") {
                    if let Some(d) = c.args_f64().first() {
                        diameter = d * factor;
                        break;
                    }
                }
            }
            via_dims.insert(name.clone(), (diameter, parse_via_drill(&name)));
        }
    }

    let network = routes
        .get("network_out")
        .ok_or_else(|| "import_ses: no (network_out ...) in SES".to_string())?;
    let mut added = 0usize;
    for net_node in network.get_all("net") {
        let l = net_node.as_list().unwrap_or(&[]);
        let net_name = l.get(1).and_then(|x| x.as_str()).unwrap_or("").to_string();
        if net_name.is_empty() {
            continue;
        }
        for wire in net_node.get_all("wire") {
            for path in wire.get_all("path") {
                let pl = path.as_list().unwrap_or(&[]);
                let layer = pl.get(1).and_then(|x| x.as_str()).unwrap_or("F.Cu").to_string();
                let width = pl.get(2).and_then(|x| x.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0) * factor;
                let coords: Vec<f64> = pl
                    .iter()
                    .skip(3)
                    .filter_map(|x| x.as_str().and_then(|s| s.parse::<f64>().ok()))
                    .collect();
                let mut i = 0;
                while i + 3 < coords.len() {
                    let x1 = coords[i] * factor;
                    let y1 = -coords[i + 1] * factor;
                    let x2 = coords[i + 2] * factor;
                    let y2 = -coords[i + 3] * factor;
                    if (x1 - x2).abs() > 1e-6 || (y1 - y2).abs() > 1e-6 {
                        board.track_add(&net_name, x1, y1, x2, y2, width, &layer);
                        added += 1;
                    }
                    i += 2;
                }
            }
        }
        for via in net_node.get_all("via") {
            let vl = via.as_list().unwrap_or(&[]);
            let ps = vl.get(1).and_then(|x| x.as_str()).unwrap_or(VIA_NAME);
            let xs: Vec<f64> = vl
                .iter()
                .skip(2)
                .filter_map(|x| x.as_str().and_then(|s| s.parse::<f64>().ok()))
                .collect();
            if xs.len() < 2 {
                continue;
            }
            let (size, drill) = via_dims.get(ps).copied().unwrap_or((0.6, parse_via_drill(ps)));
            board.via_add(&net_name, xs[0] * factor, -xs[1] * factor, size, drill);
            added += 1;
        }
    }
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_scaling() {
        let n = sexpr::parse("(routes (resolution um 10))").unwrap();
        let f = resolution_factor(&n).unwrap();
        assert!((125972.0 * f - 12.5972).abs() < 1e-9);
    }

    #[test]
    fn via_drill_name() {
        assert!((parse_via_drill("Via[0-1]_600:300_um") - 0.3).abs() < 1e-9);
        assert!((parse_via_drill("weird") - 0.3).abs() < 1e-9);
    }

    #[test]
    fn roundrect_shape_closed() {
        let pts = shape_polygon("roundrect", 0.56, 0.62, 0.0, 0.25);
        assert_eq!(pts.len(), 21);
        assert_eq!(pts.first(), pts.last());
        let xs: Vec<f64> = pts.iter().map(|p| p.0).collect();
        let max_x = xs.iter().cloned().fold(f64::MIN, f64::max);
        assert!((max_x - 280.0).abs() < 1.0, "max_x={}", max_x);
    }
}
