// Orthogonal maze router for schematic wires.
// Routes each net on a 1.27 mm grid from pin stub ends into a shared tree.
// Obstacles: symbol bodies, pin lines, other nets' pin stubs and wire vertices/
// endpoints. Perpendicular crossings of foreign wires are allowed (KiCad does
// not connect wires that merely cross); parallel overlap and touching foreign
// vertices are forbidden.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};

use crate::layout;
use crate::model::Design;

pub const G: f64 = 1.27;

#[derive(Default, Clone, Debug)]
pub struct Routes {
    pub wires: Vec<((f64, f64), (f64, f64))>,
    pub junctions: Vec<(f64, f64)>,
}

const DIR_H: u8 = 1;
const DIR_V: u8 = 2;
const TURN_COST: u32 = 4;

struct Grid {
    w: i32,
    h: i32,
    geom: Vec<bool>,
    pin_allow: Vec<i16>,
    occ: Vec<Vec<(i16, u8, bool)>>,
    tree: Vec<HashSet<(i32, i32)>>,
}

fn gx(v: f64) -> i32 {
    (v / G).round() as i32
}
fn gmm(i: i32) -> f64 {
    i as f64 * G
}
fn idx(g: &Grid, x: i32, y: i32) -> usize {
    (y * g.w + x) as usize
}
fn in_bounds(g: &Grid, x: i32, y: i32) -> bool {
    x >= 0 && y >= 0 && x < g.w && y < g.h
}

fn mark_line_geom(g: &mut Grid, a: (f64, f64), b: (f64, f64)) {
    let n = (((b.0 - a.0).abs().max((b.1 - a.1).abs())) / (G * 0.5)).ceil() as i32 + 1;
    for k in 0..=n {
        let t = if n == 0 { 0.0 } else { k as f64 / n as f64 };
        let x = a.0 + (b.0 - a.0) * t;
        let y = a.1 + (b.1 - a.1) * t;
        // mark the 2x2 closest cells to be safe
        let cx = gx(x);
        let cy = gx(y);
        for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            let (px, py) = (cx + dx, cy + dy);
            if in_bounds(g, px, py) && (gmm(px) - x).abs() <= G * 0.5 && (gmm(py) - y).abs() <= G * 0.5 {
                let i = idx(g, px, py);
                g.geom[i] = true;
            }
        }
    }
}

fn mark_stub_cells(g: &mut Grid, conn: (f64, f64), end: (f64, f64), owner: i16) {
    let n = (((end.0 - conn.0).abs().max((end.1 - conn.1).abs())) / G).round() as i32;
    for k in 0..=n {
        let t = if n == 0 { 0.0 } else { k as f64 / n as f64 };
        let x = conn.0 + (end.0 - conn.0) * t;
        let y = conn.1 + (end.1 - conn.1) * t;
        let (cx, cy) = (gx(x), gx(y));
        if in_bounds(g, cx, cy) {
            let i = idx(g, cx, cy);
            g.pin_allow[i] = owner;
        }
    }
}

fn foreign_occ(g: &Grid, x: i32, y: i32, net: i16) -> bool {
    g.occ[idx(g, x, y)].iter().any(|(n, _, _)| *n != net)
}

fn allowed(g: &Grid, x: i32, y: i32, axis: u8, net: i16) -> bool {
    if !in_bounds(g, x, y) {
        return false;
    }
    let i = idx(g, x, y);
    let pa = g.pin_allow[i];
    if pa == -2 {
        return false;
    }
    if pa == -1 && g.geom[i] {
        return false;
    }
    if pa >= 0 && pa != net {
        return false;
    }
    for (ni, mask, sens) in &g.occ[i] {
        if *ni != net && ((mask & axis) != 0 || *sens) {
            return false;
        }
    }
    true
}

fn is_goal(g: &Grid, x: i32, y: i32, net: i16) -> bool {
    g.tree[net as usize].contains(&(x, y)) && !foreign_occ(g, x, y, net)
}

fn bbox_dist(x: i32, y: i32, bb: (i32, i32, i32, i32)) -> u32 {
    let dx = if x < bb.0 { bb.0 - x } else if x > bb.1 { x - bb.1 } else { 0 };
    let dy = if y < bb.2 { bb.2 - y } else if y > bb.3 { y - bb.3 } else { 0 };
    (dx + dy) as u32
}

