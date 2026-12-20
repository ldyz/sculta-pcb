//! Native DRC-warning cleanup for KiCad boards.
//!
//! Handles the geometry warnings KiCad emits that the native DRC does not
//! model: silkscreen overlapping copper (exposed pads), silkscreen overlapping
//! silkscreen / text, silkscreen clipped by the board edge, undersized silk
//! text and isolated copper islands.  All edits happen directly on the parsed
//! `kicad_pcb` S-expression, so the result is a native board file with no
//! external tools involved.

use serde::{Deserialize, Serialize};

use crate::geom::{self, BoardData, GKind, Outline};
use crate::kicad_pcb::Board;
use crate::sexpr::{atom, Sexp};
use crate::util::f as fmt_f;

const MIN_TEXT_SIZE: f64 = 0.8;
const TEXT_MARGIN: f64 = 0.04;
const EDGE_MARGIN: f64 = 0.12;
const GRAPHIC_EDGE_MARGIN: f64 = 0.08;
const TEXT_H_FACTOR: f64 = 1.20;
const TEXT_W_FACTOR: f64 = 0.90;
const SEARCH_STEP: f64 = 0.25;
const SIZE_PENALTY: f64 = 0.20;

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct FixReport {
    pub text_resized: usize,
    pub silk_removed: usize,
    pub silk_clipped: usize,
    pub texts_moved: usize,
    pub texts_hidden: usize,
    pub isolated_removed: usize,
    pub details: Vec<String>,
}

impl FixReport {
    pub fn changes(&self) -> usize {
        self.text_resized + self.silk_removed + self.silk_clipped + self.texts_moved + self.texts_hidden + self.isolated_removed
    }
}

fn nf(v: f64) -> Sexp {
    atom(fmt_f(v))
}

fn rot2(x: f64, y: f64, deg: f64) -> (f64, f64) {
    let r = deg.to_radians();
    let (s, c) = r.sin_cos();
    (x * c - y * s, x * s + y * c)
}

fn to_board(lx: f64, ly: f64, fx: f64, fy: f64, frot: f64) -> (f64, f64) {
    let (rx, ry) = rot2(lx, ly, -frot);
    (fx + rx, fy + ry)
}

fn to_local(bx: f64, by: f64, fx: f64, fy: f64, frot: f64) -> (f64, f64) {
    rot2(bx - fx, by - fy, frot)
}

