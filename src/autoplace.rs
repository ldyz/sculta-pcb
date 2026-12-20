//! Native board auto-placement: HPWL + footprint-overlap + engineering
//! constraint simulated annealing.
//!
//! Parts with an explicit placement stay fixed; the rest are packed inside the
//! board (or an estimated region) and optimized for:
//!   - wirelength (HPWL of every net),
//!   - courtyard overlap, board-edge keep-in and pad-copper edge clearance,
//!   - edge anchors: board connectors overhang a board edge, antennas sit at
//!     the board edge,
//!   - local proximity: crystal and small passives near the IC pins they
//!     connect to, RF feed/matching network pulled towards the antenna.
//! Deterministic (fixed PRNG seeds, nets supplied sorted).

#[derive(Clone, Debug)]
pub struct PlacePart {
    /// Reference designator (R1, U1, J1, ANT1...).
    pub reference: String,
    /// Footprint `lib:name`.
    pub package: String,
    /// Local unrotated courtyard bbox (minx, maxx, miny, maxy).
    pub bbox: (f64, f64, f64, f64),
    /// Local bbox of pad copper (minx, maxx, miny, maxy).
    pub copper: (f64, f64, f64, f64),
    /// Local pad origins (pin number, x, y).
    pub pads: Vec<(String, f64, f64)>,
    /// Fixed placement if already specified explicitly.
    pub fixed: Option<(f64, f64, f64)>,
}

#[derive(Clone, Debug)]
pub struct PlaceNet {
    pub name: String,
    pub pins: Vec<(usize, String)>,
}

pub struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn f(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.f()
    }
}

fn rot2(x: f64, y: f64, deg: f64) -> (f64, f64) {
    let (s, c) = deg.to_radians().sin_cos();
    (x * c - y * s, x * s + y * c)
}

/// World displacement of a local vector rotated by footprint rotation `rot`.
/// Placement rotations are multiples of 90 degrees.
#[inline]
fn rot_fast(x: f64, y: f64, rot: f64) -> (f64, f64) {
    let q = (rot / 90.0).round();
    if (q * 90.0 - rot).abs() < 1e-6 {
        match (q as i64).rem_euclid(4) {
            0 => (x, y),
            1 => (y, -x),
            2 => (-x, -y),
            _ => (-y, x),
        }
    } else {
        rot2(x, y, -rot)
    }
}

/// World AABB of a rotated local box.
#[inline]
fn world_box(bb: (f64, f64, f64, f64), x: f64, y: f64, rot: f64) -> (f64, f64, f64, f64) {
    let (x0, x1, y0, y1) = bb;
    let q = (rot / 90.0).round();
    if (q * 90.0 - rot).abs() < 1e-6 {
        let (a, b, c, d) = match (q as i64).rem_euclid(4) {
            0 => (x0, x1, y0, y1),
            1 => (y0, y1, -x1, -x0),
            2 => (-x1, -x0, -y1, -y0),
            _ => (-y1, -y0, x0, x1),
        };
        (x + a, x + b, y + c, y + d)
    } else {
        let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
        let mut minx = f64::INFINITY;
        let mut maxx = f64::NEG_INFINITY;
        let mut miny = f64::INFINITY;
        let mut maxy = f64::NEG_INFINITY;
        for (cx, cy) in corners {
            let (rx, ry) = rot2(cx, cy, -rot);
            minx = minx.min(x + rx);
            maxx = maxx.max(x + rx);
            miny = miny.min(y + ry);
            maxy = maxy.max(y + ry);
        }
        (minx, maxx, miny, maxy)
    }
}

#[inline]
fn pad_world(x: f64, y: f64, rot: f64, lx: f64, ly: f64) -> (f64, f64) {
    let (rx, ry) = rot_fast(lx, ly, rot);
    (x + rx, y + ry)
}

#[derive(Clone, Debug)]
struct NetPin {
    part: usize,
    /// Local pad coordinates of this pin (may be several, e.g. thermal vias).
    pads: Vec<(f64, f64)>,
}

#[derive(Clone, Copy, Debug)]
enum Anchor {
    /// Antenna / wire pad: courtyard should sit within ~1 mm of a board edge.
    Antenna,
    /// Connector: outer face (local unit vector `ext`) overhangs an edge by `overhang`.
    Connector { ext: (f64, f64), overhang: f64 },
}

#[derive(Clone, Debug)]
struct Attract {
    part: usize,
    src: Vec<(f64, f64)>,
    targets: Vec<(usize, Vec<(f64, f64)>)>,
    weight: f64,
    /// Only the distance beyond this limit is penalized.
    limit: f64,
}

fn is_gnd(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    u.contains("GND") || u == "VSS" || u.starts_with("VSS_")
}

fn is_ic(parts: &[PlacePart], i: usize) -> bool {
    let p = &parts[i];
    let up = &p.reference;
    if up.starts_with("TP") || up.starts_with('J') || up.starts_with('P') {
        return false;
    }
    if up.starts_with('U') || up.starts_with('I') {
        return true;
    }
    if p.pads.len() >= 8 {
        return true;
    }
    let pk = p.package.to_ascii_lowercase();
    pk.contains("qfn") || pk.contains("qfp") || pk.contains("bga") || pk.contains("soic") || pk.contains("tssop")
}

/// Local outward normal of a connector footprint: the side of the courtyard
/// with the largest margin to the pad origins (e.g. USB-C plug body overhang).
fn connector_exterior(p: &PlacePart) -> (f64, f64) {
    let (x0, x1, y0, y1) = p.bbox;
    if p.pads.is_empty() {
        return (0.0, -1.0);
    }
    let (mut px0, mut px1, mut py0, mut py1) = (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);
    for (_, x, y) in &p.pads {
        px0 = px0.min(*x);
        px1 = px1.max(*x);
        py0 = py0.min(*y);
        py1 = py1.max(*y);
    }
    let gaps = [
        (px0 - x0, (-1.0, 0.0)),
        (x1 - px1, (1.0, 0.0)),
        (py0 - y0, (0.0, -1.0)),
        (y1 - py1, (0.0, 1.0)),
    ];
    let mut best = gaps[0];
    for g in gaps.iter().skip(1) {
        if g.0 > best.0 + 0.05 {
            best = *g;
        }
    }
    best.1
}

fn pin_local(p: &PlacePart, pin: &str) -> Vec<(f64, f64)> {
    p.pads.iter().filter(|(num, _, _)| num == pin).map(|(_, x, y)| (*x, *y)).collect()
}

fn build_constraints(parts: &[PlacePart], nets: &[PlaceNet]) -> (Vec<Option<Anchor>>, Vec<Attract>) {
    let n = parts.len();
    let mut anchors: Vec<Option<Anchor>> = vec![None; n];
    let mut attracts: Vec<Attract> = Vec::new();

    // pin -> net map per part
    let mut part_nets: Vec<Vec<(String, String)>> = vec![Vec::new(); n];
    for net in nets {
        for (pi, pin) in &net.pins {
            if *pi < n {
                part_nets[*pi].push((pin.clone(), net.name.clone()));
            }
        }
    }
    let net_by_name = |name: &str| -> Vec<(usize, String)> {
        nets.iter().find(|nn| nn.name == name).map(|nn| nn.pins.clone()).unwrap_or_default()
    };
    let attract_scale: f64 = std::env::var("SCULTA_PCB_AP_ATTRACT").ok().and_then(|v| v.parse().ok()).unwrap_or(1.0);

    // ---- edge anchors
    let mut antenna_nets: Vec<String> = Vec::new();
    let mut antenna_parts: Vec<usize> = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        let up = p.reference.to_ascii_uppercase();
        let pk = p.package.to_ascii_lowercase();
        let is_ant = up.starts_with("ANT") || pk.contains("antenna");
        let is_conn = up.starts_with('J') && pk.contains("connector_")
            || pk.contains("usb") || pk.contains("hdmi") || pk.contains("rj45") || pk.contains("barreljack") || pk.contains("audiojack");
        if is_ant {
            anchors[i] = Some(Anchor::Antenna);
            antenna_parts.push(i);
            for (_, netname) in &part_nets[i] {
                if !antenna_nets.contains(netname) {
                    antenna_nets.push(netname.clone());
                }
            }
        } else if is_conn {
            anchors[i] = Some(Anchor::Connector { ext: connector_exterior(p), overhang: 0.45 });
        }
    }

    // ---- proximity: small passives (C/R/L/D/Y/F) next to an IC pin they connect to
    for (i, p) in parts.iter().enumerate() {
        let up = p.reference.to_ascii_uppercase();
        let first = up.chars().next().unwrap_or(' ');
        if !matches!(first, 'C' | 'R' | 'L' | 'D' | 'Y' | 'F') {
            continue;
        }
        let pk = p.package.to_ascii_lowercase();
        let is_xtal = first == 'Y' || pk.contains("crystal") || pk.contains("resonator");
        for (pin, netname) in &part_nets[i] {
            if is_gnd(netname) {
                continue;
            }
            let src = pin_local(p, pin);
            if src.is_empty() {
                continue;
            }
            let targets: Vec<(usize, Vec<(f64, f64)>)> = net_by_name(netname)
                .into_iter()
                .filter(|(ti, _)| *ti != i && *ti < n && is_ic(parts, *ti))
                .filter_map(|(ti, tp)| {
                    let loc = pin_local(&parts[ti], &tp);
                    if loc.is_empty() { None } else { Some((ti, loc)) }
                })
                .collect();
            if targets.is_empty() {
                continue;
            }
            let (weight, limit) = if is_xtal { (12.0, 5.0) } else { (3.0, 3.0) };
            attracts.push(Attract { part: i, src, targets, weight: weight * attract_scale, limit });
        }
    }

    // RF feed / matching chain is left to HPWL net lengths: the chain nets
    // pull the passives compactly between the MCU RF pins and the edge antenna.
    let _ = (&antenna_nets, &antenna_parts);

    (anchors, attracts)
}

struct Problem<'a> {
    parts: &'a [PlacePart],
    /// Per net: pad groups (part index + local pad coords).
    nets: Vec<Vec<NetPin>>,
    /// Per part: (net index, local pad coords of this part on that net).
    part_pins: Vec<Vec<(usize, Vec<(f64, f64)>)>>,
    /// Movable part indices.
    movable: Vec<usize>,
    /// Optimization region.
    region: (f64, f64),
    anchors: Vec<Option<Anchor>>,
    attracts: Vec<Attract>,
    gap: f64,
    gap_ic: f64,
    ic: Vec<bool>,
    ov_weight: f64,
}