fn tree_bbox(g: &Grid, net: i16) -> (i32, i32, i32, i32) {
    let mut bb = (i32::MAX, i32::MIN, i32::MAX, i32::MIN);
    for &(x, y) in &g.tree[net as usize] {
        bb.0 = bb.0.min(x);
        bb.1 = bb.1.max(x);
        bb.2 = bb.2.min(y);
        bb.3 = bb.3.max(y);
    }
    bb
}

/// A* from `start` into the net's existing tree. Returns cells from start to goal inclusive.
fn astar(g: &Grid, net: i16, start: (i32, i32)) -> Option<Vec<(i32, i32)>> {
    let w = g.w;
    let n = (g.w * g.h) as usize;
    let sid = |x: i32, y: i32, d: u8| -> usize { idx(g, x, y) * 3 + d as usize };
    let mut gscore = vec![u32::MAX; n * 3];
    let mut prev = vec![usize::MAX; n * 3];
    let bb = tree_bbox(g, net);
    let mut heap: BinaryHeap<Reverse<(u32, u32, i32, i32, u8)>> = BinaryHeap::new();

    if is_goal(g, start.0, start.1, net) {
        return Some(vec![start]);
    }
    let s0 = sid(start.0, start.1, 0);
    gscore[s0] = 0;
    heap.push(Reverse((bbox_dist(start.0, start.1, bb), 0, start.0, start.1, 0)));

    let moves: [(i32, i32, u8); 4] = [(1, 0, DIR_H), (-1, 0, DIR_H), (0, 1, DIR_V), (0, -1, DIR_V)];

    while let Some(Reverse((_f, gc, x, y, d))) = heap.pop() {
        let cur = sid(x, y, d);
        if gc > gscore[cur] {
            continue;
        }
        if d != 0 && is_goal(g, x, y, net) {
            // reconstruct
            let mut path = Vec::new();
            let mut s = cur;
            loop {
                let cell = s / 3;
                let cx = (cell as i32) % w;
                let cy = (cell as i32) / w;
                path.push((cx, cy));
                if prev[s] == usize::MAX {
                    break;
                }
                s = prev[s];
            }
            path.dedup();
            path.reverse();
            return Some(path);
        }
        for &(dx, dy, axis) in &moves {
            let nx = x + dx;
            let ny = y + dy;
            let mut cost = 1;
            if d != 0 && axis != d {
                // turning here: not allowed on a foreign crossing
                if foreign_occ(g, x, y, net) {
                    continue;
                }
                cost += TURN_COST;
            }
            if !allowed(g, nx, ny, axis, net) {
                continue;
            }
            let ns = sid(nx, ny, axis);
            let ng = gc + cost;
            if ng < gscore[ns] {
                gscore[ns] = ng;
                prev[ns] = cur;
                heap.push(Reverse((ng + bbox_dist(nx, ny, bb), ng, nx, ny, axis)));
            }
        }
    }
    None
}

fn emit_wire(r: &mut Routes, pts: &[(i32, i32)], start_exact: (f64, f64)) {
    // simplify cells into vertices at direction changes
    let mut verts: Vec<(f64, f64)> = Vec::new();
    if pts.is_empty() {
        return;
    }
    verts.push((gmm(pts[0].0), gmm(pts[0].1)));
    let mut last_axis: Option<u8> = None;
    for w in pts.windows(2) {
        let axis = if w[0].1 == w[1].1 { DIR_H } else { DIR_V };
        if let Some(la) = last_axis {
            if la != axis {
                let prev_cell = w[0];
                verts.push((gmm(prev_cell.0), gmm(prev_cell.1)));
            }
        }
        last_axis = Some(axis);
    }
    let last = pts[pts.len() - 1];
    verts.push((gmm(last.0), gmm(last.1)));
    verts.dedup();
    // exact stub end may be off-grid: connect with an axis-aligned lead
    let g0 = verts[0];
    if (g0.0 - start_exact.0).abs() > 0.005 || (g0.1 - start_exact.1).abs() > 0.005 {
        let mut lead: Vec<(f64, f64)> = Vec::new();
        if (start_exact.0 - g0.0).abs() > 0.005 && (start_exact.1 - g0.1).abs() > 0.005 {
            lead.push((g0.0, start_exact.1));
            lead.push((g0.0, g0.1));
        } else if (start_exact.0 - g0.0).abs() > 0.005 {
            lead.push((g0.0, start_exact.1));
        } else {
            lead.push(g0);
        }
        let mut nv = vec![start_exact];
        nv.extend(lead);
        nv.extend(verts.into_iter().skip(1));
        verts = nv;
    } else {
        verts[0] = start_exact;
    }
    for w in verts.windows(2) {
        if (w[0].0 - w[1].0).abs() > 0.001 || (w[0].1 - w[1].1).abs() > 0.001 {
            r.wires.push((w[0], w[1]));
        }
    }
}

