//! Native design rule checker (clearance, width, holes, edge, connectivity).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::geom::{self, BoardData, Fill, Pad, Shape, Track, Via};

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct DrcReport {
    pub errors: usize,
    pub warnings: usize,
    pub unconnected: usize,
    pub categories: BTreeMap<String, usize>,
    pub samples: Vec<String>,
}

impl DrcReport {
    pub fn clean(&self) -> bool {
        self.errors == 0 && self.unconnected == 0
    }
}

pub struct Rules {
    pub clearance: f64,
    pub edge_clearance: f64,
    pub min_track_width: f64,
    pub min_via_diameter: f64,
    pub min_via_drill: f64,
    pub hole_to_hole: f64,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            clearance: 0.15,
            edge_clearance: 0.5,
            min_track_width: 0.15,
            min_via_diameter: 0.5,
            min_via_drill: 0.3,
            hole_to_hole: 0.25,
        }
    }
}

struct PadPoly {
    layer: String,
    poly: Vec<(f64, f64)>,
    bbox: (f64, f64, f64, f64),
}

fn pad_polys(pads: &[Pad]) -> Vec<Vec<PadPoly>> {
    pads.iter()
        .map(|p| {
            let poly = p.shape.polygon();
            let bbox = geom::poly_bbox(&poly);
            p.copper
                .iter()
                .map(|l| PadPoly { layer: l.clone(), poly: poly.clone(), bbox })
                .collect()
        })
        .collect()
}

fn grow(b: (f64, f64, f64, f64), m: f64) -> (f64, f64, f64, f64) {
    (b.0 - m, b.1 - m, b.2 + m, b.3 + m)
}

fn overlap(a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)) -> bool {
    a.0 <= b.2 && a.2 >= b.0 && a.1 <= b.3 && a.3 >= b.1
}

fn track_bbox(t: &Track) -> (f64, f64, f64, f64) {
    (
        t.x1.min(t.x2) - t.width / 2.0,
        t.y1.min(t.y2) - t.width / 2.0,
        t.x1.max(t.x2) + t.width / 2.0,
        t.y1.max(t.y2) + t.width / 2.0,
    )
}

fn via_bbox(v: &Via) -> (f64, f64, f64, f64) {
    (v.x - v.size / 2.0, v.y - v.size / 2.0, v.x + v.size / 2.0, v.y + v.size / 2.0)
}

struct Reporter {
    rep: DrcReport,
}

impl Reporter {
    fn err(&mut self, cat: &str, msg: String) {
        *self.rep.categories.entry(cat.to_string()).or_insert(0) += 1;
        self.rep.errors += 1;
        if self.rep.samples.len() < 12 {
            self.rep.samples.push(format!("{}: {}", cat, msg));
        }
    }
    fn warn(&mut self, cat: &str) {
        *self.rep.categories.entry(cat.to_string()).or_insert(0) += 1;
        self.rep.warnings += 1;
    }
}

pub fn check(data: &BoardData) -> DrcReport {
    check_rules(data, &Rules::default())
}