impl<'a> Problem<'a> {
    #[inline]
    fn hpwl(&self, pos: &[(f64, f64, f64)]) -> f64 {
        let mut h = 0.0;
        for net in &self.nets {
            if net.len() < 2 {
                continue;
            }
            let (mut minx, mut maxx, mut miny, mut maxy) = (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);
            let mut any = false;
            for np in net {
                let (x, y, r) = pos[np.part];
                for &(lx, ly) in &np.pads {
                    let (wx, wy) = pad_world(x, y, r, lx, ly);
                    minx = minx.min(wx);
                    maxx = maxx.max(wx);
                    miny = miny.min(wy);
                    maxy = maxy.max(wy);
                    any = true;
                }
            }
            if any {
                h += (maxx - minx) + (maxy - miny);
            }
        }
        h
    }

    fn breakdown(&self, pos: &[(f64, f64, f64)]) -> (f64, f64, f64, f64) {
        let hpwl = self.hpwl(pos);
        let bb: Vec<(f64, f64, f64, f64)> = (0..self.parts.len())
            .map(|i| world_box(self.parts[i].bbox, pos[i].0, pos[i].1, pos[i].2))
            .collect();
        let mut ov = 0.0;
        for i in 0..bb.len() {
            let a = bb[i];
            for j in i + 1..bb.len() {
                let b = bb[j];
                let gap = if self.ic[i] || self.ic[j] { self.gap_ic } else { self.gap };
                let ox = (a.1.min(b.1) - a.0.max(b.0) + gap).max(0.0);
                let oy = (a.3.min(b.3) - a.2.max(b.2) + gap).max(0.0);
                if ox > 0.0 && oy > 0.0 {
                    ov += self.ov_weight * ox * oy;
                }
            }
        }
        // region / edge constraints
        let (rw, rh) = self.region;
        let mut ed = 0.0;
        let edge = 0.02; // courtyard may touch the board edge
        let cu_edge = 0.52; // pad copper keeps >= 0.5 mm clearance to the outline
        for (i, &(minx, maxx, miny, maxy)) in bb.iter().enumerate() {
            let (x, y, r) = pos[i];
            let cb = world_box(self.parts[i].copper, x, y, r);
            let cpen = (cu_edge - cb.0).max(0.0) + (cb.1 - (rw - cu_edge)).max(0.0) + (cu_edge - cb.2).max(0.0) + (cb.3 - (rh - cu_edge)).max(0.0);
            if cpen > 0.0 {
                ed += 50000.0 * cpen;
            }
            match self.anchors[i] {
                None => {
                    let pen = (edge - minx).max(0.0) + (maxx - (rw - edge)).max(0.0) + (edge - miny).max(0.0) + (maxy - (rh - edge)).max(0.0);
                    if pen > 0.0 {
                        ed += 50000.0 * pen;
                    }
                }
                Some(Anchor::Antenna) => {
                    let pen = (edge - minx).max(0.0) + (maxx - (rw - edge)).max(0.0) + (edge - miny).max(0.0) + (maxy - (rh - edge)).max(0.0);
                    if pen > 0.0 {
                        ed += 50000.0 * pen;
                    }
                    let d = minx.min(rw - maxx).min(miny).min(rh - maxy);
                    if d > 1.2 {
                        ed += 2500.0 * (d - 1.2);
                    }
                }
                Some(Anchor::Connector { ext, overhang }) => {
                    let (nx, ny) = rot_fast(ext.0, ext.1, r);
                    let ideals = [
                        ((-1.0, 0.0), minx, -overhang),
                        ((1.0, 0.0), maxx, rw + overhang),
                        ((0.0, -1.0), miny, -overhang),
                        ((0.0, 1.0), maxy, rh + overhang),
                    ];
                    let mut best: Option<(f64, usize)> = None;
                    for (ei, &((ex, ey), side, ideal)) in ideals.iter().enumerate() {
                        let dot = nx * ex + ny * ey;
                        if dot >= 0.7 {
                            let err = (side - ideal).abs();
                            if best.map(|(b, _)| err < b).unwrap_or(true) {
                                best = Some((err, ei));
                            }
                        }
                    }
                    if let Some((err, ei)) = best {
                        ed += 5000.0 * err;
                        let lat = match ei {
                            0 | 1 => (edge - miny).max(0.0) + (maxy - (rh - edge)).max(0.0) + if ei == 0 { (maxx - (rw - edge)).max(0.0) } else { (edge - minx).max(0.0) },
                            _ => (edge - minx).max(0.0) + (maxx - (rw - edge)).max(0.0) + if ei == 2 { (maxy - (rh - edge)).max(0.0) } else { (edge - miny).max(0.0) },
                        };
                        if lat > 0.0 {
                            ed += 50000.0 * lat;
                        }
                    } else {
                        let maxdot = [(-1.0, 0.0), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0)].iter().map(|(ex, ey)| nx * ex + ny * ey).fold(-1.0f64, f64::max);
                        ed += 8000.0 * (1.0 - maxdot);
                        let pen = (edge - minx).max(0.0) + (maxx - (rw - edge)).max(0.0) + (edge - miny).max(0.0) + (maxy - (rh - edge)).max(0.0);
                        if pen > 0.0 {
                            ed += 50000.0 * pen;
                        }
                    }
                }
            }
        }
        let mut at_cost = 0.0;
        for at in &self.attracts {
            let (sx, sy, sr) = pos[at.part];
            let mut best = f64::INFINITY;
            for &(lx, ly) in &at.src {
                let (wx, wy) = pad_world(sx, sy, sr, lx, ly);
                for (ti, tl) in &at.targets {
                    let (tx, ty, tr) = pos[*ti];
                    for &(lx2, ly2) in tl {
                        let (ux, uy) = pad_world(tx, ty, tr, lx2, ly2);
                        let d = (wx - ux).abs() + (wy - uy).abs();
                        if d < best {
                            best = d;
                        }
                    }
                }
            }
            if best.is_finite() {
                at_cost += at.weight * (best - at.limit).max(0.0);
            }
        }
        (hpwl, ov, ed, at_cost)
    }

    #[inline]
    fn cost(&self, pos: &[(f64, f64, f64)]) -> f64 {
        let (h, o, e, a) = self.breakdown(pos);
        h + o + e + a
    }

    /// Ratsnest crossing count: MST straight segments per net, proper
    /// intersections between segments of different nets.
    fn crossings(&self, pos: &[(f64, f64, f64)]) -> usize {
        fn seg_cross(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> bool {
            let o = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| (q.0 - p.0) * (r.1 - p.1) - (q.1 - p.1) * (r.0 - p.0);
            let o1 = o(a, b, c);
            let o2 = o(a, b, d);
            let o3 = o(c, d, a);
            let o4 = o(c, d, b);
            o1 * o2 < -1e-9 && o3 * o4 < -1e-9
        }
        let mut edges: Vec<(usize, (f64, f64), (f64, f64))> = Vec::new();
        for (ni, net) in self.nets.iter().enumerate() {
            let mut pts: Vec<(f64, f64)> = Vec::new();
            for np in net {
                if np.pads.is_empty() {
                    continue;
                }
                let (x, y, r) = pos[np.part];
                let mut sx = 0.0;
                let mut sy = 0.0;
                for &(lx, ly) in &np.pads {
                    let (wx, wy) = pad_world(x, y, r, lx, ly);
                    sx += wx;
                    sy += wy;
                }
                let k = np.pads.len() as f64;
                pts.push((sx / k, sy / k));
            }
            let n = pts.len();
            if n < 2 {
                continue;
            }
            let mut in_tree = vec![false; n];
            in_tree[0] = true;
            for _ in 1..n {
                let mut best = (f64::INFINITY, 0usize, 0usize);
                for i in 0..n {
                    if !in_tree[i] {
                        continue;
                    }
                    for j in 0..n {
                        if in_tree[j] {
                            continue;
                        }
                        let dx = pts[i].0 - pts[j].0;
                        let dy = pts[i].1 - pts[j].1;
                        let d = dx * dx + dy * dy;
                        if d < best.0 {
                            best = (d, i, j);
                        }
                    }
                }
                in_tree[best.2] = true;
                edges.push((ni, pts[best.1], pts[best.2]));
            }
        }
        let mut cnt = 0usize;
        for i in 0..edges.len() {
            for j in i + 1..edges.len() {
                if edges[i].0 == edges[j].0 {
                    continue;
                }
                if seg_cross(edges[i].1, edges[i].2, edges[j].1, edges[j].2) {
                    cnt += 1;
                }
            }
        }
        cnt
    }
}

/// HPWL-directed move: relocate a part near the net-bbox centers of its
/// small nets (jumps across overlap barriers that single-step SA cannot).
fn dir_pull(prob: &Problem, rng: &mut Rng, cand: &mut [(f64, f64, f64)], movable: &[usize]) -> bool {
    let mi = movable[(rng.next() as usize) % movable.len()];
    let (cx, cy, cr) = cand[mi];
    let mut sx = 0.0;
    let mut sy = 0.0;
    let mut wsum = 0.0;
    for (ni, src) in &prob.part_pins[mi] {
        let net = &prob.nets[*ni];
        if net.len() < 2 || net.len() > 10 {
            continue;
        }
        let (mut minx, mut maxx, mut miny, mut maxy) = (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);
        let mut any = false;
        for np in net {
            if np.part == mi {
                continue;
            }
            let (qx, qy, qr) = cand[np.part];
            for &(lx, ly) in &np.pads {
                let (wx, wy) = pad_world(qx, qy, qr, lx, ly);
                minx = minx.min(wx);
                maxx = maxx.max(wx);
                miny = miny.min(wy);
                maxy = maxy.max(wy);
                any = true;
            }
        }
        if !any || src.is_empty() {
            continue;
        }
        let (lx, ly) = src[0];
        let (rx, ry) = rot_fast(lx, ly, cr);
        sx += (minx + maxx) / 2.0 - rx;
        sy += (miny + maxy) / 2.0 - ry;
        wsum += 1.0;
    }
    if wsum <= 0.0 {
        return false;
    }
    let tx = sx / wsum;
    let ty = sy / wsum;
    let alpha = rng.range(0.35, 1.0);
    let jit = rng.range(-0.3, 0.3);
    cand[mi] = (cx + (tx - cx) * alpha + jit, cy + (ty - cy) * alpha - jit, cr);
    true
}


/// Incremental (single-part) cost evaluation helpers.
struct SingleOld {
    nets: Vec<(usize, f64)>,
    attr_ids: Vec<usize>,
    old_bb: (f64, f64, f64, f64),
    old_edge: f64,
    old_attr: f64,
    old_ov: f64,
    others: Vec<(f64, f64, f64, f64)>,
}