fn mark_path(g: &mut Grid, net: i16, path: &[(i32, i32)]) {
    let last = path.len().saturating_sub(1);
    for (i, &(x, y)) in path.iter().enumerate() {
        let mut mask = 0u8;
        if i > 0 {
            mask |= if path[i - 1].1 == y { DIR_H } else { DIR_V };
        }
        if i < last {
            mask |= if path[i + 1].1 == y { DIR_H } else { DIR_V };
        }
        let sensitive = i == 0 || i == last || mask == (DIR_H | DIR_V);
        let ci = idx(g, x, y);
        g.occ[ci].push((net, mask, sensitive));
        g.tree[net as usize].insert((x, y));
    }
}

pub fn route(d: &Design, pos: &[(f64, f64)]) -> Routes {
    let mut routes = Routes::default();
    if d.parts.is_empty() {
        return routes;
    }

    // grid bounds from parts + stubs
    let mut maxx = 0.0f64;
    let mut maxy = 0.0f64;
    for (part, &(px, py)) in d.parts.iter().zip(pos) {
        let (minx, maxx_s, miny, _maxy_s) = layout::symbol_extent(&part.sym);
        maxx = maxx.max(px + maxx_s);
        maxy = maxy.max(py - miny);
        for pin in &part.sym.pins {
            let conn = layout::pin_pos((px, py), pin);
            let end = layout::stub_end(conn, layout::pin_outward(pin));
            maxx = maxx.max(end.0);
            maxy = maxy.max(end.1);
        }
        let _ = minx;
    }
    let w = gx(maxx + 5.08) + 1;
    let h = gx(maxy + 2.54) + 1;
    let n = (w * h) as usize;
    let mut g = Grid {
        w,
        h,
        geom: vec![false; n],
        pin_allow: vec![-1; n],
        occ: vec![Vec::new(); n],
        tree: vec![HashSet::new(); d.nets.len()],
    };

    // obstacles
    for (part, &(px, py)) in d.parts.iter().zip(pos) {
        let (minx, maxx_s, miny, maxy_s) = layout::symbol_extent(&part.sym);
        let (sx0, sx1, sy0, sy1) = (px + minx - 0.3, px + maxx_s + 0.3, py - maxy_s - 0.3, py - miny + 0.3);
        let (ix0, ix1, iy0, iy1) = ((sx0 / G).ceil() as i32, (sx1 / G).floor() as i32, (sy0 / G).ceil() as i32, (sy1 / G).floor() as i32);
        for y in iy0..=iy1 {
            for x in ix0..=ix1 {
                if in_bounds(&g, x, y) {
                    let i = idx(&g, x, y);
                    g.geom[i] = true;
                }
            }
        }
        for pin in &part.sym.pins {
            let conn = layout::pin_pos((px, py), pin);
            let out = layout::pin_outward(pin);
            let body = (conn.0 - out.0 * pin.length, conn.1 - out.1 * pin.length);
            let end = layout::stub_end(conn, out);
            mark_line_geom(&mut g, conn, body);
            let owner: i16 = match d.net_of_pin(&part.reference, &pin.num) {
                Some(net) => d.nets.iter().position(|x| x.name == net.name).map(|i| i as i16).unwrap_or(-2),
                None => -2,
            };
            mark_stub_cells(&mut g, conn, end, owner);
        }
    }

    // per-net routing
    let mut order: Vec<usize> = (0..d.nets.len()).collect();
    order.sort_by_key(|&i| d.nets[i].pins.len());
    for &ni in &order {
        let net = &d.nets[ni];
        let net_i = ni as i16;
        let mut pts: Vec<(String, String, (i32, i32), (f64, f64))> = Vec::new();
        for (r, p) in &net.pins {
            let Some(part) = d.part(r) else { continue };
            let Some(pi) = d.parts.iter().position(|x| x.reference == *r) else { continue };
            let Some(pin) = part.sym.pins.iter().find(|x| x.num == *p) else { continue };
            let (px, py) = pos[pi];
            let conn = layout::pin_pos((px, py), pin);
            let end = layout::stub_end(conn, layout::pin_outward(pin));
            let cell = (gx(end.0), gx(end.1));
            if !in_bounds(&g, cell.0, cell.1) {
                continue;
            }
            pts.push((r.clone(), p.clone(), cell, end));
        }
        if pts.len() < 2 {
            continue;
        }
        // anchor: first pin
        let anchor = pts[0].2;
        g.tree[ni].insert(anchor);
        // route the rest nearest-first
        let mut remaining: Vec<usize> = (1..pts.len()).collect();
        while !remaining.is_empty() {
            // pick the pin closest to any tree cell
            let mut best_k = 0usize;
            let mut best_d = u32::MAX;
            for (k, &ri) in remaining.iter().enumerate() {
                let dd = bbox_dist(pts[ri].2 .0, pts[ri].2 .1, tree_bbox(&g, net_i));
                if dd < best_d {
                    best_d = dd;
                    best_k = k;
                }
            }
            let ri = remaining.remove(best_k);
            let (start_cell, start_exact) = (pts[ri].2, pts[ri].3);
            if g.tree[ni].contains(&start_cell) {
                continue;
            }
            if let Some(path) = astar(&g, net_i, start_cell) {
                emit_wire(&mut routes, &path, start_exact);
                mark_path(&mut g, net_i, &path);
            }
        }
    }

    // junctions across all wires of each net (stubs included)
    let mut per_net_segs: Vec<Vec<((f64, f64), (f64, f64))>> = vec![Vec::new(); d.nets.len()];
    for (part, &(px, py)) in d.parts.iter().zip(pos) {
        for pin in &part.sym.pins {
            let conn = layout::pin_pos((px, py), pin);
            let end = layout::stub_end(conn, layout::pin_outward(pin));
            if let Some(net) = d.net_of_pin(&part.reference, &pin.num) {
                if let Some(ni) = d.nets.iter().position(|x| x.name == net.name) {
                    per_net_segs[ni].push((conn, end));
                }
            }
        }
    }
    // assign routed wires to nets by matching the first endpoint cell to a tree cell
    for wse in &routes.wires {
        let c = (gx(wse.0 .0), gx(wse.0 .1));
        for ni in 0..d.nets.len() {
            if g.tree[ni].contains(&c) {
                per_net_segs[ni].push(*wse);
                break;
            }
        }
    }
    let key = |p: (f64, f64)| -> (i64, i64) { ((p.0 * 1000.0).round() as i64, (p.1 * 1000.0).round() as i64) };
    let mut jset: HashSet<(i64, i64)> = HashSet::new();
    for segs in &per_net_segs {
        let mut ends: Vec<(i64, i64)> = Vec::new();
        for ((a, b), _) in segs.iter().map(|s| (s, ())) {
            ends.push(key(*a));
            ends.push(key(*b));
        }
        ends.sort();
        ends.dedup();
        for p in ends {
            let (pfx, pfy) = (p.0 as f64 / 1000.0, p.1 as f64 / 1000.0);
            let mut n_end = 0usize;
            let mut n_int = 0usize;
            for (a, b) in segs {
                let ka = key(*a);
                let kb = key(*b);
                if ka == p || kb == p {
                    n_end += 1;
                    continue;
                }
                let between = |v: f64, x: f64, y: f64| v > x.min(y) + 0.001 && v < x.max(y) - 0.001;
                if (ka.0 == kb.0 && p.0 == ka.0 && between(pfy, a.1, b.1)) || (ka.1 == kb.1 && p.1 == ka.1 && between(pfx, a.0, b.0)) {
                    n_int += 1;
                }
            }
            if n_end >= 3 || (n_end >= 1 && n_int >= 1) {
                jset.insert(p);
            }
        }
    }
    let mut jl: Vec<(f64, f64)> = jset.into_iter().map(|(x, y)| (x as f64 / 1000.0, y as f64 / 1000.0)).collect();
    jl.sort_by(|a, b| a.partial_cmp(b).unwrap());
    routes.junctions = jl;
    routes
}