pub fn check_rules(data: &BoardData, rules: &Rules) -> DrcReport {
    let mut r = Reporter { rep: DrcReport::default() };
    let ppolys = pad_polys(&data.pads);

    // ---- per-layer copper clearance
    for layer in &data.copper_layers {
        // Collect references to copper items on this layer.
        // (kind, index, bbox, net)
        let mut pads: Vec<usize> = Vec::new();
        let mut tracks: Vec<usize> = Vec::new();
        let mut vias: Vec<usize> = Vec::new();
        for (i, pp) in ppolys.iter().enumerate() {
            if let Some(p) = pp.iter().find(|x| x.layer == *layer) {
                pads.push(i);
                let _ = p;
            }
        }
        for (i, t) in data.tracks.iter().enumerate() {
            if t.layer == *layer {
                tracks.push(i);
            }
        }
        for i in 0..data.vias.len() {
            vias.push(i);
        }
        let cl = rules.clearance;
        // pad-pad
        for ai in 0..pads.len() {
            let i = pads[ai];
            let pi = &ppolys[i];
            let pa = &pi.iter().find(|x| x.layer == *layer).unwrap();
            for bj in ai + 1..pads.len() {
                let j = pads[bj];
                if data.pads[i].net == data.pads[j].net && !data.pads[i].net.is_empty() {
                    continue;
                }
                if data.pads[i].net.is_empty() && data.pads[j].net.is_empty() {
                    continue;
                }
                let pb = &ppolys[j];
                let pbp = pb.iter().find(|x| x.layer == *layer).unwrap();
                if !overlap(grow(pa.bbox, cl), pbp.bbox) {
                    continue;
                }
                let d = geom::poly_poly_dist(&pa.poly, &pbp.poly);
                if d < cl - 1e-6 {
                    r.err(
                        "clearance",
                        format!(
                            "Pad {}.{} [{}] to Pad {}.{} [{}] on {}: {:.3} mm < {:.3} mm",
                            data.pads[i].reference, data.pads[i].num, data.pads[i].net,
                            data.pads[j].reference, data.pads[j].num, data.pads[j].net,
                            layer, d, cl
                        ),
                    );
                }
            }
        }
        // pad-track
        for &i in &pads {
            let pa = ppolys[i].iter().find(|x| x.layer == *layer).unwrap();
            for &ti in &tracks {
                let t = &data.tracks[ti];
                if t.net == data.pads[i].net && !t.net.is_empty() {
                    continue;
                }
                // ignore un-netted? copper still physical
                if data.pads[i].net.is_empty() && t.net.is_empty() {
                    continue;
                }
                if !overlap(grow(pa.bbox, cl + t.width / 2.0), track_bbox(t)) {
                    continue;
                }
                let d = geom::poly_seg_dist(&pa.poly, t.x1, t.y1, t.x2, t.y2) - t.width / 2.0;
                if d < cl - 1e-6 {
                    r.err(
                        "clearance",
                        format!(
                            "Pad {}.{} [{}] to Track [{}] on {}: {:.3} mm < {:.3} mm",
                            data.pads[i].reference, data.pads[i].num, data.pads[i].net, t.net, layer, d, cl
                        ),
                    );
                }
            }
        }
        // pad-via
        for &i in &pads {
            let pa = ppolys[i].iter().find(|x| x.layer == *layer).unwrap();
            for &vi in &vias {
                let v = &data.vias[vi];
                if v.net == data.pads[i].net && !v.net.is_empty() {
                    continue;
                }
                if data.pads[i].net.is_empty() && v.net.is_empty() {
                    continue;
                }
                if !overlap(grow(pa.bbox, cl + v.size / 2.0), via_bbox(v)) {
                    continue;
                }
                let d = geom::dist_point_poly(v.x, v.y, &pa.poly) - v.size / 2.0;
                if d < cl - 1e-6 {
                    r.err(
                        "clearance",
                        format!(
                            "Pad {}.{} [{}] to Via [{}] on {}: {:.3} mm < {:.3} mm",
                            data.pads[i].reference, data.pads[i].num, data.pads[i].net, v.net, layer, d, cl
                        ),
                    );
                }
            }
        }
        // track-track
        for ai in 0..tracks.len() {
            let i = tracks[ai];
            let a = &data.tracks[i];
            for bj in ai + 1..tracks.len() {
                let j = tracks[bj];
                let b = &data.tracks[j];
                if a.net == b.net && !a.net.is_empty() {
                    continue;
                }
                if a.net.is_empty() && b.net.is_empty() {
                    continue;
                }
                if !overlap(grow(track_bbox(a), cl), track_bbox(b)) {
                    continue;
                }
                let d = geom::dist_seg_seg((a.x1, a.y1), (a.x2, a.y2), (b.x1, b.y1), (b.x2, b.y2))
                    - (a.width + b.width) / 2.0;
                if d < cl - 1e-6 {
                    r.err(
                        "clearance",
                        format!("Track [{}] to Track [{}] on {}: {:.3} mm < {:.3} mm", a.net, b.net, layer, d, cl),
                    );
                }
            }
        }
        // track-via
        for &ti in &tracks {
            let t = &data.tracks[ti];
            for &vi in &vias {
                let v = &data.vias[vi];
                if t.net == v.net && !t.net.is_empty() {
                    continue;
                }
                if t.net.is_empty() && v.net.is_empty() {
                    continue;
                }
                if !overlap(grow(track_bbox(t), cl + v.size / 2.0), via_bbox(v)) {
                    continue;
                }
                let d = geom::dist_point_seg(v.x, v.y, t.x1, t.y1, t.x2, t.y2) - t.width / 2.0 - v.size / 2.0;
                if d < cl - 1e-6 {
                    r.err(
                        "clearance",
                        format!("Track [{}] to Via [{}] on {}: {:.3} mm < {:.3} mm", t.net, v.net, layer, d, cl),
                    );
                }
            }
        }
        // via-via (only check once on F.Cu)
        if layer == "F.Cu" {
            for ai in 0..vias.len() {
                let a = &data.vias[vias[ai]];
                for bj in ai + 1..vias.len() {
                    let b = &data.vias[vias[bj]];
                    if a.net == b.net && !a.net.is_empty() {
                        continue;
                    }
                    if a.net.is_empty() && b.net.is_empty() {
                        continue;
                    }
                    let d = ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt() - a.size / 2.0 - b.size / 2.0;
                    if d < cl - 1e-6 {
                        r.err("clearance", format!("Via [{}] to Via [{}]: {:.3} mm < {:.3} mm", a.net, b.net, d, cl));
                    }
                }
            }
        }
    }

    // ---- widths / sizes
    for t in &data.tracks {
        if t.width + 1e-9 < rules.min_track_width {
            r.err(
                "track_width",
                format!("Track [{}] width {:.3} mm < {:.3} mm", t.net, t.width, rules.min_track_width),
            );
        }
    }
    for v in &data.vias {
        if v.size + 1e-9 < rules.min_via_diameter {
            r.err("via_diameter", format!("Via [{}] diameter {:.3} mm < {:.3} mm", v.net, v.size, rules.min_via_diameter));
        }
        if v.drill + 1e-9 < rules.min_via_drill {
            r.err("via_drill", format!("Via [{}] drill {:.3} mm < {:.3} mm", v.net, v.drill, rules.min_via_drill));
        }
    }

    // ---- board edge clearance
    if let Some(o) = &data.outline {
        let edge_dist_pt = |x: f64, y: f64| -> f64 {
            if x < o.minx || x > o.maxx || y < o.miny || y > o.maxy {
                return -1.0;
            }
            (x - o.minx).min(o.maxx - x).min(y - o.miny).min(o.maxy - y)
        };
        for (i, pp) in ppolys.iter().enumerate() {
            let mut m = f64::INFINITY;
            for p in pp {
                for &(x, y) in &p.poly {
                    m = m.min(edge_dist_pt(x, y));
                }
            }
            if m + 1e-6 < rules.edge_clearance {
                r.err(
                    "copper_edge_clearance",
                    format!(
                        "Pad {}.{} [{}] to Edge.Cuts: {:.3} mm < {:.3} mm",
                        data.pads[i].reference, data.pads[i].num, data.pads[i].net, m, rules.edge_clearance
                    ),
                );
            }
        }
        for t in &data.tracks {
            let mut m = f64::INFINITY;
            let n = 8;
            for k in 0..=n {
                let x = t.x1 + (t.x2 - t.x1) * k as f64 / n as f64;
                let y = t.y1 + (t.y2 - t.y1) * k as f64 / n as f64;
                m = m.min(edge_dist_pt(x, y));
            }
            m -= t.width / 2.0;
            if m + 1e-6 < rules.edge_clearance {
                r.err(
                    "copper_edge_clearance",
                    format!("Track [{}] to Edge.Cuts: {:.3} mm < {:.3} mm", t.net, m, rules.edge_clearance),
                );
            }
        }
        for v in &data.vias {
            let m = edge_dist_pt(v.x, v.y) - v.size / 2.0;
            if m + 1e-6 < rules.edge_clearance {
                r.err(
                    "copper_edge_clearance",
                    format!("Via [{}] to Edge.Cuts: {:.3} mm < {:.3} mm", v.net, m, rules.edge_clearance),
                );
            }
        }
    }

    // ---- hole to hole
    let mut holes: Vec<(f64, f64, f64, String)> = Vec::new();
    for p in &data.pads {
        if p.drill > 0.0 {
            holes.push((p.shape.x, p.shape.y, p.drill, format!("Pad {}.{}", p.reference, p.num)));
        }
    }
    for v in &data.vias {
        if v.drill > 0.0 {
            holes.push((v.x, v.y, v.drill, format!("Via [{}]", v.net)));
        }
    }
    for i in 0..holes.len() {
        for j in i + 1..holes.len() {
            let d = ((holes[i].0 - holes[j].0).powi(2) + (holes[i].1 - holes[j].1).powi(2)).sqrt()
                - (holes[i].2 + holes[j].2) / 2.0;
            if d + 1e-6 < rules.hole_to_hole {
                r.err(
                    "hole_to_hole",
                    format!("{} to {}: {:.3} mm < {:.3} mm", holes[i].3, holes[j].3, d, rules.hole_to_hole),
                );
            }
        }
    }

    // ---- connectivity / unconnected
    r.rep.unconnected = unconnected_count(data, &ppolys);

    // ---- lightweight warnings (silk over copper) for parity with KiCad
    let mut silk_hits = 0usize;
    for g in &data.graphics {
        if g.layer != "F.SilkS" && g.layer != "B.SilkS" && g.layer != "F.Silkscreen" && g.layer != "B.Silkscreen" {
            continue;
        }
        if g.kind as u8 == geom::GKind::Line as u8 {
            if let Some(a) = g.pts.first() {
                if let Some(b) = g.pts.get(1) {
                    let cu = if g.layer.starts_with('F') { "F.Cu" } else { "B.Cu" };
                    'pads: for (i, pp) in ppolys.iter().enumerate() {
                        if !pp.iter().any(|x| x.layer == cu) {
                            continue;
                        }
                        let poly = &pp.iter().find(|x| x.layer == cu).unwrap().poly;
                        if geom::poly_seg_dist(poly, a.0, a.1, b.0, b.1) < 0.01 {
                            silk_hits += 1;
                            let _ = &data.pads[i];
                            break 'pads;
                        }
                    }
                }
            }
        }
    }
    for _ in 0..silk_hits.min(100) {
        r.warn("silk_over_copper");
    }

    r.rep
}