impl<'a> Problem<'a> {
    fn net_hpwl_one(&self, ni: usize, pos: &[(f64, f64, f64)], i: usize, cand: (f64, f64, f64)) -> f64 {
        let net = &self.nets[ni];
        if net.len() < 2 {
            return 0.0;
        }
        let (mut minx, mut maxx, mut miny, mut maxy) = (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);
        let mut any = false;
        for np in net {
            let (x, y, r) = if np.part == i { cand } else { pos[np.part] };
            for &(lx, ly) in &np.pads {
                let (wx, wy) = pad_world(x, y, r, lx, ly);
                minx = minx.min(wx);
                maxx = maxx.max(wx);
                miny = miny.min(wy);
                maxy = maxy.max(wy);
                any = true;
            }
        }
        if any { (maxx - minx) + (maxy - miny) } else { 0.0 }
    }

    fn edge_part(&self, i: usize, pose: (f64, f64, f64)) -> f64 {
        let (x, y, r) = pose;
        let bb = world_box(self.parts[i].bbox, x, y, r);
        let (minx, maxx, miny, maxy) = bb;
        let (rw, rh) = self.region;
        let mut ed = 0.0;
        let edge = 0.02;
        let cu_edge = 0.52;
        let cb = world_box(self.parts[i].copper, x, y, r);
        let cpen = (cu_edge - cb.0).max(0.0) + (cb.1 - (rw - cu_edge)).max(0.0) + (cu_edge - cb.2).max(0.0) + (cb.3 - (rh - cu_edge)).max(0.0);
        if cpen > 0.0 {
            ed += 50000.0 * cpen;
        }
        match self.anchors[i] {
            None => {
                let pen = (edge - minx).max(0.0) + (maxx - (rw - edge)).max(0.0) + (edge - miny).max(0.0) + (maxy - (rh - edge)).max(0.0);
                if pen > 0.0 {
                    ed += 50000.0 * pen;
                }
            }
            Some(Anchor::Antenna) => {
                let pen = (edge - minx).max(0.0) + (maxx - (rw - edge)).max(0.0) + (edge - miny).max(0.0) + (maxy - (rh - edge)).max(0.0);
                if pen > 0.0 {
                    ed += 50000.0 * pen;
                }
                let d = minx.min(rw - maxx).min(miny).min(rh - maxy);
                if d > 1.2 {
                    ed += 2500.0 * (d - 1.2);
                }
            }
            Some(Anchor::Connector { ext, overhang }) => {
                let (nx, ny) = rot_fast(ext.0, ext.1, r);
                let ideals = [
                    ((-1.0, 0.0), minx, -overhang),
                    ((1.0, 0.0), maxx, rw + overhang),
                    ((0.0, -1.0), miny, -overhang),
                    ((0.0, 1.0), maxy, rh + overhang),
                ];
                let mut best: Option<(f64, usize)> = None;
                for (ei, &((ex, ey), side, ideal)) in ideals.iter().enumerate() {
                    let dot = nx * ex + ny * ey;
                    if dot >= 0.7 {
                        let err = (side - ideal).abs();
                        if best.map(|(b, _)| err < b).unwrap_or(true) {
                            best = Some((err, ei));
                        }
                    }
                }
                if let Some((err, ei)) = best {
                    ed += 5000.0 * err;
                    let lat = match ei {
                        0 | 1 => (edge - miny).max(0.0) + (maxy - (rh - edge)).max(0.0) + if ei == 0 { (maxx - (rw - edge)).max(0.0) } else { (edge - minx).max(0.0) },
                        _ => (edge - minx).max(0.0) + (maxx - (rw - edge)).max(0.0) + if ei == 2 { (maxy - (rh - edge)).max(0.0) } else { (edge - miny).max(0.0) },
                    };
                    if lat > 0.0 {
                        ed += 50000.0 * lat;
                    }
                } else {
                    let maxdot = [(-1.0, 0.0), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0)].iter().map(|(ex, ey)| nx * ex + ny * ey).fold(-1.0f64, f64::max);
                    ed += 8000.0 * (1.0 - maxdot);
                    let pen = (edge - minx).max(0.0) + (maxx - (rw - edge)).max(0.0) + (edge - miny).max(0.0) + (maxy - (rh - edge)).max(0.0);
                    if pen > 0.0 {
                        ed += 50000.0 * pen;
                    }
                }
            }
        }
        ed
    }

    fn attr_one(&self, at: &Attract, pos: &[(f64, f64, f64)], i: usize, cand: (f64, f64, f64)) -> f64 {
        let (sx, sy, sr) = if at.part == i { cand } else { pos[at.part] };
        let mut best = f64::INFINITY;
        for &(lx, ly) in &at.src {
            let (wx, wy) = pad_world(sx, sy, sr, lx, ly);
            for (ti, tl) in &at.targets {
                let (tx, ty, tr) = if *ti == i { cand } else { pos[*ti] };
                for &(lx2, ly2) in tl {
                    let (ux, uy) = pad_world(tx, ty, tr, lx2, ly2);
                    let d = (wx - ux).abs() + (wy - uy).abs();
                    if d < best {
                        best = d;
                    }
                }
            }
        }
        if best.is_finite() { at.weight * (best - at.limit).max(0.0) } else { 0.0 }
    }

    fn pair_ov(&self, i: usize, j: usize, a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)) -> f64 {
        let gap = if self.ic[i] || self.ic[j] { self.gap_ic } else { self.gap };
        let ox = (a.1.min(b.1) - a.0.max(b.0) + gap).max(0.0);
        let oy = (a.3.min(b.3) - a.2.max(b.2) + gap).max(0.0);
        if ox > 0.0 && oy > 0.0 { self.ov_weight * ox * oy } else { 0.0 }
    }

    fn prepare_single(&self, pos: &[(f64, f64, f64)], i: usize) -> SingleOld {
        let mut net_ids: Vec<usize> = self.part_pins[i].iter().map(|(ni, _)| *ni).collect();
        net_ids.sort_unstable();
        net_ids.dedup();
        let nets = net_ids.iter().map(|&ni| (ni, self.net_hpwl_one(ni, pos, i, pos[i]))).collect();
        let old_pose = pos[i];
        let attr_ids: Vec<usize> = self.attracts.iter().enumerate().filter(|(_, at)| at.part == i || at.targets.iter().any(|(ti, _)| *ti == i)).map(|(k, _)| k).collect();
        let old_attr: f64 = attr_ids.iter().map(|&k| self.attr_one(&self.attracts[k], pos, i, old_pose)).sum();
        let old_edge = self.edge_part(i, old_pose);
        let old_bb = world_box(self.parts[i].bbox, old_pose.0, old_pose.1, old_pose.2);
        let others: Vec<(f64, f64, f64, f64)> = (0..self.parts.len()).map(|j| world_box(self.parts[j].bbox, pos[j].0, pos[j].1, pos[j].2)).collect();
        let old_ov: f64 = (0..self.parts.len()).filter(|&j| j != i).map(|j| self.pair_ov(i, j, old_bb, others[j])).sum();
        SingleOld { nets, attr_ids, old_bb, old_edge, old_attr, old_ov, others }
    }

    fn eval_single(&self, pos: &[(f64, f64, f64)], i: usize, cand: (f64, f64, f64), old: &SingleOld) -> f64 {
        let mut c = 0.0;
        for &(ni, old_h) in &old.nets {
            c += self.net_hpwl_one(ni, pos, i, cand) - old_h;
        }
        c += self.edge_part(i, cand) - old.old_edge;
        let attr: f64 = old.attr_ids.iter().map(|&k| self.attr_one(&self.attracts[k], pos, i, cand)).sum();
        c += attr - old.old_attr;
        let bb = world_box(self.parts[i].bbox, cand.0, cand.1, cand.2);
        let mut ov = 0.0;
        for (j, ob) in old.others.iter().enumerate() {
            if j != i {
                ov += self.pair_ov(i, j, bb, *ob);
            }
        }
        c += ov - old.old_ov;
        c
    }
}


fn random_init(parts: &[PlacePart], movable: &[usize], region: (f64, f64), rng: &mut Rng) -> Vec<(f64, f64, f64)> {
    let mut pos = vec![(0.0, 0.0, 0.0); parts.len()];
    let mut order = movable.to_vec();
    for k in (1..order.len()).rev() {
        let j = (rng.next() as usize) % (k + 1);
        order.swap(k, j);
    }
    let mut placed: Vec<(f64, f64, f64, f64)> = Vec::new();
    for &i in &order {
        let p = &parts[i];
        let mut best_pose = (region.0 / 2.0, region.1 / 2.0, 0.0);
        let mut best_ov = f64::INFINITY;
        for _ in 0..80 {
            let rot = ([0.0, 90.0, 180.0, 270.0][(rng.next() % 4) as usize]) as f64;
            let x = rng.range(-1.0, region.0 + 1.0);
            let y = rng.range(-1.0, region.1 + 1.0);
            let bb = world_box(p.bbox, x, y, rot);
            let mut ov = 0.0;
            for q in &placed {
                let ox = (bb.1.min(q.1) - bb.0.max(q.0) + 0.1).max(0.0);
                let oy = (bb.3.min(q.3) - bb.2.max(q.2) + 0.1).max(0.0);
                ov += ox * oy;
            }
            if ov < best_ov {
                best_ov = ov;
                best_pose = (x, y, rot);
                if ov == 0.0 {
                    break;
                }
            }
        }
        pos[i] = best_pose;
        placed.push(world_box(p.bbox, best_pose.0, best_pose.1, best_pose.2));
    }
    pos
}

/// Coordinate-descent single-part relocations on a grid with refinement.
/// Returns (new pose, best delta) and total sweep improvement.
fn sweep_part(prob: &Problem, pos: &mut [(f64, f64, f64)], i: usize) -> f64 {
    let old = prob.prepare_single(pos, i);
    let old_pose = pos[i];
    let mut best_pose = old_pose;
    let mut best_delta = 0.0;
    let (rw, rh) = prob.region;
    let mut eval = |cand: (f64, f64, f64)| -> f64 { prob.eval_single(pos, i, cand, &old) };
    let step = 1.0;
    let xs: Vec<f64> = {
        let mut v = Vec::new();
        let mut x = -2.0;
        while x <= rw + 2.0 {
            v.push(x);
            x += step;
        }
        v
    };
    let ys: Vec<f64> = {
        let mut v = Vec::new();
        let mut y = -2.0;
        while y <= rh + 2.0 {
            v.push(y);
            y += step;
        }
        v
    };
    for &x in &xs {
        for &y in &ys {
            for rot in [0.0, 90.0, 180.0, 270.0] {
                if (x - old_pose.0).abs() < 1e-9 && (y - old_pose.1).abs() < 1e-9 && (rot - old_pose.2).abs() < 1e-9 {
                    continue;
                }
                let cand = (x, y, rot);
                let d = eval(cand);
                if d < best_delta {
                    best_delta = d;
                    best_pose = cand;
                }
            }
        }
    }
    // refine around best
    let mut span = step;
    while span > 0.06 {
        span *= 0.5;
        let base = best_pose;
        let mut best_local = base;
        let mut best_local_d = best_delta;
        for ix in -1..=1 {
            for iy in -1..=1 {
                if ix == 0 && iy == 0 {
                    continue;
                }
                for rot in [base.2] {
                    let cand = (base.0 + ix as f64 * span, base.1 + iy as f64 * span, rot);
                    let d = eval(cand);
                    if d < best_local_d - 1e-9 {
                        best_local_d = d;
                        best_local = cand;
                    }
                }
            }
        }
        if best_local_d < best_delta - 1e-9 {
            best_delta = best_local_d;
            best_pose = best_local;
        }
    }
    if best_delta < -1e-9 {
        pos[i] = best_pose;
        best_delta
    } else {
        0.0
    }
}

