//! Shared 2D geometry + flattened board model used by the native DRC, autorouter,
//! copper pour fill, renderer, Gerber exporter and 3D exporter.

use std::f64::consts::PI;

use crate::kicad_pcb::{footprint_ref, footprint_value, Board};
use crate::sexpr::Sexp;

#[derive(Clone, Copy, Debug)]
pub struct Outline {
    pub minx: f64,
    pub miny: f64,
    pub maxx: f64,
    pub maxy: f64,
    /// Closed outline polygon (when the edge is a simple rect/poly); else bbox rect.
    pub pts: [(f64, f64); 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PadKind {
    Circle,
    Rect,
    RoundRect,
    Oval,
}

#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub kind: PadKind,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub angle: f64, // degrees, board coords
    pub rratio: f64,
}

fn rot2(x: f64, y: f64, deg: f64) -> (f64, f64) {
    let r = deg.to_radians();
    let (s, c) = r.sin_cos();
    (x * c - y * s, x * s + y * c)
}

impl Shape {
    pub fn to_local(&self, px: f64, py: f64) -> (f64, f64) {
        let dx = px - self.x;
        let dy = py - self.y;
        let r = (-self.angle).to_radians();
        let (s, c) = r.sin_cos();
        (dx * c - dy * s, dx * s + dy * c)
    }

    pub fn bbox(&self) -> (f64, f64, f64, f64) {
        let hw = self.w / 2.0;
        let hh = self.h / 2.0;
        let mut minx = f64::INFINITY;
        let mut miny = f64::INFINITY;
        let mut maxx = f64::NEG_INFINITY;
        let mut maxy = f64::NEG_INFINITY;
        for (lx, ly) in [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)] {
            let (x, y) = rot2(lx, ly, self.angle);
            minx = minx.min(self.x + x);
            maxx = maxx.max(self.x + x);
            miny = miny.min(self.y + y);
            maxy = maxy.max(self.y + y);
        }
        (minx, miny, maxx, maxy)
    }

    /// Signed distance from a point to the shape (negative inside).
    pub fn dist_point(&self, px: f64, py: f64) -> f64 {
        let (lx, ly) = self.to_local(px, py);
        match self.kind {
            PadKind::Circle => (lx * lx + ly * ly).sqrt() - self.w / 2.0,
            PadKind::Rect => {
                let dx = lx.abs() - self.w / 2.0;
                let dy = ly.abs() - self.h / 2.0;
                let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
                if dx > 0.0 || dy > 0.0 {
                    outside
                } else {
                    dx.max(dy)
                }
            }
            PadKind::RoundRect => {
                let r = self.rratio.clamp(0.0, 0.5) * self.w.min(self.h);
                let qx = lx.abs() - (self.w / 2.0 - r);
                let qy = ly.abs() - (self.h / 2.0 - r);
                let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
                outside + qx.max(qy).min(0.0) - r
            }
            PadKind::Oval => {
                let r = self.w.min(self.h) / 2.0;
                let half = (self.w.max(self.h) / 2.0 - r).max(0.0);
                let (a, b) = if self.w >= self.h { (lx.abs(), ly) } else { (ly.abs(), lx) };
                let ex = (a - half).max(0.0);
                (ex * ex + b * b).sqrt() - r
            }
        }
    }