// ------------------------------------------------------------------ connectivity

struct Dsu {
    p: Vec<usize>,
}

impl Dsu {
    fn new(n: usize) -> Self {
        Dsu { p: (0..n).collect() }
    }
    fn find(&mut self, mut x: usize) -> usize {
        while self.p[x] != x {
            self.p[x] = self.p[self.p[x]];
            x = self.p[x];
        }
        x
    }
    fn union(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            self.p[ra] = rb;
        }
    }
}

fn point_in_pad(p: &Pad, x: f64, y: f64) -> bool {
    p.shape.dist_point(x, y) <= 1e-3
}

/// Nets whose pads (>= 2) are all in one connected copper group.
pub fn connected_nets(data: &BoardData) -> std::collections::HashSet<String> {
    let ppolys = pad_polys(&data.pads);
    let mut nets: Vec<String> = data.pads.iter().map(|p| p.net.clone()).filter(|n| !n.is_empty()).collect();
    nets.sort();
    nets.dedup();
    let mut out = std::collections::HashSet::new();
    for net in nets {
        if net_pad_groups(data, &ppolys, &net) == 1 {
            out.insert(net);
        }
    }
    out
}

fn unconnected_count(data: &BoardData, ppolys: &[Vec<PadPoly>]) -> usize {
    let nets: Vec<String> = {
        let mut v: Vec<String> = data.pads.iter().map(|p| p.net.clone()).filter(|n| !n.is_empty()).collect();
        v.sort();
        v.dedup();
        v
    };
    let mut unconnected = 0usize;
    for net in nets {
        let g = net_pad_groups(data, ppolys, &net);
        if g > 1 {
            if std::env::var("SCULTA_PCB_DRC_DEBUG").is_ok() {
                eprintln!("DEBUG drc unconnected net={} groups={}", net, g);
            }
            unconnected += g - 1;
        }
    }
    unconnected
}