fn coordinate_sweeps<'a>(prob: &Problem<'a>, pos: &mut [(f64, f64, f64)], rng: &mut Rng, max_sweeps: usize) -> f64 {
    let mut total = 0.0;
    for _ in 0..max_sweeps {
        let mut order = prob.movable.clone();
        // shuffle
        for k in (1..order.len()).rev() {
            let j = (rng.next() as usize) % (k + 1);
            order.swap(k, j);
        }
        let mut gain = 0.0;
        for &i in &order {
            gain += sweep_part(prob, pos, i);
        }
        total += gain;
        if gain > -0.05 {
            break;
        }
    }
    total
}


/// Crossing-aware local polish: small moves/rotations around the current
/// position, minimizing cost + cross_w * crossings. Evaluates the full
/// objective (including ratsnest crossings) per candidate, so it is used
/// only on the selected placement.
fn polish_crossings(prob: &Problem, pos: &mut [(f64, f64, f64)], cross_w: f64, sweeps: usize) -> f64 {
    if cross_w <= 0.0 {
        return 0.0;
    }
    let mut rng = Rng(0xDEAD_BEEF_1234_5678);
    let mut total_gain = 0.0;
    for _sw in 0..sweeps {
        let mut order = prob.movable.clone();
        for k in (1..order.len()).rev() {
            let j = (rng.next() as usize) % (k + 1);
            order.swap(k, j);
        }
        let mut gain = 0.0;
        for &i in &order {
            let old = prob.prepare_single(pos, i);
            let base = prob.cost(pos);
            let base_score = base + cross_w * (prob.crossings(pos) as f64);
            let cur = pos[i];
            let mut best_pose = cur;
            let mut best_score = base_score;
            let span = 3.0;
            let mut dxs: Vec<f64> = vec![-span, -2.0, -1.0, 0.0, 1.0, 2.0, span];
            dxs.dedup();
            for &dx in &dxs {
                for &dy in &dxs {
                    for rot in [0.0, 90.0, 180.0, 270.0] {
                        if dx == 0.0 && dy == 0.0 && (rot - cur.2).abs() < 1e-9 {
                            continue;
                        }
                        let cand = (cur.0 + dx, cur.1 + dy, rot);
                        let dbase = prob.eval_single(pos, i, cand, &old);
                        if base + dbase > best_score + 400.0 {
                            continue;
                        }
                        pos[i] = cand;
                        let cr = prob.crossings(pos);
                        pos[i] = cur;
                        let score = base + dbase + cross_w * (cr as f64);
                        if score < best_score - 1e-6 {
                            best_score = score;
                            best_pose = cand;
                        }
                    }
                }
            }
            // local continuous refinement around best pose (keep rotation)
            let mut step = 0.5;
            while step > 0.08 {
                let bp = best_pose;
                let mut improved = false;
                for (ddx, ddy) in [(-1.0, 0.0), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0)] {
                    let cand = (bp.0 + ddx * step, bp.1 + ddy * step, bp.2);
                    let dbase = prob.eval_single(pos, i, cand, &old);
                    pos[i] = cand;
                    let cr = prob.crossings(pos);
                    pos[i] = cur;
                    let score = base + dbase + cross_w * (cr as f64);
                    if score < best_score - 1e-6 {
                        best_score = score;
                        best_pose = cand;
                        improved = true;
                    }
                }
                if !improved {
                    step *= 0.5;
                }
            }
            if (best_score - base_score).abs() > 1e-6 && best_score < base_score {
                gain += best_score - base_score;
                pos[i] = best_pose;
            }
        }
        total_gain += gain;
        if gain > -0.05 {
            break;
        }
    }
    total_gain
}

type Box4 = (f64, f64, f64, f64);

#[inline]
fn box_axis_gap(a: Box4, b: Box4) -> f64 {
    let gx = (a.0 - b.1).max(b.0 - a.1).max(0.0);
    let gy = (a.2 - b.3).max(b.2 - a.3).max(0.0);
    gx.max(gy)
}

#[inline]
fn box_dist(a: Box4, b: Box4) -> f64 {
    let gx = (a.0 - b.1).max(b.0 - a.1).max(0.0);
    let gy = (a.2 - b.3).max(b.2 - a.3).max(0.0);
    (gx * gx + gy * gy).sqrt()
}

/// GNN-guided local search helpers: legal local mutations of a placement
/// layout for surrogate evaluation with the native GNN (quality output).

fn boxes_overlap(a: Box4, b: Box4) -> bool {
    let eps = 1e-4;
    a.0 < b.1 - eps && b.0 < a.1 - eps && a.2 < b.3 - eps && b.2 < a.3 - eps
}

fn part_adjacency(n: usize, nets: &[PlaceNet]) -> Vec<Vec<usize>> {
    let mut adj = vec![Vec::new(); n];
    for net in nets {
        let mut parts: Vec<usize> = net.pins.iter().map(|(pi, _)| *pi).filter(|&i| i < n).collect();
        parts.sort_unstable();
        parts.dedup();
        if parts.len() < 2 {
            continue;
        }
        for &a in &parts {
            for &b in &parts {
                if a != b && !adj[a].contains(&b) {
                    adj[a].push(b);
                }
            }
        }
    }
    adj
}

fn bbox_center(b: Box4) -> (f64, f64) {
    (0.5 * (b.0 + b.1), 0.5 * (b.2 + b.3))
}

fn mutate_layout(
    parts: &[PlacePart],
    parent: &[(f64, f64, f64)],
    movable: &[usize],
    region: (f64, f64),
    adj: &[Vec<usize>],
    rng: &mut Rng,
) -> Option<Vec<(f64, f64, f64)>> {
    let n = parts.len();
    if movable.is_empty() {
        return None;
    }
    let cur_boxes: Vec<Box4> = (0..n)
        .map(|i| world_box(parts[i].bbox, parent[i].0, parent[i].1, parent[i].2))
        .collect();
    let cur_centers: Vec<(f64, f64)> = cur_boxes.iter().map(|&b| bbox_center(b)).collect();
    let eps = 1e-4;

    let inside = |b: Box4| -> bool {
        b.0 >= -eps && b.2 >= -eps && b.1 <= region.0 + eps && b.3 <= region.1 + eps
    };
    let clear_of = |nb: Box4, me: usize, skip: Option<usize>| -> bool {
        for j in 0..n {
            if j == me || Some(j) == skip {
                continue;
            }
            if boxes_overlap(nb, cur_boxes[j]) {
                return false;
            }
        }
        true
    };

    for _attempt in 0..16 {
        let a = movable[(rng.next() as usize) % movable.len()];
        let mode = rng.next() % 100;
        if mode < 50 {
            // local translation at a random scale
            let scale_idx = (rng.next() % 5) as usize;
            let mag = [0.5, 1.0, 2.0, 3.5, 6.0][scale_idx] * rng.range(0.6, 1.4);
            let ang = rng.range(0.0, std::f64::consts::TAU);
            let nx = parent[a].0 + ang.cos() * mag;
            let ny = parent[a].1 + ang.sin() * mag;
            let nb = world_box(parts[a].bbox, nx, ny, parent[a].2);
            if inside(nb) && clear_of(nb, a, None) {
                let mut c = parent.to_vec();
                c[a] = (nx, ny, parent[a].2);
                return Some(c);
            }
        } else if mode < 66 {
            // rotate by 90/180/270 degrees
            let steps = 1 + (rng.next() % 3);
            let nr = (parent[a].2 + 90.0 * steps as f64).rem_euclid(360.0);
            let nb = world_box(parts[a].bbox, parent[a].0, parent[a].1, nr);
            if inside(nb) && clear_of(nb, a, None) {
                let mut c = parent.to_vec();
                c[a] = (parent[a].0, parent[a].1, nr);
                return Some(c);
            }
        } else if mode < 80 && movable.len() >= 2 {
            // swap the positions (bbox centers) of two movable parts
            let b = movable[(rng.next() as usize) % movable.len()];
            if b == a {
                continue;
            }
            let (cax, cay) = cur_centers[a];
            let (cbx, cby) = cur_centers[b];
            let ax = parent[a].0 + (cbx - cax);
            let ay = parent[a].1 + (cby - cay);
            let bx = parent[b].0 + (cax - cbx);
            let by = parent[b].1 + (cay - cby);
            let nba = world_box(parts[a].bbox, ax, ay, parent[a].2);
            let nbb = world_box(parts[b].bbox, bx, by, parent[b].2);
            if inside(nba) && inside(nbb) && clear_of(nba, a, Some(b)) && clear_of(nbb, b, Some(a)) {
                let mut c = parent.to_vec();
                c[a] = (ax, ay, parent[a].2);
                c[b] = (bx, by, parent[b].2);
                return Some(c);
            }
        } else if !adj[a].is_empty() {
            // move toward the centroid of connected parts
            let (mut sx, mut sy) = (0.0, 0.0);
            for &nb_i in &adj[a] {
                sx += cur_centers[nb_i].0;
                sy += cur_centers[nb_i].1;
            }
            let k = adj[a].len() as f64;
            let tx = sx / k - cur_centers[a].0;
            let ty = sy / k - cur_centers[a].1;
            let dist = (tx * tx + ty * ty).sqrt();
            if dist < 0.05 {
                continue;
            }
            let frac = rng.range(0.2, 0.75).min(6.0 / dist);
            let nx = parent[a].0 + tx * frac;
            let ny = parent[a].1 + ty * frac;
            let nb = world_box(parts[a].bbox, nx, ny, parent[a].2);
            if inside(nb) && clear_of(nb, a, None) {
                let mut c = parent.to_vec();
                c[a] = (nx, ny, parent[a].2);
                return Some(c);
            }
        }
    }
    None
}