fn layer_of(node: &Sexp) -> String {
    node.get("layer")
        .and_then(|l| l.as_list())
        .and_then(|v| v.get(1))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

fn is_silk(layer: &str) -> bool {
    matches!(layer, "F.SilkS" | "B.SilkS" | "F.Silkscreen" | "B.Silkscreen")
}

fn is_bottom(layer: &str) -> bool {
    layer.starts_with("B.")
}

fn is_hidden(node: &Sexp) -> bool {
    if let Some(h) = node.get("hide") {
        return h
            .as_list()
            .map(|l| l.iter().skip(1).any(|x| x.as_atom() == Some("yes")))
            .unwrap_or(true);
    }
    if let Some(l) = node.as_list() {
        if l.iter().any(|x| x.as_atom() == Some("hide")) {
            return true;
        }
    }
    false
}

fn set_hidden(node: &mut Sexp) {
    if is_hidden(node) {
        return;
    }
    if let Some(h) = node.get_mut("hide") {
        *h = Sexp::call("hide", vec![atom("yes")]);
        return;
    }
    if let Some(l) = node.as_list_mut() {
        l.push(Sexp::call("hide", vec![atom("yes")]));
    }
}

fn node_at(node: &Sexp) -> Option<(f64, f64, f64)> {
    let a = node.get("at")?.args_f64();
    if a.len() < 2 {
        return None;
    }
    Some((a[0], a[1], a.get(2).copied().unwrap_or(0.0)))
}

fn set_at(node: &mut Sexp, x: f64, y: f64, ang: Option<f64>) {
    let mut args = vec![atom("at"), nf(x), nf(y)];
    if let Some(a) = ang {
        args.push(nf(a));
    }
    let repl = Sexp::List(args);
    if let Some(at) = node.get_mut("at") {
        *at = repl;
    } else if let Some(l) = node.as_list_mut() {
        l.push(repl);
    }
}

fn node_text_size(node: &Sexp) -> f64 {
    node.get("effects")
        .and_then(|e| e.get("font"))
        .and_then(|f| f.get("size"))
        .and_then(|s| s.args_f64().first().copied())
        .unwrap_or(1.0)
}

fn set_text_size(node: &mut Sexp, size: f64) -> bool {
    let Some(size_node) = node
        .get_mut("effects")
        .and_then(|e| e.get_mut("font"))
        .and_then(|f| f.get_mut("size"))
    else {
        return false;
    };
    *size_node = Sexp::List(vec![atom("size"), nf(size), nf(size)]);
    true
}

// ------------------------------------------------------------------ isolated copper

fn fill_anchored(fill: &geom::Fill, data: &BoardData) -> bool {
    let poly = &fill.pts;
    if poly.len() < 3 {
        return false;
    }
    let net = &fill.net;
    let layer = &fill.layer;
    let fb = geom::poly_bbox(poly);
    for p in &data.pads {
        if p.net != *net || !p.copper.iter().any(|l| l == layer) {
            continue;
        }
        let pb = p.shape.bbox();
        if fb.2 + 0.05 < pb.0 || fb.0 - 0.05 > pb.2 || fb.3 + 0.05 < pb.1 || fb.1 - 0.05 > pb.3 {
            continue;
        }
        let ppoly = p.shape.polygon();
        if geom::poly_poly_dist(poly, &ppoly) <= 0.05 {
            return true;
        }
    }
    for t in &data.tracks {
        if t.net != *net || t.layer != *layer {
            continue;
        }
        let m = t.width / 2.0 + 0.05;
        if fb.2 + m < t.x1.min(t.x2) || fb.0 - m > t.x1.max(t.x2) || fb.3 + m < t.y1.min(t.y2) || fb.1 - m > t.y1.max(t.y2) {
            continue;
        }
        if geom::poly_seg_dist(poly, t.x1, t.y1, t.x2, t.y2) <= m {
            return true;
        }
    }
    for v in &data.vias {
        if v.net != *net {
            continue;
        }
        let m = v.size / 2.0 + 0.05;
        if fb.2 + m < v.x || fb.0 - m > v.x || fb.3 + m < v.y || fb.1 - m > v.y {
            continue;
        }
        if geom::dist_point_poly(v.x, v.y, poly) <= m {
            return true;
        }
    }
    false
}

/// Remove zone filled polygons that have no connection to any same-net pad,
/// track or via on their layer (KiCad's `isolated_copper`).
fn clean_isolated_copper(board: &mut Board, rep: &mut FixReport) -> usize {
    let data = geom::extract(board);
    if data.zones.is_empty() {
        return 0;
    }
    let anchors: Vec<Vec<bool>> = data
        .zones
        .iter()
        .map(|z| {
            if z.keepout {
                return Vec::new();
            }
            z.fills.iter().map(|f| fill_anchored(f, &data)).collect()
        })
        .collect();
    let mut zi = 0usize;
    let mut removed = 0usize;
    if let Some(items) = board.root.as_list_mut() {
        for it in items.iter_mut().skip(1) {
            if it.head() != Some("zone") {
                continue;
            }
            let flags = anchors.get(zi).cloned().unwrap_or_default();
            let net = it
                .get("net_name")
                .and_then(|n| n.as_list())
                .and_then(|l| l.get(1))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            zi += 1;
            let mut fi = 0usize;
            if let Some(l) = it.as_list_mut() {
                l.retain(|ch| {
                    if ch.head() != Some("filled_polygon") {
                        return true;
                    }
                    let keep = flags.get(fi).copied().unwrap_or(true);
                    fi += 1;
                    if !keep {
                        removed += 1;
                        if rep.details.len() < 400 {
                            rep.details.push(format!("isolated copper removed: {} zone polygon", net));
                        }
                    }
                    keep
                });
            }
        }
    }
    rep.isolated_removed += removed;
    removed
}

// ------------------------------------------------------------------ text size

fn normalize_silk_sizes(board: &mut Board, rep: &mut FixReport) -> usize {
    let mut resized = 0usize;
    if let Some(items) = board.root.as_list_mut() {
        for it in items.iter_mut().skip(1) {
            if it.head() != Some("footprint") {
                continue;
            }
            let Some(children) = it.as_list_mut() else { continue; };
            for ch in children.iter_mut() {
                let h = ch.head();
                if h != Some("property") && h != Some("fp_text") {
                    continue;
                }
                if !is_silk(&layer_of(ch)) || is_hidden(ch) {
                    continue;
                }
                let sz = node_text_size(ch);
                if sz < MIN_TEXT_SIZE - 1e-9 {
                    if set_text_size(ch, MIN_TEXT_SIZE) {
                        resized += 1;
                        if rep.details.len() < 400 {
                            rep.details.push(format!("silk text resized {:.2} -> {:.2} mm", sz, MIN_TEXT_SIZE));
                        }
                    }
                }
            }
        }
    }
    rep.text_resized += resized;
    resized
}

// ------------------------------------------------------------------ silk edge cleanup

fn stroke_width(node: &Sexp) -> f64 {
    node.get("stroke")
        .and_then(|s| s.get("width"))
        .and_then(|w| w.args_f64().first().copied())
        .or_else(|| node.get("width").and_then(|w| w.args_f64().first().copied()))
        .unwrap_or(0.12)
}

fn parse_xy(node: &Sexp, key: &str) -> Option<(f64, f64)> {
    let a = node.get(key)?.args_f64();
    if a.len() < 2 {
        return None;
    }
    Some((a[0], a[1]))
}

fn set_xy(node: &mut Sexp, key: &str, x: f64, y: f64) {
    let repl = Sexp::call(key, vec![nf(x), nf(y)]);
    if let Some(n) = node.get_mut(key) {
        *n = repl;
    }
}

fn parse_pts(node: &Sexp) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    if let Some(p) = node.get("pts") {
        for xy in p.get_all("xy") {
            let a = xy.args_f64();
            if a.len() >= 2 {
                out.push((a[0], a[1]));
            }
        }
    }
    out
}

