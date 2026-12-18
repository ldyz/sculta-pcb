//! Native grid autorouter (2 copper layers): 0.1 mm grid, A* with 8-neighbour
//! moves + vias, multi-terminal nets, dynamic obstacle masks, multiple routing
//! orders. Replaces the external Freerouting process.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};
use std::time::Instant;

use crate::geom::{self, BoardData, Shape};
use crate::kicad_pcb::Board;

const PITCH: f64 = 0.1;
const TRACK_W: f64 = 0.2;
const VIA_SIZE: f64 = 0.6;
const VIA_DRILL: f64 = 0.3;
const CLEARANCE: f64 = 0.2;
const EDGE_CLEARANCE: f64 = 0.5;
const SAFETY: f64 = 0.0;
const ALWAYS: u128 = 1u128 << 127;
const HOLE_CLEAR: u128 = 1u128 << 126; // hole-to-hole keeper bit (blocks every net)

#[derive(Debug, Clone)]
pub struct RouteResult {
    pub routed: usize,
    pub unrouted: usize,
    pub nets_failed: Vec<String>,
    pub seconds: f64,
}

struct Grid {
    x0: f64,
    y0: f64,
    nx: usize,
    ny: usize,
    blocked: [Vec<u128>; 2],
    via_blocked: [Vec<u128>; 2],
}

#[derive(Clone, Copy)]
struct Meta { x0: f64, y0: f64, nx: usize, ny: usize }
impl Meta {
    fn xy(&self, ix: usize, iy: usize) -> (f64, f64) { (self.x0 + ix as f64 * PITCH, self.y0 + iy as f64 * PITCH) }
    fn ix(&self, x: f64) -> f64 { (x - self.x0) / PITCH }
    fn iy(&self, y: f64) -> f64 { (y - self.y0) / PITCH }
}

impl Grid {
    fn meta(&self) -> Meta { Meta { x0: self.x0, y0: self.y0, nx: self.nx, ny: self.ny } }
    fn pos(&self, ix: usize, iy: usize) -> usize {
        iy * self.nx + ix
    }
    fn node(&self, layer: usize, ix: usize, iy: usize) -> u32 {
        (layer * self.nx * self.ny + self.pos(ix, iy)) as u32
    }
    fn xy(&self, ix: usize, iy: usize) -> (f64, f64) {
        (self.x0 + ix as f64 * PITCH, self.y0 + iy as f64 * PITCH)
    }
    fn ix(&self, x: f64) -> f64 {
        (x - self.x0) / PITCH
    }
    fn iy(&self, y: f64) -> f64 {
        (y - self.y0) / PITCH
    }
    fn layer_of(&self, node: u32) -> usize {
        (node as usize) / (self.nx * self.ny)
    }
    fn pos_of(&self, node: u32) -> usize {
        (node as usize) % (self.nx * self.ny)
    }
}

fn cell_bbox(g: &Meta, b: (f64, f64, f64, f64)) -> Option<(usize, usize, usize, usize)> {
    let ix0 = (g.ix(b.0).floor() as isize).max(0);
    let ix1 = (g.ix(b.2).ceil() as isize).min(g.nx as isize - 1);
    let iy0 = (g.iy(b.1).floor() as isize).max(0);
    let iy1 = (g.iy(b.3).ceil() as isize).min(g.ny as isize - 1);
    if ix1 < 0 || iy1 < 0 || ix0 >= g.nx as isize || iy0 >= g.ny as isize || ix1 < ix0 || iy1 < iy0 {
        return None;
    }
    Some((ix0 as usize, ix1 as usize, iy0 as usize, iy1 as usize))
}

fn mark_fn<F: Fn(f64, f64) -> f64>(g: &Meta, arr: &mut [Vec<u128>], layer: usize, bb: (f64, f64, f64, f64), thresh: f64, bit: u128, dist: F) {
    let bb = (bb.0 - thresh, bb.1 - thresh, bb.2 + thresh, bb.3 + thresh);
    let Some((ix0, ix1, iy0, iy1)) = cell_bbox(g, bb) else { return };
    let nx = g.nx;
    for iy in iy0..=iy1 {
        for ix in ix0..=ix1 {
            let (x, y) = g.xy(ix, iy);
            if dist(x, y) < thresh - 1e-9 {
                arr[layer][iy * nx + ix] |= bit;
            }
        }
    }
}

fn mark_seg(g: &Meta, arr: &mut [Vec<u128>], layer: usize, x1: f64, y1: f64, x2: f64, y2: f64, radius: f64, bit: u128) {
    let bb = (x1.min(x2), y1.min(y2), x1.max(x2), y1.max(y2));
    mark_fn(g, arr, layer, bb, radius, bit, |x, y| geom::dist_point_seg(x, y, x1, y1, x2, y2));
}

fn mark_circle(g: &Meta, arr: &mut [Vec<u128>], layer: usize, cx: f64, cy: f64, radius: f64, bit: u128) {
    let bb = (cx, cy, cx, cy);
    mark_fn(g, arr, layer, bb, radius, bit, |x, y| ((x - cx).powi(2) + (y - cy).powi(2)).sqrt());
}

fn mark_pad(g: &Meta, arr: &mut [Vec<u128>], layer: usize, shape: &Shape, thresh: f64, bit: u128) {
    let bb = shape.bbox();
    mark_fn(g, arr, layer, bb, thresh, bit, |x, y| shape.dist_point(x, y));
}

fn mark_poly_inside(g: &Meta, arr: &mut [Vec<u128>], layer: usize, pts: &[(f64, f64)], grow_r: f64, bit: u128) {
    let bb = geom::poly_bbox(pts);
    let bb = (bb.0 - grow_r, bb.1 - grow_r, bb.2 + grow_r, bb.3 + grow_r);
    let Some((ix0, ix1, iy0, iy1)) = cell_bbox(g, bb) else { return };
    let nx = g.nx;
    for iy in iy0..=iy1 {
        for ix in ix0..=ix1 {
            let (x, y) = g.xy(ix, iy);
            if grow_r <= 0.0 {
                if geom::point_in_poly(x, y, pts) {
                    arr[layer][iy * nx + ix] |= bit;
                }
            } else if geom::dist_point_poly(x, y, pts) <= grow_r {
                arr[layer][iy * nx + ix] |= bit;
            }
        }
    }
}