fn layout_pose_key(pos: &[(f64, f64, f64)]) -> String {
    let mut s = String::with_capacity(pos.len() * 12);
    for (x, y, r) in pos {
        s.push_str(&format!("{:.1},{:.1},{:.0};", x * 10.0, y * 10.0, r.rem_euclid(360.0)));
    }
    s
}

/// Extra placement features aimed at routability: copper gap to ICs, fanout
/// ring intrusion, local pad crowding, IC-pin escape blockage and net bbox
/// overlap.  These complement the cheap HPWL/crossing proxies.

fn lpath_cells(a: (f64, f64), b: (f64, f64), horizontal_first: bool,
               cgw: usize, cgh: usize, cell: f64) -> Vec<usize> {
    let cx = |x: f64| -> usize { ((x / cell).floor() as isize).clamp(0, cgw as isize - 1) as usize };
    let cy = |y: f64| -> usize { ((y / cell).floor() as isize).clamp(0, cgh as isize - 1) as usize };
    let (i0, j0) = (cx(a.0), cy(a.1));
    let (i1, j1) = (cx(b.0), cy(b.1));
    let mut cells: Vec<usize> = Vec::new();
    let mut push = |i: usize, j: usize| {
        let idx = j * cgw + i;
        if cells.last() != Some(&idx) {
            cells.push(idx);
        }
    };
    let hseg = |push: &mut dyn FnMut(usize, usize), j: usize| {
        if i0 <= i1 {
            for i in i0..=i1 { push(i, j); }
        } else {
            for i in (i1..=i0).rev() { push(i, j); }
        }
    };
    let vseg = |push: &mut dyn FnMut(usize, usize), i: usize| {
        if j0 <= j1 {
            for j in j0..=j1 { push(i, j); }
        } else {
            for j in (j1..=j0).rev() { push(i, j); }
        }
    };
    if horizontal_first {
        hseg(&mut push, j0);
        vseg(&mut push, i1);
    } else {
        vseg(&mut push, i0);
        hseg(&mut push, j1);
    }
    cells
}

fn placement_feat(prob: &Problem, parts: &[PlacePart], pos: &[(f64, f64, f64)]) -> (serde_json::Value, Vec<serde_json::Value>) {
    let (rw, rh) = prob.region;
    let n = parts.len();
    let bbs: Vec<Box4> = (0..n).map(|i| world_box(parts[i].bbox, pos[i].0, pos[i].1, pos[i].2)).collect();
    let cus: Vec<Box4> = (0..n).map(|i| world_box(parts[i].copper, pos[i].0, pos[i].1, pos[i].2)).collect();

    let mut bbox_area = 0.0;
    let mut cu_area = 0.0;
    for i in 0..n {
        bbox_area += (bbs[i].1 - bbs[i].0) * (bbs[i].3 - bbs[i].2);
        cu_area += (cus[i].1 - cus[i].0) * (cus[i].3 - cus[i].2);
    }

    let mut ic_cu_close = 0usize;
    let mut ic_cu_gap_pen = 0.0;
    let mut ic_ring_pen = 0.0;
    for i in 0..n {
        for j in (i + 1)..n {
            if prob.ic[i] != prob.ic[j] {
                let d = box_dist(cus[i], cus[j]);
                if d < 0.7 {
                    ic_cu_close += 1;
                    ic_cu_gap_pen += 0.7 - d;
                }
                let g = box_axis_gap(bbs[i], bbs[j]);
                if g < prob.gap_ic {
                    ic_ring_pen += prob.gap_ic - g;
                }
            }
        }
    }

    // World pad coordinates per part.
    let mut pads_by_part: Vec<Vec<(f64, f64)>> = vec![Vec::new(); n];
    let mut all_pads: Vec<(usize, f64, f64)> = Vec::new();
    for i in 0..n {
        let (x, y, r) = pos[i];
        for (_, lx, ly) in &parts[i].pads {
            let (wx, wy) = pad_world(x, y, r, *lx, *ly);
            pads_by_part[i].push((wx, wy));
            all_pads.push((i, wx, wy));
        }
    }

    // Local pad crowding: pairs of pads of different parts closer than 1 mm,
    // and 2 mm grid cell occupancy.
    let mut pad_close_1mm = 0usize;
    let mut pad_close_06mm = 0usize;
    let mut foreign_pads_1mm = vec![0usize; n];
    let mut foreign_pads_2mm = vec![0usize; n];
    let mut min_pad_gap = vec![3.0f64; n];
    for a in 0..all_pads.len() {
        for b in (a + 1)..all_pads.len() {
            if all_pads[a].0 == all_pads[b].0 {
                continue;
            }
            let pa = all_pads[a].0;
            let pb = all_pads[b].0;
            let d = ((all_pads[a].1 - all_pads[b].1).powi(2) + (all_pads[a].2 - all_pads[b].2).powi(2)).sqrt();
            min_pad_gap[pa] = min_pad_gap[pa].min(d);
            min_pad_gap[pb] = min_pad_gap[pb].min(d);
            if d < 2.0 {
                foreign_pads_2mm[pa] += 1;
                foreign_pads_2mm[pb] += 1;
            }
            if d < 1.0 {
                pad_close_1mm += 1;
                foreign_pads_1mm[pa] += 1;
                foreign_pads_1mm[pb] += 1;
                if d < 0.6 {
                    pad_close_06mm += 1;
                }
            }
        }
    }
    let cell = 2.0f64;
    let gw = ((rw / cell).ceil() as usize).max(1);
    let gh = ((rh / cell).ceil() as usize).max(1);
    let mut cells = vec![0usize; gw * gh];
    for &(_, px, py) in &all_pads {
        let cx = ((px / cell).floor() as isize).clamp(0, gw as isize - 1) as usize;
        let cy = ((py / cell).floor() as isize).clamp(0, gh as isize - 1) as usize;
        cells[cy * gw + cx] += 1;
    }
    let pad_cell_max = cells.iter().copied().max().unwrap_or(0);
    let pad_cell_occupied = cells.iter().filter(|&&c| c > 0).count();
    let mut sorted = cells.clone();
    sorted.sort_unstable();
    let pad_cell_p90 = sorted.get((sorted.len() * 9 / 10).min(sorted.len().saturating_sub(1))).copied().unwrap_or(0);

    // IC pin escape rays: 8 directions, 0.15 mm steps up to 1.5 mm; a ray is
    // blocked if it enters a foreign part's copper expanded by 0.25 mm.
    let dirs: [(f64, f64); 8] = [
        (1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0),
        (0.70710678, 0.70710678), (-0.70710678, 0.70710678),
        (0.70710678, -0.70710678), (-0.70710678, -0.70710678),
    ];
    let mut ray_total = 0usize;
    let mut ray_blocked_short = 0usize; // hit within 0.9 mm
    let mut ray_blocked_long = 0usize;  // hit within 1.5 mm
    let mut ic_pin_foreign = 0usize;    // foreign copper within 0.8 mm of an IC pin
    let mut part_ray_total = vec![0usize; n];
    let mut part_ray_short = vec![0usize; n];
    let mut part_ray_long = vec![0usize; n];
    for i in 0..n {
        if !prob.ic[i] {
            continue;
        }
        for &(wx, wy) in &pads_by_part[i] {
            for j in 0..n {
                if j == i {
                    continue;
                }
                let c = cus[j];
                if wx >= c.0 - 0.8 && wx <= c.1 + 0.8 && wy >= c.2 - 0.8 && wy <= c.3 + 0.8 {
                    ic_pin_foreign += 1;
                }
            }
            for &(dx, dy) in &dirs {
                ray_total += 1;
                part_ray_total[i] += 1;
                let mut hit_d = f64::INFINITY;
                for step in 1..=10 {
                    let d = step as f64 * 0.15;
                    let px = wx + dx * d;
                    let py = wy + dy * d;
                    if px < 0.0 || py < 0.0 || px > rw || py > rh {
                        break;
                    }
                    let mut hit = false;
                    for j in 0..n {
                        if j == i {
                            continue;
                        }
                        let c = cus[j];
                        if px >= c.0 - 0.25 && px <= c.1 + 0.25 && py >= c.2 - 0.25 && py <= c.3 + 0.25 {
                            hit = true;
                            break;
                        }
                    }
                    if hit {
                        hit_d = d;
                        break;
                    }
                }
                if hit_d <= 0.9 {
                    ray_blocked_short += 1;
                    part_ray_short[i] += 1;
                }
                if hit_d <= 1.5 {
                    ray_blocked_long += 1;
                    part_ray_long[i] += 1;
                }
            }
        }
    }

    // Net bbox overlap between distinct nets (coarse congestion proxy).
    let mut nb: Vec<Box4> = Vec::new();
    for net in &prob.nets {
        if net.len() < 2 {
            continue;
        }
        let (mut x0, mut x1, mut y0, mut y1) = (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);
        let mut any = false;
        for np in net {
            let (x, y, r) = pos[np.part];
            for &(lx, ly) in &np.pads {
                let (wx, wy) = pad_world(x, y, r, lx, ly);
                x0 = x0.min(wx);
                x1 = x1.max(wx);
                y0 = y0.min(wy);
                y1 = y1.max(wy);
                any = true;
            }
        }
        if any {
            nb.push((x0, x1, y0, y1));
        }
    }
    let mut net_box_overlap = 0.0;
    let mut net_box_area = 0.0;
    for i in 0..nb.len() {
        net_box_area += (nb[i].1 - nb[i].0) * (nb[i].3 - nb[i].2);
        for j in (i + 1)..nb.len() {
            let ox = (nb[i].1.min(nb[j].1) - nb[i].0.max(nb[j].0)).max(0.0);
            let oy = (nb[i].3.min(nb[j].3) - nb[i].2.max(nb[j].2)).max(0.0);
            net_box_overlap += ox * oy;
        }
    }
    // Coarse global-routing congestion estimate: straight MST per net, greedy
    // L-shaped path on a 1 mm grid, occupancy grid stats.
    let gcell = 1.0f64;
    let cgw = ((rw / gcell).ceil() as usize).max(1);
    let cgh = ((rh / gcell).ceil() as usize).max(1);
    let mut cong_grid = vec![0.0f64; cgw * cgh];
    let mut mst_len = 0.0f64;
    let mut net_path_cells: Vec<Vec<usize>> = vec![Vec::new(); prob.nets.len()];
    for (ni, net) in prob.nets.iter().enumerate() {
        if net.len() < 2 {
            continue;
        }
        let mut pts: Vec<(f64, f64)> = Vec::new();
        for np in net {
            if np.pads.is_empty() {
                continue;
            }
            let (x, y, r) = pos[np.part];
            let mut sx = 0.0;
            let mut sy = 0.0;
            for &(lx, ly) in &np.pads {
                let (wx, wy) = pad_world(x, y, r, lx, ly);
                sx += wx;
                sy += wy;
            }
            let k = np.pads.len() as f64;
            pts.push((sx / k, sy / k));
        }
        let npt = pts.len();
        if npt < 2 {
            continue;
        }
        let mut in_tree = vec![false; npt];
        in_tree[0] = true;
        for _ in 1..npt {
            let mut best = (f64::INFINITY, 0usize, 0usize);
            for i in 0..npt {
                if !in_tree[i] {
                    continue;
                }
                for j in 0..npt {
                    if in_tree[j] {
                        continue;
                    }
                    let dx = pts[i].0 - pts[j].0;
                    let dy = pts[i].1 - pts[j].1;
                    let d2 = dx * dx + dy * dy;
                    if d2 < best.0 {
                        best = (d2, i, j);
                    }
                }
            }
            let (_d2, i, j) = best;
            if !_d2.is_finite() {
                break;
            }
            mst_len += _d2.sqrt();
            let p1 = lpath_cells(pts[i], pts[j], true, cgw, cgh, gcell);
            let p2 = lpath_cells(pts[i], pts[j], false, cgw, cgh, gcell);
            let c1: f64 = p1.iter().map(|&idx| cong_grid[idx]).sum();
            let c2: f64 = p2.iter().map(|&idx| cong_grid[idx]).sum();
            let chosen = if c1 <= c2 { p1 } else { p2 };
            for &idx in &chosen {
                cong_grid[idx] += 1.0;
                net_path_cells[ni].push(idx);
            }
            in_tree[j] = true;
        }
    }
    let cong_max = cong_grid.iter().copied().fold(0.0f64, f64::max);
    let cong_mean = cong_grid.iter().sum::<f64>() / (cong_grid.len().max(1) as f64);
    let mut cong_sorted = cong_grid.clone();
    cong_sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let cong_p95 = cong_sorted
        .get(((cong_sorted.len() as f64) * 0.95) as usize)
        .copied()
        .unwrap_or(cong_max)
        .min(cong_max);
    let cong_p99 = cong_sorted
        .get(((cong_sorted.len() as f64) * 0.99) as usize)
        .copied()
        .unwrap_or(cong_max)
        .min(cong_max);
    let cong_over1_frac = cong_grid.iter().filter(|&&v| v > 1.0).count() as f64 / (cong_grid.len().max(1) as f64);
    let cong_over2_frac = cong_grid.iter().filter(|&&v| v > 2.0).count() as f64 / (cong_grid.len().max(1) as f64);
    // Per-node routing-aware features from the congestion grid.
    let mut cong_at_part = vec![0.0f64; n];
    let mut cong_escape = vec![0.0f64; n];
    for i in 0..n {
        let c = cus[i];
        let (mut at_s, mut at_n, mut es_s, mut es_n) = (0.0f64, 0usize, 0.0f64, 0usize);
        let mut cy = 0usize;
        while cy < cgh {
            let py = (cy as f64 + 0.5) * gcell;
            let mut cx = 0usize;
            while cx < cgw {
                let px = (cx as f64 + 0.5) * gcell;
                let v = cong_grid[cy * cgw + cx];
                if px >= c.0 && px <= c.1 && py >= c.2 && py <= c.3 {
                    at_s += v;
                    at_n += 1;
                } else if px >= c.0 - 1.5 && px <= c.1 + 1.5 && py >= c.2 - 1.5 && py <= c.3 + 1.5 {
                    es_s += v;
                    es_n += 1;
                }
                cx += 1;
            }
            cy += 1;
        }
        cong_at_part[i] = if at_n > 0 { at_s / at_n as f64 } else { 0.0 };
        cong_escape[i] = if es_n > 0 { es_s / es_n as f64 } else { 0.0 };
    }
    // Mean final congestion along each net's greedy L-paths, attributed to its parts.
    let mut net_path_cong: Vec<Option<f64>> = vec![None; prob.nets.len()];
    for (ni, cells) in net_path_cells.iter().enumerate() {
        if !cells.is_empty() {
            let sum: f64 = cells.iter().map(|&ix| cong_grid[ix]).sum();
            net_path_cong[ni] = Some(sum / cells.len() as f64);
        }
    }
    let mut part_path_cong_sum = vec![0.0f64; n];
    let mut part_path_cong_cnt = vec![0usize; n];
    for (ni, net) in prob.nets.iter().enumerate() {
        if let Some(v) = net_path_cong[ni] {
            let mut seen = vec![false; n];
            for np in net.iter() {
                if !seen[np.part] {
                    seen[np.part] = true;
                    part_path_cong_sum[np.part] += v;
                    part_path_cong_cnt[np.part] += 1;
                }
            }
        }
    }
    let net_path_cong_node: Vec<f64> = (0..n)
        .map(|i| if part_path_cong_cnt[i] > 0 { part_path_cong_sum[i] / part_path_cong_cnt[i] as f64 } else { 0.0 })
        .collect();
    let cong_overflow = |cap: f64| -> f64 {
        cong_grid.iter().map(|&v| (v - cap).max(0.0)).sum()
    };
    let cong_overflow2 = cong_overflow(2.0);
    let cong_overflow3 = cong_overflow(3.0);
    let cong_overflow4 = cong_overflow(4.0);
    let cong_sq: f64 = cong_grid.iter().map(|&v| v * v).sum();

    let denom = (rw * rh).max(1e-9);
    let mut node_extra = Vec::with_capacity(n);
    let mut min_part_gap = 3.0f64;
    for i in 0..n {
        let mut min_gap = 3.0f64;
        let mut min_ic_gap = 3.0f64;
        for j in 0..n {
            if i == j {
                continue;
            }
            let d = box_dist(cus[i], cus[j]);
            min_gap = min_gap.min(d);
            min_part_gap = min_part_gap.min(d);
            if prob.ic[i] != prob.ic[j] {
                min_ic_gap = min_ic_gap.min(d);
            }
        }
        node_extra.push(serde_json::json!({
            "min_cu_gap": min_gap,
            "nearest_ic_gap": min_ic_gap,
            "foreign_pads_1mm": foreign_pads_1mm[i],
            "foreign_pads_2mm": foreign_pads_2mm[i],
            "min_pad_gap": min_pad_gap[i],
            "cong_at_part": cong_at_part[i],
            "cong_escape": cong_escape[i],
            "net_path_cong": net_path_cong_node[i],
            "ray_blocked_short_frac": if part_ray_total[i] > 0 { part_ray_short[i] as f64 / part_ray_total[i] as f64 } else { 0.0 },
            "ray_blocked_long_frac": if part_ray_total[i] > 0 { part_ray_long[i] as f64 / part_ray_total[i] as f64 } else { 0.0 },
        }));
    }
    let value = serde_json::json!({
        "board_area": rw * rh,
        "bbox_util": bbox_area / denom,
        "cu_util": cu_area / denom,
        "ic_cu_close": ic_cu_close,
        "ic_cu_gap_pen": ic_cu_gap_pen,
        "ic_ring_pen": ic_ring_pen,
        "pad_close_1mm": pad_close_1mm,
        "pad_close_06mm": pad_close_06mm,
        "pad_cell_max": pad_cell_max,
        "pad_cell_occupied": pad_cell_occupied,
        "pad_cell_p90": pad_cell_p90,
        "ic_pin_foreign": ic_pin_foreign,
        "ray_total": ray_total,
        "ray_blocked_short": ray_blocked_short,
        "ray_blocked_long": ray_blocked_long,
        "ray_blocked_short_frac": if ray_total > 0 { ray_blocked_short as f64 / ray_total as f64 } else { 0.0 },
        "ray_blocked_long_frac": if ray_total > 0 { ray_blocked_long as f64 / ray_total as f64 } else { 0.0 },
        "net_box_overlap": net_box_overlap,
        "net_box_area": net_box_area,
        "mst_len": mst_len,
        "cong_max": cong_max,
        "cong_p95": cong_p95,
        "cong_mean": cong_mean,
        "cong_overflow2": cong_overflow2,
        "cong_overflow3": cong_overflow3,
        "cong_overflow4": cong_overflow4,
        "cong_sq": cong_sq,
        "cong_over1_frac": cong_over1_frac,
        "cong_over2_frac": cong_over2_frac,
        "cong_p99": cong_p99,
        "min_part_gap": min_part_gap,
    });
    (value, node_extra)
}