/// Board-space point list for a silk graphic primitive.
fn graphic_board_pts(node: &Sexp, fx: f64, fy: f64, frot: f64, local: bool) -> Option<Vec<(f64, f64)>> {
    let tr = |x: f64, y: f64| {
        if local {
            to_board(x, y, fx, fy, frot)
        } else {
            (x, y)
        }
    };
    match node.head()? {
        "fp_line" | "gr_line" => {
            let a = parse_xy(node, "start")?;
            let b = parse_xy(node, "end")?;
            Some(vec![tr(a.0, a.1), tr(b.0, b.1)])
        }
        "fp_rect" | "gr_rect" => {
            let a = parse_xy(node, "start")?;
            let b = parse_xy(node, "end")?;
            Some(vec![tr(a.0, a.1), tr(b.0, a.1), tr(b.0, b.1), tr(a.0, b.1), tr(a.0, a.1)])
        }
        "fp_circle" | "gr_circle" => {
            let c = parse_xy(node, "center")?;
            let e = parse_xy(node, "end")?;
            let r = ((c.0 - e.0).powi(2) + (c.1 - e.1).powi(2)).sqrt();
            let (ccx, ccy) = tr(c.0, c.1);
            // radius is preserved under rotation
            let mut pts = Vec::with_capacity(33);
            for i in 0..=32 {
                let a = 2.0 * std::f64::consts::PI * i as f64 / 32.0;
                pts.push((ccx + r * a.cos(), ccy + r * a.sin()));
            }
            Some(pts)
        }
        "fp_poly" | "gr_poly" => {
            let raw = parse_pts(node);
            if raw.len() < 2 {
                return None;
            }
            let mut pts: Vec<(f64, f64)> = raw.into_iter().map(|(x, y)| tr(x, y)).collect();
            if let Some(&p0) = pts.first() {
                pts.push(p0);
            }
            Some(pts)
        }
        "fp_arc" | "gr_arc" => {
            let s = parse_xy(node, "start")?;
            let m = parse_xy(node, "mid")?;
            let e = parse_xy(node, "end")?;
            let pts = geom::arc_points(s, m, e);
            Some(pts.into_iter().map(|(x, y)| tr(x, y)).collect())
        }
        _ => None,
    }
}

fn pts_inside(pts: &[(f64, f64)], minx: f64, miny: f64, maxx: f64, maxy: f64) -> bool {
    pts.iter().all(|&(x, y)| x >= minx && x <= maxx && y >= miny && y <= maxy)
}