fn build_grid(data: &BoardData, net_bit: &HashMap<String, u128>) -> Result<Grid, String> {
    let o = data.outline.clone().ok_or("no outline")?;
    let x0 = o.minx;
    let y0 = o.miny;
    let nx = (((o.maxx - o.minx) / PITCH).floor() as usize) + 1;
    let ny = (((o.maxy - o.miny) / PITCH).floor() as usize) + 1;
    let n = nx * ny;
    let mut g = Grid {
        x0,
        y0,
        nx,
        ny,
        blocked: [vec![0u128; n], vec![0u128; n]],
        via_blocked: [vec![0u128; n], vec![0u128; n]],
    };
    let m = g.meta();

    // board edge
    let edge_t = EDGE_CLEARANCE + TRACK_W / 2.0 + SAFETY;
    let edge_v = EDGE_CLEARANCE + VIA_SIZE / 2.0 + SAFETY;
    for iy in 0..ny {
        for ix in 0..nx {
            let (x, y) = g.xy(ix, iy);
            let d = (x - o.minx).min(o.maxx - x).min(y - o.miny).min(o.maxy - y);
            let p = iy * nx + ix;
            if d < edge_t {
                g.blocked[0][p] |= ALWAYS;
                g.blocked[1][p] |= ALWAYS;
            }
            if d < edge_v {
                g.via_blocked[0][p] |= ALWAYS;
                g.via_blocked[1][p] |= ALWAYS;
            }
        }
    }

    // pads
    for p in &data.pads {
        let bit = net_bit.get(&p.net).copied().unwrap_or(ALWAYS);
        for c in &p.copper {
            let l = match c.as_str() {
                "F.Cu" => 0usize,
                "B.Cu" => 1usize,
                _ => continue,
            };
            mark_pad(&m, &mut g.blocked, l, &p.shape, CLEARANCE + TRACK_W / 2.0 + SAFETY, bit);
            mark_pad(&m, &mut g.via_blocked, l, &p.shape, CLEARANCE + VIA_SIZE / 2.0 + SAFETY, bit);
        }
    }
    // holes of plated pads (drill) block via placement for every net
    for p in &data.pads {
        if p.drill > 0.0 {
            let r = p.drill / 2.0 + 0.25 + VIA_DRILL / 2.0 + SAFETY;
            for l in 0..2 {
                mark_circle(&m, &mut g.via_blocked, l, p.shape.x, p.shape.y, r, HOLE_CLEAR);
            }
        }
    }
    // existing tracks / vias as obstacles
    for t in &data.tracks {
        let bit = net_bit.get(&t.net).copied().unwrap_or(ALWAYS);
        let l = if t.layer == "F.Cu" { 0 } else { 1 };
        mark_seg(&m, &mut g.blocked, l, t.x1, t.y1, t.x2, t.y2, t.width / 2.0 + CLEARANCE + TRACK_W / 2.0 + SAFETY, bit);
        mark_seg(&m, &mut g.via_blocked, l, t.x1, t.y1, t.x2, t.y2, t.width / 2.0 + CLEARANCE + VIA_SIZE / 2.0 + SAFETY, bit);
    }
    for v in &data.vias {
        let bit = net_bit.get(&v.net).copied().unwrap_or(ALWAYS);
        for l in 0..2 {
            mark_circle(&m, &mut g.blocked, l, v.x, v.y, v.size / 2.0 + CLEARANCE + TRACK_W / 2.0 + SAFETY, bit);
            mark_circle(&m, &mut g.via_blocked, l, v.x, v.y, v.size / 2.0 + CLEARANCE + VIA_SIZE / 2.0 + SAFETY, bit);
            let hv = if v.drill > 0.0 { v.drill } else { VIA_DRILL };
            mark_circle(&m, &mut g.via_blocked, l, v.x, v.y, hv / 2.0 + 0.25 + VIA_DRILL / 2.0 + SAFETY, HOLE_CLEAR);
        }
    }
    // keepouts
    for z in &data.zones {
        if !z.keepout || z.outline.len() < 3 {
            continue;
        }
        let mut ls: Vec<usize> = Vec::new();
        if z.layers.is_empty() || z.layers.iter().any(|l| l == "*.Cu") {
            ls.push(0);
            ls.push(1);
        } else {
            for l in &z.layers {
                if l == "F.Cu" {
                    ls.push(0);
                } else if l == "B.Cu" {
                    ls.push(1);
                }
            }
        }
        for l in ls {
            if z.no_tracks {
                mark_poly_inside(&m, &mut g.blocked, l, &z.outline, TRACK_W / 2.0 + SAFETY, ALWAYS);
            }
            if z.no_vias {
                mark_poly_inside(&m, &mut g.via_blocked, l, &z.outline, VIA_SIZE / 2.0 + SAFETY, ALWAYS);
            }
        }
    }
    Ok(g)
}