    /// Polygon outline (board coordinates), CCW-ish. Enough segments for
    /// clearance checks, Gerber fills, SVG/Fab rendering.
    pub fn polygon(&self) -> Vec<(f64, f64)> {
        let mut local: Vec<(f64, f64)> = Vec::new();
        match self.kind {
            PadKind::Circle => {
                let r = self.w / 2.0;
                let n = 40;
                for i in 0..n {
                    let a = 2.0 * PI * i as f64 / n as f64;
                    local.push((r * a.cos(), r * a.sin()));
                }
            }
            PadKind::Rect => {
                let (hw, hh) = (self.w / 2.0, self.h / 2.0);
                local.extend_from_slice(&[(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)]);
            }
            PadKind::RoundRect => {
                let r = self.rratio.clamp(0.0, 0.5) * self.w.min(self.h);
                let (hw, hh) = (self.w / 2.0 - r, self.h / 2.0 - r);
                let steps = 6;
                // corner arcs: TR, TL, BL, BR
                let corners = [(hw, hh, 0.0f64), (-hw, hh, 90.0), (-hw, -hh, 180.0), (hw, -hh, 270.0)];
                for (cx, cy, a0) in corners {
                    for k in 0..=steps {
                        let a = (a0 + 90.0 * k as f64 / steps as f64).to_radians();
                        local.push((cx + r * a.cos(), cy + r * a.sin()));
                    }
                }
            }
            PadKind::Oval => {
                let r = self.w.min(self.h) / 2.0;
                let half = (self.w.max(self.h) / 2.0 - r).max(0.0);
                let n = 12;
                let horizontal = self.w >= self.h;
                // right cap (angles -90..90), left cap (90..270)
                for k in 0..=n {
                    let a = (-90.0 + 180.0 * k as f64 / n as f64).to_radians();
                    let (cx, sy) = (half, r * a.sin());
                    let x = cx + r * a.cos();
                    local.push(if horizontal { (x, sy) } else { (-sy, x) });
                }
                for k in 0..=n {
                    let a = (90.0 + 180.0 * k as f64 / n as f64).to_radians();
                    let (cx, sy) = (-half, r * a.sin());
                    let x = cx + r * a.cos();
                    local.push(if horizontal { (x, sy) } else { (-sy, x) });
                }
            }
        }
        local
            .into_iter()
            .map(|(lx, ly)| {
                let (x, y) = rot2(lx, ly, self.angle);
                (self.x + x, self.y + y)
            })
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct Pad {
    pub reference: String,
    pub value: String,
    pub num: String,
    pub net: String,
    pub shape: Shape,
    pub copper: Vec<String>,
    pub mask: Vec<String>,
    pub paste: Vec<String>,
    pub drill: f64,
    pub hole: Option<(f64, f64)>, // oval hole w,h or round
    pub smd: bool,
}

#[derive(Clone, Debug)]
pub struct Track {
    pub net: String,
    pub layer: String,
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
    pub width: f64,
}

#[derive(Clone, Debug)]
pub struct Via {
    pub net: String,
    pub x: f64,
    pub y: f64,
    pub size: f64,
    pub drill: f64,
}

#[derive(Clone, Debug)]
pub struct Fill {
    pub net: String,
    pub layer: String,
    pub pts: Vec<(f64, f64)>,
}

#[derive(Clone, Debug)]
pub struct Zone {
    pub net: String,
    pub layers: Vec<String>,
    pub keepout: bool,
    pub no_pour: bool,
    pub no_tracks: bool,
    pub no_vias: bool,
    pub outline: Vec<(f64, f64)>,
    pub fills: Vec<Fill>,
}

#[derive(Clone, Copy, Debug)]
pub enum GKind {
    Line,
    Rect,
    Circle,
    Poly,
    Arc,
}

#[derive(Clone, Debug)]
pub struct Graphic {
    pub owner: String,
    pub layer: String,
    pub kind: GKind,
    pub pts: Vec<(f64, f64)>,
    pub width: f64,
    pub fill: bool,
}

#[derive(Clone, Debug)]
pub struct Text {
    pub owner: String,
    pub layer: String,
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub angle: f64,
    pub size: f64,
    pub thickness: f64,
}

#[derive(Clone, Debug)]
pub struct ModelRef {
    pub reference: String,
    pub path: String,
    pub offset: (f64, f64, f64),
    pub rotate: (f64, f64, f64),
    pub scale: (f64, f64, f64),
}

#[derive(Clone, Debug)]
pub struct Place {
    pub reference: String,
    pub value: String,
    pub package: String,
    pub x: f64,
    pub y: f64,
    pub rot: f64,
    pub side: String,
}

#[derive(Clone, Debug, Default)]
pub struct BoardData {
    pub places: Vec<Place>,
    pub outline: Option<Outline>,
    pub pads: Vec<Pad>,
    pub tracks: Vec<Track>,
    pub vias: Vec<Via>,
    pub zones: Vec<Zone>,
    pub fills: Vec<Fill>,
    pub graphics: Vec<Graphic>,
    pub texts: Vec<Text>,
    pub models: Vec<ModelRef>,
    pub net_names: Vec<String>,
    pub thickness: f64,
    pub copper_layers: Vec<String>,
}

fn layer_str(node: &Sexp) -> String {
    node.get("layer")
        .and_then(|l| l.as_list())
        .and_then(|v| v.get(1))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

fn args_xy(node: &Sexp) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    for key in ["start", "mid", "end", "center"] {
        for n in node.get_all(key) {
            let a = n.args_f64();
            if a.len() >= 2 {
                out.push((a[0], a[1]));
            }
        }
    }
    out
}

fn parse_pts_node(node: &Sexp) -> Vec<(f64, f64)> {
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

fn parse_xyz(node: &Sexp, key: &str) -> Option<(f64, f64, f64)> {
    let n = node.get(key)?;
    for c in n.get_all("xyz") {
        let a = c.args_f64();
        if a.len() >= 3 {
            return Some((a[0], a[1], a[2]));
        }
    }
    None
}

/// Extract the flattened model of a board.
pub fn extract(board: &Board) -> BoardData {
    let mut data = BoardData::default();
    data.net_names = board.nets().into_iter().map(|(_, n)| n).collect();
    data.copper_layers = board.copper_layers();
    data.thickness = board
        .items()
        .iter()
        .find(|x| x.head() == Some("general"))
        .and_then(|g| g.get("thickness"))
        .and_then(|t| t.args_f64().first().copied())
        .unwrap_or(1.6);

    // outline
    let edge = extract_outline(board);
    data.outline = Some(edge);

    let copper_layers = data.copper_layers.clone();
    let code_to_name = |code: i32| -> String { board.net_name(code) };

    for it in board.items() {
        match it.head() {
            Some("footprint") => {
                let reference = footprint_ref(it).unwrap_or_default();
                let value = footprint_value(it).unwrap_or_default();
                let (fx, fy, frot) = it
                    .get("at")
                    .map(|a| {
                        let v = a.args_f64();
                        (v.first().copied().unwrap_or(0.0), v.get(1).copied().unwrap_or(0.0), v.get(2).copied().unwrap_or(0.0))
                    })
                    .unwrap_or((0.0, 0.0, 0.0));
                let side_back = layer_str(it) == "B.Cu";
                let package = it
                    .as_list()
                    .and_then(|l| l.get(1))
                    .and_then(|x| x.as_str())
                    .map(|s| s.split(':').last().unwrap_or(s).to_string())
                    .unwrap_or_default();
                data.places.push(Place {
                    reference: reference.clone(),
                    value: value.clone(),
                    package,
                    x: fx,
                    y: fy,
                    rot: frot,
                    side: if side_back { "bottom".to_string() } else { "top".to_string() },
                });
                // pads
                for pad in it.get_all("pad") {
                    let l = pad.as_list().unwrap_or(&[]);
                    let num = l.get(1).and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let ptype = l.get(2).and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let shape_s = l.get(3).and_then(|x| x.as_str()).unwrap_or("rect");
                    let pa = pad.get("at").map(|a| a.args_f64()).unwrap_or_default();
                    let (plx, ply) = (pa.first().copied().unwrap_or(0.0), pa.get(1).copied().unwrap_or(0.0));
                    let pang = pa.get(2).copied().unwrap_or(0.0);
                    let (rx, ry) = rot2(plx, ply, -frot);
                    let sz = pad.get("size").map(|s| s.args_f64()).unwrap_or_default();
                    let w = sz.first().copied().unwrap_or(0.0);
                    let h = sz.get(1).copied().unwrap_or(sz.first().copied().unwrap_or(0.0));
                    let kind = match shape_s {
                        "circle" => PadKind::Circle,
                        "oval" => PadKind::Oval,
                        "roundrect" => PadKind::RoundRect,
                        _ => PadKind::Rect,
                    };
                    let rratio = pad
                        .get("roundrect_rratio")
                        .and_then(|r| r.args_f64().first().copied())
                        .unwrap_or(0.25);
                    let mut shape = Shape { kind, x: fx + rx, y: fy + ry, w, h, angle: -pang, rratio };
                    // Rotated pads on a rotated footprint: pad angle in board file
                    // already includes the footprint rotation.
                    // KiCad bottom footprints keep local coordinates unchanged in
                    // the file; the footprint rotation/layer determines placement.
                    let mut copper: Vec<String> = Vec::new();
                    let mut mask: Vec<String> = Vec::new();
                    let mut paste: Vec<String> = Vec::new();
                    for ls in pad.get_all("layers") {
                        if let Some(v) = ls.as_list() {
                            for x in v.iter().skip(1) {
                                let s = x.as_str().unwrap_or("");
                                match s {
                                    "*.Cu" => {
                                        for cl in &copper_layers {
                                            copper.push(cl.clone());
                                        }
                                    }
                                    _ if s.ends_with(".Cu") => {
                                        copper.push(s.to_string())
                                    }
                                    "*.Mask" => {
                                        mask.push("F.Mask".to_string());
                                        mask.push("B.Mask".to_string());
                                    }
                                    "F.Mask" | "B.Mask" => mask.push(s.to_string()),
                                    "*.Paste" => {
                                        paste.push("F.Paste".to_string());
                                        paste.push("B.Paste".to_string());
                                    }
                                    "F.Paste" | "B.Paste" => paste.push(s.to_string()),
                                    _ => {}
                                }
                            }
                        }
                    }
                    if copper.is_empty() {
                        // Paste/mask-only pads (e.g. thermal paste apertures) are
                        // not copper copper objects: skip them entirely.
                        if pad.get("layers").is_some() {
                            continue;
                        }
                        if ptype == "thru_hole" || ptype == "np_thru_hole" {
                            copper.push("F.Cu".to_string());
                            copper.push("B.Cu".to_string());
                        } else if side_back {
                            copper.push("B.Cu".to_string());
                        } else {
                            copper.push("F.Cu".to_string());
                        }
                    }
                    if mask.is_empty() && ptype != "np_thru_hole" {
                        if side_back {
                            mask.push("B.Mask".to_string());
                        } else {
                            mask.push("F.Mask".to_string());
                        }
                    }
                    if paste.is_empty() && ptype == "smd" {
                        if side_back {
                            paste.push("B.Paste".to_string());
                        } else {
                            paste.push("F.Paste".to_string());
                        }
                    }
                    let drill_node = pad.get("drill");
                    let mut drill = 0.0;
                    let mut hole = None;
                    if let Some(dn) = drill_node {
                        let vals = dn.args_f64();
                        if !vals.is_empty() {
                            let oval = dn.as_list().map(|v| v.iter().any(|x| x.as_atom() == Some("oval"))).unwrap_or(false);
                            if oval && vals.len() >= 2 {
                                drill = vals[0].min(vals[1]);
                                hole = Some((vals[0], vals[1]));
                            } else {
                                drill = vals[0];
                                hole = Some((vals[0], vals[0]));
                            }
                        }
                    }
                    let net = pad
                        .get("net")
                        .map(|n| {
                            let l = n.as_list().map(|v| v.to_vec()).unwrap_or_default();
                            if let Some(s) = l.get(2).and_then(|x| x.as_str()) {
                                s.to_string()
                            } else {
                                code_to_name(l.get(1).and_then(|x| x.as_f64()).unwrap_or(0.0) as i32)
                            }
                        })
                        .unwrap_or_default();
                    data.pads.push(Pad {
                        reference: reference.clone(),
                        value: value.clone(),
                        num,
                        net,
                        shape,
                        copper,
                        mask,
                        paste,
                        drill,
                        hole,
                        smd: ptype == "smd",
                    });
                }
                // graphics
                for g in fp_graphics(it, &reference, fx, fy, frot, side_back) {
                    data.graphics.push(g);
                }
                for t in fp_texts(it, &reference, fx, fy, frot) {
                    data.texts.push(t);
                }
                for m in it.get_all("model") {
                    if let Some(path) = m.as_list().and_then(|l| l.get(1)).and_then(|x| x.as_str()) {
                        data.models.push(ModelRef {
                            reference: reference.clone(),
                            path: path.to_string(),
                            offset: parse_xyz(m, "offset").unwrap_or((0.0, 0.0, 0.0)),
                            rotate: parse_xyz(m, "rotate").unwrap_or((0.0, 0.0, 0.0)),
                            scale: parse_xyz(m, "scale").unwrap_or((1.0, 1.0, 1.0)),
                        });
                    }
                }
            }
            Some("segment") => {
                let s = it.get("start").map(|x| x.args_f64()).unwrap_or_default();
                let e = it.get("end").map(|x| x.args_f64()).unwrap_or_default();
                if s.len() >= 2 && e.len() >= 2 {
                    let code = it.get("net").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.0) as i32;
                    data.tracks.push(Track {
                        net: code_to_name(code),
                        layer: layer_str(it),
                        x1: s[0],
                        y1: s[1],
                        x2: e[0],
                        y2: e[1],
                        width: it.get("width").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.2),
                    });
                }
            }
            Some("arc") => {
                let s = it.get("start").map(|x| x.args_f64()).unwrap_or_default();
                let e = it.get("end").map(|x| x.args_f64()).unwrap_or_default();
                if s.len() >= 2 && e.len() >= 2 {
                    let code = it.get("net").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.0) as i32;
                    data.tracks.push(Track {
                        net: code_to_name(code),
                        layer: layer_str(it),
                        x1: s[0],
                        y1: s[1],
                        x2: e[0],
                        y2: e[1],
                        width: it.get("width").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.2),
                    });
                }
            }
            Some("via") => {
                let a = it.get("at").map(|x| x.args_f64()).unwrap_or_default();
                if a.len() >= 2 {
                    let code = it.get("net").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.0) as i32;
                    data.vias.push(Via {
                        net: code_to_name(code),
                        x: a[0],
                        y: a[1],
                        size: it.get("size").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.6),
                        drill: it.get("drill").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.3),
                    });
                }
            }
            Some("zone") => {
                let code = it.get("net").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.0) as i32;
                let mut net = it
                    .get("net_name")
                    .and_then(|x| x.args_f64().first().copied())
                    .map(|_| String::new())
                    .unwrap_or_default();
                if let Some(nn) = it.get("net_name") {
                    if let Some(s) = nn.as_list().and_then(|l| l.get(1)).and_then(|x| x.as_str()) {
                        net = s.to_string();
                    }
                }
                if net.is_empty() {
                    net = code_to_name(code);
                }
                let mut layers = Vec::new();
                if let Some(l) = it.get("layer") {
                    if let Some(s) = l.as_list().and_then(|v| v.get(1)).and_then(|x| x.as_str()) {
                        layers.push(s.to_string());
                    }
                }
                for ls in it.get_all("layers") {
                    if let Some(v) = ls.as_list() {
                        for x in v.iter().skip(1) {
                            if let Some(s) = x.as_str() {
                                layers.push(s.to_string());
                            }
                        }
                    }
                }
                let keepout = it.get("keepout").is_some();
                let st = |key: &str| -> String {
                    it.get("keepout")
                        .and_then(|k| k.get(key))
                        .and_then(|x| x.as_list())
                        .and_then(|l| l.get(1))
                        .and_then(|x| x.as_str())
                        .unwrap_or("allowed")
                        .to_string()
                };
                let mut zone = Zone {
                    net,
                    layers,
                    keepout,
                    no_pour: st("copperpour") == "not_allowed",
                    no_tracks: st("tracks") == "not_allowed",
                    no_vias: st("vias") == "not_allowed",
                    outline: Vec::new(),
                    fills: Vec::new(),
                };
                if let Some(pg) = it.get("polygon") {
                    zone.outline = parse_pts_node(pg);
                }
                for fp in it.get_all("filled_polygon") {
                    let pts = parse_pts_node(fp);
                    if pts.len() >= 3 {
                        let l = layer_str(fp);
                        let layer = if l.is_empty() { zone.layers.first().cloned().unwrap_or_else(|| "B.Cu".to_string()) } else { l };
                        let f = Fill { net: zone.net.clone(), layer: layer.clone(), pts };
                        zone.fills.push(f.clone());
                        data.fills.push(f);
                    }
                }
                data.zones.push(zone);
            }
            Some(h) if h.starts_with("gr_") => {
                if let Some(g) = gr_graphic(it, "", 0.0, 0.0, 0.0, false) {
                    data.graphics.push(g);
                }
            }
            _ => {}
        }
    }
    data
}