/// Liang-Barsky segment clip to an axis-aligned rectangle.
fn clip_segment(a: (f64, f64), b: (f64, f64), minx: f64, miny: f64, maxx: f64, maxy: f64) -> Option<((f64, f64), (f64, f64))> {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let mut t0 = 0.0f64;
    let mut t1 = 1.0f64;
    let checks = [
        (-dx, a.0 - minx),
        (dx, maxx - a.0),
        (-dy, a.1 - miny),
        (dy, maxy - a.1),
    ];
    for (p, q) in checks {
        if p.abs() < 1e-12 {
            if q < 0.0 {
                return None;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return None;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return None;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }
    let p0 = (a.0 + t0 * dx, a.1 + t0 * dy);
    let p1 = (a.0 + t1 * dx, a.1 + t1 * dy);
    Some((p0, p1))
}

fn cleanup_silk_edges(board: &mut Board, rep: &mut FixReport) -> (usize, usize) {
    let outline = match geom::extract(board).outline {
        Some(o) => o,
        None => return (0, 0),
    };
    let mut clipped = 0usize;
    let mut removed = 0usize;

    let mut clean_item = |node: &mut Sexp, local: bool, fx: f64, fy: f64, frot: f64, owner: &str, clipped: &mut usize, removed: &mut usize| -> bool {
        let h = match node.head() {
            Some(h) if h.starts_with("fp_") || h.starts_with("gr_") => h.to_string(),
            _ => return true,
        };
        let layer = layer_of(node);
        if !is_silk(&layer) {
            return true;
        }
        let pts = match graphic_board_pts(node, fx, fy, frot, local) {
            Some(p) => p,
            None => return true,
        };
        let w = stroke_width(node);
        let inset = GRAPHIC_EDGE_MARGIN + w / 2.0;
        let minx = outline.minx + inset;
        let miny = outline.miny + inset;
        let maxx = outline.maxx - inset;
        let maxy = outline.maxy - inset;
        if pts_inside(&pts, minx, miny, maxx, maxy) {
            return true;
        }
        let is_line = h == "fp_line" || h == "gr_line";
        if is_line && pts.len() == 2 {
            if let Some((p0, p1)) = clip_segment(pts[0], pts[1], minx, miny, maxx, maxy) {
                let len = ((p1.0 - p0.0).powi(2) + (p1.1 - p0.1).powi(2)).sqrt();
                if len >= 0.3 {
                    let (l0, l1) = if local {
                        (to_local(p0.0, p0.1, fx, fy, frot), to_local(p1.0, p1.1, fx, fy, frot))
                    } else {
                        (p0, p1)
                    };
                    set_xy(node, "start", l0.0, l0.1);
                    set_xy(node, "end", l1.0, l1.1);
                    *clipped += 1;
                    if rep.details.len() < 400 {
                        rep.details.push(format!("silk clipped at edge: {} {}", owner, h));
                    }
                    return true;
                }
            }
        }
        *removed += 1;
        if rep.details.len() < 400 {
            rep.details.push(format!("silk removed (outside board): {} {}", owner, h));
        }
        false
    };

    if let Some(items) = board.root.as_list_mut() {
        // footprints: local coordinates
        for it in items.iter_mut().skip(1) {
            if it.head() != Some("footprint") {
                continue;
            }
            let (fx, fy, frot) = node_at(it).map(|(x, y, r)| (x, y, r)).unwrap_or((0.0, 0.0, 0.0));
            let owner = it
                .get_all("property")
                .iter()
                .find(|p| {
                    p.as_list().and_then(|l| l.get(1)).and_then(|x| x.as_str()) == Some("Reference")
                })
                .and_then(|p| p.as_list().and_then(|l| l.get(2)).and_then(|x| x.as_str()))
                .unwrap_or("")
                .to_string();
            let Some(children) = it.as_list_mut() else { continue; };
            let mut idx = 0;
            while idx < children.len() {
                let keep = {
                    let ch = &mut children[idx];
                    let h = ch.head().unwrap_or("");
                    if h.starts_with("fp_") {
                        clean_item(ch, true, fx, fy, frot, &owner, &mut clipped, &mut removed)
                    } else {
                        true
                    }
                };
                if keep {
                    idx += 1;
                } else {
                    children.remove(idx);
                }
            }
        }
        // top-level graphics: board coordinates
        let mut idx = 1; // skip root head atom
        while idx < items.len() {
            let keep = {
                let ch = &mut items[idx];
                let h = ch.head().unwrap_or("");
                if h.starts_with("gr_") {
                    clean_item(ch, false, 0.0, 0.0, 0.0, "board", &mut clipped, &mut removed)
                } else {
                    true
                }
            };
            if keep {
                idx += 1;
            } else {
                items.remove(idx);
            }
        }
    }
    rep.silk_clipped += clipped;
    rep.silk_removed += removed;
    (clipped, removed)
}

// ------------------------------------------------------------------ reference text placement

#[derive(Clone)]
struct TextMeta {
    fp_idx: usize,
    child_idx: usize,
    reference: String,
    text: String,
    side: usize, // 0 top, 1 bottom
    layer: String,
    size: f64,
    angle: f64,
    cx: f64,
    cy: f64,
    fx: f64,
    fy: f64,
    frot: f64,
    pad_bbox: Option<(f64, f64, f64, f64)>,
    legacy: bool,
}

struct Obstacles {
    outline: Outline,
    pads: [Vec<Vec<(f64, f64)>>; 2],
    segs: [Vec<((f64, f64), (f64, f64), f64)>; 2], // (a, b, half-width)
    pad_bbox: std::collections::HashMap<String, (f64, f64, f64, f64)>,
}

fn poly_overlap_strict(a: &[(f64, f64)], b: &[(f64, f64)]) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    // Robust for touching/contained polygons: bbox overlap is checked by the
    // caller; poly_poly_dist catches containment and edge contact even when
    // the first vertex lies exactly on a shared boundary.
    geom::poly_poly_dist(a, b) <= 1e-7
}

fn rect_poly(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<(f64, f64)> {
    vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
}

fn text_dims(text: &str, size: f64) -> (f64, f64) {
    let n = text.chars().count().max(1) as f64;
    (n * TEXT_W_FACTOR * size, TEXT_H_FACTOR * size)
}

fn text_rect(cx: f64, cy: f64, text: &str, size: f64, angle: f64) -> Vec<(f64, f64)> {
    let (w, h) = text_dims(text, size);
    let a = angle.rem_euclid(360.0);
    let (w, h) = if (a - 90.0).abs() < 1.0 || (a - 270.0).abs() < 1.0 { (h, w) } else { (w, h) };
    rect_poly(cx - w / 2.0, cy - h / 2.0, cx + w / 2.0, cy + h / 2.0)
}

fn rect_grown(r: &[(f64, f64)], m: f64) -> Vec<(f64, f64)> {
    let (b0, b1, b2, b3) = geom::poly_bbox(r);
    rect_poly(b0 - m, b1 - m, b2 + m, b3 + m)
}

fn seg_hits_rect(a: (f64, f64), b: (f64, f64), r: &[(f64, f64)]) -> bool {
    if geom::point_in_poly(a.0, a.1, r) || geom::point_in_poly(b.0, b.1, r) {
        return true;
    }
    for i in 0..4 {
        let c = r[i];
        let d = r[(i + 1) % 4];
        if geom::seg_intersect(a, b, c, d) {
            return true;
        }
    }
    false
}

fn position_valid(
    cx: f64,
    cy: f64,
    text: &str,
    size: f64,
    angle: f64,
    side: usize,
    obs: &Obstacles,
    placed: &[Vec<Vec<(f64, f64)>>; 2],
) -> bool {
    let base = text_rect(cx, cy, text, size, angle);
    let (x0, y0, x1, y1) = geom::poly_bbox(&base);
    let o = &obs.outline;
    if x0 < o.minx + EDGE_MARGIN || y0 < o.miny + EDGE_MARGIN || x1 > o.maxx - EDGE_MARGIN || y1 > o.maxy - EDGE_MARGIN {
        return false;
    }
    let grown = rect_poly(x0 - TEXT_MARGIN, y0 - TEXT_MARGIN, x1 + TEXT_MARGIN, y1 + TEXT_MARGIN);
    let gb = (x0 - TEXT_MARGIN, y0 - TEXT_MARGIN, x1 + TEXT_MARGIN, y1 + TEXT_MARGIN);
    for pp in &obs.pads[side] {
        let pb = geom::poly_bbox(pp);
        if gb.2 < pb.0 || gb.0 > pb.2 || gb.3 < pb.1 || gb.1 > pb.3 {
            continue;
        }
        if poly_overlap_strict(&grown, pp) {
            return false;
        }
    }
    for &(a, b, hw) in &obs.segs[side] {
        let m = TEXT_MARGIN + hw;
        let sb = (
            a.0.min(b.0) - m,
            a.1.min(b.1) - m,
            a.0.max(b.0) + m,
            a.1.max(b.1) + m,
        );
        if gb.2 + hw < sb.0 || gb.0 - hw > sb.2 || gb.3 + hw < sb.1 || gb.1 - hw > sb.3 {
            continue;
        }
        let gre = rect_poly(gb.0 - hw, gb.1 - hw, gb.2 + hw, gb.3 + hw);
        if seg_hits_rect(a, b, &gre) {
            return false;
        }
    }
    for pr in &placed[side] {
        let pg = rect_grown(pr, TEXT_MARGIN);
        let pb = geom::poly_bbox(&pg);
        if gb.2 < pb.0 || gb.0 > pb.2 || gb.3 < pb.1 || gb.1 > pb.3 {
            continue;
        }
        if poly_overlap_strict(&grown, &pg) {
            return false;
        }
    }
    true
}

fn collect_obstacles(board: &Board) -> Obstacles {
    let data = geom::extract(board);
    let outline = data.outline.unwrap_or(Outline {
        minx: 0.0,
        miny: 0.0,
        maxx: 40.0,
        maxy: 30.0,
        pts: [(0.0, 0.0), (40.0, 0.0), (40.0, 30.0), (0.0, 30.0)],
    });
    let mut pads: [Vec<Vec<(f64, f64)>>; 2] = [Vec::new(), Vec::new()];
    let mut pad_bbox: std::collections::HashMap<String, (f64, f64, f64, f64)> =
        std::collections::HashMap::new();
    for p in &data.pads {
        let poly = p.shape.polygon();
        let (b0, b1, b2, b3) = geom::poly_bbox(&poly);
        if b2 - b0 < 1e-6 || b3 - b1 < 1e-6 {
            continue;
        }
        pad_bbox
            .entry(p.reference.clone())
            .and_modify(|b| {
                b.0 = b.0.min(b0);
                b.1 = b.1.min(b1);
                b.2 = b.2.max(b2);
                b.3 = b.3.max(b3);
            })
            .or_insert((b0, b1, b2, b3));
        if p.mask.is_empty() {
            continue;
        }
        if p.mask.iter().any(|m| m == "F.Mask") {
            pads[0].push(poly.clone());
        }
        if p.mask.iter().any(|m| m == "B.Mask") {
            pads[1].push(poly);
        }
    }
    let mut segs: [Vec<((f64, f64), (f64, f64), f64)>; 2] = [Vec::new(), Vec::new()];
    for g in &data.graphics {
        if !is_silk(&g.layer) {
            continue;
        }
        let side = if is_bottom(&g.layer) { 1 } else { 0 };
        let hw = g.width / 2.0;
        match g.kind {
            GKind::Line => {
                if g.pts.len() >= 2 {
                    segs[side].push((g.pts[0], g.pts[1], hw));
                }
            }
            GKind::Rect | GKind::Poly => {
                let n = g.pts.len();
                if n >= 2 {
                    let closed = matches!(g.kind, GKind::Rect)
                        || ((g.pts[0].0 - g.pts[n - 1].0).abs() < 1e-9 && (g.pts[0].1 - g.pts[n - 1].1).abs() < 1e-9);
                    let count = if closed { n } else { n - 1 };
                    for i in 0..count {
                        segs[side].push((g.pts[i], g.pts[(i + 1) % n], hw));
                    }
                }
            }
            GKind::Circle => {
                if g.pts.len() >= 2 {
                    let c = g.pts[0];
                    let r = g.pts[1].0;
                    let n = 32usize;
                    for i in 0..n {
                        let a0 = 2.0 * std::f64::consts::PI * i as f64 / n as f64;
                        let a1 = 2.0 * std::f64::consts::PI * (i + 1) as f64 / n as f64;
                        segs[side].push((
                            (c.0 + r * a0.cos(), c.1 + r * a0.sin()),
                            (c.0 + r * a1.cos(), c.1 + r * a1.sin()),
                            hw,
                        ));
                    }
                }
            }
            GKind::Arc => {
                if g.pts.len() >= 2 {
                    for i in 0..g.pts.len() - 1 {
                        segs[side].push((g.pts[i], g.pts[i + 1], hw));
                    }
                }
            }
        }
    }
    Obstacles { outline, pads, segs, pad_bbox }
}

fn collect_texts(board: &Board) -> (Vec<TextMeta>, [Vec<Vec<(f64, f64)>>; 2]) {
    let mut metas = Vec::new();
    let mut fixed: [Vec<Vec<(f64, f64)>>; 2] = [Vec::new(), Vec::new()];
    let Some(items) = board.root.as_list() else {
        return (metas, fixed);
    };
    for (fi, it) in items.iter().enumerate().skip(1) {
        if it.head() != Some("footprint") {
            continue;
        }
        let (fx, fy, frot) = node_at(it).unwrap_or((0.0, 0.0, 0.0));
        let mut ref_name = String::new();
        let Some(children) = it.as_list() else { continue; };
        for (ci, ch) in children.iter().enumerate() {
            let h = ch.head();
            if h != Some("property") && h != Some("fp_text") {
                continue;
            }
            let layer = layer_of(ch);
            if !is_silk(&layer) || is_hidden(ch) {
                continue;
            }
            let l = ch.as_list().unwrap_or(&[]);
            let (kind_name, text) = if h == Some("property") {
                let name = l.get(1).and_then(|x| x.as_str()).unwrap_or("");
                (name.to_string(), l.get(2).and_then(|x| x.as_str()).unwrap_or("").to_string())
            } else {
                let kind = l.get(1).and_then(|x| x.as_str()).unwrap_or("");
                if !kind.eq_ignore_ascii_case("reference") {
                    continue;
                }
                ("Reference".to_string(), l.get(2).and_then(|x| x.as_str()).unwrap_or("").to_string())
            };
            let Some((lx, ly, ang)) = node_at(ch) else { continue; };
            let (cx, cy) = to_board(lx, ly, fx, fy, frot);
            let size = node_text_size(ch);
            let side = if is_bottom(&layer) { 1 } else { 0 };
            if kind_name == "Reference" {
                if ref_name.is_empty() {
                    ref_name = text.clone();
                }
                metas.push(TextMeta {
                    fp_idx: fi,
                    child_idx: ci,
                    reference: text.clone(),
                    text: text.clone(),
                    side,
                    layer: layer.clone(),
                    size,
                    angle: ang,
                    cx,
                    cy,
                    fx,
                    fy,
                    frot,
                    pad_bbox: None,
                    legacy: h == Some("fp_text"),
                });
            } else if !text.is_empty() {
                fixed[side].push(text_rect(cx, cy, &text, size, ang));
            }
        }
    }
    (metas, fixed)
}

#[derive(Clone, Copy)]
struct Place {
    x: f64,
    y: f64,
    ang: f64,
    sz: f64,
}

fn rect_dist(a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)) -> f64 {
    let dx = (a.0 - b.2).max(b.0 - a.2).max(0.0);
    let dy = (a.1 - b.3).max(b.1 - a.3).max(0.0);
    (dx * dx + dy * dy).sqrt()
}

fn place_rect(m: &TextMeta, p: Place) -> (f64, f64, f64, f64) {
    let (w, h) = text_dims(&m.text, p.sz);
    let a = p.ang.rem_euclid(360.0);
    let (w, h) = if (a - 90.0).abs() < 1.0 || (a - 270.0).abs() < 1.0 {
        (h, w)
    } else {
        (w, h)
    };
    (p.x - w / 2.0, p.y - h / 2.0, p.x + w / 2.0, p.y + h / 2.0)
}

fn place_cost(m: &TextMeta, p: Place) -> f64 {
    let pen = if p.sz > MIN_TEXT_SIZE + 0.01 { SIZE_PENALTY } else { 0.0 };
    let center_d = ((p.x - m.fx).powi(2) + (p.y - m.fy).powi(2)).sqrt();
    let d = match m.pad_bbox {
        Some(bb) => rect_dist(place_rect(m, p), bb),
        None => center_d,
    };
    d + 0.01 * center_d + pen
}

fn point_bbox_dist(x: f64, y: f64, bb: (f64, f64, f64, f64)) -> f64 {
    let dx = (bb.0 - x).max(x - bb.2).max(0.0);
    let dy = (bb.1 - y).max(y - bb.3).max(0.0);
    (dx * dx + dy * dy).sqrt()
}

fn placement_valid(
    m: &TextMeta,
    p: Place,
    obs: &Obstacles,
    placed: &[Vec<Vec<(f64, f64)>>; 2],
) -> bool {
    position_valid(p.x, p.y, &m.text, p.sz, p.ang, m.side, obs, placed)
}

fn find_best_place(
    m: &TextMeta,
    obs: &Obstacles,
    placed: &[Vec<Vec<(f64, f64)>>; 2],
    max_cost: f64,
) -> Option<Place> {
    let mut sizes = vec![MIN_TEXT_SIZE];
    if m.size > MIN_TEXT_SIZE + 0.01 {
        sizes.push(m.size);
    }
    let angles = [0.0f64, 90.0f64];
    let configs: Vec<(f64, f64)> = sizes
        .iter()
        .flat_map(|&sz| angles.iter().map(move |&ang| (sz, ang)))
        .collect();
    let outline = obs.outline;
    let x0 = outline.minx + EDGE_MARGIN;
    let y0 = outline.miny + EDGE_MARGIN;
    let x1 = outline.maxx - EDGE_MARGIN;
    let y1 = outline.maxy - EDGE_MARGIN;
    let nx = ((x1 - x0) / SEARCH_STEP).floor() as i64;
    let ny = ((y1 - y0) / SEARCH_STEP).floor() as i64;
    if nx < 0 || ny < 0 {
        return None;
    }
    let max_sz = sizes.iter().cloned().fold(MIN_TEXT_SIZE, f64::max);
    let (mw, mh) = text_dims(&m.text, max_sz);
    let half_diag = 0.5 * (mw * mw + mh * mh).sqrt();
    let target_bb = m.pad_bbox.unwrap_or((m.fx, m.fy, m.fx, m.fy));
    let mut cand: Vec<(f64, f64, f64)> = Vec::new();
    for iy in 0..=ny {
        let y = y0 + (iy as f64 + 0.5) * SEARCH_STEP;
        for ix in 0..=nx {
            let x = x0 + (ix as f64 + 0.5) * SEARCH_STEP;
            let d = point_bbox_dist(x, y, target_bb);
            if (d - half_diag).max(0.0) < max_cost {
                cand.push((d, x, y));
            }
        }
    }
    cand.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.total_cmp(&b.1))
            .then_with(|| a.2.total_cmp(&b.2))
    });
    let mut best: Option<(f64, Place)> = None;
    let mut best_cost = max_cost;
    for &(d, x, y) in &cand {
        if (d - half_diag).max(0.0) >= best_cost {
            break;
        }
        for &(sz, ang) in &configs {
            let pen = if sz > MIN_TEXT_SIZE + 0.01 { SIZE_PENALTY } else { 0.0 };
            let p = Place { x, y, ang, sz };
            let center_d = ((x - m.fx).powi(2) + (y - m.fy).powi(2)).sqrt();
            let lower = (d - half_diag).max(0.0) + 0.01 * center_d + pen;
            if lower >= best_cost {
                continue;
            }
            if placement_valid(m, p, obs, placed) {
                let cost = place_cost(m, p);
                if cost < best_cost {
                    best_cost = cost;
                    best = Some((cost, p));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

fn occupancy_excluding(
    base: &[Vec<Vec<(f64, f64)>>; 2],
    moves: &[(TextMeta, Option<Place>)],
    skip: &[usize],
) -> [Vec<Vec<(f64, f64)>>; 2] {
    let mut out = base.clone();
    for (idx, (m, p)) in moves.iter().enumerate() {
        if skip.contains(&idx) {
            continue;
        }
        if let Some(p) = p {
            out[m.side].push(text_rect(p.x, p.y, &m.text, p.sz, p.ang));
        }
    }
    out
}

/// Hidden reference designators (e.g. from earlier cleanup passes) are
/// re-enabled before placement so the optimizer can put them on silk instead
/// of leaving the board without reference text.
fn unhide_reference_texts(board: &mut Board) {
    let Some(items) = board.root.as_list_mut() else { return };
    for it in items.iter_mut().skip(1) {
        if it.head() != Some("footprint") {
            continue;
        }
        let Some(children) = it.as_list_mut() else { continue };
        for ch in children.iter_mut().skip(1) {
            let h = ch.head();
            let is_ref = if h == Some("property") {
                ch.as_list().and_then(|l| l.get(1)).and_then(|x| x.as_str()) == Some("Reference")
            } else if h == Some("fp_text") {
                ch.as_list()
                    .and_then(|l| l.get(1))
                    .and_then(|x| x.as_str())
                    .map(|s| s.eq_ignore_ascii_case("reference"))
                    .unwrap_or(false)
            } else {
                false
            };
            if !is_ref || !is_silk(&layer_of(ch)) {
                continue;
            }
            if let Some(v) = ch.as_list_mut() {
                // Remove both `(hide yes)` and legacy bare `hide` tokens.
                v.retain(|x| {
                    if x.head() == Some("hide") || x.as_atom() == Some("hide") {
                        return false;
                    }
                    true
                });
            }
        }
    }
}

fn place_reference_texts(board: &mut Board, rep: &mut FixReport) -> (usize, usize) {
    unhide_reference_texts(board);
    let obs = collect_obstacles(board);
    let (mut metas, mut placed) = collect_texts(board);
    for m in &mut metas {
        m.pad_bbox = obs.pad_bbox.get(&m.reference).copied();
    }
    // First lock in every text that is already clean so relocating a
    // conflicting reference never steals another reference's valid spot.
    let mut pending: Vec<TextMeta> = Vec::new();
    for m in &metas {
        if position_valid(m.cx, m.cy, &m.text, m.size, m.angle, m.side, &obs, &placed) {
            placed[m.side].push(text_rect(m.cx, m.cy, &m.text, m.size, m.angle));
        } else {
            pending.push(m.clone());
        }
    }
    let base_placed = placed.clone();
    // Wider texts first so the big ones find room before small refs fill it.
    pending.sort_by(|a, b| {
        let wa = text_dims(&a.text, a.size).0;
        let wb = text_dims(&b.text, b.size).0;
        wb.partial_cmp(&wa).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.reference.cmp(&b.reference))
    });
    let mut moves: Vec<(TextMeta, Option<Place>)> = Vec::new();
    let mut moved = 0usize;
    let mut hidden = 0usize;
    // Candidate placement: stay as close as possible to the component's
    // centre, preferring the minimum readable size (0.8 mm) over a larger
    // label that has to run away from its component.
    for m in &pending {
        match find_best_place(m, &obs, &placed, f64::INFINITY) {
            Some(p) => {
                placed[m.side].push(text_rect(p.x, p.y, &m.text, p.sz, p.ang));
                moves.push((m.clone(), Some(p)));
                moved += 1;
            }
            None => {
                moves.push((m.clone(), None));
                hidden += 1;
            }
        }
    }
    // Local optimisation: move a label closer to its component when a better
    // free spot exists, and swap two labels' spots when that shortens their
    // combined distance.  This cleans up greedy-order artefacts in dense
    // clusters where several references compete for the same free space.
    for _round in 0..24 {
        let mut improved = false;
        for i in 0..moves.len() {
            let Some(cur) = moves[i].1 else { continue; };
            let cur_cost = place_cost(&moves[i].0, cur);
            let occ = occupancy_excluding(&base_placed, &moves, &[i]);
            if let Some(p) = find_best_place(&moves[i].0, &obs, &occ, cur_cost - 1e-6) {
                if place_cost(&moves[i].0, p) < cur_cost - 1e-6 {
                    moves[i].1 = Some(p);
                    improved = true;
                }
            }
        }
        for i in 0..moves.len() {
            let Some(pi) = moves[i].1 else { continue; };
            for j in (i + 1)..moves.len() {
                let Some(pj) = moves[j].1 else { continue; };
                let old = place_cost(&moves[i].0, pi) + place_cost(&moves[j].0, pj);
                let new = place_cost(&moves[i].0, pj) + place_cost(&moves[j].0, pi);
                if new >= old - 1e-6 {
                    continue;
                }
                let occ = occupancy_excluding(&base_placed, &moves, &[i, j]);
                if placement_valid(&moves[i].0, pj, &obs, &occ)
                    && placement_valid(&moves[j].0, pi, &obs, &occ)
                {
                    moves[i].1 = Some(pj);
                    moves[j].1 = Some(pi);
                    improved = true;
                }
            }
        }
        if !improved {
            break;
        }
    }
    // apply edits to the board
    if let Some(items) = board.root.as_list_mut() {
        for (m, target) in &moves {
            let Some(fp) = items.get_mut(m.fp_idx) else { continue; };
            let Some(children) = fp.as_list_mut() else { continue; };
            let Some(node) = children.get_mut(m.child_idx) else { continue; };
            match target {
                Some(p) => {
                    let (lx, ly) = to_local(p.x, p.y, m.fx, m.fy, m.frot);
                    // Stored property angle is absolute board orientation.
                    set_at(node, lx, ly, Some(p.ang));
                    if (p.sz - m.size).abs() > 1e-6 {
                        set_text_size(node, p.sz);
                    }
                    if rep.details.len() < 400 {
                        rep.details.push(format!(
                            "text moved: {} ({:.2},{:.2}) -> ({:.2},{:.2}) ang {} size {}",
                            m.reference, m.cx, m.cy, p.x, p.y, p.ang, p.sz
                        ));
                    }
                }
                None => {
                    set_hidden(node);
                    if rep.details.len() < 400 {
                        rep.details.push(format!("text hidden (no free spot): {}", m.reference));
                    }
                }
            }
        }
    }
    rep.texts_moved += moved;
    rep.texts_hidden += hidden;
    (moved, hidden)
}

/// Run the full native DRC warning cleanup on a board.
pub fn fix_board(board: &mut Board) -> FixReport {
    let mut rep = FixReport::default();
    clean_isolated_copper(board, &mut rep);
    normalize_silk_sizes(board, &mut rep);
    cleanup_silk_edges(board, &mut rep);
    // A first pass can leave a swapped label slightly out of bounds after
    // coordinate round-tripping; rerun until the placement is stable.
    for _ in 0..4 {
        let (moved, hidden) = place_reference_texts(board, &mut rep);
        if moved + hidden == 0 {
            break;
        }
    }
    rep
}

/// Fix a board file on disk. When `save` is false nothing is written.
pub fn fix_file(path: &std::path::Path, save: bool) -> Result<FixReport, String> {
    let mut board = Board::load(path)?;
    let rep = fix_board(&mut board);
    if save {
        board.save(path)?;
    }
    Ok(rep)
}
