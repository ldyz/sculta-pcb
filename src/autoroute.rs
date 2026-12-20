//! Native grid autorouter (any even copper layer count: 2/4/6/8...): 0.1 mm
//! grid, A* with 8-neighbour moves + through vias, multi-terminal nets, dynamic
//! obstacle masks, multiple routing orders. Replaces the external Freerouting
//! process.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};
use std::time::Instant;

use crate::geom::{self, BoardData, Shape};
use crate::kicad_pcb::Board;

const PITCH: f64 = 0.1;
const TRACK_W: f64 = 0.15;
const VIA_SIZE: f64 = 0.5;
const VIA_DRILL: f64 = 0.3;
const CLEARANCE: f64 = 0.15;
const EDGE_CLEARANCE: f64 = 0.5;
const SAFETY: f64 = 0.0;
// Multiplier on track step cost for inner copper layers. Outer layers stay
// cheapest so the router only dives through inner planes when the detour on
// the outer layers would be much longer, keeping plane pours mostly solid.
const INNER_LAYER_COST: f32 = 1.1;
fn inner_layer_cost() -> f32 {
    use std::sync::OnceLock;
    static C: OnceLock<f32> = OnceLock::new();
    *C.get_or_init(|| {
        std::env::var("SCULTA_PCB_INNER_COST")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| *v > 0.0 && v.is_finite())
            .unwrap_or(INNER_LAYER_COST)
    })
}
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
    // Copper layer names in board stack order (F.Cu, In1.Cu, ..., B.Cu).
    layers: Vec<String>,
    blocked: Vec<Vec<u128>>,
    via_blocked: Vec<Vec<u128>>,
    // Cells where a via disk would touch/overlap any pad copper (any layer).
    via_pad: Vec<u8>,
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
    fn nl(&self) -> usize {
        self.layers.len()
    }
    fn layer_idx(&self, name: &str) -> Option<usize> {
        self.layers.iter().position(|l| l == name)
    }
    fn any_via_blocked(&self, pos: usize, mask: u128) -> bool {
        self.via_blocked.iter().any(|v| (v[pos] & mask) != 0)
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

fn mark_pad_flag(g: &Meta, arr: &mut [u8], shape: &Shape, thresh: f64) {
    let bb = shape.bbox();
    let bb = (bb.0 - thresh, bb.1 - thresh, bb.2 + thresh, bb.3 + thresh);
    let Some((ix0, ix1, iy0, iy1)) = cell_bbox(g, bb) else { return };
    let nx = g.nx;
    for iy in iy0..=iy1 {
        for ix in ix0..=ix1 {
            let (x, y) = g.xy(ix, iy);
            if shape.dist_point(x, y) < thresh - 1e-9 {
                arr[iy * nx + ix] = 1;
            }
        }
    }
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
    let mut layers = data.copper_layers.clone();
    if layers.len() < 2 {
        layers = vec!["F.Cu".to_string(), "B.Cu".to_string()];
    }
    let nl = layers.len();
    let mut g = Grid {
        x0,
        y0,
        nx,
        ny,
        layers: layers.clone(),
        blocked: vec![vec![0u128; n]; nl],
        via_blocked: vec![vec![0u128; n]; nl],
        via_pad: vec![0u8; n],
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
                for l in 0..nl {
                    g.blocked[l][p] |= ALWAYS;
                }
            }
            if d < edge_v {
                for l in 0..nl {
                    g.via_blocked[l][p] |= ALWAYS;
                }
            }
        }
    }

    // pads
    for p in &data.pads {
        let bit = net_bit.get(&p.net).copied().unwrap_or(ALWAYS);
        for c in &p.copper {
            let Some(l) = layers.iter().position(|x| x == c) else { continue };
            mark_pad(&m, &mut g.blocked, l, &p.shape, CLEARANCE + TRACK_W / 2.0 + SAFETY, bit);
            mark_pad(&m, &mut g.via_blocked, l, &p.shape, CLEARANCE + VIA_SIZE / 2.0 + SAFETY, bit);
        }
        // Strongly discourage placing a via on/against pad copper (same net
        // included). A through via spans both layers, so this is layer-independent.
        mark_pad_flag(&m, &mut g.via_pad, &p.shape, VIA_SIZE / 2.0 + 0.01);
    }
    // holes of plated pads (drill) block via placement for every net
    for p in &data.pads {
        if p.drill > 0.0 {
            let r = p.drill / 2.0 + 0.25 + VIA_DRILL / 2.0 + SAFETY;
            for l in 0..nl {
                mark_circle(&m, &mut g.via_blocked, l, p.shape.x, p.shape.y, r, HOLE_CLEAR);
            }
        }
    }
    // existing tracks / vias as obstacles
    for t in &data.tracks {
        let bit = net_bit.get(&t.net).copied().unwrap_or(ALWAYS);
        let Some(l) = layers.iter().position(|x| x == &t.layer) else { continue };
        mark_seg(&m, &mut g.blocked, l, t.x1, t.y1, t.x2, t.y2, t.width / 2.0 + CLEARANCE + TRACK_W / 2.0 + SAFETY, bit);
        mark_seg(&m, &mut g.via_blocked, l, t.x1, t.y1, t.x2, t.y2, t.width / 2.0 + CLEARANCE + VIA_SIZE / 2.0 + SAFETY, bit);
    }
    for v in &data.vias {
        let bit = net_bit.get(&v.net).copied().unwrap_or(ALWAYS);
        for l in 0..nl {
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
        if z.layers.is_empty()
            || z.layers.iter().any(|l| l == "*.Cu" || l == "F&B.Cu")
        {
            ls.extend(0..nl);
        } else {
            for l in &z.layers {
                if let Some(li) = layers.iter().position(|x| x == l) {
                    if !ls.contains(&li) {
                        ls.push(li);
                    }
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
        let Some(l) = g.layers.iter().position(|x| x == c) else { continue };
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
        let Some(l) = g.layers.iter().position(|x| x == &p.copper[0]) else { continue };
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
            let base_target = match (dx, dy) {
                (1, 0) | (0, 1) => ext_hi + margin,
                _ => ext_lo - margin,
            };
            // Connector rows (USB-C etc.) need long parallel escape lanes so
            // the inner pins can get past coarse obstacles on the far side
            // (e.g. a bottom-side IC) before they need to turn or drop a via.
            let extras: &[f64] = if p.reference.starts_with('J') { &[3.0, 0.0] } else if p.reference == "U1" { &[0.0] } else { &[0.0] };
            let mut dir_best: Option<(usize, i64, usize, usize, usize, isize, isize)> = None;
            for &extra in extras {
                let target = match (dx, dy) {
                    (1, 0) | (0, 1) => base_target + extra,
                    _ => base_target - extra,
                };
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
                let mut ray_best: Option<(usize, i64, usize, usize, usize, isize, isize)> = None;
                for (line_key, (sx, sy)) in lines {
                    let start_along = if dx != 0 { g.x0 + sx as f64 * PITCH } else { g.y0 + sy as f64 * PITCH };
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
                    let better = match ray_best {
                        None => true,
                        Some(b) => (cand.0, cand.1, cand.2) < (b.0, b.1, b.2),
                    };
                    if better {
                        ray_best = Some(cand);
                    }
                }
                if ray_best.is_some() {
                    dir_best = ray_best;
                    break;
                }
            }
            if let Some(cand) = dir_best {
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
        let lname = g.layers[l].clone();
        ops.push(SegmentOp::Track { net: p.net.clone(), layer: lname, x1, y1, x2, y2, width: TRACK_W });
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
    let nl = g.nl();
    let total = n2 * nl;
    let mut dist = vec![f32::INFINITY; total];
    let mut parent = vec![-1i32; total];
    let mut heap: BinaryHeap<HeapItem> = BinaryHeap::new();
    // heuristic: Euclidean distance to the target cells' bounding box.
    // Admissible (the box contains every target cell) and O(1) regardless of
    // how many copper cells the target pad has.
    let mut tminx = f32::INFINITY;
    let mut tmaxx = f32::NEG_INFINITY;
    let mut tminy = f32::INFINITY;
    let mut tmaxy = f32::NEG_INFINITY;
    for &n in target {
        let p = g.pos_of(n);
        let ix = (p % g.nx) as f32;
        let iy = (p / g.nx) as f32;
        tminx = tminx.min(ix);
        tmaxx = tmaxx.max(ix);
        tminy = tminy.min(iy);
        tmaxy = tmaxy.max(iy);
    }
    let h = |node: u32| -> f32 {
        let p = g.pos_of(node);
        let ix = (p % g.nx) as f32;
        let iy = (p / g.nx) as f32;
        let dx = if ix < tminx { tminx - ix } else if ix > tmaxx { ix - tmaxx } else { 0.0 };
        let dy = if iy < tminy { tminy - iy } else if iy > tmaxy { iy - tmaxy } else { 0.0 };
        (dx * dx + dy * dy).sqrt()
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
        let layer_cost = if l == 0 || l + 1 == nl { 1.0 } else { inner_layer_cost() };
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
            let nd = dcur + cost * layer_cost;
            let vi = v as usize;
            if nd + 1e-6 < dist[vi] {
                dist[vi] = nd;
                parent[vi] = node as i32;
                heap.push(HeapItem { f: nd + h(v), node: v });
            }
        }
        // layer switch via (through via reaches every other copper layer)
        let op = pos;
        if (g.blocked[l][op] & !bit) == 0
            && !g.any_via_blocked(op, !bit)
        {
            let pad_pen = if g.via_pad[op] != 0 { 2000.0 } else { 0.0 };
            for other in 0..nl {
                if other == l {
                    continue;
                }
                if (g.blocked[other][op] & !bit) != 0 {
                    continue;
                }
                let v = g.node(other, ix, iy);
                let nd = dcur + 2.0 + pad_pen;
                let vi = v as usize;
                if nd + 1e-6 < dist[vi] {
                    dist[vi] = nd;
                    parent[vi] = node as i32;
                    heap.push(HeapItem { f: nd + h(v), node: v });
                }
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

fn cell_node(g: &Grid, l: usize, x: isize, y: isize) -> Option<u32> {
    if x < 0 || y < 0 || x as usize >= g.nx || y as usize >= g.ny {
        return None;
    }
    Some(g.node(l, x as usize, y as usize))
}

/// Check that a single grid step (8-neighbour) is legal for `bit`.
fn grid_step_ok(g: &Grid, l: usize, fx: isize, fy: isize, tx: isize, ty: isize, bit: u128) -> bool {
    let Some(n) = cell_node(g, l, tx, ty) else { return false };
    let pos = g.pos_of(n) as usize;
    if (g.blocked[l][pos] & !bit) != 0 {
        return false;
    }
    if tx != fx && ty != fy {
        let Some(a) = cell_node(g, l, tx, fy) else { return false };
        let Some(b) = cell_node(g, l, fx, ty) else { return false };
        if (g.blocked[l][g.pos_of(a) as usize] & !bit) != 0
            || (g.blocked[l][g.pos_of(b) as usize] & !bit) != 0
        {
            return false;
        }
    }
    true
}

/// Build the canonical floor-plan of a monotone run between two cells: all
/// diagonal steps first, then the remaining straight run (or the reverse).
fn canonical_run(
    g: &Grid,
    l: usize,
    x0: isize,
    y0: isize,
    x1: isize,
    y1: isize,
    diag_first: bool,
    bit: u128,
) -> Option<Vec<u32>> {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let sx = dx.signum();
    let sy = dy.signum();
    let adx = dx.abs();
    let ady = dy.abs();
    let diag = adx.min(ady);
    let rem = adx.max(ady) - diag;
    let mut seq: Vec<(isize, isize)> = Vec::with_capacity((diag + rem) as usize);
    if diag_first {
        for _ in 0..diag {
            seq.push((sx, sy));
        }
        for _ in 0..rem {
            if adx > ady { seq.push((sx, 0)); } else { seq.push((0, sy)); }
        }
    } else {
        for _ in 0..rem {
            if adx > ady { seq.push((sx, 0)); } else { seq.push((0, sy)); }
        }
        for _ in 0..diag {
            seq.push((sx, sy));
        }
    }
    let mut out = vec![g.node(l, x0 as usize, y0 as usize)];
    let (mut cx, mut cy) = (x0, y0);
    for (dx, dy) in seq {
        let nx = cx + dx;
        let ny = cy + dy;
        if !grid_step_ok(g, l, cx, cy, nx, ny, bit) {
            return None;
        }
        out.push(cell_node(g, l, nx, ny)?);
        cx = nx;
        cy = ny;
    }
    if cx != x1 || cy != y1 {
        return None;
    }
    Some(out)
}

fn clean_layer(g: &Grid, nodes: &[u32], bit: u128) -> Vec<u32> {
    if nodes.len() <= 2 {
        return nodes.to_vec();
    }
    let l = g.layer_of(nodes[0]);
    fn rec(g: &Grid, l: usize, nodes: &[u32], bit: u128) -> Vec<u32> {
        let n = nodes.len();
        if n <= 2 {
            return nodes.to_vec();
        }
        let p0 = g.pos_of(nodes[0]);
        let (x0, y0) = ((p0 % g.nx) as isize, (p0 / g.nx) as isize);
        let mut sx = 0i8;
        let mut sy = 0i8;
        let mut monotone = true;
        for w in nodes.windows(2) {
            let pa = g.pos_of(w[0]);
            let pb = g.pos_of(w[1]);
            let dx = (pb % g.nx) as isize - (pa % g.nx) as isize;
            let dy = (pb / g.nx) as isize - (pa / g.nx) as isize;
            if dx > 0 {
                if sx < 0 { monotone = false; break; }
                sx = 1;
            } else if dx < 0 {
                if sx > 0 { monotone = false; break; }
                sx = -1;
            }
            if dy > 0 {
                if sy < 0 { monotone = false; break; }
                sy = 1;
            } else if dy < 0 {
                if sy > 0 { monotone = false; break; }
                sy = -1;
            }
        }
        if monotone {
            let pl = g.pos_of(*nodes.last().unwrap());
            let (x1, y1) = ((pl % g.nx) as isize, (pl / g.nx) as isize);
            for diag_first in [true, false] {
                if let Some(cand) = canonical_run(g, l, x0, y0, x1, y1, diag_first, bit) {
                    return cand;
                }
            }
        }
        // fall back to splitting the path (keeps obstacle detours intact)
        let mid = n / 2;
        let mut a = rec(g, l, &nodes[..=mid], bit);
        let b = rec(g, l, &nodes[mid..], bit);
        a.pop();
        a.extend(b);
        a
    }
    rec(g, l, nodes, bit)
}

/// Greedy string-pulling on the routing grid. Replaces staircase / wiggly
/// cell-by-cell A* paths with straight axis-aligned or 45-degree segments,
/// checking every traversed cell so the shortcut stays obstacle-free.
fn shortcut_layer(g: &Grid, nodes: &[u32], bit: u128) -> Vec<u32> {
    if nodes.len() <= 2 {
        return nodes.to_vec();
    }
    let l = g.layer_of(nodes[0]);
    let mut last: HashMap<u32, usize> = HashMap::new();
    for (i, &n) in nodes.iter().enumerate() {
        last.insert(n, i);
    }
    let dirs: [(isize, isize); 8] = [
        (1, 0), (-1, 0), (0, 1), (0, -1),
        (1, 1), (1, -1), (-1, 1), (-1, -1),
    ];
    let mut out = vec![nodes[0]];
    let mut i = 0usize;
    let mut prev_dir: Option<(isize, isize)> = None;
    while i + 1 < nodes.len() {
        let p = g.pos_of(nodes[i]);
        let ix = (p % g.nx) as isize;
        let iy = (p / g.nx) as isize;
        let mut best = i + 1;
        let mut best_dir: Option<(isize, isize)> = None;
        for &(dx, dy) in &dirs {
            // Never turn sharper than 90 degrees (which would create an acute
            // angle between the two copper segments at this vertex).
            if let Some((px, py)) = prev_dir {
                if px * dx + py * dy < 0 {
                    continue;
                }
            }
            let mut x = ix + dx;
            let mut y = iy + dy;
            while x >= 0 && y >= 0 && (x as usize) < g.nx && (y as usize) < g.ny {
                let pos = g.pos(x as usize, y as usize);
                if (g.blocked[l][pos] & !bit) != 0 {
                    break;
                }
                if dx != 0 && dy != 0 {
                    // keep the same no-corner-cutting rule as A*
                    let px = g.pos((x - dx) as usize, y as usize);
                    let py = g.pos(x as usize, (y - dy) as usize);
                    if (g.blocked[l][px] & !bit) != 0 || (g.blocked[l][py] & !bit) != 0 {
                        break;
                    }
                }
                let n = g.node(l, x as usize, y as usize);
                if let Some(&j) = last.get(&n) {
                    if j > best {
                        best = j;
                        best_dir = Some((dx, dy));
                    }
                }
                x += dx;
                y += dy;
            }
        }
        if best_dir.is_none() {
            // Fallback: consume the next node; record its direction so later
            // segments can still respect the turn limit.
            let pn = g.pos_of(nodes[best]);
            let nx = (pn % g.nx) as isize;
            let ny = (pn / g.nx) as isize;
            best_dir = Some(((nx - ix).signum(), (ny - iy).signum()));
        }
        out.push(nodes[best]);
        prev_dir = best_dir;
        i = best;
    }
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
    let nl = g.nl();
    let total = n2 * nl;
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
        let layer_cost = if l == 0 || l + 1 == nl { 1.0 } else { inner_layer_cost() };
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
            let nd = dcur + cost * layer_cost * (1.0 + 40.0 * foreign);
            if nd + 1e-6 < dist[vi] {
                dist[vi] = nd;
                obst[vi] = om;
                parent[vi] = node as i32;
                heap.push(HeapItem { f: nd + h(v), node: v });
            }
        }
        // soft via
        if !g.any_via_blocked(pos, ALWAYS | HOLE_CLEAR) {
            for other in 0..nl {
                if other == l {
                    continue;
                }
                if (g.blocked[other][pos] & ALWAYS) != 0
                    || (g.blocked[other][pos] & bit) != 0
                {
                    continue;
                }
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

fn route_attempt(data: &BoardData, net_names: &[String], order: &[String], reserved: &[(String, f64, f64)]) -> Result<(Vec<SegmentOp>, usize, Vec<String>, HashMap<String, Vec<String>>), String> {
    let mut net_bit: HashMap<String, u128> = HashMap::new();
    if net_names.len() > 126 {
        return Err(format!("autoroute: too many nets ({})", net_names.len()));
    }
    for (i, n) in net_names.iter().enumerate() {
        net_bit.insert(n.clone(), 1u128 << i);
    }
    let mut g = build_grid(data, &net_bit)?;
    // Reserved via-landing spots: keep other nets' copper and vias out of a
    // small disk so a later via can land cleanly here. Marking the disk with
    // the owning net's bit is passable only for that net.
    for (rnet, rx, ry) in reserved {
        if let Some(&rbit) = net_bit.get(rnet) {
            let m = g.meta();
            for l in 0..g.nl() {
                mark_circle(&m, &mut g.blocked, l, *rx, *ry, VIA_SIZE / 2.0 + CLEARANCE + TRACK_W / 2.0 + SAFETY, rbit);
                mark_circle(&m, &mut g.via_blocked, l, *rx, *ry, VIA_SIZE / 2.0 + CLEARANCE + VIA_SIZE / 2.0 + SAFETY, rbit);
            }
        }
    }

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

    for (oi, net) in order.iter().enumerate() {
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
            let mut cells = pad_cells(&g, p, bit);
            if let Some(t) = stub_tips.get(&pi) {
                // Keep the escape tip in the terminal set, but also allow the
                // router to connect directly to any cell of the pad copper.
                // Forcing the tip alone made every connection detour out to
                // the stub end and back; unused stubs are pruned by cleanup.
                cells.extend(t.iter().copied());
                cells.sort_unstable();
                cells.dedup();
            }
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
        // order remaining terminals nearest-first (Prim's algorithm on pad
        // centres): always extend the connected cluster by the closest
        // unconnected pad instead of comparing against the tree centroid,
        // which drifts toward the middle of long multi-pin nets and creates
        // long branches.
        let mut term_center: Vec<(f64, f64)> = terms
            .iter()
            .map(|(cells, _)| {
                if cells.is_empty() {
                    return (f64::INFINITY, f64::INFINITY);
                }
                let (mut sx, mut sy) = (0.0f64, 0.0f64);
                for &c in cells {
                    let p = g.pos_of(c);
                    let (x, y) = g.xy(p % g.nx, p / g.nx);
                    sx += x;
                    sy += y;
                }
                (sx / cells.len() as f64, sy / cells.len() as f64)
            })
            .collect();
        let mut tree_centers: Vec<(f64, f64)> = vec![term_center[0]];
        let mut pending: Vec<usize> = (1..terms.len()).collect();
        while !pending.is_empty() {
            let mut best_k = 0usize;
            let mut best_d = f64::INFINITY;
            for (k, &ti) in pending.iter().enumerate() {
                if terms[ti].0.is_empty() {
                    continue;
                }
                let (x, y) = term_center[ti];
                let mut dmin = f64::INFINITY;
                for &(tx, ty) in &tree_centers {
                    let d2 = (x - tx).powi(2) + (y - ty).powi(2);
                    if d2 < dmin {
                        dmin = d2;
                    }
                }
                if dmin < best_d {
                    best_d = dmin;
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
                    let mut blist: Vec<String> = failed_blockers.get(net).cloned().unwrap_or_default();
                    if blist.is_empty() { blist.push("?".into()); }
                    eprintln!("DEBUG astar-fail net={} pad={}.{} shape={} tree={} target={} blockers={:?}", net, pd.reference, pd.num, format!("{:?}", sh).chars().take(80).collect::<String>(), tree.len(), target.len(), blist);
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
            tree_centers.push(term_center[ti]);
        }
        if ok {
            routed_nets += 1;
        } else {
            failed.push(net.clone());
        }
        live_route_frame(
            data,
            &ops,
            &format!("routing {} ({}/{}) {}", net, oi + 1, order.len(), if ok { "ok" } else { "failed" }),
            oi + 1,
            order.len(),
            false,
        );
    }
    Ok((ops, routed_nets, failed, failed_blockers))
}

#[derive(Debug, Clone)]
enum SegmentOp {
    Track { net: String, layer: String, x1: f64, y1: f64, x2: f64, y2: f64, width: f64 },
    Via { net: String, x: f64, y: f64 },
}

fn live_route_frame(data: &BoardData, ops: &[SegmentOp], detail: &str, step: usize, total: usize, done: bool) {
    if !done && !crate::live::can_capture() {
        return;
    }
    let mut d = data.clone();
    for op in ops {
        match op {
            SegmentOp::Track { net, layer, x1, y1, x2, y2, width } => d.tracks.push(crate::geom::Track {
                net: net.clone(),
                layer: layer.clone(),
                x1: *x1,
                y1: *y1,
                x2: *x2,
                y2: *y2,
                width: *width,
            }),
            SegmentOp::Via { net, x, y } => d.vias.push(crate::geom::Via {
                net: net.clone(),
                x: *x,
                y: *y,
                size: VIA_SIZE,
                drill: VIA_DRILL,
            }),
        }
    }
    crate::live::publish(d, "route", detail, step, total, done);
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
            let lname = g.layers[layer].clone();
            for w in simp.windows(2) {
                let a = w[0];
                let b = w[1];
                if ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt() > 1e-6 {
                    ops.push(SegmentOp::Track {
                        net: net.to_string(),
                        layer: lname.clone(),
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
            for ll in 0..g.nl() {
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

/// Copper metrics for a routed solution. Tracks are spliced into unique
/// unit grid edges (per net + layer) before summing, so overlapping segments
/// that the cleanup pass later merges are not double-counted. Dead-end escape
/// stubs that end in bare board space (dropped by cleanup) are also excluded,
/// so the length tracks the real post-cleanup copper.
fn ops_metrics(data: &BoardData, ops: &[SegmentOp]) -> (f64, usize, usize) {
    use std::collections::HashMap as HMap;
    type V = (i32, i32);
    const Q: f64 = 1000.0;
    let q = |x: f64| -> i32 { (x * Q).round() as i32 };
    let copper_layers: Vec<&str> = if data.copper_layers.is_empty() {
        vec!["F.Cu", "B.Cu"]
    } else {
        data.copper_layers.iter().map(|s| s.as_str()).collect()
    };
    let mut net_id: HMap<&str, u32> = HMap::new();
    let mut net_names: Vec<&str> = Vec::new();
    fn get_nid<'a>(
        name: &'a str,
        net_id: &mut HMap<&'a str, u32>,
        net_names: &mut Vec<&'a str>,
    ) -> u32 {
        if let Some(&id) = net_id.get(name) {
            return id;
        }
        let id = net_names.len() as u32;
        net_id.insert(name, id);
        net_names.push(name);
        id
    }
    // edges per group: key = (net_id, layer, a, b) -> (group id, edge idx)
    let mut edge_map: HMap<(u32, u8, V, V), (usize, usize)> = HMap::new();
    let mut groups: Vec<(u32, u8, Vec<(V, V, f64)>)> = Vec::new();
    let mut group_of: HMap<(u32, u8), usize> = HMap::new();
    let mut vias_xy: HashSet<(u32, V)> = HashSet::new();
    let mut via_seen: HashSet<(u32, V)> = HashSet::new();
    let mut vias = 0usize;

    for op in ops {
        match op {
            SegmentOp::Track { net, layer, x1, y1, x2, y2, .. } => {
                let nid = get_nid(net, &mut net_id, &mut net_names);
                let li: u8 = copper_layers
                    .iter()
                    .position(|l| *l == layer.as_str())
                    .unwrap_or(1) as u8;
                let dx = x2 - x1;
                let dy = y2 - y1;
                let seg_len = (dx * dx + dy * dy).sqrt();
                if seg_len < 1e-9 {
                    continue;
                }
                let steps = ((dx.abs().max(dy.abs())) / PITCH).round().max(1.0) as usize;
                let sx = dx / steps as f64;
                let sy = dy / steps as f64;
                let step_len = seg_len / steps as f64;
                for k in 0..steps {
                    let ax = x1 + sx * k as f64;
                    let ay = y1 + sy * k as f64;
                    let bx = ax + sx;
                    let by = ay + sy;
                    let (mut xa, mut ya, mut xb, mut yb) = (q(ax), q(ay), q(bx), q(by));
                    if (xa, ya) > (xb, yb) {
                        std::mem::swap(&mut xa, &mut xb);
                        std::mem::swap(&mut ya, &mut yb);
                    }
                    let va = (xa, ya);
                    let vb = (xb, yb);
                    let ekey = (nid, li, va, vb);
                    if edge_map.contains_key(&ekey) {
                        continue;
                    }
                    let gi = *group_of.entry((nid, li)).or_insert_with(|| {
                        groups.push((nid, li, Vec::new()));
                        groups.len() - 1
                    });
                    let ei = groups[gi].2.len();
                    groups[gi].2.push((va, vb, step_len));
                    edge_map.insert(ekey, (gi, ei));
                }
            }
            SegmentOp::Via { net, x, y } => {
                let nid = get_nid(net, &mut net_id, &mut net_names);
                let v = (q(*x), q(*y));
                vias_xy.insert((nid, v));
                if via_seen.insert((nid, v)) {
                    vias += 1;
                }
            }
        }
    }
    // existing pads / vias / tracks are anchors for cleanup-style pruning
    // (pads are looked up lazily below through this per-net index)
    let mut pads_by_net: HMap<&str, Vec<&geom::Pad>> = HMap::new();
    for p in &data.pads {
        pads_by_net.entry(p.net.as_str()).or_default().push(p);
    }
    let mut existing_vias: HashSet<(u32, V)> = HashSet::new();
    for v in &data.vias {
        let nm = v.net.as_str();
        if let Some(&nid) = net_id.get(nm) {
            existing_vias.insert((nid, (q(v.x), q(v.y))));
        }
    }
    let inside_pad = |nid: u32, li: u8, v: V| -> bool {
        let name = net_names[nid as usize];
        let Some(ps) = pads_by_net.get(name) else { return false };
        let lname = copper_layers.get(li as usize).copied().unwrap_or("");
        let x = v.0 as f64 / Q;
        let y = v.1 as f64 / Q;
        ps.iter().any(|p| p.copper.iter().any(|c| c == lname) && p.shape.dist_point(x, y) <= 0.02)
    };
    let via_at = |nid: u32, v: V| -> bool {
        vias_xy.contains(&(nid, v)) || existing_vias.contains(&(nid, v))
    };
    let mut len = 0.0f64;
    for (nid, li, edges) in &groups {
        let mut adj: HMap<V, Vec<usize>> = HMap::new();
        for (ei, (a, b, _)) in edges.iter().enumerate() {
            adj.entry(*a).or_default().push(ei);
            adj.entry(*b).or_default().push(ei);
        }
        let deg = |v: &V| -> usize { adj.get(v).map(|x| x.len()).unwrap_or(0) };
        let anchored = |v: &V| -> bool {
            if via_at(*nid, *v) {
                return true;
            }
            inside_pad(*nid, *li, *v)
        };
        let special = |v: &V| -> bool { via_at(*nid, *v) || inside_pad(*nid, *li, *v) };
        let mut dropped = vec![false; edges.len()];
        // Drop any dead-end chain that starts at a bare degree-1 vertex.
        for (&v0, es0) in &adj {
            if es0.len() != 1 || anchored(&v0) {
                continue;
            }
            let mut cur_e = es0[0];
            let mut cur_v = v0;
            loop {
                if dropped[cur_e] {
                    break;
                }
                dropped[cur_e] = true;
                let (a, b, _) = edges[cur_e];
                let nxt = if a == cur_v { b } else { a };
                if deg(&nxt) != 2 || special(&nxt) {
                    break;
                }
                let Some(list) = adj.get(&nxt) else { break };
                let Some(&ne) = list.iter().find(|&&e| e != cur_e) else { break };
                cur_v = nxt;
                cur_e = ne;
            }
        }
        for (ei, (_, _, l)) in edges.iter().enumerate() {
            if !dropped[ei] {
                len += *l;
            }
        }
    }
    (len, vias, ops.len())
}

/// Number of vias whose copper overlaps/touches a pad (same net included).
fn via_pad_overlaps(data: &BoardData, ops: &[SegmentOp]) -> usize {
    let mut n = 0usize;
    let thresh = VIA_SIZE / 2.0 + 0.01;
    for op in ops {
        if let SegmentOp::Via { x, y, .. } = op {
            if data.pads.iter().any(|p| p.shape.dist_point(*x, *y) < thresh) {
                n += 1;
            }
        }
    }
    n
}

/// Post-process the completed route: straighten staircase paths, remove dead
/// stubs and eliminate 45-degree acute corners on the final grid copper. Runs
/// after routing so it cannot hurt routability; every candidate segment is
/// checked against all other nets and falls back to the original chain when
/// blocked.
fn cleanup_ops(ops: Vec<SegmentOp>, data: &BoardData, net_names: &[String]) -> Vec<SegmentOp> {
    let mut net_bit: HashMap<String, u128> = HashMap::new();
    for (i, n) in net_names.iter().enumerate() {
        net_bit.insert(n.clone(), 1u128 << i);
    }
    let Ok(mut g) = build_grid(data, &net_bit) else { return ops; };
    let m = g.meta();
    // Mark the current routed copper as obstacles (own-net bits are ignored
    // by each net's validation), so cleanup never moves a track into another net.
    for op in &ops {
        match op {
            SegmentOp::Track { net, layer, x1, y1, x2, y2, width } => {
                let bit = net_bit.get(net).copied().unwrap_or(ALWAYS);
                let Some(l) = g.layer_idx(layer) else { continue };
                mark_seg(&m, &mut g.blocked, l, *x1, *y1, *x2, *y2, width / 2.0 + CLEARANCE + TRACK_W / 2.0 + SAFETY, bit);
                mark_seg(&m, &mut g.via_blocked, l, *x1, *y1, *x2, *y2, width / 2.0 + CLEARANCE + VIA_SIZE / 2.0 + SAFETY, bit);
            }
            SegmentOp::Via { net, x, y } => {
                let bit = net_bit.get(net).copied().unwrap_or(ALWAYS);
                for l in 0..g.nl() {
                    mark_circle(&m, &mut g.blocked, l, *x, *y, VIA_SIZE / 2.0 + CLEARANCE + TRACK_W / 2.0 + SAFETY, bit);
                    mark_circle(&m, &mut g.via_blocked, l, *x, *y, VIA_SIZE / 2.0 + CLEARANCE + VIA_SIZE / 2.0 + SAFETY, bit);
                    mark_circle(&m, &mut g.via_blocked, l, *x, *y, VIA_DRILL / 2.0 + 0.25 + VIA_DRILL / 2.0 + SAFETY, HOLE_CLEAR);
                }
            }
        }
    }
    let to_cell = |x: f64, y: f64| -> Option<(usize, usize)> {
        let fx = (x - g.x0) / PITCH;
        let fy = (y - g.y0) / PITCH;
        let rx = fx.round() as isize;
        let ry = fy.round() as isize;
        if rx < 0 || ry < 0 || rx as usize >= g.nx || ry as usize >= g.ny {
            return None;
        }
        let (ux, uy) = (rx as usize, ry as usize);
        let (gx, gy) = g.xy(ux, uy);
        if (gx - x).abs() > 0.02 || (gy - y).abs() > 0.02 {
            return None;
        }
        Some((ux, uy))
    };

    // Exact geometric clearance test for a point against every other-net pad,
    // track and via. Used only for short pad-centring adjustments.
    let point_clear = |x: f64, y: f64, net: &str, lname: &str| -> bool {
        let pad_thresh = CLEARANCE + TRACK_W / 2.0 + 1e-6;
        for p in &data.pads {
            if p.net == net || !p.copper.iter().any(|c| c == lname) {
                continue;
            }
            if p.shape.dist_point(x, y) < pad_thresh {
                return false;
            }
        }
        for t in &data.tracks {
            if t.net == net || t.layer != lname {
                continue;
            }
            let thresh = t.width / 2.0 + CLEARANCE + TRACK_W / 2.0 + 1e-6;
            if geom::dist_point_seg(x, y, t.x1, t.y1, t.x2, t.y2) < thresh {
                return false;
            }
        }
        for v in &data.vias {
            if v.net == net {
                continue;
            }
            let thresh = v.size / 2.0 + CLEARANCE + TRACK_W / 2.0 + 1e-6;
            if ((x - v.x).powi(2) + (y - v.y).powi(2)).sqrt() < thresh {
                return false;
            }
        }
        for op in &ops {
            match op {
                SegmentOp::Track { net: on, layer: ol, x1, y1, x2, y2, width } => {
                    if on == net || ol != lname {
                        continue;
                    }
                    let thresh = width / 2.0 + CLEARANCE + TRACK_W / 2.0 + 1e-6;
                    if geom::dist_point_seg(x, y, *x1, *y1, *x2, *y2) < thresh {
                        return false;
                    }
                }
                SegmentOp::Via { net: on, x: vx, y: vy } => {
                    if on == net {
                        continue;
                    }
                    let thresh = VIA_SIZE / 2.0 + CLEARANCE + TRACK_W / 2.0 + 1e-6;
                    if ((x - vx).powi(2) + (y - vy).powi(2)).sqrt() < thresh {
                        return false;
                    }
                }
            }
        }
        true
    };
    let seg_clear = |a: (f64, f64), b: (f64, f64), net: &str, lname: &str| -> bool {
        let len = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
        let n = ((len / 0.02).ceil() as usize).max(1);
        for i in 0..=n {
            let t = i as f64 / n as f64;
            if !point_clear(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t, net, lname) {
                return false;
            }
        }
        true
    };
    let pad_center_at = |x: f64, y: f64, net: &str, lname: &str| -> Option<(f64, f64)> {
        let mut best: Option<(f64, (f64, f64))> = None;
        for p in &data.pads {
            if p.net != net || !p.copper.iter().any(|c| c == lname) {
                continue;
            }
            let d = p.shape.dist_point(x, y);
            if d <= 0.02 {
                let dist2 = (p.shape.x - x).powi(2) + (p.shape.y - y).powi(2);
                if best.map(|(bd, _)| dist2 < bd).unwrap_or(true) {
                    best = Some((dist2, (p.shape.x, p.shape.y)));
                }
            }
        }
        best.map(|(_, c)| c)
    };

    fn walk_chain(
        start: (usize, usize),
        e0: usize,
        edges: &[((usize, usize), (usize, usize))],
        adj: &HashMap<(usize, usize), Vec<usize>>,
        visited: &mut [bool],
        special: &HashSet<(usize, usize, usize)>,
        layer: usize,
    ) -> Vec<(usize, usize)> {
        let mut verts = vec![start];
        let mut cur_v = start;
        let mut cur_e = e0;
        loop {
            if visited[cur_e] {
                break;
            }
            visited[cur_e] = true;
            let (a, b) = edges[cur_e];
            let nxt = if a == cur_v { b } else { a };
            verts.push(nxt);
            let deg = adj.get(&nxt).map(|v| v.len()).unwrap_or(0);
            if deg != 2 || special.contains(&(layer, nxt.0, nxt.1)) {
                break;
            }
            let Some(list) = adj.get(&nxt) else { break };
            let Some(&ne) = list.iter().find(|&&e| !visited[e]) else { break };
            cur_v = nxt;
            cur_e = ne;
        }
        verts
    }

    // Cells that carry a via or lie inside pad copper are fixed connection
    // points: cleaning must never shortcut past them.
    let mut special: HashSet<(usize, usize, usize)> = HashSet::new();
    let mut via_cells: HashSet<(usize, usize, usize)> = HashSet::new();
    let nl_clean = g.nl();
    for op in &ops {
        if let SegmentOp::Via { x, y, .. } = op {
            if let Some(c) = to_cell(*x, *y) {
                for l in 0..nl_clean {
                    special.insert((l, c.0, c.1));
                    via_cells.insert((l, c.0, c.1));
                }
            }
        }
    }
    for v in &data.vias {
        if let Some(c) = to_cell(v.x, v.y) {
            for l in 0..nl_clean {
                special.insert((l, c.0, c.1));
                via_cells.insert((l, c.0, c.1));
            }
        }
    }
    // Track endpoints touching pad copper are fixed connection cells too.
    for op in &ops {
        if let SegmentOp::Track { net, layer, x1, y1, x2, y2, .. } = op {
            let Some(l) = g.layer_idx(layer) else { continue };
            for (x, y) in [(*x1, *y1), (*x2, *y2)] {
                if let Some(c) = to_cell(x, y) {
                    let (cx, cy) = g.xy(c.0, c.1);
                    let on_pad = data.pads.iter().any(|p| {
                        p.net == *net
                            && p.copper.iter().any(|cc| cc == layer)
                            && p.shape.dist_point(cx, cy) <= 0.02
                    });
                    if on_pad {
                        special.insert((l, c.0, c.1));
                    }
                }
            }
        }
    }
    let mut by_group: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    let mut out: Vec<SegmentOp> = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        match op {
            SegmentOp::Track { net, layer, .. } => {
                by_group.entry((net.clone(), layer.clone())).or_default().push(i);
            }
            SegmentOp::Via { .. } => out.push(op.clone()),
        }
    }
    for ((net, layer), idxs) in by_group {
        let bit = net_bit.get(&net).copied().unwrap_or(ALWAYS);
        let Some(layer_idx) = g.layer_idx(&layer) else { continue };
        let mut edges: Vec<((usize, usize), (usize, usize))> = Vec::new();
        let mut bad = false;
        for &i in &idxs {
            if let SegmentOp::Track { x1, y1, x2, y2, .. } = &ops[i] {
                let (Some(a), Some(b)) = (to_cell(*x1, *y1), to_cell(*x2, *y2)) else {
                    bad = true;
                    break;
                };
                if a == b {
                    continue;
                }
                let dx = b.0 as isize - a.0 as isize;
                let dy = b.1 as isize - a.1 as isize;
                if dx != 0 && dy != 0 && dx.abs() != dy.abs() {
                    bad = true;
                    break;
                }
                edges.push((a, b));
            }
        }
        if bad {
            for &i in &idxs {
                out.push(ops[i].clone());
            }
            continue;
        }
        // Split every segment into unit grid edges; shared cells become graph
        // vertices, so T-junctions break chains and stay connected.
        let mut unit_edges: Vec<((usize, usize), (usize, usize))> = Vec::new();
        let mut seen_edges: HashSet<((usize, usize), (usize, usize))> = HashSet::new();
        for (a, b) in &edges {
            let dx = b.0 as isize - a.0 as isize;
            let dy = b.1 as isize - a.1 as isize;
            let steps = dx.abs().max(dy.abs());
            let sx = dx.signum();
            let sy = dy.signum();
            for k in 0..steps {
                let p = ((a.0 as isize + sx * k) as usize, (a.1 as isize + sy * k) as usize);
                let q = ((a.0 as isize + sx * (k + 1)) as usize, (a.1 as isize + sy * (k + 1)) as usize);
                let key = if p <= q { (p, q) } else { (q, p) };
                if seen_edges.insert(key) {
                    unit_edges.push(key);
                }
            }
        }
        let mut adj: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
        for (ei, (a, b)) in unit_edges.iter().enumerate() {
            adj.entry(*a).or_default().push(ei);
            adj.entry(*b).or_default().push(ei);
        }
        let deg_of = |v: &(usize, usize)| adj.get(v).map(|x| x.len()).unwrap_or(0);
        let mut visited = vec![false; unit_edges.len()];
        let mut chains: Vec<Vec<(usize, usize)>> = Vec::new();
        let breaks: Vec<(usize, usize)> = adj.keys().copied().filter(|v| deg_of(v) != 2 || special.contains(&(layer_idx, v.0, v.1))).collect();
        for v in breaks {
            if let Some(list) = adj.get(&v) {
                let es = list.clone();
                for e in es {
                    if !visited[e] {
                        chains.push(walk_chain(v, e, &unit_edges, &adj, &mut visited, &special, layer_idx));
                    }
                }
            }
        }
        for e in 0..unit_edges.len() {
            if !visited[e] {
                chains.push(walk_chain(unit_edges[e].0, e, &unit_edges, &adj, &mut visited, &special, layer_idx));
            }
        }
        let mut group_out: Vec<SegmentOp> = Vec::new();
        for verts in chains {
            if verts.len() < 2 {
                continue;
            }
            let nodes: Vec<u32> = verts.iter().map(|&(ix, iy)| g.node(layer_idx, ix, iy)).collect();
            let cleaned = clean_layer(&g, &nodes, bit);
            let sc = shortcut_layer(&g, &cleaned, bit);
            let mut poly: Vec<(f64, f64)> = sc
                .iter()
                .map(|&n| {
                    let p = g.pos_of(n);
                    g.xy(p % g.nx, p / g.nx)
                })
                .collect();
            if poly.len() < 2 {
                continue;
            }
            // Drop dead-end spurs: a chain end that is a bare degree-1 cell
            // (not a via, not inside a same-net pad, not on existing same-net
            // copper) is not required for connectivity and would only create a
            // dangling stub.
            let anchored = |v: &(usize, usize)| -> bool {
                if deg_of(v) != 1 {
                    return true;
                }
                if via_cells.contains(&(layer_idx, v.0, v.1)) {
                    return true;
                }
                let (cx, cy) = g.xy(v.0, v.1);
                if pad_center_at(cx, cy, &net, &layer).is_some() {
                    return true;
                }
                for t in &data.tracks {
                    if t.net == net && t.layer == layer {
                        let thresh = t.width / 2.0 + 0.02;
                        if geom::dist_point_seg(cx, cy, t.x1, t.y1, t.x2, t.y2) <= thresh {
                            return true;
                        }
                    }
                }
                false
            };
            if !anchored(&verts[0]) || !anchored(verts.last().unwrap()) {
                continue;
            }
            let simp = simplify(poly);
            for w in simp.windows(2) {
                let a = w[0];
                let b = w[1];
                if ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt() > 1e-6 {
                    group_out.push(SegmentOp::Track {
                        net: net.clone(),
                        layer: layer.clone(),
                        x1: a.0,
                        y1: a.1,
                        x2: b.0,
                        y2: b.1,
                        width: TRACK_W,
                    });
                }
            }
        }
        out.extend(group_out);
    }
    repair_acute_ops(out, data, &net_bit, &g)
}

type AcuteCell = (usize, usize);
type AcuteEdge = (AcuteCell, AcuteCell);

fn acute_key(a: AcuteCell, b: AcuteCell) -> AcuteEdge {
    if a <= b { (a, b) } else { (b, a) }
}

fn acute_neighbors(edges: &HashSet<AcuteEdge>, v: AcuteCell) -> Vec<AcuteCell> {
    let mut out = Vec::new();
    for &(a, b) in edges {
        if a == v { out.push(b); }
        else if b == v { out.push(a); }
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn acute_pairs_at(edges: &HashSet<AcuteEdge>, v: AcuteCell) -> usize {
    let ns = acute_neighbors(edges, v);
    let mut n = 0usize;
    for i in 0..ns.len() {
        for j in i + 1..ns.len() {
            let dx1 = ns[i].0 as isize - v.0 as isize;
            let dy1 = ns[i].1 as isize - v.1 as isize;
            let dx2 = ns[j].0 as isize - v.0 as isize;
            let dy2 = ns[j].1 as isize - v.1 as isize;
            if dx1 * dx2 + dy1 * dy2 > 0 {
                n += 1;
            }
        }
    }
    n
}

/// Number of incident direction pairs at `v` that meet at <= 90 degrees
/// (dot >= 0 covers both 45-degree acute pairs and 90-degree right angles).
fn bad_pairs_at(edges: &HashSet<AcuteEdge>, v: AcuteCell) -> usize {
    let ns = acute_neighbors(edges, v);
    let mut n = 0usize;
    for i in 0..ns.len() {
        for j in i + 1..ns.len() {
            let dx1 = ns[i].0 as isize - v.0 as isize;
            let dy1 = ns[i].1 as isize - v.1 as isize;
            let dx2 = ns[j].0 as isize - v.0 as isize;
            let dy2 = ns[j].1 as isize - v.1 as isize;
            if dx1 * dx2 + dy1 * dy2 >= 0 {
                n += 1;
            }
        }
    }
    n
}

/// Post-pass on the final grid copper: replace diagonal unit steps that meet
/// another edge at a 45-degree acute angle with a two-step Manhattan corner,
/// checking clearance against every other net and keeping only moves that
/// strictly reduce the number of acute pairs at the affected vertices.
fn repair_acute_ops(
    ops: Vec<SegmentOp>,
    data: &BoardData,
    net_bit: &HashMap<String, u128>,
    g: &Grid,
) -> Vec<SegmentOp> {
    let to_cell = |x: f64, y: f64| -> Option<AcuteCell> {
        let fx = (x - g.x0) / PITCH;
        let fy = (y - g.y0) / PITCH;
        let rx = fx.round() as isize;
        let ry = fy.round() as isize;
        if rx < 0 || ry < 0 || rx as usize >= g.nx || ry as usize >= g.ny {
            return None;
        }
        let (ux, uy) = (rx as usize, ry as usize);
        let (gx, gy) = g.xy(ux, uy);
        if (gx - x).abs() > 0.02 || (gy - y).abs() > 0.02 {
            return None;
        }
        Some((ux, uy))
    };
    let mut groups: BTreeMap<(String, String), HashSet<AcuteEdge>> = BTreeMap::new();
    let mut bad: HashSet<(String, String)> = HashSet::new();
    let mut passthrough: Vec<SegmentOp> = Vec::new();
    let mut fixed_cells: HashSet<(usize, AcuteCell)> = HashSet::new();
    let mut routed_vias: Vec<(String, f64, f64)> = Vec::new();
    let nl_ac = g.nl();
    for v in &data.vias {
        if let Some(c) = to_cell(v.x, v.y) {
            for l in 0..nl_ac {
                fixed_cells.insert((l, c));
            }
        }
    }
    for op in &ops {
        match op {
            SegmentOp::Via { net, x, y } => {
                routed_vias.push((net.clone(), *x, *y));
                if let Some(c) = to_cell(*x, *y) {
                    for l in 0..nl_ac {
                        fixed_cells.insert((l, c));
                    }
                }
            }
            _ => {}
        }
    }
    for op in &ops {
        match op {
            SegmentOp::Track { net, layer, x1, y1, x2, y2, .. } => {
                let key = (net.clone(), layer.clone());
                if bad.contains(&key) {
                    passthrough.push(op.clone());
                    continue;
                }
                let (Some(a), Some(b)) = (to_cell(*x1, *y1), to_cell(*x2, *y2)) else {
                    bad.insert(key);
                    passthrough.push(op.clone());
                    continue;
                };
                if a == b {
                    continue;
                }
                let dx = b.0 as isize - a.0 as isize;
                let dy = b.1 as isize - a.1 as isize;
                if dx != 0 && dy != 0 && dx.abs() != dy.abs() {
                    bad.insert(key);
                    passthrough.push(op.clone());
                    continue;
                }
                let steps = dx.abs().max(dy.abs());
                let sx = dx.signum();
                let sy = dy.signum();
                let set = groups.entry(key).or_default();
                for k in 0..steps {
                    let p = ((a.0 as isize + sx * k) as usize, (a.1 as isize + sy * k) as usize);
                    let q = ((a.0 as isize + sx * (k + 1)) as usize, (a.1 as isize + sy * (k + 1)) as usize);
                    set.insert(acute_key(p, q));
                }
            }
            SegmentOp::Via { .. } => passthrough.push(op.clone()),
        }
    }
    if groups.is_empty() {
        return ops;
    }
    let edge_seg = |e: &AcuteEdge| -> ((f64, f64), (f64, f64)) {
        let a = g.xy(e.0.0, e.0.1);
        let b = g.xy(e.1.0, e.1.1);
        (a, b)
    };
    let edge_clear = |net: &str, layer: &str, layer_idx: usize, e: &AcuteEdge, all: &BTreeMap<(String, String), HashSet<AcuteEdge>>, own: &HashSet<AcuteEdge>| -> bool {
        let _ = net_bit;
        // Grid map: only permanent obstacles (board edge / keep-outs). Other-net
        // copper is checked geometrically below with the exact edge geometry.
        let mut edge_cells = vec![e.0, e.1];
        if e.0.0 != e.1.0 && e.0.1 != e.1.1 {
            edge_cells.push((e.0.0, e.1.1));
            edge_cells.push((e.1.0, e.0.1));
        }
        for cell in edge_cells {
            if cell.0 >= g.nx || cell.1 >= g.ny {
                return false;
            }
            let pos = (cell.1 * g.nx + cell.0) as usize;
            if (g.blocked[layer_idx][pos] & ALWAYS) != 0 {
                return false;
            }
        }
        let (p, q) = edge_seg(e);
        let eps = 1e-4;
        // exact clearance against other-net final grid copper on this layer
        for ((on, ol), set) in all {
            if on == net || ol != layer {
                continue;
            }
            for oe in set {
                let (a, b) = edge_seg(oe);
                if geom::dist_seg_seg(p, q, a, b) + eps < 2.0 * (TRACK_W / 2.0) + CLEARANCE {
                    return false;
                }
            }
        }
        let _ = own;
        let n = (((p.0 - q.0).powi(2) + (p.1 - q.1).powi(2)).sqrt() / 0.01).ceil() as usize;
        let n = n.max(1);
        for i in 0..=n {
            let t = i as f64 / n as f64;
            let x = p.0 + (q.0 - p.0) * t;
            let y = p.1 + (q.1 - p.1) * t;
            for pad in &data.pads {
                if pad.net == net || !pad.copper.iter().any(|c| c == layer) {
                    continue;
                }
                if pad.shape.dist_point(x, y) + eps < CLEARANCE + TRACK_W / 2.0 {
                    return false;
                }
            }
            for v in &data.vias {
                if v.net == net {
                    continue;
                }
                if geom::dist_point_seg(v.x, v.y, p.0, p.1, q.0, q.1) + eps < v.size / 2.0 + CLEARANCE + TRACK_W / 2.0 {
                    return false;
                }
            }
            for (vn, vx, vy) in &routed_vias {
                if vn == net {
                    continue;
                }
                if geom::dist_point_seg(*vx, *vy, p.0, p.1, q.0, q.1) + eps < VIA_SIZE / 2.0 + CLEARANCE + TRACK_W / 2.0 {
                    return false;
                }
            }
        }
        for t in &data.tracks {
            if t.net == net || t.layer != layer {
                continue;
            }
            if geom::dist_seg_seg((t.x1, t.y1), (t.x2, t.y2), p, q) + eps < t.width / 2.0 + TRACK_W / 2.0 + CLEARANCE {
                return false;
            }
        }
        true
    };
    let mut rounds = 0usize;
    while rounds < 4000 {
        rounds += 1;
        let snapshot: Vec<(String, String, HashSet<AcuteEdge>)> =
            groups.iter().map(|(k, v)| (k.0.clone(), k.1.clone(), v.clone())).collect();
        let mut changed = false;
        'groups: for (net, layer, edges) in snapshot {
            let Some(layer_idx) = g.layer_idx(&layer) else { continue };
            let mut verts: Vec<AcuteCell> = Vec::new();
            for &(a, b) in &edges {
                verts.push(a);
                verts.push(b);
            }
            verts.sort_unstable();
            verts.dedup();
            for v in verts {
                if acute_pairs_at(&edges, v) == 0 {
                    continue;
                }
                let ns = acute_neighbors(&edges, v);
                for w in ns {
                    let dx = w.0 as isize - v.0 as isize;
                    let dy = w.1 as isize - v.1 as isize;
                    if dx == 0 || dy == 0 || dx.abs() != 1 || dy.abs() != 1 {
                        continue;
                    }
                    // Only meaningful if this diagonal edge is part of an acute pair at v.
                    let mut diag_acute = false;
                    for u in acute_neighbors(&edges, v) {
                        if u == w { continue; }
                        let ux = u.0 as isize - v.0 as isize;
                        let uy = u.1 as isize - v.1 as isize;
                        if dx * ux + dy * uy > 0 {
                            diag_acute = true;
                            break;
                        }
                    }
                    if !diag_acute {
                        continue;
                    }
                    for order in 0..2usize {
                        let c: AcuteCell = if order == 0 {
                            (w.0, v.1)
                        } else {
                            (v.0, w.1)
                        };
                        if c == v || c == w || c.0 >= g.nx || c.1 >= g.ny {
                            continue;
                        }
                        let old_vw = acute_key(v, w);
                        if !edges.contains(&old_vw) {
                            continue;
                        }
                        let e1 = acute_key(v, c);
                        let e2 = acute_key(c, w);
                        let before = acute_pairs_at(&edges, v)
                            + acute_pairs_at(&edges, c)
                            + acute_pairs_at(&edges, w);
                        let mut cand = edges.clone();
                        cand.remove(&old_vw);
                        cand.insert(e1);
                        cand.insert(e2);
                        let after = acute_pairs_at(&cand, v)
                            + acute_pairs_at(&cand, c)
                            + acute_pairs_at(&cand, w);
                        if after >= before {
                            continue;
                        }
                        // Never turn a real connection point into a bare leaf
                        // stub (happens when the chosen corner reuses the one
                        // existing axis edge and leaves v hanging).
                        let dv_before = acute_neighbors(&edges, v).len();
                        let dw_before = acute_neighbors(&edges, w).len();
                        let dv_after = acute_neighbors(&cand, v).len();
                        let dw_after = acute_neighbors(&cand, w).len();
                        if (dv_before >= 2 && dv_after < 2) || (dw_before >= 2 && dw_after < 2) {
                            continue;
                        }
                        if !edges.contains(&e1) && !edge_clear(&net, &layer, layer_idx, &e1, &groups, &edges) {
                            continue;
                        }
                        if !edges.contains(&e2) && !edge_clear(&net, &layer, layer_idx, &e2, &groups, &edges) {
                            continue;
                        }
                        groups.insert((net.clone(), layer.clone()), cand);
                        changed = true;
                        break 'groups;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    let anchored_cell = |net: &str, layer: &str, layer_idx: usize, c: AcuteCell| -> bool {
        if fixed_cells.contains(&(layer_idx, c)) {
            return true;
        }
        let (cx, cy) = g.xy(c.0, c.1);
        for pad in &data.pads {
            if pad.net == net
                && pad.copper.iter().any(|cc| cc == layer)
                && pad.shape.dist_point(cx, cy) <= 0.02
            {
                return true;
            }
        }
        for t in &data.tracks {
            if t.net == net && t.layer == layer {
                let thresh = t.width / 2.0 + 0.02;
                if geom::dist_point_seg(cx, cy, t.x1, t.y1, t.x2, t.y2) <= thresh {
                    return true;
                }
            }
        }
        false
    };
    // Replace every degree-2 90-degree right-angle bend with a 45-degree
    // chamfer: the corner becomes two 135-degree bends. Axis/axis corners cut
    // the corner vertex out with a diagonal chord; diagonal/diagonal corners
    // are cut with a two-step axis chord through the midpoint cell.
    let mut chamfer_rounds = 0usize;
    while chamfer_rounds < 4000 {
        chamfer_rounds += 1;
        let snapshot: Vec<(String, String, HashSet<AcuteEdge>)> =
            groups.iter().map(|(k, v)| (k.0.clone(), k.1.clone(), v.clone())).collect();
        let mut changed = false;
        'chamfer_groups: for (net, layer, edges) in snapshot {
            let Some(layer_idx) = g.layer_idx(&layer) else { continue };
            let mut verts: Vec<AcuteCell> = Vec::new();
            for &(a, b) in &edges {
                verts.push(a);
                verts.push(b);
            }
            verts.sort_unstable();
            verts.dedup();
            for v in verts {
                if anchored_cell(&net, &layer, layer_idx, v) {
                    continue;
                }
                let ns = acute_neighbors(&edges, v);
                if ns.len() != 2 {
                    continue;
                }
                let a = ns[0];
                let b = ns[1];
                let vax = a.0 as isize - v.0 as isize;
                let vay = a.1 as isize - v.1 as isize;
                let vbx = b.0 as isize - v.0 as isize;
                let vby = b.1 as isize - v.1 as isize;
                if vax * vbx + vay * vby != 0 {
                    continue;
                }
                if vax.abs() > 1 || vay.abs() > 1 || vbx.abs() > 1 || vby.abs() > 1 {
                    continue;
                }
                let a_axis = vax == 0 || vay == 0;
                let b_axis = vbx == 0 || vby == 0;
                if a_axis != b_axis {
                    continue;
                }
                let e_va = acute_key(v, a);
                let e_vb = acute_key(v, b);
                if !edges.contains(&e_va) || !edges.contains(&e_vb) {
                    continue;
                }
                let mut cand = edges.clone();
                cand.remove(&e_va);
                cand.remove(&e_vb);
                let mut new_edges: Vec<AcuteEdge> = Vec::new();
                let mut affected: Vec<AcuteCell> = vec![v, a, b];
                if a_axis {
                    // Axis/axis: A and B are diagonal neighbours; chord A-B is one 45-degree edge.
                    if (a.0 as isize - b.0 as isize).abs() != 1 || (a.1 as isize - b.1 as isize).abs() != 1 {
                        continue;
                    }
                    let e_ab = acute_key(a, b);
                    if !edges.contains(&e_ab) {
                        new_edges.push(e_ab);
                    }
                    cand.insert(e_ab);
                } else {
                    // Diagonal/diagonal: A and B share one coordinate and are two cells apart.
                    let mid = if a.0 == b.0 && (a.1 as isize - b.1 as isize).abs() == 2 {
                        Some((a.0, ((a.1 + b.1) / 2)))
                    } else if a.1 == b.1 && (a.0 as isize - b.0 as isize).abs() == 2 {
                        Some(((a.0 + b.0) / 2, a.1))
                    } else {
                        None
                    };
                    let Some(c) = mid else { continue };
                    if c.0 >= g.nx || c.1 >= g.ny {
                        continue;
                    }
                    let e_ac = acute_key(a, c);
                    let e_cb = acute_key(c, b);
                    if !edges.contains(&e_ac) {
                        new_edges.push(e_ac);
                    }
                    if !edges.contains(&e_cb) {
                        new_edges.push(e_cb);
                    }
                    cand.insert(e_ac);
                    cand.insert(e_cb);
                    affected.push(c);
                }
                let before: usize = affected.iter().map(|x| bad_pairs_at(&edges, *x)).sum();
                let after: usize = affected.iter().map(|x| bad_pairs_at(&cand, *x)).sum();
                if after >= before {
                    continue;
                }
                let acute_after: usize = affected.iter().map(|x| acute_pairs_at(&cand, *x)).sum();
                if acute_after != 0 {
                    continue;
                }
                let ok = new_edges.iter().all(|e| edge_clear(&net, &layer, layer_idx, e, &groups, &edges));
                if !ok {
                    continue;
                }
                groups.insert((net.clone(), layer.clone()), cand);
                changed = true;
                break 'chamfer_groups;
            }
        }
        if !changed {
            break;
        }
    }
    // Drop any bare degree-1 leaf stubs in the repaired grid graph. Leaves
    // that sit on a via, inside same-net pad copper or on existing same-net
    // copper are kept; everything else is dead copper and would trip the
    // dangling-track check.
    for ((net, layer), edges) in groups.iter_mut() {
        let Some(layer_idx) = g.layer_idx(layer) else { continue };
        loop {
            let mut adj: HashMap<AcuteCell, Vec<AcuteCell>> = HashMap::new();
            for &(a, b) in edges.iter() {
                adj.entry(a).or_default().push(b);
                adj.entry(b).or_default().push(a);
            }
            let mut prune: Vec<AcuteEdge> = Vec::new();
            for (v, ns) in &adj {
                if ns.len() == 1 && !anchored_cell(net, layer, layer_idx, *v) {
                    prune.push(acute_key(*v, ns[0]));
                }
            }
            if prune.is_empty() {
                break;
            }
            for e in prune {
                edges.remove(&e);
            }
        }
    }
    // Re-serialize each grid graph as simplified segments between branches/bends.
    let mut out = passthrough;
    for ((net, layer), raw_edges) in groups {
        if bad.contains(&(net.clone(), layer.clone())) {
            continue;
        }
        let mut edges = raw_edges;
        let mut adj: HashMap<AcuteCell, Vec<AcuteCell>> = HashMap::new();
        for &(a, b) in &edges {
            adj.entry(a).or_default().push(b);
            adj.entry(b).or_default().push(a);
        }
        for list in adj.values_mut() {
            list.sort_unstable();
            list.dedup();
        }
        let mut visited: HashSet<AcuteEdge> = HashSet::new();
        let mut chains: Vec<Vec<AcuteCell>> = Vec::new();
        let mut starts: Vec<AcuteCell> = adj.keys().copied().filter(|v| adj[v].len() != 2).collect();
        starts.sort_unstable();
        let mut walk = |start: AcuteCell, first: AcuteCell, visited: &mut HashSet<AcuteEdge>| -> Vec<AcuteCell> {
            let mut verts = vec![start];
            let mut prev = start;
            let mut cur = first;
            let key0 = acute_key(start, first);
            if !visited.insert(key0) {
                return verts;
            }
            verts.push(cur);
            loop {
                let deg = adj.get(&cur).map(|l| l.len()).unwrap_or(0);
                if deg != 2 {
                    break;
                }
                let mut next = None;
                for &nb in &adj[&cur] {
                    if nb != prev {
                        next = Some(nb);
                        break;
                    }
                }
                let Some(nb) = next else { break };
                let ek = acute_key(cur, nb);
                if !visited.insert(ek) {
                    break;
                }
                verts.push(nb);
                prev = cur;
                cur = nb;
            }
            verts
        };
        for v in starts {
            for nb in adj[&v].clone() {
                let ek = acute_key(v, nb);
                if !visited.contains(&ek) {
                    chains.push(walk(v, nb, &mut visited));
                }
            }
        }
        // cycles
        loop {
            let Some(&e) = edges.iter().find(|e| !visited.contains(*e)) else { break };
            let ch = walk(e.0, e.1, &mut visited);
            if ch.len() >= 2 {
                chains.push(ch);
            }
        }
        for ch in chains {
            if ch.len() < 2 {
                continue;
            }
            let poly: Vec<(f64, f64)> = ch.iter().map(|&(ix, iy)| g.xy(ix, iy)).collect();
            let simp = simplify(poly);
            for w in simp.windows(2) {
                let a = w[0];
                let b = w[1];
                if ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt() > 1e-6 {
                    out.push(SegmentOp::Track {
                        net: net.clone(),
                        layer: layer.clone(),
                        x1: a.0,
                        y1: a.1,
                        x2: b.0,
                        y2: b.1,
                        width: TRACK_W,
                    });
                }
            }
        }
        let _ = &mut edges;
    }
    chamfer_right_angles_ops(out, data, g)
}

#[derive(Clone, Copy)]
struct ChamferSeg {
    a: (f64, f64),
    b: (f64, f64),
}

#[derive(Clone)]
struct ChamferCorner {
    group: (String, String),
    seg1: usize,
    seg2: usize,
    v: (f64, f64),
    a: (f64, f64),
    b: (f64, f64),
    ua: (f64, f64),
    ub: (f64, f64),
    dmax: f64,
    chosen: Option<((f64, f64), (f64, f64))>,
}

fn chamfer_r4(x: f64) -> f64 {
    (x * 10000.0).round() / 10000.0
}

fn chamfer_key(p: (f64, f64)) -> (i64, i64) {
    ((p.0 * 10000.0).round() as i64, (p.1 * 10000.0).round() as i64)
}

fn chamfer_min_dist(
    a: (f64, f64),
    b: (f64, f64),
    step: f64,
    mut dist: impl FnMut(f64, f64) -> f64,
) -> f64 {
    let len = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
    let n = ((len / step).ceil() as usize).max(1);
    let mut best = f64::INFINITY;
    for i in 0..=n {
        let t = i as f64 / n as f64;
        let x = a.0 + (b.0 - a.0) * t;
        let y = a.1 + (b.1 - a.1) * t;
        best = best.min(dist(x, y));
    }
    best
}

fn chamfer_all_samples(
    a: (f64, f64),
    b: (f64, f64),
    step: f64,
    mut ok: impl FnMut(f64, f64) -> bool,
) -> bool {
    let len = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
    let n = ((len / step).ceil() as usize).max(1);
    for i in 0..=n {
        let t = i as f64 / n as f64;
        let x = a.0 + (b.0 - a.0) * t;
        let y = a.1 + (b.1 - a.1) * t;
        if !ok(x, y) {
            return false;
        }
    }
    true
}

/// Rebuild one group's final copper from its original segments plus any
/// accepted corner chamfers (trimmed legs + 45-degree chord).
fn chamfer_group_geom(
    segs: &[ChamferSeg],
    ids: &[usize],
    corners: &[ChamferCorner],
) -> Vec<ChamferSeg> {
    let mut ea: Vec<(f64, f64)> = segs.iter().map(|s| s.a).collect();
    let mut eb: Vec<(f64, f64)> = segs.iter().map(|s| s.b).collect();
    let mut chords: Vec<ChamferSeg> = Vec::new();
    let same = |x: (f64, f64), y: (f64, f64)| {
        (x.0 - y.0).abs() < 1e-6 && (x.1 - y.1).abs() < 1e-6
    };
    for &ci in ids {
        let c = &corners[ci];
        let Some((p, q)) = c.chosen else { continue };
        if same(segs[c.seg1].a, c.v) {
            ea[c.seg1] = p;
        } else {
            eb[c.seg1] = p;
        }
        if same(segs[c.seg2].a, c.v) {
            ea[c.seg2] = q;
        } else {
            eb[c.seg2] = q;
        }
        chords.push(ChamferSeg { a: p, b: q });
    }
    let mut out = Vec::new();
    for i in 0..segs.len() {
        let (a, b) = (ea[i], eb[i]);
        if ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt() > 1e-6 {
            out.push(ChamferSeg { a, b });
        }
    }
    out.extend(chords);
    out
}

/// Final geometric pass: replace every degree-2 90-degree bend (including
/// bends sitting inside pads/vias and adjacent corners on short grid steps)
/// by a 45-degree chamfer, yielding two 135-degree bends. The cut distance is
/// at most 0.2 mm and at most 45% of either adjacent segment so neighbouring
/// corners never consume each other; clearance is verified against every
/// other net, pads, vias and pre-existing copper. Bends with a third arm
/// (junction vertices) are left untouched.
fn chamfer_right_angles_ops(ops: Vec<SegmentOp>, data: &BoardData, g: &Grid) -> Vec<SegmentOp> {
    let mut routed_vias: Vec<(String, f64, f64)> = Vec::new();
    for op in &ops {
        if let SegmentOp::Via { net, x, y } = op {
            routed_vias.push((net.clone(), *x, *y));
        }
    }
    let mut vias: Vec<SegmentOp> = Vec::new();
    let mut fixed: Vec<SegmentOp> = Vec::new();
    let mut fixed_tracks: Vec<(String, String, f64, f64, f64, f64, f64)> = Vec::new();
    let mut by_group: BTreeMap<(String, String), Vec<ChamferSeg>> = BTreeMap::new();
    for op in ops {
        match &op {
            SegmentOp::Via { .. } => vias.push(op),
            SegmentOp::Track { net, layer, x1, y1, x2, y2, width } => {
                if net.is_empty() || (width - TRACK_W).abs() > 1e-9 {
                    fixed_tracks.push((net.clone(), layer.clone(), *x1, *y1, *x2, *y2, *width));
                    fixed.push(op);
                } else {
                    by_group
                        .entry((net.clone(), layer.clone()))
                        .or_default()
                        .push(ChamferSeg { a: (*x1, *y1), b: (*x2, *y2) });
                }
            }
        }
    }
    if by_group.is_empty() {
        let mut out = vias;
        out.extend(fixed);
        return out;
    }
    let mut corners: Vec<ChamferCorner> = Vec::new();
    let mut group_corners: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    for ((net, layer), segs) in &by_group {
        let mut inc: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
        for (i, s) in segs.iter().enumerate() {
            inc.entry(chamfer_key(s.a)).or_default().push(i);
            inc.entry(chamfer_key(s.b)).or_default().push(i);
        }
        let mut keys: Vec<(i64, i64)> = inc.keys().copied().collect();
        keys.sort_unstable();
        for k in keys {
            let idxs = &inc[&k];
            if idxs.len() != 2 {
                continue;
            }
            let (i, j) = (idxs[0], idxs[1]);
            if i == j {
                continue;
            }
            let s1 = segs[i];
            let s2 = segs[j];
            if chamfer_key(s1.a) != k && chamfer_key(s1.b) != k {
                continue;
            }
            if chamfer_key(s2.a) != k && chamfer_key(s2.b) != k {
                continue;
            }
            let v = if chamfer_key(s1.a) == k { s1.a } else { s1.b };
            let a = if chamfer_key(s1.a) == k { s1.b } else { s1.a };
            let b = if chamfer_key(s2.a) == k { s2.b } else { s2.a };
            if chamfer_key(a) == chamfer_key(b) {
                continue;
            }
            let l1 = ((a.0 - v.0).powi(2) + (a.1 - v.1).powi(2)).sqrt();
            let l2 = ((b.0 - v.0).powi(2) + (b.1 - v.1).powi(2)).sqrt();
            if l1 < 0.02 || l2 < 0.02 {
                continue;
            }
            let ua = ((a.0 - v.0) / l1, (a.1 - v.1) / l1);
            let ub = ((b.0 - v.0) / l2, (b.1 - v.1) / l2);
            if (ua.0 * ub.0 + ua.1 * ub.1).abs() > 1e-4 {
                continue;
            }
            let dmax = 0.2f64.min(0.45 * l1).min(0.45 * l2);
            if dmax < 0.008 {
                continue;
            }
            let ci = corners.len();
            corners.push(ChamferCorner {
                group: (net.clone(), layer.clone()),
                seg1: i,
                seg2: j,
                v,
                a,
                b,
                ua,
                ub,
                dmax,
                chosen: None,
            });
            group_corners.entry((net.clone(), layer.clone())).or_default().push(ci);
        }
    }
    if corners.is_empty() {
        let mut out = vias;
        out.extend(fixed);
        for ((net, layer), segs) in &by_group {
            for sg in segs {
                out.push(SegmentOp::Track {
                    net: net.clone(),
                    layer: layer.clone(),
                    x1: sg.a.0,
                    y1: sg.a.1,
                    x2: sg.b.0,
                    y2: sg.b.1,
                    width: TRACK_W,
                });
            }
        }
        return out;
    }
    let mut cache: BTreeMap<(String, String), Vec<ChamferSeg>> = BTreeMap::new();
    for (k, segs) in &by_group {
        let ids = group_corners.get(k).map(|v| v.as_slice()).unwrap_or(&[]);
        cache.insert(k.clone(), chamfer_group_geom(segs, ids, &corners));
    }
    let eps = 1e-4;
    for idx in 0..corners.len() {
        let c = corners[idx].clone();
        let Some(layer_idx) = g.layer_idx(&c.group.1) else { continue };
        let mut chosen = None;
        for factor in [1.0f64, 0.65, 0.35] {
            let d = c.dmax * factor;
            if d < 0.008 {
                continue;
            }
            let p = (
                chamfer_r4(c.v.0 + c.ua.0 * d),
                chamfer_r4(c.v.1 + c.ua.1 * d),
            );
            let q = (
                chamfer_r4(c.v.0 + c.ub.0 * d),
                chamfer_r4(c.v.1 + c.ub.1 * d),
            );
            if (p.0 - q.0).abs() < 1e-6 && (p.1 - q.1).abs() < 1e-6 {
                continue;
            }
            let pieces = [(c.a, p), (p, q), (q, c.b)];
            // If the removed corner touched same-net copper (pad, via or old
            // track), make sure the chamfered replacement still overlaps it.
            let mut anchored_ok = true;
            for pad in &data.pads {
                if pad.net != c.group.0
                    || !pad.copper.iter().any(|cc| cc == &c.group.1)
                {
                    continue;
                }
                if pad.shape.dist_point(c.v.0, c.v.1) > 0.02 {
                    continue;
                }
                let mut md = f64::INFINITY;
                for &(s0, s1) in &pieces {
                    md = md.min(chamfer_min_dist(s0, s1, 0.005, |x, y| {
                        pad.shape.dist_point(x, y)
                    }));
                }
                if md > TRACK_W / 2.0 - 0.005 {
                    anchored_ok = false;
                    break;
                }
            }
            if anchored_ok {
                for v in &data.vias {
                    if v.net != c.group.0
                        || (v.x - c.v.0).abs() > 0.02
                        || (v.y - c.v.1).abs() > 0.02
                    {
                        continue;
                    }
                    let mut md = f64::INFINITY;
                    for &(s0, s1) in &pieces {
                        md = md.min(chamfer_min_dist(s0, s1, 0.005, |x, y| {
                            let _ = (x, y);
                            geom::dist_point_seg(v.x, v.y, s0.0, s0.1, s1.0, s1.1)
                        }));
                    }
                    if md > v.size / 2.0 + TRACK_W / 2.0 - 0.005 {
                        anchored_ok = false;
                        break;
                    }
                }
            }
            if anchored_ok {
                for (vn, vx, vy) in &routed_vias {
                    if vn != &c.group.0
                        || (vx - c.v.0).abs() > 0.02
                        || (vy - c.v.1).abs() > 0.02
                    {
                        continue;
                    }
                    let mut md = f64::INFINITY;
                    for &(s0, s1) in &pieces {
                        md = md.min(chamfer_min_dist(s0, s1, 0.005, |x, y| {
                            geom::dist_point_seg(*vx, *vy, s0.0, s0.1, s1.0, s1.1)
                        }));
                    }
                    if md > VIA_SIZE / 2.0 + TRACK_W / 2.0 - 0.005 {
                        anchored_ok = false;
                        break;
                    }
                }
            }
            if anchored_ok {
                for t in &data.tracks {
                    if t.net != c.group.0 || t.layer != c.group.1 {
                        continue;
                    }
                    if geom::dist_point_seg(c.v.0, c.v.1, t.x1, t.y1, t.x2, t.y2)
                        > t.width / 2.0 + 0.02
                    {
                        continue;
                    }
                    let mut md = f64::INFINITY;
                    for &(s0, s1) in &pieces {
                        md = md.min(chamfer_min_dist(s0, s1, 0.01, |x, y| {
                            geom::dist_point_seg(x, y, t.x1, t.y1, t.x2, t.y2)
                        }));
                    }
                    if md > t.width / 2.0 + TRACK_W / 2.0 - 0.005 {
                        anchored_ok = false;
                        break;
                    }
                }
            }
            if !anchored_ok {
                continue;
            }
            // Clearance of the new chord against every other net and fixed
            // copper on this layer, plus permanent board/keepout cells.
            let ok_grid = chamfer_all_samples(p, q, 0.02, |x, y| {
                let ix = ((x - g.x0) / PITCH).round() as isize;
                let iy = ((y - g.y0) / PITCH).round() as isize;
                if ix < 0 || iy < 0 || ix as usize >= g.nx || iy as usize >= g.ny {
                    return false;
                }
                (g.blocked[layer_idx][iy as usize * g.nx + ix as usize] & ALWAYS) == 0
            });
            if !ok_grid {
                continue;
            }
            let mut clear = true;
            'clear: for ((on, ol), sg) in &cache {
                if ol != &c.group.1 || on == &c.group.0 {
                    continue;
                }
                for gs in sg {
                    if geom::dist_seg_seg(p, q, gs.a, gs.b) + eps
                        < TRACK_W + CLEARANCE
                    {
                        clear = false;
                        break 'clear;
                    }
                }
            }
            if clear {
                for t in &fixed_tracks {
                    if t.1 != c.group.1 || t.0 == c.group.0 {
                        continue;
                    }
                    if geom::dist_seg_seg(p, q, (t.2, t.3), (t.4, t.5)) + eps
                        < t.6 / 2.0 + TRACK_W / 2.0 + CLEARANCE
                    {
                        clear = false;
                        break;
                    }
                }
            }
            if clear {
                for t in &data.tracks {
                    if t.layer != c.group.1 || t.net == c.group.0 {
                        continue;
                    }
                    if geom::dist_seg_seg(p, q, (t.x1, t.y1), (t.x2, t.y2)) + eps
                        < t.width / 2.0 + TRACK_W / 2.0 + CLEARANCE
                    {
                        clear = false;
                        break;
                    }
                }
            }
            if clear {
                for pad in &data.pads {
                    if pad.net == c.group.0
                        || !pad.copper.iter().any(|cc| cc == &c.group.1)
                    {
                        continue;
                    }
                    if !chamfer_all_samples(p, q, 0.01, |x, y| {
                        pad.shape.dist_point(x, y) + eps
                            >= CLEARANCE + TRACK_W / 2.0
                    }) {
                        clear = false;
                        break;
                    }
                }
            }
            if clear {
                for v in &data.vias {
                    if v.net == c.group.0 {
                        continue;
                    }
                    if geom::dist_point_seg(v.x, v.y, p.0, p.1, q.0, q.1) + eps
                        < v.size / 2.0 + CLEARANCE + TRACK_W / 2.0
                    {
                        clear = false;
                        break;
                    }
                }
            }
            if clear {
                for (vn, vx, vy) in &routed_vias {
                    if vn == &c.group.0 {
                        continue;
                    }
                    if geom::dist_point_seg(*vx, *vy, p.0, p.1, q.0, q.1) + eps
                        < VIA_SIZE / 2.0 + CLEARANCE + TRACK_W / 2.0
                    {
                        clear = false;
                        break;
                    }
                }
            }
            if !clear {
                continue;
            }
            chosen = Some((p, q));
            break;
        }
        if let Some((p, q)) = chosen {
            corners[idx].chosen = Some((p, q));
            if let (Some(ids), Some(segs)) =
                (group_corners.get(&c.group), by_group.get(&c.group))
            {
                cache.insert(
                    c.group.clone(),
                    chamfer_group_geom(segs, ids, &corners),
                );
            }
        }
    }
    let mut out = vias;
    out.extend(fixed);
    for ((net, layer), raw_segs) in &by_group {
        let ids = group_corners
            .get(&(net.clone(), layer.clone()))
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        for sg in chamfer_group_geom(raw_segs, ids, &corners) {
            if ((sg.a.0 - sg.b.0).powi(2) + (sg.a.1 - sg.b.1).powi(2)).sqrt() > 1e-6 {
                out.push(SegmentOp::Track {
                    net: net.clone(),
                    layer: layer.clone(),
                    x1: sg.a.0,
                    y1: sg.a.1,
                    x2: sg.b.0,
                    y2: sg.b.1,
                    width: TRACK_W,
                });
            }
        }
    }
    out
}


fn plane_nets(data: &BoardData) -> HashSet<String> {
    let mut out = HashSet::new();
    for z in &data.zones {
        if z.keepout || z.net.is_empty() {
            continue;
        }
        if z.layers.iter().any(|l| l != "F.Cu" && l != "B.Cu" && l.ends_with(".Cu")) {
            out.insert(z.net.clone());
        }
    }
    out
}

/// Route a plane-net SMD pad to a nearby through via that lands on an inner
/// copper plane. Each pad gets its own short escape stub + via; once the inner
/// plane is filled every via on the net is joined, so the plane nets do not
/// consume the outer-layer routing channels.
fn plane_fanout(
    data: &BoardData,
    plane: &HashSet<String>,
) -> Result<(Vec<SegmentOp>, HashSet<String>), String> {
    let mut all_names: Vec<String> = data.pads.iter().map(|p| p.net.clone())
        .chain(data.tracks.iter().map(|t| t.net.clone()))
        .chain(data.vias.iter().map(|v| v.net.clone()))
        .filter(|n| !n.is_empty()).collect();
    all_names.sort();
    all_names.dedup();
    if all_names.len() > 126 {
        return Ok((Vec::new(), plane.clone()));
    }
    let mut net_bits: HashMap<String, u128> = HashMap::new();
    for (i, n) in all_names.iter().enumerate() {
        net_bits.insert(n.clone(), 1u128 << i);
    }
    // SMD pads needing a fanout via, in data order.
    let mut todo: Vec<usize> = Vec::new();
    for (pi, p) in data.pads.iter().enumerate() {
        if !plane.contains(&p.net) || p.net.is_empty() { continue; }
        if p.drill > 0.0 || p.copper.iter().any(|c| c != "F.Cu" && c != "B.Cu") { continue; }
        let already = data.vias.iter().any(|v| v.net == p.net && p.shape.dist_point(v.x, v.y) <= 0.0)
            || data.pads.iter().any(|q| q.net == p.net && q.drill > 0.0 && p.shape.dist_point(q.shape.x, q.shape.y) <= 0.0);
        if already { continue; }
        todo.push(pi);
    }
    let debug = std::env::var("SCULTA_PCB_ROUTE_DEBUG").is_ok();
    let mut order: Vec<usize> = todo.clone();
    let mut best: Option<(Vec<SegmentOp>, HashSet<String>)> = None;
    for attempt in 0..6 {
        let (ops, failed, failed_pads) = fanout_attempt(data, plane, &net_bits, &order)?;
        let keep = match &best {
            None => true,
            Some((_, bf)) => failed.len() < bf.len(),
        };
        if keep {
            best = Some((ops, failed.clone()));
        }
        if failed.is_empty() { break; }
        if failed_pads.is_empty() { break; }
        if debug {
            eprintln!("DEBUG plane-fanout attempt {} failed pads={} order front reset", attempt, failed_pads.len());
        }
        // Retry with the pads that could not escape moved to the front so
        // they claim their escape route before neighbouring fanouts trap them.
        let mut next: Vec<usize> = failed_pads.clone();
        for &pi in &order {
            if !next.contains(&pi) { next.push(pi); }
        }
        order = next;
        if attempt == 5 { break; }
    }
    Ok(best.unwrap_or_else(|| (Vec::new(), plane.clone())))
}

fn fanout_attempt(
    data: &BoardData,
    plane: &HashSet<String>,
    net_bits: &HashMap<String, u128>,
    order: &[usize],
) -> Result<(Vec<SegmentOp>, HashSet<String>, Vec<usize>), String> {
    let mut g = build_grid(data, net_bits)?;
    // Reserve short escape corridors for signal pads before placing plane
    // fanout vias. Otherwise a plane pad's greedy nearest-via fanout can cross
    // the only outward channel of an adjacent signal pin and seal it in.
    let mut signal_pads: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, p) in data.pads.iter().enumerate() {
        if !p.net.is_empty() && !plane.contains(&p.net) {
            signal_pads.entry(p.net.clone()).or_default().push(i);
        }
    }
    let _ = escape_stubs(data, &mut g, net_bits, &signal_pads);
    let mut ops: Vec<SegmentOp> = Vec::new();
    let mut failed: HashSet<String> = HashSet::new();
    let mut failed_pads: Vec<usize> = Vec::new();
    let debug = std::env::var("SCULTA_PCB_ROUTE_DEBUG").is_ok();
    let n2 = g.nx * g.ny;
    let dirs: [(isize, isize, f32); 8] = [
        (1, 0, 1.0), (-1, 0, 1.0), (0, 1, 1.0), (0, -1, 1.0),
        (1, 1, 1.41421356), (1, -1, 1.41421356), (-1, 1, 1.41421356), (-1, -1, 1.41421356),
    ];
    for &pi in order {
        let p = &data.pads[pi];
        if !plane.contains(&p.net) || p.net.is_empty() { continue; }
        let Some(layer) = p.copper.iter().find_map(|c| g.layer_idx(c)) else { continue };
        let Some(&bit) = net_bits.get(&p.net) else { continue; };
        let cells = pad_cells(&g, p, bit);
        if cells.is_empty() {
            failed.insert(p.net.clone());
            failed_pads.push(pi);
            continue;
        }
        let center_cell = cells.iter().copied().min_by(|&a, &b| {
            let pa = g.xy(g.pos_of(a) % g.nx, g.pos_of(a) / g.nx);
            let pb = g.xy(g.pos_of(b) % g.nx, g.pos_of(b) / g.nx);
            let da = (pa.0 - p.shape.x).powi(2) + (pa.1 - p.shape.y).powi(2);
            let db = (pb.0 - p.shape.x).powi(2) + (pb.1 - p.shape.y).powi(2);
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        });
        let nl_f = g.nl();
        let mut dist = vec![f32::INFINITY; nl_f * n2];
        let mut parent = vec![-1i32; nl_f * n2];
        let mut heap: BinaryHeap<HeapItem> = BinaryHeap::new();
        if let Some(node) = center_cell {
            if g.layer_of(node) as usize == layer {
                let vi = node as usize;
                dist[vi] = 0.0;
                heap.push(HeapItem { f: 0.0, node });
            }
        }
        let mut goal: Option<usize> = None;
        while let Some(it) = heap.pop() {
            let node = it.node;
            let pos = g.pos_of(node) as usize;
            let vi = node as usize;
            if it.f > dist[vi] + 1e-6 { continue; }
            if g.via_pad[pos] == 0
                && !g.any_via_blocked(pos, !bit)
            {
                goal = Some(pos);
                break;
            }
            let ix = pos % g.nx;
            let iy = pos / g.nx;
            for &(dx, dy, cost) in &dirs {
                let nx = ix as isize + dx;
                let ny = iy as isize + dy;
                if nx < 0 || ny < 0 || nx >= g.nx as isize || ny >= g.ny as isize { continue; }
                let (ux, uy) = (nx as usize, ny as usize);
                let np = g.pos(ux, uy);
                if (g.blocked[layer][np] & !bit) != 0 { continue; }
                if dx != 0 && dy != 0 {
                    if (g.blocked[layer][g.pos((ix as isize + dx) as usize, iy)] & !bit) != 0 { continue; }
                    if (g.blocked[layer][g.pos(ix, (iy as isize + dy) as usize)] & !bit) != 0 { continue; }
                }
                let v = g.node(layer, ux, uy);
                let nvi = v as usize;
                let nd = dist[vi] + cost;
                if nd + 1e-6 < dist[nvi] {
                    dist[nvi] = nd;
                    parent[nvi] = node as i32;
                    heap.push(HeapItem { f: nd, node: v });
                }
            }
        }
        let Some(gp) = goal else {
            failed.insert(p.net.clone());
            failed_pads.push(pi);
            if debug {
                eprintln!("DEBUG plane-fanout no via spot {}.{} at {:.2},{:.2}", p.reference, p.num, p.shape.x, p.shape.y);
            }
            continue;
        };
        let mut rev: Vec<usize> = Vec::new();
        let mut cur = g.node(layer, gp % g.nx, gp / g.nx) as i32;
        while cur >= 0 {
            rev.push(cur as usize);
            cur = parent[cur as usize];
        }
        rev.reverse();
        let path_nodes: Vec<u32> = rev.into_iter().map(|c| g.node(layer, g.pos_of(c as u32) % g.nx, g.pos_of(c as u32) / g.nx)).collect();
        let cleaned = clean_layer(&g, &path_nodes, bit);
        let sc = shortcut_layer(&g, &cleaned, bit);
        emit_path(&mut g, &mut ops, &p.net, &sc, bit)?;
        let xy = g.xy(gp % g.nx, gp / g.nx);
        ops.push(SegmentOp::Via { net: p.net.clone(), x: xy.0, y: xy.1 });
        let m = g.meta();
        for ll in 0..g.nl() {
            mark_circle(&m, &mut g.blocked, ll, xy.0, xy.1, VIA_SIZE / 2.0 + CLEARANCE + TRACK_W / 2.0 + SAFETY, bit);
            mark_circle(&m, &mut g.via_blocked, ll, xy.0, xy.1, VIA_SIZE / 2.0 + CLEARANCE + VIA_SIZE / 2.0 + SAFETY, bit);
            mark_circle(&m, &mut g.via_blocked, ll, xy.0, xy.1, VIA_DRILL / 2.0 + 0.25 + VIA_DRILL / 2.0 + SAFETY, HOLE_CLEAR);
        }
        if debug {
            eprintln!("DEBUG plane-fanout {}.{} -> via {:.2},{:.2}", p.reference, p.num, xy.0, xy.1);
        }
    }
    Ok((ops, failed, failed_pads))
}

pub fn autoroute(board: &mut Board) -> Result<RouteResult, String> {
    let t0 = Instant::now();
    let mut data = geom::extract(board);
    // Nets poured on inner copper layers are served by the plane: fan every
    // SMD pad of those nets out to a nearby via instead of routing them as
    // outer-layer traces.
    let pnets = plane_nets(&data);
    let (fanout_ops, fanout_failed) = if pnets.is_empty() {
        (Vec::new(), HashSet::new())
    } else {
        plane_fanout(&data, &pnets)?
    };
    if !fanout_ops.is_empty() {
        for op in &fanout_ops {
            match op {
                SegmentOp::Track { net, layer, x1, y1, x2, y2, width } => {
                    board.track_add(net, *x1, *y1, *x2, *y2, *width, layer);
                }
                SegmentOp::Via { net, x, y } => {
                    board.via_add(net, *x, *y, VIA_SIZE, VIA_DRILL);
                }
            }
        }
    }
    let skip_plane: HashSet<String> = pnets.iter().filter(|n| !fanout_failed.contains(*n)).cloned().collect();
    let original = board.to_text();
    let data = geom::extract(board);
    let mut net_names: Vec<String> = data.pads.iter().map(|p| p.net.clone()).filter(|n| !n.is_empty()).collect();
    net_names.sort();
    net_names.dedup();
    let _ = &net_names;
    // Nets already fully connected by existing copper (manual edits or a
    // previously routed board kept by route_board_opts) are not re-routed.
    let complete = crate::drc::connected_nets(&data);
    net_names.retain(|n| !complete.contains(n) && !skip_plane.contains(n));
    live_route_frame(&data, &[], &format!("routing {} net(s)", net_names.len()), 0, net_names.len(), false);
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
            let (mut ops, mut routed, mut failed, mut blockers) = route_attempt(&data, &net_names, &order, &[])?;
            let (len, vias, nops) = ops_metrics(&data, &ops);
            let ov = via_pad_overlaps(&data, &ops);
            let score = (failed_weight(&failed), failed.len(), ov, (len * 1000.0).round() as i64, vias, nops);
            let cur_score = best_ops
                .as_ref()
                .map(|o| {
                    let (l, v, n) = ops_metrics(&data, o);
                    let oov = via_pad_overlaps(&data, o);
                    (best_fweight, best_failed.len(), oov, (l * 1000.0).round() as i64, v, n)
                })
                .unwrap_or((usize::MAX, usize::MAX, usize::MAX, i64::MAX, usize::MAX, usize::MAX));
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
                let (o2, r2, f2, b2) = route_attempt(&data, &net_names, &cand, &[])?;
                let (l2, v2, n2) = ops_metrics(&data, &o2);
                let ov2 = via_pad_overlaps(&data, &o2);
                let sc2 = (failed_weight(&f2), f2.len(), ov2, (l2 * 1000.0).round() as i64, v2, n2);
                let cur2 = best_ops
                    .as_ref()
                    .map(|o| {
                        let (l, v, n) = ops_metrics(&data, o);
                        let oov = via_pad_overlaps(&data, o);
                        (best_fweight, best_failed.len(), oov, (l * 1000.0).round() as i64, v, n)
                    })
                    .unwrap_or((usize::MAX, usize::MAX, usize::MAX, i64::MAX, usize::MAX, usize::MAX));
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
    // Length optimization phase. Once a fully routed solution is found, the
    // remaining routing budget is spent searching net orders that keep the
    // board clean while reducing total copper length (random relocations /
    // swaps around the best order, with light annealing to escape local
    // minima). Previously autoroute stopped at the first clean order, which
    // often came from failure-driven rip-up chains and left short nets taking
    // long detours around long nets routed before them.
    let mut best_ops = best_ops.unwrap_or_default();
    if best_failed.is_empty() && !best_order.is_empty() {
        let mut len_trials = std::env::var("SCULTA_PCB_ROUTE_LEN_TRIALS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(192);
        if len_trials > 0 && net_names.len() > 1 {
            let n = net_names.len();
            let mut cur_order = best_order.clone();
            let mut cur_len = ops_metrics(&data, &best_ops).0;
            let mut cur_vias = ops_metrics(&data, &best_ops).1;
            let mut cur_ov = via_pad_overlaps(&data, &best_ops);
            let mut cur_score = (cur_ov, (cur_len * 1000.0).round() as i64, cur_vias);
            let mut best_score_clean = cur_score;
            let mut rng_state: u64 = 0x243f6a8885a308d3
                ^ ((used as u64).wrapping_mul(0x9e3779b97f4a7c15))
                ^ ((n as u64) << 32);
            let mut rng_next = |st: &mut u64| -> u64 {
                let mut x = *st;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *st = x;
                x
            };
            for trial in 0..len_trials {
                let mut cand: Option<Vec<String>> = None;
                for _attempt in 0..24 {
                    let mut o = cur_order.clone();
                    let r = rng_next(&mut rng_state);
                    let kind = r % 100;
                    if kind < 40 && n > 1 {
                        // move a net earlier
                        let i = (rng_next(&mut rng_state) as usize) % n;
                        if i == 0 {
                            continue;
                        }
                        let j = (rng_next(&mut rng_state) as usize) % i;
                        let net = o.remove(i);
                        o.insert(j, net);
                    } else if kind < 75 && n > 1 {
                        // move a net later
                        let i = (rng_next(&mut rng_state) as usize) % n;
                        if i + 1 >= n {
                            continue;
                        }
                        let j = i + 1 + (rng_next(&mut rng_state) as usize) % (n - i - 1);
                        let net = o.remove(i);
                        o.insert(j, net);
                    } else {
                        // swap two positions
                        let i = (rng_next(&mut rng_state) as usize) % n;
                        let j = (rng_next(&mut rng_state) as usize) % n;
                        if i == j {
                            continue;
                        }
                        o.swap(i, j);
                    }
                    let k = o.join("\u{1}");
                    if seen_orders.insert(k) {
                        cand = Some(o);
                        break;
                    }
                }
                let Some(cand) = cand else { continue };
                used += 1;
                let (ops, routed, failed, blockers) = route_attempt(&data, &net_names, &cand, &[])?;
                if failed.is_empty() {
                    let (len, vias, _) = ops_metrics(&data, &ops);
                    let ov = via_pad_overlaps(&data, &ops);
                    let sc = (ov, (len * 1000.0).round() as i64, vias);
                    if sc < best_score_clean {
                        best_ops = ops;
                        best_order = cand.clone();
                        best_score_clean = sc;
                        best_fweight = 0;
                        best_routed = routed;
                    }
                    let improved = sc < cur_score;
                    let mut accept = improved || sc == cur_score;
                    if !accept {
                        // simulated annealing on total copper length
                        let t = 8.0 * (1.0 - trial as f64 / len_trials.max(1) as f64) + 0.3;
                        let obj = len + ov as f64 * 1000.0;
                        let cur_obj = cur_len + cur_ov as f64 * 1000.0;
                        let delta = (obj - cur_obj).max(0.0);
                        let u = (rng_next(&mut rng_state) as f64) / (u64::MAX as f64);
                        if (rng_next(&mut rng_state) % 1024) == 0 || u < (-delta / t).exp() {
                            accept = true;
                        }
                    }
                    if accept {
                        cur_order = cand;
                        cur_len = len;
                        cur_vias = vias;
                        cur_ov = ov;
                        cur_score = sc;
                    }
                }
            }
            let _ = cur_vias;
        }
    }
    // Via-pad overlap repair: if a clean route still has vias overlapping
    // pad copper, reserve a nearby clean grid spot for each offending via's
    // net and re-route; other nets are kept out of that landing disk.
    if best_failed.is_empty() && via_pad_overlaps(&data, &best_ops) > 0 {
        let mut reserved: Vec<(String, f64, f64)> = Vec::new();
        for _round in 0..4 {
            let cur_ov = via_pad_overlaps(&data, &best_ops);
            if cur_ov == 0 {
                break;
            }
            let thresh = VIA_SIZE / 2.0 + 0.01;
            let mut added = false;
            for op in &best_ops {
                let SegmentOp::Via { net, x, y } = op else { continue };
                if !data.pads.iter().any(|p| p.shape.dist_point(*x, *y) < thresh) {
                    continue;
                }
                if reserved.iter().any(|(n, rx, ry)| n == net && (rx - x).abs() < 1e-6 && (ry - y).abs() < 1e-6) {
                    continue;
                }
                // nearest grid-aligned spot with no pad overlap and full
                // clearance to all other-net pads
                let mut best: Option<(i64, f64, f64)> = None;
                for dy in -6i64..=6 {
                    for dx in -6i64..=6 {
                        if dx == 0 && dy == 0 {
                            continue;
                        }
                        let cx = *x + dx as f64 * PITCH;
                        let cy = *y + dy as f64 * PITCH;
                        let mut ok = true;
                        for p in &data.pads {
                            let d = p.shape.dist_point(cx, cy);
                            let need = if &p.net == net {
                                VIA_SIZE / 2.0 + 0.01
                            } else {
                                VIA_SIZE / 2.0 + CLEARANCE + 0.01
                            };
                            if d < need {
                                ok = false;
                                break;
                            }
                        }
                        if !ok {
                            continue;
                        }
                        let d2 = dx * dx + dy * dy;
                        if best.map(|(bd, _, _)| d2 < bd).unwrap_or(true) {
                            best = Some((d2, cx, cy));
                        }
                    }
                }
                if let Some((_, cx, cy)) = best {
                    if !reserved.iter().any(|(n, rx, ry)| n == net && (rx - cx).abs() < 1e-6 && (ry - cy).abs() < 1e-6) {
                        reserved.push((net.clone(), cx, cy));
                        added = true;
                    }
                }
            }
            if !added {
                break;
            }
            let (o3, r3, f3, b3) = route_attempt(&data, &net_names, &best_order, &reserved)?;
            if f3.is_empty() {
                let ov3 = via_pad_overlaps(&data, &o3);
                if ov3 < cur_ov {
                    best_ops = o3;
                    best_routed = r3;
                    best_fweight = 0;
                }
            } else {
                break;
            }
        }
    }
    let ops = cleanup_ops(best_ops, &data, &net_names);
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
    let final_data = geom::extract(board);
    crate::live::publish(
        final_data,
        "route",
        &format!("routing complete ({} unrouted)", best_failed.len()),
        total_nets,
        total_nets,
        true,
    );
    Ok(RouteResult {
        routed: best_routed,
        unrouted: best_failed.len(),
        nets_failed: best_failed,
        seconds: t0.elapsed().as_secs_f64(),
    })
}