fn extract_outline(board: &Board) -> Outline {
    let mut minx = f64::INFINITY;
    let mut miny = f64::INFINITY;
    let mut maxx = f64::NEG_INFINITY;
    let mut maxy = f64::NEG_INFINITY;
    let mut grow = |x: f64, y: f64| {
        minx = minx.min(x);
        miny = miny.min(y);
        maxx = maxx.max(x);
        maxy = maxy.max(y);
    };
    for it in board.items() {
        let h = it.head().unwrap_or("");
        if !h.starts_with("gr_") || layer_str(it) != "Edge.Cuts" {
            continue;
        }
        match h {
            "gr_rect" | "gr_line" | "gr_arc" => {
                for p in args_xy(it) {
                    grow(p.0, p.1);
                }
            }
            "gr_circle" => {
                if let (Some(c), Some(e)) = (it.get("center").map(|x| x.args_f64()), it.get("end").map(|x| x.args_f64())) {
                    if c.len() >= 2 && e.len() >= 2 {
                        let r = ((c[0] - e[0]).powi(2) + (c[1] - e[1]).powi(2)).sqrt();
                        grow(c[0] - r, c[1] - r);
                        grow(c[0] + r, c[1] + r);
                    }
                }
            }
            "gr_poly" => {
                for p in parse_pts_node(it) {
                    grow(p.0, p.1);
                }
            }
            _ => {}
        }
    }
    if !minx.is_finite() || maxx <= minx || maxy <= miny {
        minx = 0.0;
        miny = 0.0;
        maxx = 40.0;
        maxy = 30.0;
    }
    Outline {
        minx,
        miny,
        maxx,
        maxy,
        pts: [(minx, miny), (maxx, miny), (maxx, maxy), (minx, maxy)],
    }
}