fn pad_cells(g: &Grid, pad: &geom::Pad, _bit: u128) -> Vec<u32> {
    let mut out = Vec::new();
    let bb = pad.shape.bbox();
    let meta = g.meta();
    let Some((ix0, ix1, iy0, iy1)) = cell_bbox(&meta, bb) else { return out };
    for c in &pad.copper {
        let l = match c.as_str() {
            "F.Cu" => 0usize,
            "B.Cu" => 1usize,
            _ => continue,
        };
        for iy in iy0..=iy1 {
            for ix in ix0..=ix1 {
                let (x, y) = g.xy(ix, iy);
                if pad.shape.dist_point(x, y) <= 0.0 {
                    out.push(g.node(l, ix, iy));
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Pre-route short escape stubs from dense SMD pads so later nets cannot seal
/// the narrow channels between neighbouring pads (USB-C row, QFN pins, ...).
/// Returns (stub track ops, pad index -> tip node override).
fn escape_stubs(
    data: &BoardData,
    g: &mut Grid,
    net_bit: &HashMap<String, u128>,
    pads_by_net: &HashMap<String, Vec<usize>>,
) -> (Vec<SegmentOp>, HashMap<usize, Vec<u32>>) {
    let mut ops: Vec<SegmentOp> = Vec::new();
    let mut tips: HashMap<usize, Vec<u32>> = HashMap::new();
    // pads grouped per footprint reference
    let mut frefs: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, p) in data.pads.iter().enumerate() {
        if !p.reference.is_empty() {
            frefs.entry(p.reference.clone()).or_default().push(i);
        }
    }
    let m = g.meta();
    let margin = CLEARANCE + TRACK_W / 2.0 + 0.05;
    let dirs: [(isize, isize); 4] = [(1, 0), (-1, 0), (0, 1), (0, -1)];
    let max_steps = 80usize;
    for (pi, p) in data.pads.iter().enumerate() {
        let bit = match net_bit.get(&p.net) {
            Some(b) if !p.net.is_empty() => *b,
            _ => continue,
        };
        if pads_by_net.get(&p.net).map(|v| v.len()).unwrap_or(0) < 2 {
            continue;
        }
        if p.copper.len() != 1 {
            continue;
        }
        let l = match p.copper[0].as_str() {
            "F.Cu" => 0usize,
            "B.Cu" => 1usize,
            _ => continue,
        };
        let cells = pad_cells(g, p, bit);
        if cells.is_empty() {
            continue;
        }
        let pb = p.shape.bbox();
        let mut best: Option<(usize, i64, usize, usize, usize, isize, isize)> = None; // (steps, perp_err, key, ix, iy, dx, dy)
        for &(dx, dy) in &dirs {
            // local pad cluster extent along the ray direction (ignore far pads
            // of the same footprint, e.g. USB-C shield tabs when escaping pins)
            let (mut ext_lo, mut ext_hi) = match (dx, dy) {
                (1, 0) => (pb.2, pb.2),
                (-1, 0) => (pb.0, pb.0),
                (0, 1) => (pb.3, pb.3),
                _ => (pb.1, pb.1),
            };
            let pad_perp = if dx != 0 { p.shape.y } else { p.shape.x };
            if !p.reference.is_empty() {
                if let Some(group) = frefs.get(&p.reference) {
                    for &j in group {
                        let q = &data.pads[j];
                        let qperp = if dx != 0 { q.shape.y } else { q.shape.x };
                        if (qperp - pad_perp).abs() > 0.65 {
                            continue;
                        }
                        let qb = q.shape.bbox();
                        match (dx, dy) {
                            (1, 0) => ext_hi = ext_hi.max(qb.2),
                            (-1, 0) => ext_lo = ext_lo.min(qb.0),
                            (0, 1) => ext_hi = ext_hi.max(qb.3),
                            _ => ext_lo = ext_lo.min(qb.1),
                        }
                    }
                }
            }
            let target = match (dx, dy) {
                (1, 0) | (0, 1) => ext_hi + margin,
                _ => ext_lo - margin,
            };
            let target_lo = target;
            // group candidate start cells by perpendicular coordinate; choose the
            // extreme cell along the ray direction for each line
            let mut lines: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
            for &n in &cells {
                if g.layer_of(n) as usize != l {
                    continue;
                }
                let pos = g.pos_of(n);
                let ix = pos % g.nx;
                let iy = pos / g.nx;
                match (dx, dy) {
                    (1, 0) | (-1, 0) => {
                        let e = lines.entry(iy).or_insert((ix, iy));
                        if (dx == 1 && ix > e.0) || (dx == -1 && ix < e.0) {
                            e.0 = ix;
                        }
                    }
                    _ => {
                        let e = lines.entry(ix).or_insert((ix, iy));
                        if (dy == 1 && iy > e.1) || (dy == -1 && iy < e.1) {
                            e.1 = iy;
                        }
                    }
                }
            }
            for (line_key, (sx, sy)) in lines {
                let start_along = if dx != 0 { g.x0 + sx as f64 * PITCH } else { g.y0 + sy as f64 * PITCH };
                let target = target_lo;
                let delta = if dx > 0 || dy > 0 { target - start_along } else { start_along - target };
                if delta <= 0.0 {
                    continue;
                }
                let steps = ((delta / PITCH) - 1e-9).ceil() as usize;
                if steps == 0 || steps > max_steps {
                    continue;
                }
                // check the whole ray
                let mut ok = true;
                for k in 0..=steps {
                    let ix = sx as isize + dx * k as isize;
                    let iy = sy as isize + dy * k as isize;
                    if ix < 0 || iy < 0 || ix >= g.nx as isize || iy >= g.ny as isize {
                        ok = false;
                        break;
                    }
                    let q = g.pos(ix as usize, iy as usize);
                    if (g.blocked[l][q] & !bit) != 0 {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    continue;
                }
                let perp_coord = if dx != 0 { g.y0 + sy as f64 * PITCH } else { g.x0 + sx as f64 * PITCH };
                let perp_err = ((perp_coord - pad_perp).abs() * 1000.0).round() as i64;
                let cand = (steps, perp_err, line_key, sx, sy, dx, dy);
                let better = match best {
                    None => true,
                    Some(b) => (cand.0, cand.1, cand.2) < (b.0, b.1, b.2),
                };
                if better {
                    best = Some(cand);
                }
            }
        }
        let Some((steps, _, _, sx, sy, dx, dy)) = best else {
            continue;
        };
        let tx = (sx as isize + dx * steps as isize) as usize;
        let ty = (sy as isize + dy * steps as isize) as usize;
        let (x1, y1) = g.xy(sx, sy);
        let (x2, y2) = g.xy(tx, ty);
        if ((x1 - x2).powi(2) + (y1 - y2).powi(2)).sqrt() < 1e-6 {
            continue;
        }
        let lname = if l == 0 { "F.Cu" } else { "B.Cu" };
        ops.push(SegmentOp::Track { net: p.net.clone(), layer: lname.to_string(), x1, y1, x2, y2, width: TRACK_W });
        mark_seg(&m, &mut g.blocked, l, x1, y1, x2, y2, TRACK_W / 2.0 + CLEARANCE + TRACK_W / 2.0 + SAFETY, bit);
        mark_seg(&m, &mut g.via_blocked, l, x1, y1, x2, y2, TRACK_W / 2.0 + CLEARANCE + VIA_SIZE / 2.0 + SAFETY, bit);
        tips.insert(pi, vec![g.node(l, tx, ty)]);
    }
    (ops, tips)
}

struct HeapItem {
    f: f32,
    node: u32,
}
impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.f == other.f
    }
}
impl Eq for HeapItem {}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        other.f.total_cmp(&self.f).then_with(|| other.node.cmp(&self.node))
    }
}

#[allow(clippy::too_many_arguments)]
fn astar(g: &Grid, tree: &[u32], target: &[u32], target_set: &HashSet<u32>, bit: u128) -> Option<Vec<u32>> {
    let n2 = g.nx * g.ny;
    let total = n2 * 2;
    let mut dist = vec![f32::INFINITY; total];
    let mut parent = vec![-1i32; total];
    let mut heap: BinaryHeap<HeapItem> = BinaryHeap::new();
    // heuristic: min distance to target cells
    let tcoords: Vec<(f32, f32)> = target
        .iter()
        .map(|&n| {
            let p = g.pos_of(n);
            let ix = p % g.nx;
            let iy = p / g.nx;
            (ix as f32, iy as f32)
        })
        .collect();
    let h = |node: u32| -> f32 {
        let p = g.pos_of(node);
        let ix = (p % g.nx) as f32;
        let iy = (p / g.nx) as f32;
        let mut m = f32::INFINITY;
        for &(tx, ty) in &tcoords {
            let d = ((ix - tx).powi(2) + (iy - ty).powi(2)).sqrt();
            if d < m {
                m = d;
            }
        }
        if m.is_finite() {
            m
        } else {
            0.0
        }
    };
    for &t in tree {
        let ti = t as usize;
        if dist[ti] > 0.0 {
            dist[ti] = 0.0;
            parent[ti] = -2;
            heap.push(HeapItem { f: h(t), node: t });
        }
    }
    let dirs: [(isize, isize, f32); 8] = [
        (1, 0, 1.0),
        (-1, 0, 1.0),
        (0, 1, 1.0),
        (0, -1, 1.0),
        (1, 1, 1.4142135),
        (1, -1, 1.4142135),
        (-1, 1, 1.4142135),
        (-1, -1, 1.4142135),
    ];
    while let Some(HeapItem { f: _, node }) = heap.pop() {
        let u = node as usize;
        let l = g.layer_of(node);
        let pos = g.pos_of(node);
        let ix = pos % g.nx;
        let iy = pos / g.nx;
        // stale entry check omitted (closed via parent? we use dist and a closed set below)
        if target_set.contains(&node) {
            // reconstruct
            let mut path = Vec::new();
            let mut cur = node as i32;
            while cur >= 0 {
                let c = cur as u32;
                path.push(c);
                let p = parent[c as usize];
                if p == -2 {
                    break;
                }
                cur = p;
            }
            path.reverse();
            return Some(path);
        }
        let dcur = dist[u];
        // moves on same layer
        let passable = |n: u32| -> bool {
            let nl = g.layer_of(n) as usize;
            let np = g.pos_of(n) as usize;
            (g.blocked[nl][np] & !bit) == 0
        };
        for &(dx, dy, cost) in &dirs {
            let nx = ix as isize + dx;
            let ny = iy as isize + dy;
            if nx < 0 || ny < 0 || nx >= g.nx as isize || ny >= g.ny as isize {
                continue;
            }
            let (ux, uy) = (nx as usize, ny as usize);
            let np = g.pos(ux, uy);
            let v = g.node(l, ux, uy);
            let allow = target_set.contains(&v);
            if !allow {
                if (g.blocked[l][np] & !bit) != 0 {
                    continue;
                }
                if dx != 0 && dy != 0 {
                    // no corner cutting
                    if (g.blocked[l][g.pos((ix as isize + dx) as usize, iy)] & !bit) != 0 {
                        continue;
                    }
                    if (g.blocked[l][g.pos(ix, (iy as isize + dy) as usize)] & !bit) != 0 {
                        continue;
                    }
                }
            }
            let nd = dcur + cost;
            let vi = v as usize;
            if nd + 1e-6 < dist[vi] {
                dist[vi] = nd;
                parent[vi] = node as i32;
                heap.push(HeapItem { f: nd + h(v), node: v });
            }
        }
        // layer switch via
        let other = 1 - l;
        let op = pos;
        if (g.blocked[other][op] & !bit) == 0
            && (g.via_blocked[0][op] & !bit) == 0
            && (g.via_blocked[1][op] & !bit) == 0
            && (g.blocked[l][op] & !bit) == 0
        {
            let v = g.node(other, ix, iy);
            let nd = dcur + 2.0;
            let vi = v as usize;
            if nd + 1e-6 < dist[vi] {
                dist[vi] = nd;
                parent[vi] = node as i32;
                heap.push(HeapItem { f: nd + h(v), node: v });
            }
        }
        let _ = passable;
    }
    None
}

fn simplify(poly: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    if poly.len() <= 2 {
        return poly;
    }
    let mut out = vec![poly[0]];
    for i in 1..poly.len() - 1 {
        let a = *out.last().unwrap();
        let b = poly[i];
        let c = poly[i + 1];
        let cross = (b.0 - a.0) * (c.1 - b.1) - (b.1 - a.1) * (c.0 - b.0);
        let dot = (b.0 - a.0) * (c.0 - b.0) + (b.1 - a.1) * (c.1 - b.1);
        if cross.abs() > 1e-9 || dot < 0.0 {
            out.push(b);
        }
    }
    out.push(*poly.last().unwrap());
    out
}

fn find_blockers(
    g: &Grid,
    tree: &[u32],
    target: &[u32],
    target_set: &HashSet<u32>,
    bit: u128,
) -> Option<Vec<u128>> {
    let n2 = g.nx * g.ny;
    let total = n2 * 2;
    let mut dist = vec![f32::INFINITY; total];
    let mut parent = vec![-1i32; total];
    let mut obst: Vec<u128> = vec![0; total];
    let mut heap: BinaryHeap<HeapItem> = BinaryHeap::new();
    let tcoords: Vec<(f32, f32)> = target
        .iter()
        .map(|&n| {
            let p = g.pos_of(n);
            ((p % g.nx) as f32, (p / g.nx) as f32)
        })
        .collect();
    let h = |node: u32| -> f32 {
        let p = g.pos_of(node);
        let ix = (p % g.nx) as f32;
        let iy = (p / g.nx) as f32;
        let mut m = f32::INFINITY;
        for &(tx, ty) in &tcoords {
            let d = ((ix - tx).powi(2) + (iy - ty).powi(2)).sqrt();
            if d < m {
                m = d;
            }
        }
        if m.is_finite() { m } else { 0.0 }
    };
    for &t in tree {
        let ti = t as usize;
        if dist[ti] > 0.0 {
            dist[ti] = 0.0;
            parent[ti] = -2;
            heap.push(HeapItem { f: h(t), node: t });
        }
    }
    let dirs: [(isize, isize, f32); 8] = [
        (1, 0, 1.0), (-1, 0, 1.0), (0, 1, 1.0), (0, -1, 1.0),
        (1, 1, 1.4142135), (1, -1, 1.4142135), (-1, 1, 1.4142135), (-1, -1, 1.4142135),
    ];
    let mut found: Option<u32> = None;
    while let Some(HeapItem { f: _, node }) = heap.pop() {
        let u = node as usize;
        if target_set.contains(&node) {
            found = Some(node);
            break;
        }
        let l = g.layer_of(node);
        let pos = g.pos_of(node);
        let ix = pos % g.nx;
        let iy = pos / g.nx;
        let dcur = dist[u];
        for &(dx, dy, cost) in &dirs {
            let nx = ix as isize + dx;
            let ny = iy as isize + dy;
            if nx < 0 || ny < 0 || nx >= g.nx as isize || ny >= g.ny as isize {
                continue;
            }
            let (ux, uy) = (nx as usize, ny as usize);
            let np = g.pos(ux, uy);
            let v = g.node(l, ux, uy);
            let vi = v as usize;
            let allow_t = target_set.contains(&v);
            if !allow_t {
                let bm = g.blocked[l][np];
                if bm & ALWAYS != 0 {
                    continue;
                }
                if dx != 0 && dy != 0 {
                    let bx = g.pos((ix as isize + dx) as usize, iy);
                    let by = g.pos(ix, (iy as isize + dy) as usize);
                    if (g.blocked[l][bx] & ALWAYS) != 0 || (g.blocked[l][by] & ALWAYS) != 0 {
                        continue;
                    }
                }
            }
            let mut fm = g.blocked[l][np] & !bit & !ALWAYS;
            if dx != 0 && dy != 0 {
                let bx = g.pos((ix as isize + dx) as usize, iy);
                let by = g.pos(ix, (iy as isize + dy) as usize);
                fm |= g.blocked[l][bx] & !bit & !ALWAYS;
                fm |= g.blocked[l][by] & !bit & !ALWAYS;
            }
            let om = obst[u] | fm;
            let foreign = fm.count_ones() as f32;
            let nd = dcur + cost * (1.0 + 40.0 * foreign);
            if nd + 1e-6 < dist[vi] {
                dist[vi] = nd;
                obst[vi] = om;
                parent[vi] = node as i32;
                heap.push(HeapItem { f: nd + h(v), node: v });
            }
        }
        // soft via
        let other = 1 - l;
        if (g.blocked[other][pos] & ALWAYS) == 0
            && (g.via_blocked[0][pos] & (ALWAYS | HOLE_CLEAR)) == 0
            && (g.via_blocked[1][pos] & (ALWAYS | HOLE_CLEAR)) == 0
            && (g.blocked[other][pos] & bit) == 0
        {
            let v = g.node(other, ix, iy);
            let vi = v as usize;
            let fm = g.blocked[other][pos] & !bit & !ALWAYS;
            let foreign = fm.count_ones() as f32;
            let nd = dcur + 8.0 + 40.0 * foreign;
            if nd + 1e-6 < dist[vi] {
                dist[vi] = nd;
                obst[vi] = obst[u] | fm;
                parent[vi] = node as i32;
                heap.push(HeapItem { f: nd + h(v), node: v });
            }
        }
    }
    let end = found?;
    let mut m = obst[end as usize];
    let mut bits: Vec<u128> = Vec::new();
    while m != 0 {
        let b = m & m.wrapping_neg();
        bits.push(b);
        m &= m - 1;
    }
    Some(bits)
}

fn route_attempt(data: &BoardData, net_names: &[String], order: &[String]) -> Result<(Vec<SegmentOp>, usize, Vec<String>, HashMap<String, Vec<String>>), String> {
    let mut net_bit: HashMap<String, u128> = HashMap::new();
    if net_names.len() > 126 {
        return Err(format!("autoroute: too many nets ({})", net_names.len()));
    }
    for (i, n) in net_names.iter().enumerate() {
        net_bit.insert(n.clone(), 1u128 << i);
    }
    let mut g = build_grid(data, &net_bit)?;

    // group pads by net
    let mut pads_by_net: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, p) in data.pads.iter().enumerate() {
        if !p.net.is_empty() {
            pads_by_net.entry(p.net.clone()).or_default().push(i);
        }
    }
    let (stub_ops, stub_tips) = escape_stubs(data, &mut g, &net_bit, &pads_by_net);
    let mut ops: Vec<SegmentOp> = stub_ops;
    let mut failed: Vec<String> = Vec::new();
    let mut failed_blockers: HashMap<String, Vec<String>> = HashMap::new();
    let mut bit_to_net: HashMap<u128, String> = HashMap::new();
    for (n, b) in &net_bit {
        bit_to_net.insert(*b, n.clone());
    }
    let mut routed_nets = 0usize;

    for net in order {
        let Some(plist) = pads_by_net.get(net) else { continue };
        if plist.len() < 2 {
            routed_nets += 1;
            continue;
        }
        let bit = net_bit[net];
        let mut terms: Vec<(Vec<u32>, bool)> = Vec::new();
        let mut term_pad: Vec<usize> = plist.clone();
        for &pi in plist {
            let p = &data.pads[pi];
            let cells = if let Some(t) = stub_tips.get(&pi) { t.clone() } else { pad_cells(&g, p, bit) };
            if cells.is_empty() {
                // pad has no accessible interior cell; try neighbors inside bbox
                terms.push((cells, false));
            } else {
                terms.push((cells, true));
            }
        }
        let mut tree: Vec<u32> = Vec::new();
        let mut in_tree: HashSet<u32> = HashSet::new();
        let mut ok = true;
        for c in &terms[0].0 {
            if in_tree.insert(*c) {
                tree.push(*c);
            }
        }
        // if root pad has no cells -> try any other pad with cells as root
        if tree.is_empty() {
            if let Some(pos) = terms.iter().position(|t| !t.0.is_empty()) {
                terms.swap(0, pos);
                term_pad.swap(0, pos);
                for c in &terms[0].0 {
                    if in_tree.insert(*c) {
                        tree.push(*c);
                    }
                }
            }
        }
        if tree.is_empty() {
            if std::env::var("SCULTA_PCB_ROUTE_DEBUG").is_ok() {
                for (k, &pi) in plist.iter().enumerate() {
                    let pd = &data.pads[pi];
                    eprintln!("DEBUG root-empty net={} pad={}.{} cells={}", net, pd.reference, pd.num, terms[k].0.len());
                }
            }
            failed.push(net.clone());
            continue;
        }
        // order remaining terminals nearest-first
        let mut pending: Vec<usize> = (1..terms.len()).collect();
        while !pending.is_empty() {
            // pick pending terminal whose centroid is nearest to tree bbox center
            let (mut txsum, mut tysum, mut cnt) = (0.0f64, 0.0f64, 0usize);
            for &t in &tree {
                let p = g.pos_of(t);
                let (x, y) = g.xy(p % g.nx, p / g.nx);
                txsum += x;
                tysum += y;
                cnt += 1;
            }
            let (tcx, tcy) = (txsum / cnt.max(1) as f64, tysum / cnt.max(1) as f64);
            let mut best_k = 0usize;
            let mut best_d = f64::INFINITY;
            for (k, &ti) in pending.iter().enumerate() {
                if terms[ti].0.is_empty() {
                    continue;
                }
                let mut sum = 0.0f64;
                let mut n = 0usize;
                for &c in &terms[ti].0 {
                    let p = g.pos_of(c);
                    let (x, y) = g.xy(p % g.nx, p / g.nx);
                    sum += ((x - tcx).powi(2) + (y - tcy).powi(2)).sqrt();
                    n += 1;
                }
                let d = sum / n.max(1) as f64;
                if d < best_d {
                    best_d = d;
                    best_k = k;
                }
            }
            let ti = pending.remove(best_k);
            let target = &terms[ti].0;
            if target.is_empty() {
                if std::env::var("SCULTA_PCB_ROUTE_DEBUG").is_ok() {
                    let pd = &data.pads[term_pad[ti]];
                    eprintln!("DEBUG empty-target net={} pad={}.{}", net, pd.reference, pd.num);
                }
                ok = false;
                break;
            }
            let target_set: HashSet<u32> = target.iter().copied().collect();
            let Some(path) = astar(&g, &tree, target, &target_set, bit) else {
                // soft search to identify nets whose copper boxes this terminal in
                if let Some(bits) = find_blockers(&g, &tree, target, &target_set, bit) {
                    let mut bl: Vec<String> = Vec::new();
                    for b in bits {
                        if let Some(n) = bit_to_net.get(&b) {
                            if n != net && !bl.contains(n) {
                                bl.push(n.clone());
                            }
                        }
                    }
                    failed_blockers.insert(net.clone(), bl);
                }
                if std::env::var("SCULTA_PCB_ROUTE_DEBUG").is_ok() {
                    let pd = &data.pads[term_pad[ti]];
                    let sh = &pd.shape;
                    eprintln!("DEBUG astar-fail net={} pad={}.{} shape={} tree={} target={}", net, pd.reference, pd.num, format!("{:?}", sh).chars().take(80).collect::<String>(), tree.len(), target.len());
                }
                ok = false;
                break;
            };
            // emit copper for path
            emit_path(&mut g, &mut ops, net, &path, bit)?;
            for c in &path {
                if in_tree.insert(*c) {
                    tree.push(*c);
                }
            }
            // all cells of the reached pad are now connected via pad copper
            for c in target {
                if in_tree.insert(*c) {
                    tree.push(*c);
                }
            }
        }
        if ok {
            routed_nets += 1;
        } else {
            failed.push(net.clone());
        }
    }
    Ok((ops, routed_nets, failed, failed_blockers))
}