fn net_pad_groups(data: &BoardData, ppolys: &[Vec<PadPoly>], net: &str) -> usize {
    let pads: Vec<usize> = data.pads.iter().enumerate().filter(|(_, p)| p.net == net).map(|(i, _)| i).collect();
    if pads.len() < 2 {
        return 0;
    }
    {
        let tracks: Vec<&Track> = data.tracks.iter().filter(|t| t.net == net).collect();
        let vias: Vec<&Via> = data.vias.iter().filter(|v| v.net == net).collect();
        let fills: Vec<&Fill> = data.fills.iter().filter(|f| f.net == net).collect();
        let n = pads.len() + tracks.len() + vias.len() + fills.len();
        let mut dsu = Dsu::new(n);
        let pad_id = |i: usize| i;
        let tr_id = |i: usize| pads.len() + i;
        let via_id = |i: usize| pads.len() + tracks.len() + i;
        let fill_id = |i: usize| pads.len() + tracks.len() + vias.len() + i;

        let pad_has_layer = |pi: usize, l: &str| -> bool { data.pads[pi].copper.iter().any(|x| x == l) };
        let pad_layer_poly = |pi: usize, l: &str| -> Option<&Vec<(f64, f64)>> {
            ppolys[pi].iter().find(|x| x.layer == l).map(|x| &x.poly)
        };

        // pad-pad overlap same net
        for a in 0..pads.len() {
            for b in a + 1..pads.len() {
                let (pa, pb) = (pads[a], pads[b]);
                for l in &data.pads[pa].copper {
                    if !pad_has_layer(pb, l) {
                        continue;
                    }
                    if let (Some(pa_poly), Some(pb_poly)) = (pad_layer_poly(pa, l), pad_layer_poly(pb, l)) {
                        if geom::poly_poly_dist(pa_poly, pb_poly) <= 0.001 {
                            dsu.union(pad_id(a), pad_id(b));
                        }
                    }
                }
            }
        }
        // track connections
        for (ti, t) in tracks.iter().enumerate() {
            // track-pad
            for (a, &pi) in pads.iter().enumerate() {
                if !pad_has_layer(pi, &t.layer) {
                    continue;
                }
                let poly = pad_layer_poly(pi, &t.layer).unwrap();
                if geom::poly_seg_dist(poly, t.x1, t.y1, t.x2, t.y2) <= t.width / 2.0 + 0.002 {
                    dsu.union(tr_id(ti), pad_id(a));
                }
            }
            // track-via
            for (vi, v) in vias.iter().enumerate() {
                if geom::dist_point_seg(v.x, v.y, t.x1, t.y1, t.x2, t.y2) <= t.width / 2.0 + v.size / 2.0 + 0.002 {
                    dsu.union(tr_id(ti), via_id(vi));
                }
            }
            // track-track
            for t2i in ti + 1..tracks.len() {
                let t2 = tracks[t2i];
                if t2.layer != t.layer {
                    continue;
                }
                if geom::dist_seg_seg((t.x1, t.y1), (t.x2, t.y2), (t2.x1, t2.y1), (t2.x2, t2.y2))
                    <= (t.width + t2.width) / 2.0 + 0.002
                {
                    dsu.union(tr_id(ti), tr_id(t2i));
                }
            }
            // track-fill
            for (fi, f) in fills.iter().enumerate() {
                if f.layer != t.layer {
                    continue;
                }
                if dist_seg_fill(t, f) <= t.width / 2.0 + 0.002 {
                    dsu.union(tr_id(ti), fill_id(fi));
                }
            }
        }
        // via-pad / via-via / via-fill
        for (vi, v) in vias.iter().enumerate() {
            for (a, &pi) in pads.iter().enumerate() {
                for l in &data.pads[pi].copper {
                    if let Some(poly) = pad_layer_poly(pi, l) {
                        if geom::dist_point_poly(v.x, v.y, poly) <= v.size / 2.0 + 0.002 {
                            dsu.union(via_id(vi), pad_id(a));
                        }
                    }
                }
            }
            for v2i in vi + 1..vias.len() {
                let v2 = vias[v2i];
                if ((v.x - v2.x).powi(2) + (v.y - v2.y).powi(2)).sqrt() <= (v.size + v2.size) / 2.0 + 0.002 {
                    dsu.union(via_id(vi), via_id(v2i));
                }
            }
            for (fi, f) in fills.iter().enumerate() {
                if geom::dist_point_poly(v.x, v.y, &f.pts) <= v.size / 2.0 + 0.002 {
                    dsu.union(via_id(vi), fill_id(fi));
                }
            }
        }
        // pad-fill (includes thermal spoke gap allowance)
        for (a, &pi) in pads.iter().enumerate() {
            let p = &data.pads[pi];
            for (fi, f) in fills.iter().enumerate() {
                if !p.copper.iter().any(|l| l == &f.layer) {
                    continue;
                }
                if let Some(poly) = pad_layer_poly(pi, &f.layer) {
                    if geom::poly_poly_dist(poly, &f.pts) <= 0.6 {
                        dsu.union(pad_id(a), fill_id(fi));
                    }
                }
            }
        }
        // count pad groups
        let mut roots: Vec<usize> = pads.iter().enumerate().map(|(a, _)| dsu.find(pad_id(a))).collect();
        roots.sort();
        roots.dedup();
        if roots.len() > 1 && std::env::var("SCULTA_PCB_DRC_DEBUG").is_ok() && (net == "GND" || net == "3V3") {
            let mut gm: std::collections::HashMap<usize, Vec<String>> = std::collections::HashMap::new();
            for (a, &pi) in pads.iter().enumerate() {
                let r = dsu.find(pad_id(a));
                let p = &data.pads[pi];
                gm.entry(r).or_default().push(format!("{}.{}@{:.2},{:.2}", p.reference, p.num, p.shape.x, p.shape.y));
            }
            for (r, v) in gm {
                eprintln!("DEBUG group net={} root={} pads={}", net, r, v.join(" "));
            }
        }
        roots.len()
    }
}


fn dist_seg_fill(t: &Track, f: &Fill) -> f64 {
    geom::poly_seg_dist(&f.pts, t.x1, t.y1, t.x2, t.y2)
}

#[allow(dead_code)]
fn _unused(_: &Shape) {}