fn xf(x: f64, y: f64, fx: f64, fy: f64, frot: f64, _back: bool) -> (f64, f64) {
    let (rx, ry) = rot2(x, y, -frot);
    (fx + rx, fy + ry)
}

fn gr_graphic(it: &Sexp, owner: &str, fx: f64, fy: f64, frot: f64, back: bool) -> Option<Graphic> {
    let h = it.head()?;
    let layer = layer_str(it);
    let width = it
        .get("stroke")
        .and_then(|s| s.get("width"))
        .and_then(|w| w.args_f64().first().copied())
        .or_else(|| it.get("width").and_then(|w| w.args_f64().first().copied()))
        .unwrap_or(0.1);
    let fill = it
        .get("fill")
        .and_then(|f| f.as_list().and_then(|l| l.get(1)))
        .and_then(|x| x.as_str())
        .map(|s| s == "solid" || s == "yes")
        .unwrap_or(false);
    let tr = |x: f64, y: f64| xf(x, y, fx, fy, frot, back);
    match h {
        "gr_line" | "fp_line" => {
            let s = it.get("start")?.args_f64();
            let e = it.get("end")?.args_f64();
            if s.len() < 2 || e.len() < 2 {
                return None;
            }
            let a = tr(s[0], s[1]);
            let b = tr(e[0], e[1]);
            Some(Graphic { owner: owner.to_string(), layer, kind: GKind::Line, pts: vec![a, b], width, fill })
        }
        "gr_rect" | "fp_rect" => {
            let s = it.get("start")?.args_f64();
            let e = it.get("end")?.args_f64();
            if s.len() < 2 || e.len() < 2 {
                return None;
            }
            let pts = vec![tr(s[0], s[1]), tr(e[0], s[1]), tr(e[0], e[1]), tr(s[0], e[1])];
            Some(Graphic { owner: owner.to_string(), layer, kind: GKind::Rect, pts, width, fill })
        }
        "gr_circle" | "fp_circle" => {
            let c = it.get("center")?.args_f64();
            let e = it.get("end")?.args_f64();
            if c.len() < 2 || e.len() < 2 {
                return None;
            }
            let cc = tr(c[0], c[1]);
            let r = ((c[0] - e[0]).powi(2) + (c[1] - e[1]).powi(2)).sqrt();
            Some(Graphic { owner: owner.to_string(), layer, kind: GKind::Circle, pts: vec![cc, (r, 0.0)], width, fill })
        }
        "gr_poly" | "fp_poly" => {
            let raw = parse_pts_node(it);
            if raw.len() < 2 {
                return None;
            }
            let pts = raw.into_iter().map(|(x, y)| tr(x, y)).collect();
            Some(Graphic { owner: owner.to_string(), layer, kind: GKind::Poly, pts, width, fill })
        }
        "gr_arc" | "fp_arc" => {
            let s = it.get("start")?.args_f64();
            let m = it.get("mid")?.args_f64();
            let e = it.get("end")?.args_f64();
            if s.len() < 2 || m.len() < 2 || e.len() < 2 {
                return None;
            }
            let pts = arc_points((s[0], s[1]), (m[0], m[1]), (e[0], e[1]));
            let pts = pts.into_iter().map(|(x, y)| tr(x, y)).collect();
            Some(Graphic { owner: owner.to_string(), layer, kind: GKind::Arc, pts, width, fill })
        }
        _ => None,
    }
}