#[derive(Debug, Clone)]
enum SegmentOp {
    Track { net: String, layer: String, x1: f64, y1: f64, x2: f64, y2: f64, width: f64 },
    Via { net: String, x: f64, y: f64 },
}

fn emit_path(g: &mut Grid, ops: &mut Vec<SegmentOp>, net: &str, path: &[u32], bit: u128) -> Result<(), String> {
    if path.is_empty() {
        return Ok(());
    }
    let m = g.meta();
    let mut cur_layer = g.layer_of(path[0]);
    let mut poly: Vec<(f64, f64)> = Vec::new();
    {
        let p = g.pos_of(path[0]);
        poly.push(g.xy(p % g.nx, p / g.nx));
    }
    let flush = |g: &mut Grid, ops: &mut Vec<SegmentOp>, poly: &mut Vec<(f64, f64)>, layer: usize| {
        if poly.len() >= 2 {
            let simp = simplify(std::mem::take(poly));
            let lname = if layer == 0 { "F.Cu" } else { "B.Cu" };
            for w in simp.windows(2) {
                let a = w[0];
                let b = w[1];
                if ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt() > 1e-6 {
                    ops.push(SegmentOp::Track {
                        net: net.to_string(),
                        layer: lname.to_string(),
                        x1: a.0,
                        y1: a.1,
                        x2: b.0,
                        y2: b.1,
                        width: TRACK_W,
                    });
                    mark_seg(
                        &m,
                        &mut g.blocked,
                        layer,
                        a.0,
                        a.1,
                        b.0,
                        b.1,
                        TRACK_W / 2.0 + CLEARANCE + TRACK_W / 2.0 + SAFETY,
                        bit,
                    );
                    mark_seg(
                        &m,
                        &mut g.via_blocked,
                        layer,
                        a.0,
                        a.1,
                        b.0,
                        b.1,
                        TRACK_W / 2.0 + CLEARANCE + VIA_SIZE / 2.0 + SAFETY,
                        bit,
                    );
                }
            }
        }
    };
    for &node in path.iter().skip(1) {
        let l = g.layer_of(node);
        let p = g.pos_of(node);
        let xy = g.xy(p % g.nx, p / g.nx);
        if l != cur_layer {
            flush(g, ops, &mut poly, cur_layer);
            ops.push(SegmentOp::Via { net: net.to_string(), x: xy.0, y: xy.1 });
            for ll in 0..2 {
                mark_circle(&m, &mut g.blocked, ll, xy.0, xy.1, VIA_SIZE / 2.0 + CLEARANCE + TRACK_W / 2.0 + SAFETY, bit);
                mark_circle(&m, &mut g.via_blocked, ll, xy.0, xy.1, VIA_SIZE / 2.0 + CLEARANCE + VIA_SIZE / 2.0 + SAFETY, bit);
                mark_circle(&m, &mut g.via_blocked, ll, xy.0, xy.1, VIA_DRILL / 2.0 + 0.25 + VIA_DRILL / 2.0 + SAFETY, HOLE_CLEAR);
            }
            cur_layer = l;
            poly = vec![xy];
        } else {
            poly.push(xy);
        }
    }
    flush(g, ops, &mut poly, cur_layer);
    let _ = board_dummy;
    Ok(())
}