/// Build the JSON row describing a placement candidate (shared by the dataset
/// dump and the native GNN rernaker; the schema must match tools/place_gnn.py).
fn candidate_row(prob: &Problem, parts: &[PlacePart], tag: &str, cand: &[(f64, f64, f64)]) -> serde_json::Value {
    let (h, o, e, a) = prob.breakdown(cand);
    let cross = prob.crossings(cand);
    let mut poses = serde_json::Map::new();
    for (i, p) in parts.iter().enumerate() {
        let (x, y, r) = cand[i];
        poses.insert(p.reference.clone(), serde_json::json!([x, y, r]));
    }
    let (feat, node_extra) = placement_feat(prob, parts, cand);
    let mut nodes = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        let (x, y, r) = cand[i];
        let bb = world_box(p.bbox, x, y, r);
        let mut obj = serde_json::json!({
            "ref": p.reference,
            "x": x, "y": y, "rot": r,
            "w": p.bbox.1 - p.bbox.0, "h": p.bbox.3 - p.bbox.2,
            "cu_w": p.copper.1 - p.copper.0, "cu_h": p.copper.3 - p.copper.2,
            "npads": p.pads.len(),
            "ic": prob.ic[i],
            "fixed": p.fixed.is_some(),
            "bbox": [bb.0, bb.1, bb.2, bb.3],
        });
        if let (Some(dst), Some(src)) = (obj.as_object_mut(), node_extra[i].as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        nodes.push(obj);
    }
    let mut nets: Vec<Vec<usize>> = Vec::new();
    for net in &prob.nets {
        let mut uniq: Vec<usize> = net.iter().map(|np| np.part).collect();
        uniq.sort_unstable();
        uniq.dedup();
        if uniq.len() >= 2 {
            nets.push(uniq);
        }
    }
    let (rw, rh) = prob.region;
    serde_json::json!({
        "tag": tag,
        "hpwl": h, "overlap": o, "edge": e, "attract": a, "cross": cross,
        "poses": poses,
        "region": [rw, rh],
        "nodes": nodes,
        "nets": nets,
        "feat": feat,
    })
}

fn dump_ap_candidate(prob: &Problem, parts: &[PlacePart], tag: &str, cand: &[(f64, f64, f64)]) {
    let dir = match std::env::var("SCULTA_PCB_AP_DUMP_DIR") {
        Ok(d) => d,
        Err(_) => return,
    };
    let row = candidate_row(prob, parts, tag, cand);
    let path = std::path::Path::new(&dir).join("rs_candidates.jsonl");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        use std::io::Write;
        let _ = writeln!(f, "{}", row);
    }
}