fn fp_graphics(fp: &Sexp, owner: &str, fx: f64, fy: f64, frot: f64, back: bool) -> Vec<Graphic> {
    let mut out = Vec::new();
    for it in fp.as_list().unwrap_or(&[]).iter().skip(1) {
        if let Some(g) = gr_graphic(it, owner, fx, fy, frot, back) {
            // fp_* child coordinates are footprint-local; convert even for gr_*.
            if it.head().map(|h| h.starts_with("fp_")).unwrap_or(false) {
                out.push(g);
            }
        }
    }
    out
}

fn fp_texts(fp: &Sexp, owner: &str, fx: f64, fy: f64, frot: f64) -> Vec<Text> {
    let mut out = Vec::new();
    // Reference property text (only when visible)
    for p in fp.get_all("property") {
        let l = p.as_list().unwrap_or(&[]);
        if l.get(1).and_then(|x| x.as_str()) != Some("Reference") {
            continue;
        }
        let hidden = p.get("hide").map(|h| h.as_list().map(|v| v.iter().skip(1).any(|x| x.as_atom() == Some("yes"))).unwrap_or(false)).unwrap_or(false);
        if hidden {
            continue;
        }
        let at = p.get("at").map(|a| a.args_f64()).unwrap_or_default();
        if at.len() < 2 {
            continue;
        }
        let text = l.get(2).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let layer = layer_str(p);
        if layer != "F.SilkS" && layer != "B.SilkS" && layer != "F.Silkscreen" && layer != "B.Silkscreen" {
            continue;
        }
        let (x, y) = xf(at[0], at[1], fx, fy, frot, false);
        let size = p
            .get("effects")
            .and_then(|e| e.get("font"))
            .and_then(|f| f.get("size"))
            .and_then(|s| s.args_f64().first().copied())
            .unwrap_or(1.0);
        out.push(Text {
            owner: owner.to_string(),
            layer,
            text,
            x,
            y,
            angle: at.get(2).copied().unwrap_or(0.0).rem_euclid(360.0),
            size,
            thickness: 0.15,
        });
    }
    for t in fp.get_all("fp_text") {
        let l = t.as_list().unwrap_or(&[]);
        if l.get(1).and_then(|x| x.as_str()) != Some("reference") {
            continue;
        }
        let at = t.get("at").map(|a| a.args_f64()).unwrap_or_default();
        if at.len() < 2 {
            continue;
        }
        let layer = layer_str(t);
        let (x, y) = xf(at[0], at[1], fx, fy, frot, false);
        out.push(Text {
            owner: owner.to_string(),
            layer,
            text: owner.to_string(),
            x,
            y,
            angle: at.get(2).copied().unwrap_or(0.0).rem_euclid(360.0),
            size: 1.0,
            thickness: 0.15,
        });
    }
    out
}