fn board_dummy() {}

fn log_route_attempt(
    log_path: &str,
    tag: &str,
    attempt: usize,
    kind: &str,
    order: &[String],
    routed: usize,
    failed: &[String],
    blockers: &HashMap<String, Vec<String>>,
    ops: usize,
    seconds: f64,
) {
    use std::io::Write;
    let row = serde_json::json!({
        "tag": tag,
        "attempt": attempt,
        "kind": kind,
        "order": order,
        "routed": routed,
        "failed": failed,
        "blockers": blockers,
        "ops": ops,
        "seconds": (seconds * 1e6).round() / 1e6,
    });
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(f, "{}", row);
    }
}

pub fn autoroute(board: &mut Board) -> Result<RouteResult, String> {
    let t0 = Instant::now();
    let original = board.to_text();
    let data = geom::extract(board);
    let mut net_names: Vec<String> = data.pads.iter().map(|p| p.net.clone()).filter(|n| !n.is_empty()).collect();
    net_names.sort();
    net_names.dedup();
    // Nets already fully connected by existing copper (manual edits or a
    // previously routed board kept by route_board_opts) are not re-routed.
    let complete = crate::drc::connected_nets(&data);
    net_names.retain(|n| !complete.contains(n));
    // net HPWL
    let mut hpwl: HashMap<String, f64> = HashMap::new();
    for n in &net_names {
        let pts: Vec<(f64, f64)> = data.pads.iter().filter(|p| &p.net == n).map(|p| (p.shape.x, p.shape.y)).collect();
        let span = if pts.is_empty() {
            0.0
        } else {
            let (minx, maxx) = pts.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), p| (a.min(p.0), b.max(p.0)));
            let (miny, maxy) = pts.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), p| (a.min(p.1), b.max(p.1)));
            (maxx - minx) + (maxy - miny)
        };
        hpwl.insert(n.clone(), span);
    }
    let mut random_orders: Vec<Vec<String>> = Vec::new();
    let mut seed: u64 = 0x9e3779b97f4a7c15;
    for _ in 0..8 {
        let mut o = net_names.clone();
        let n = o.len();
        for i in (1..n).rev() {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let j = ((seed >> 33) as usize) % (i + 1);
            o.swap(i, j);
        }
        random_orders.push(o);
    }
    let mut o1 = net_names.clone();
    o1.sort_by(|a, b| hpwl[a].partial_cmp(&hpwl[b]).unwrap_or(Ordering::Equal).then_with(|| a.cmp(b)));
    let mut o2 = net_names.clone();
    o2.sort_by(|a, b| {
        let pa = data.pads.iter().filter(|p| &p.net == a).count();
        let pb = data.pads.iter().filter(|p| &p.net == b).count();
        pa.cmp(&pb).then_with(|| hpwl[a].partial_cmp(&hpwl[b]).unwrap_or(Ordering::Equal))
    });
    let mut o3 = net_names.clone();
    o3.sort_by(|a, b| {
        let pa = data.pads.iter().filter(|p| &p.net == a).count();
        let pb = data.pads.iter().filter(|p| &p.net == b).count();
        pb.cmp(&pa).then_with(|| hpwl[a].partial_cmp(&hpwl[b]).unwrap_or(Ordering::Equal))
    });
    let mut o4 = net_names.clone();
    o4.sort_by(|a, b| hpwl[b].partial_cmp(&hpwl[a]).unwrap_or(Ordering::Equal).then_with(|| a.cmp(b)));
    let mut queue: VecDeque<Vec<String>> = VecDeque::new();
    queue.push_back(o1);
    queue.push_back(o2);
    queue.push_back(o3);
    queue.push_back(o4);
    for o in random_orders {
        queue.push_back(o);
    }
    if let Ok(pref) = std::env::var("SCULTA_PCB_ROUTE_PRIORITY") {
        let mut head: Vec<String> = Vec::new();
        for n in pref.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            if net_names.contains(&n) && !head.contains(&n) {
                head.push(n);
            }
        }
        let mut o: Vec<String> = head;
        for n in &net_names {
            if !o.contains(n) {
                o.push(n.clone());
            }
        }
        queue.push_front(o);
    }
    let mut net_pad_count: HashMap<String, usize> = HashMap::new();
    for p in &data.pads {
        if !p.net.is_empty() {
            *net_pad_count.entry(p.net.clone()).or_insert(0) += 1;
        }
    }
    let failed_weight = |f: &[String]| -> usize {
        f.iter().map(|n| net_pad_count.get(n).copied().unwrap_or(1).saturating_sub(1).max(1)).sum()
    };
    let mut seen_orders: HashSet<String> = HashSet::new();
    let mut expanded: HashSet<String> = HashSet::new();
    let mut best_ops: Option<Vec<SegmentOp>> = None;
    let mut best_failed: Vec<String> = net_names.clone();
    let mut best_fweight = failed_weight(&best_failed);
    let mut best_routed = 0usize;
    let mut best_order: Vec<String> = Vec::new();
    let budget = std::env::var("SCULTA_PCB_ROUTE_ATTEMPTS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(256)
        .max(1);
    let log_path = std::env::var("SCULTA_PCB_ROUTE_LOG").ok().filter(|s| !s.is_empty());
    let log_tag = std::env::var("SCULTA_PCB_ROUTE_TAG").unwrap_or_default();
    let mut used = 0usize;
    loop {
        while let Some(order) = queue.pop_front() {
            if used >= budget {
                break;
            }
            let key = order.join("\u{1}");
            if !seen_orders.insert(key) {
                continue;
            }
            used += 1;
            let cur = Board::parse(&original)?;
            let data = geom::extract(&cur);
            let ta = Instant::now();
            let (mut ops, mut routed, mut failed, mut blockers) = route_attempt(&data, &net_names, &order)?;
            if let Some(lp) = &log_path {
                log_route_attempt(lp, &log_tag, used, "queue", &order, routed, &failed, &blockers, ops.len(), ta.elapsed().as_secs_f64());
            }
            let score = (failed_weight(&failed), failed.len(), ops.len());
            let cur_score = (best_fweight, best_failed.len(), best_ops.as_ref().map(|v| v.len()).unwrap_or(usize::MAX));
            if best_ops.is_none() || score < cur_score {
                best_ops = Some(ops.clone());
                best_failed = failed.clone();
                best_fweight = score.0;
                best_routed = routed;
                best_order = order.clone();
            }
            // guided rip-up chain: route the failed net first, then the nets
            // whose copper currently boxes it in.
            let mut chain_order = order.clone();
            for _ in 0..8 {
                if failed.is_empty() || used >= budget {
                    break;
                }
                let Some(f) = failed.first().cloned() else { break };
                let Some(bl) = blockers.get(&f) else { break };
                let mut head: Vec<String> = vec![f.clone()];
                for b in bl {
                    if !head.contains(b) && net_names.contains(b) {
                        head.push(b.clone());
                    }
                }
                if head.len() <= 1 {
                    break;
                }
                let mut cand: Vec<String> = head.clone();
                for n in &chain_order {
                    if !head.contains(n) {
                        cand.push(n.clone());
                    }
                }
                let k = cand.join("\u{1}");
                if !seen_orders.insert(k) {
                    break;
                }
                used += 1;
                let ta = Instant::now();
                let (o2, r2, f2, b2) = route_attempt(&data, &net_names, &cand)?;
                if let Some(lp) = &log_path {
                    log_route_attempt(lp, &log_tag, used, "chain", &cand, r2, &f2, &b2, o2.len(), ta.elapsed().as_secs_f64());
                }
                let sc2 = (failed_weight(&f2), f2.len(), o2.len());
                let cur2 = (best_fweight, best_failed.len(), best_ops.as_ref().map(|v| v.len()).unwrap_or(usize::MAX));
                if best_ops.is_none() || sc2 < cur2 {
                    best_ops = Some(o2.clone());
                    best_failed = f2.clone();
                    best_fweight = sc2.0;
                    best_routed = r2;
                    best_order = cand.clone();
                }
                chain_order = cand;
                failed = f2;
                blockers = b2;
            }
            if best_failed.is_empty() || used >= budget {
                break;
            }
        }
        if best_failed.is_empty() || used >= budget {
            break;
        }
        let key = best_order.join("\u{1}");
        if !expanded.insert(key) {
            // fall back to another shuffled order if we can still afford it
            let mut o = net_names.clone();
            let n = o.len();
            for i in (1..n).rev() {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let j = ((seed >> 33) as usize) % (i + 1);
                o.swap(i, j);
            }
            let k = o.join("\u{1}");
            if seen_orders.contains(&k) {
                break;
            }
            queue.push_back(o);
            continue;
        }
        // neighborhood: move each failed net to every position of the best order
        for f in &best_failed {
            let mut rest = best_order.clone();
            rest.retain(|x| x != f);
            let orig_pos = best_order.iter().position(|x| x == f).unwrap_or(0);
            for pos in 0..=rest.len() {
                if pos == orig_pos {
                    continue;
                }
                let mut cand = rest.clone();
                cand.insert(pos, f.clone());
                let k = cand.join("\u{1}");
                if !seen_orders.contains(&k) {
                    queue.push_back(cand);
                }
            }
        }
    }
    let ops = best_ops.unwrap_or_default();
    // apply to board
    for op in &ops {
        match op {
            SegmentOp::Track { net, layer, x1, y1, x2, y2, width } => {
                board.track_add(net, *x1, *y1, *x2, *y2, *width, layer);
            }
            SegmentOp::Via { net, x, y } => {
                board.via_add(net, *x, *y, VIA_SIZE, VIA_DRILL);
            }
        }
    }
    let total_nets = net_names.len();
    let _ = total_nets;
    if let Some(lp) = &log_path {
        use std::io::Write;
        let row = serde_json::json!({
            "tag": log_tag,
            "result": true,
            "used": used,
            "unrouted": best_failed.len(),
            "nets_failed": best_failed,
            "best_order": best_order,
            "net_count": total_nets,
            "seconds": (t0.elapsed().as_secs_f64() * 1e6).round() / 1e6,
        });
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(lp) {
            let _ = writeln!(f, "{}", row);
        }
    }
    Ok(RouteResult {
        routed: best_routed,
        unrouted: best_failed.len(),
        nets_failed: best_failed,
        seconds: t0.elapsed().as_secs_f64(),
    })
}