fn place_gnn_cached() -> Option<&'static crate::gnn::PlaceGnn> {
    use std::sync::OnceLock;
    static MODEL: OnceLock<Option<crate::gnn::PlaceGnn>> = OnceLock::new();
    MODEL.get_or_init(crate::gnn::PlaceGnn::load_default).as_ref()
}

/// Place parts. `board` Some((w,h)) constrains everything to that rectangle;
/// None estimates a region. Returns (x, y, rot) per part.
pub fn auto_place(parts: &[PlacePart], nets: &[PlaceNet], board: Option<(f64, f64)>) -> Vec<(f64, f64, f64)> {
    if parts.is_empty() {
        return Vec::new();
    }
    let mut base = vec![(0.0, 0.0, 0.0); parts.len()];
    let mut fixed_area_bb: Option<(f64, f64, f64, f64)> = None;
    for (i, p) in parts.iter().enumerate() {
        if let Some((x, y, r)) = p.fixed {
            base[i] = (x, y, r);
            let bb = world_box(p.bbox, x, y, r);
            fixed_area_bb = Some(match fixed_area_bb {
                None => bb,
                Some(f) => (f.0.min(bb.0), f.1.max(bb.1), f.2.min(bb.2), f.3.max(bb.3)),
            });
        }
    }
    let movable: Vec<usize> = (0..parts.len()).filter(|&i| parts[i].fixed.is_none()).collect();
    let mut total_area = 0.0;
    for p in parts {
        let (w, h) = (p.bbox.1 - p.bbox.0 + 0.4, p.bbox.3 - p.bbox.2 + 0.4);
        total_area += w * h;
    }
    let region = match board {
        Some((w, h)) => (w, h),
        None => {
            let side = (total_area * 2.2).max(25.0).sqrt().max(10.0);
            let mut w = side.max(10.0);
            let mut h = (total_area * 2.6 / w).max(10.0);
            if let Some(fb) = fixed_area_bb {
                w = w.max(fb.1 + 5.0);
                h = h.max(fb.3 + 5.0);
            }
            (w.ceil(), h.ceil())
        }
    };
    let (anchors, attracts) = build_constraints(parts, nets);

    // precompute net pad data
    let mut net_data: Vec<Vec<NetPin>> = Vec::with_capacity(nets.len());
    let mut part_pins: Vec<Vec<(usize, Vec<(f64, f64)>)>> = vec![Vec::new(); parts.len()];
    for (ni, net) in nets.iter().enumerate() {
        let mut pins: Vec<NetPin> = Vec::new();
        for (pi, pin) in &net.pins {
            if *pi >= parts.len() {
                continue;
            }
            let loc = pin_local(&parts[*pi], pin);
            if loc.is_empty() {
                continue;
            }
            if !part_pins[*pi].iter().any(|(k, l)| *k == ni && l == &loc) {
                part_pins[*pi].push((ni, loc.clone()));
            }
            pins.push(NetPin { part: *pi, pads: loc });
        }
        net_data.push(pins);
    }

    let gap: f64 = std::env::var("SCULTA_PCB_AP_GAP").ok().and_then(|v| v.parse().ok()).unwrap_or(0.02);
    let gap_ic: f64 = std::env::var("SCULTA_PCB_AP_GAP_IC").ok().and_then(|v| v.parse().ok()).unwrap_or(1.1);
    let ic: Vec<bool> = parts
        .iter()
        .map(|p| {
            let pk = p.package.to_ascii_lowercase();
            p.reference.starts_with('U') || p.reference.starts_with('J') || pk.contains("qfn") || pk.contains("qfp") || pk.contains("soic") || pk.contains("tssop")
        })
        .collect();
    let prob = Problem {
        parts,
        nets: net_data,
        part_pins,
        movable: movable.clone(),
        region,
        anchors,
        attracts,
        gap,
        gap_ic,
        ic,
        ov_weight: 3000.0,
    };

    // Initial row packing inside the region.
    let margin = 0.3;
    let mut init = base.clone();
    let gap0 = 0.15;
    let mut cx = margin;
    let mut cy = margin;
    let mut row_h: f64 = 0.0;
    for &i in &movable {
        let p = &parts[i];
        let (w, h) = (p.bbox.1 - p.bbox.0, p.bbox.3 - p.bbox.2);
        if cx + w > region.0 - margin && cx > margin {
            cx = margin;
            cy += row_h + gap0;
            row_h = 0.0;
        }
        init[i] = (cx - p.bbox.0, cy - p.bbox.2, 0.0);
        cx += w + gap0;
        row_h = row_h.max(h);
    }

    let dense = parts.len() > 20;
    let chains = std::env::var("SCULTA_PCB_AP_CHAINS").ok().and_then(|v| v.parse().ok()).unwrap_or(if dense { 12usize } else { 6usize });
    let iters = std::env::var("SCULTA_PCB_AP_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(if dense { 25000usize } else { 12000usize });
    let t0 = std::env::var("SCULTA_PCB_AP_T0").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(3000.0);
    let t1 = std::env::var("SCULTA_PCB_AP_T1").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(1.0);

    let cross_w: f64 = std::env::var("SCULTA_PCB_AP_CROSSW").ok().and_then(|v| v.parse().ok()).unwrap_or(5.0);
    let mut best = init.clone();
    let mut best_cost = prob.cost(&best);
    if !movable.is_empty() {
    crate::live::layout_frame(parts, &best, region, "initial packing", 0, 1, false);
    for chain in 0..chains {
        // Half the chains start from the initial packing, half refine the best.
        let mut cur = if chain % 2 == 0 { init.clone() } else { best.clone() };
        let mut cur_cost = prob.cost(&cur);
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15u64.wrapping_mul(chain as u64 + 1) ^ 0xD1B5_4A32_D192_ED03);
        for it in 0..iters {
            let frac = it as f64 / iters as f64;
            let temp = t0 * (t1 / t0).powf(frac);
            let delta_max = 4.0 * (1.0 - frac) + 0.4;
            let kind = rng.f();
            let mut cand = cur.clone();
            if kind < 0.50 {
                let mi = movable[(rng.next() as usize) % movable.len()];
                let (x, y, r) = cand[mi];
                let dx = rng.range(-delta_max, delta_max);
                let dy = rng.range(-delta_max, delta_max);
                cand[mi] = (x + dx, y + dy, r);
            } else if kind < 0.68 {
                let mi = movable[(rng.next() as usize) % movable.len()];
                let (x, y, r) = cand[mi];
                cand[mi] = (x, y, (r + 90.0).rem_euclid(360.0));
            } else if kind < 0.82 && dir_pull(&prob, &mut rng, &mut cand, &movable) {
            } else if movable.len() >= 2 {
                let a = movable[(rng.next() as usize) % movable.len()];
                let b = movable[(rng.next() as usize) % movable.len()];
                let (ax, ay, ar) = cand[a];
                let (bx, by, br) = cand[b];
                cand[a] = (bx, by, ar);
                cand[b] = (ax, ay, br);
            } else {
                continue;
            }
            let cc = prob.cost(&cand);
            if cc <= cur_cost || rng.f() < ((cur_cost - cc) / temp).exp() {
                cur = cand;
                cur_cost = cc;
                if cur_cost < best_cost {
                    best = cur.clone();
                    best_cost = cur_cost;
                }
            }
        }
        crate::live::layout_frame(
            parts,
            &best,
            region,
            &format!("SA chain {}/{}", chain + 1, chains),
            chain + 1,
            chains,
            false,
        );
    }
    // Coordinate-descent refinement sweeps on the best SA layout.
    if !movable.is_empty() && std::env::var("SCULTA_PCB_AP_NOSWEEP").is_err() {
        let sweeps = std::env::var("SCULTA_PCB_AP_SWEEPS").ok().and_then(|v| v.parse().ok()).unwrap_or(4usize);
        // pick a deterministic rng
        let mut srng = Rng(0x1234_5678_9ABC_DEF1);
        for _round in 0..2 {
            let before = best_cost;
            best_cost += coordinate_sweeps(&prob, &mut best, &mut srng, sweeps);
            if before - best_cost < 0.1 {
                break;
            }
        }
    }
    crate::live::layout_frame(parts, &best, region, "coordinate polish", 1, 1, false);
    }
    let mut best_total = prob.cost(&best) + cross_w * (prob.crossings(&best) as f64);
    // Candidate pool for the native GNN reranker: every RS restart + final.
    let mut cand_pool: Vec<(String, Vec<(f64, f64, f64)>, f64)> = Vec::new();
    if !movable.is_empty() {
        let rs: usize = std::env::var("SCULTA_PCB_AP_RS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(12);
        let sweeps: usize = std::env::var("SCULTA_PCB_AP_SWEEPS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4);
        let kicks: usize = std::env::var("SCULTA_PCB_AP_KICKS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2);
        if rs > 0 {
            let run_one = |r: usize| -> (usize, f64, f64, usize, Vec<(f64, f64, f64)>) {
                let mut rrng = Rng(0xABCD_1234_5678_0000u64.wrapping_add(r as u64 * 7919));
                let mut cand = random_init(parts, &movable, region, &mut rrng);
                let c0 = prob.cost(&cand);
                for _round in 0..2 {
                    let g = coordinate_sweeps(&prob, &mut cand, &mut rrng, sweeps);
                    if g > -0.1 {
                        break;
                    }
                }
                let c1 = prob.cost(&cand);
                let mut local_best = cand;
                let mut local_cross = prob.crossings(&local_best);
                let mut local_score = c1 + cross_w * (local_cross as f64);
                for _k in 0..kicks {
                    let mut cc = local_best.clone();
                    let nk = 1 + (rrng.next() as usize % 3);
                    for _ in 0..nk {
                        let a = movable[(rrng.next() as usize) % movable.len()];
                        if rrng.next() % 2 == 0 && movable.len() >= 2 {
                            let b = movable[(rrng.next() as usize) % movable.len()];
                            let tmp = cc[a];
                            cc[a] = (cc[b].0, cc[b].1, tmp.2);
                            cc[b] = (tmp.0, tmp.1, cc[b].2);
                        } else {
                            let rot = [0.0, 90.0, 180.0, 270.0][(rrng.next() % 4) as usize];
                            cc[a] = (rrng.range(0.0, region.0), rrng.range(0.0, region.1), rot);
                        }
                    }
                    for _round in 0..2 {
                        let g = coordinate_sweeps(&prob, &mut cc, &mut rrng, sweeps);
                        if g > -0.1 {
                            break;
                        }
                    }
                    let ck = prob.cost(&cc);
                    let ck_cross = prob.crossings(&cc);
                    let sc = ck + cross_w * (ck_cross as f64);
                    if sc < local_score - 1e-6 {
                        local_best = cc;
                        local_cross = ck_cross;
                        local_score = sc;
                    }
                }
                let c1_final = prob.cost(&local_best);
                (r, c0, c1_final, local_cross, local_best)
            };
            let results: Vec<(usize, f64, f64, usize, Vec<(f64, f64, f64)>)> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..rs).map(|r| scope.spawn(move || run_one(r))).collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for (r, c0, c1_final, cross, cand) in results {
                if std::env::var("SCULTA_PCB_AP_DEBUG").is_ok() {
                    let (h, o, e, a) = prob.breakdown(&cand);
                    eprintln!("AP_RS {} {:.1}->{:.1} hpwl={:.1} ov={:.1} ed={:.1} at={:.1} cross={}", r, c0, c1_final, h, o, e, a, cross);
                }
                let total = c1_final + cross_w * (cross as f64);
                let tag = format!("rs{}", r);
                dump_ap_candidate(&prob, parts, &tag, &cand);
                crate::live::layout_frame(
                    parts,
                    &cand,
                    region,
                    &format!("RS restart {}/{}", r + 1, rs),
                    r + 1,
                    rs,
                    false,
                );
                cand_pool.push((tag, cand.clone(), total));
                if total < best_total - 1e-6 {
                    best = cand;
                    best_cost = c1_final;
                    best_total = total;
                }
            }
        }
    }
    let psw: usize = std::env::var("SCULTA_PCB_AP_POLISH_SWEEPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    if psw > 0 && !movable.is_empty() {
        let g = polish_crossings(&prob, &mut best, cross_w, psw);
        let _ = best_cost;
        if std::env::var("SCULTA_PCB_AP_DEBUG").is_ok() {
            eprintln!("AP_POLISH gain={:.1}", g);
        }
    }
    dump_ap_candidate(&prob, parts, "final", &best);
    crate::live::layout_frame(parts, &best, region, "search finalists", 1, 1, false);
    // Native Rust GNN rerank over {RS candidates, heuristic final}.  The
    // model is loaded once (env SCULTA_PCB_PLACE_GNN overrides; 0/off
    // disables; otherwise bundled/located place_gnn.npz).
    if !cand_pool.is_empty() {
        let final_total = prob.cost(&best) + cross_w * (prob.crossings(&best) as f64);
        cand_pool.push(("final".to_string(), best.clone(), final_total));
        if let Some(model) = place_gnn_cached() {
            let debug = std::env::var("SCULTA_PCB_AP_DEBUG").is_ok();
            let mut scored: Vec<(f64, usize, String, Vec<(f64, f64, f64)>)> = Vec::with_capacity(cand_pool.len());
            for (i, (tag, cand, _)) in cand_pool.iter().enumerate() {
                let row = candidate_row(&prob, parts, tag, cand);
                match model.score_row(&row) {
                    Ok(out) => {
                        if debug {
                            eprintln!(
                                "AP_GNN {} q={:.3} p_bad={:.3} unr={:.2} cost={:.2}",
                                tag, out[3], crate::gnn::sigmoid(out[1]), out[0].max(0.0), out[2]
                            );
                        }
                        scored.push((out[3], i, tag.clone(), cand.clone()));
                    }
                    Err(e) => {
                        if debug {
                            eprintln!("AP_GNN {} failed: {}", tag, e);
                        }
                    }
                }
            }
            if let Some((q, _, tag, cand)) = scored
                .iter()
                .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            {
                if debug {
                    eprintln!("AP_GNN selected {} (quality {:.3})", tag, q);
                }
                best = cand.clone();
                crate::live::layout_frame(
                    parts,
                    &best,
                    region,
                    &format!("GNN selected {} (q={:.3})", tag, q),
                    1,
                    1,
                    false,
                );
            }
            // GNN-guided local search (generate-and-rank beam): mutate the
            // best layouts, keep a small elite beam ranked by the GNN itself.
            // Enabled by default when a model and movable parts exist; set
            // SCULTA_PCB_AP_GNN_SEARCH=0 to disable.
            let gs_on = !matches!(
                std::env::var("SCULTA_PCB_AP_GNN_SEARCH").ok().as_deref(),
                Some("0") | Some("off") | Some("false") | Some("none")
            );
            if gs_on && movable.len() >= 2 && !scored.is_empty() {
                let rounds: usize = std::env::var("SCULTA_PCB_AP_GNN_ROUNDS")
                    .ok().and_then(|v| v.parse().ok()).unwrap_or(6);
                let muts: usize = std::env::var("SCULTA_PCB_AP_GNN_MUTS")
                    .ok().and_then(|v| v.parse().ok()).unwrap_or(10);
                let beam_w: usize = std::env::var("SCULTA_PCB_AP_GNN_BEAM")
                    .ok().and_then(|v| v.parse().ok()).unwrap_or(3);
                if rounds > 0 && muts > 0 {
                    let heur_gate = !matches!(
                        std::env::var("SCULTA_PCB_AP_GNN_HEUR_GATE").ok().as_deref(),
                        Some("0") | Some("off") | Some("false") | Some("none")
                    );
                    let base_heur = prob.cost(&best) + cross_w * (prob.crossings(&best) as f64);
                    scored.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                    let mut beam: Vec<(f64, Vec<(f64, f64, f64)>)> = scored
                        .iter()
                        .take(beam_w.max(1))
                        .map(|(q, _, _, c)| (*q, c.clone()))
                        .collect();
                    let mut best_q = beam[0].0;
                    let mut best_gs = beam[0].1.clone();
                    let mut gs_tag: Option<String> = None;
                    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                    for (_, _, _, c) in &scored {
                        seen.insert(layout_pose_key(c));
                    }
                    let adj = part_adjacency(parts.len(), nets);
                    let mut rng = Rng(0x5151_9A3C_7711_F00Du64);
                    let mut evals = 0usize;
                    let mut accepted = 0usize;
                    for _round in 0..rounds {
                        let mut proposals: Vec<(f64, Vec<(f64, f64, f64)>)> = Vec::new();
                        for _ in 0..muts {
                            let parent_idx = if beam.len() > 1 && (rng.next() % 3 == 0) {
                                (rng.next() as usize) % beam.len()
                            } else {
                                0
                            };
                            if let Some(cand) = mutate_layout(parts, &beam[parent_idx].1, &movable, region, &adj, &mut rng) {
                                let key = layout_pose_key(&cand);
                                if !seen.insert(key) {
                                    continue;
                                }
                                let row = candidate_row(&prob, parts, "gs", &cand);
                                match model.score_row(&row) {
                                    Ok(out) => {
                                        evals += 1;
                                        let q = out[3];
                                        if heur_gate {
                                            let ch = prob.cost(&cand)
                                                + cross_w * (prob.crossings(&cand) as f64);
                                            if ch >= base_heur - 1e-6 {
                                                continue;
                                            }
                                        }
                                        proposals.push((q, cand));
                                    }
                                    Err(_) => {}
                                }
                            }
                        }
                        proposals.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                        if let Some((q, cand)) = proposals.first() {
                            let worse = beam.last().map(|x| x.0).unwrap_or(f64::INFINITY);
                            if *q < worse - 1e-9 {
                                beam.push((*q, cand.clone()));
                                beam.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                                beam.truncate(beam_w.max(1));
                                accepted += 1;
                                if *q < best_q - 1e-9 {
                                    best_q = *q;
                                    best_gs = cand.clone();
                                    gs_tag = Some(format!("gs{}", _round));
                                    crate::live::layout_frame(
                                        parts,
                                        &best_gs,
                                        region,
                                        &format!("GNN search round {}/{} q={:.3}", _round + 1, rounds, *q),
                                        _round + 1,
                                        rounds,
                                        false,
                                    );
                                }
                            }
                        }
                    }
                    if let Some(tag) = gs_tag {
                        // Record the searched winner for offline inspection/data.
                        dump_ap_candidate(&prob, parts, &tag, &best_gs);
                        if debug {
                            eprintln!("AP_GNN_SEARCH rounds={} muts={} evals={} accepted={} best_q={:.3} (pool {:.3})",
                                rounds, muts, evals, accepted, best_q, scored[0].0);
                        }
                        let pool_best_q = scored[0].0;
                        if best_q < pool_best_q - 1e-9 {
                            best = best_gs;
                            if debug {
                                eprintln!("AP_GNN_SEARCH selected {} (quality {:.3})", tag, best_q);
                            }
                        }
                    } else if debug {
                        eprintln!("AP_GNN_SEARCH rounds={} muts={} evals={} accepted={} no improvement over pool {:.3}",
                            rounds, muts, evals, accepted, scored[0].0);
                    }
                }
            }
        }
    }
    if std::env::var("SCULTA_PCB_AP_DEBUG").is_ok() {
        let (h, o, e, a) = prob.breakdown(&best);
        let cr = prob.crossings(&best);
        eprintln!("AP_DEBUG hpwl={:.1} overlap={:.1} edge={:.1} attract={:.1} cross={} total={:.1}", h, o, e, a, cr, h + o + e + a);
        if std::env::var("SCULTA_PCB_AP_DEBUG3").is_ok() {
            for at in &prob.attracts {
                let (sx, sy, sr) = best[at.part];
                let mut mind = f64::INFINITY;
                for &(lx, ly) in &at.src {
                    let (wx, wy) = pad_world(sx, sy, sr, lx, ly);
                    for (ti, tl) in &at.targets {
                        let (tx, ty, tr) = best[*ti];
                        for &(lx2, ly2) in tl {
                            let (ux, uy) = pad_world(tx, ty, tr, lx2, ly2);
                            mind = mind.min((wx - ux).abs() + (wy - uy).abs());
                        }
                    }
                }
                let trefs: Vec<&str> = at.targets.iter().map(|(ti, _)| parts[*ti].reference.as_str()).collect();
                eprintln!("  attr {} w={} lim={} d={:.2} -> {:?}", parts[at.part].reference, at.weight, at.limit, mind, trefs);
            }
        }
        if std::env::var("SCULTA_PCB_AP_DEBUG2").is_ok() {
            let mut rows: Vec<(f64, String)> = nets.iter().enumerate().filter_map(|(ni, _)| {
                let h = prob.net_hpwl_one(ni, &best, usize::MAX, (0.0,0.0,0.0));
                Some((h, format!("{}[{}]", nets[ni].name, nets[ni].pins.len())))
            }).collect();
            rows.sort_by(|a,b| b.0.partial_cmp(&a.0).unwrap());
            for (h, nm) in rows.iter().take(12) { eprintln!("  net {:.1} {}", h, nm); }
        }
    }
    crate::live::layout_frame(parts, &best, region, "placement complete", 1, 1, true);
    best
}