// ------------------------------------------------------------------ polygon/math utilities

pub fn dist_point_seg(px: f64, py: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> f64 {
    let dx = x2 - x1;
    let dy = y2 - y1;
    let l2 = dx * dx + dy * dy;
    if l2 < 1e-12 {
        return ((px - x1).powi(2) + (py - y1).powi(2)).sqrt();
    }
    let t = (((px - x1) * dx + (py - y1) * dy) / l2).clamp(0.0, 1.0);
    let cx = x1 + t * dx;
    let cy = y1 + t * dy;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

pub fn seg_intersect(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> bool {
    fn orient(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> f64 {
        (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
    }
    let o1 = orient(a, b, c);
    let o2 = orient(a, b, d);
    let o3 = orient(c, d, a);
    let o4 = orient(c, d, b);
    if ((o1 > 0.0 && o2 < 0.0) || (o1 < 0.0 && o2 > 0.0)) && ((o3 > 0.0 && o4 < 0.0) || (o3 < 0.0 && o4 > 0.0)) {
        return true;
    }
    false
}

pub fn dist_seg_seg(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> f64 {
    if seg_intersect(a, b, c, d) {
        return 0.0;
    }
    let mut m = dist_point_seg(a.0, a.1, c.0, c.1, d.0, d.1);
    m = m.min(dist_point_seg(b.0, b.1, c.0, c.1, d.0, d.1));
    m = m.min(dist_point_seg(c.0, c.1, a.0, a.1, b.0, b.1));
    m = m.min(dist_point_seg(d.0, d.1, a.0, a.1, b.0, b.1));
    m
}

pub fn point_in_poly(px: f64, py: f64, pts: &[(f64, f64)]) -> bool {
    let mut inside = false;
    let n = pts.len();
    let mut j = n.wrapping_sub(1);
    for i in 0..n {
        let (xi, yi) = pts[i];
        let (xj, yj) = pts[j];
        if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn dist_point_poly_edge(px: f64, py: f64, pts: &[(f64, f64)]) -> f64 {
    let mut m = f64::INFINITY;
    for i in 0..pts.len() {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        m = m.min(dist_point_seg(px, py, a.0, a.1, b.0, b.1));
    }
    m
}

/// Signed distance from a point to a filled polygon (negative inside).
pub fn dist_point_poly(px: f64, py: f64, pts: &[(f64, f64)]) -> f64 {
    let d = dist_point_poly_edge(px, py, pts);
    if point_in_poly(px, py, pts) {
        -d
    } else {
        d
    }
}

pub fn poly_bbox(pts: &[(f64, f64)]) -> (f64, f64, f64, f64) {
    let mut b = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    for &(x, y) in pts {
        b.0 = b.0.min(x);
        b.1 = b.1.min(y);
        b.2 = b.2.max(x);
        b.3 = b.3.max(y);
    }
    b
}

/// Minimum distance between two filled polygons (0 if either contains a vertex
/// of the other or edges cross).
pub fn poly_poly_dist(a: &[(f64, f64)], b: &[(f64, f64)]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return f64::INFINITY;
    }
    if point_in_poly(a[0].0, a[0].1, b) || point_in_poly(b[0].0, b[0].1, a) {
        return 0.0;
    }
    let mut m = f64::INFINITY;
    for i in 0..a.len() {
        let p = a[i];
        let q = a[(i + 1) % a.len()];
        for j in 0..b.len() {
            let r = b[j];
            let s = b[(j + 1) % b.len()];
            m = m.min(dist_seg_seg(p, q, r, s));
            if m <= 0.0 {
                return 0.0;
            }
        }
    }
    m
}

pub fn poly_seg_dist(poly: &[(f64, f64)], x1: f64, y1: f64, x2: f64, y2: f64) -> f64 {
    if point_in_poly(x1, y1, poly) || point_in_poly(x2, y2, poly) {
        return 0.0;
    }
    let mut m = f64::INFINITY;
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        m = m.min(dist_seg_seg((x1, y1), (x2, y2), a, b));
        if m <= 0.0 {
            return 0.0;
        }
    }
    m
}

/// Approximate arc through start/mid/end with a polyline.
pub fn arc_points(s: (f64, f64), m: (f64, f64), e: (f64, f64)) -> Vec<(f64, f64)> {
    // circle center from three points
    let (ax, ay) = s;
    let (bx, by) = m;
    let (cx, cy) = e;
    let d = 2.0 * (ax * (by - cy) + bx * (cy - ay) + cx * (ay - by));
    if d.abs() < 1e-9 {
        return vec![s, m, e];
    }
    let a2 = ax * ax + ay * ay;
    let b2 = bx * bx + by * by;
    let c2 = cx * cx + cy * cy;
    let ux = (a2 * (by - cy) + b2 * (cy - ay) + c2 * (ay - by)) / d;
    let uy = (a2 * (cx - bx) + b2 * (ax - cx) + c2 * (bx - ax)) / d;
    let r = ((ax - ux).powi(2) + (ay - uy).powi(2)).sqrt();
    let a0 = (ay - uy).atan2(ax - ux);
    let am = (by - uy).atan2(bx - ux);
    let a1 = (cy - uy).atan2(cx - ux);
    // choose sweep direction that passes through mid
    let mut sweep = a1 - a0;
    while sweep <= -PI {
        sweep += 2.0 * PI;
    }
    while sweep > PI {
        sweep -= 2.0 * PI;
    }
    let mut dm = am - a0;
    while dm <= -PI {
        dm += 2.0 * PI;
    }
    while dm > PI {
        dm -= 2.0 * PI;
    }
    if (dm > 0.0) != (sweep > 0.0) {
        if sweep > 0.0 {
            sweep -= 2.0 * PI;
        } else {
            sweep += 2.0 * PI;
        }
    }
    let n = ((sweep.abs() / (PI / 16.0)).ceil() as usize).max(2);
    let mut pts = Vec::with_capacity(n + 1);
    for i in 0..=n {
        let a = a0 + sweep * i as f64 / n as f64;
        pts.push((ux + r * a.cos(), uy + r * a.sin()));
    }
    pts
}
