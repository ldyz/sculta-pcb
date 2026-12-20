//! Native copper pour (zone) creation and fill. Replaces pcbnew's ZONE_FILLER
//! (native Rust, replacing the old python bridge). Grid-based (0.2 mm) solid fill with clearance to
//! foreign copper, keepouts and board edge; emits merged filled_polygon
//! rectangles that KiCad accepts and reloads as rendering hints.

use crate::geom::{self, BoardData, PadKind, Shape};
use crate::kicad_pcb::Board;
use crate::sexpr::{self, atom, string, Sexp};
use crate::util::{f as fmt_f, uuid4};

const PITCH: f64 = 0.2;
const EDGE_CLEARANCE: f64 = 0.5;
const CLEARANCE: f64 = 0.15;

struct Grid {
    x0: f64,
    y0: f64,
    nx: usize,
    ny: usize,
    pitch: f64,
    occ: Vec<bool>,
    /// Cells that lie on same-net copper (pad/track/via). Fill islands
    /// without any anchored cell are dead copper and are dropped.
    anchor: Vec<bool>,
}

impl Grid {
    fn idx(&self, ix: usize, iy: usize) -> usize {
        iy * self.nx + ix
    }
    fn center(&self, ix: usize, iy: usize) -> (f64, f64) {
        (self.x0 + (ix as f64 + 0.5) * self.pitch, self.y0 + (iy as f64 + 0.5) * self.pitch)
    }
}

pub fn apply_pours(board: &mut Board, pours: &[(String, String)]) -> Result<Vec<String>, String> {
    if pours.is_empty() {
        return Ok(Vec::new());
    }
    let data = geom::extract(board);
    let outline = data.outline.ok_or("no board outline")?;
    let mut done = Vec::new();
    for (net, layer_spec) in pours {
        let layers: Vec<&str> = match layer_spec.as_str() {
            "both" => vec!["F.Cu", "B.Cu"],
            l => vec![l],
        };
        if !data.net_names.iter().any(|n| n == net) {
            return Err(format!("pour: unknown net {}", net));
        }
        for layer in layers {
            if !data.copper_layers.iter().any(|l| l == layer) {
                return Err(format!("pour: unsupported layer {} (board has {})", layer, data.copper_layers.join(", ")));
            }
            let polys = fill_layer(&data, &outline, net, layer);
            let zone = build_zone(board, &data, net, layer, &polys, &outline);
            board.add_item(zone);
            done.push(format!("{}@{} ({} polys)", net, layer, polys.len()));
        }
    }
    Ok(done)
}


/// Add empty (unfilled) zone outlines for the configured pours so the
/// autorouter can see which nets have inner-layer planes before the fills are
/// generated. Remove them again with `remove_zone_outlines` before the real
/// filled zones are applied.
pub fn add_zone_outlines(board: &mut Board, pours: &[(String, String)]) -> Result<usize, String> {
    if pours.is_empty() {
        return Ok(0);
    }
    let data = geom::extract(board);
    let outline = data.outline.clone().ok_or("no board outline")?;
    let mut n = 0usize;
    for (net, layer_spec) in pours {
        let layers: Vec<&str> = match layer_spec.as_str() {
            "both" => vec!["F.Cu", "B.Cu"],
            l => vec![l],
        };
        if !data.net_names.iter().any(|x| x == net) {
            return Err(format!("pour: unknown net {}", net));
        }
        for layer in layers {
            if !data.copper_layers.iter().any(|l| l == layer) {
                return Err(format!("pour: unsupported layer {} (board has {})", layer, data.copper_layers.join(", ")));
            }
            let zone = build_zone(board, &data, net, layer, &[], &outline);
            board.add_item(zone);
            n += 1;
        }
    }
    Ok(n)
}

/// Remove zone items that have no filled_polygon (the temporary outlines
/// created by `add_zone_outlines`).
pub fn remove_zone_outlines(board: &mut Board) {
    board.items_mut().retain(|it| !(it.head() == Some("zone") && it.get("filled_polygon").is_none()));
}

fn fill_layer(data: &BoardData, outline: &geom::Outline, net: &str, layer: &str) -> Vec<Vec<(f64, f64)>> {
    fill_layer_cl(data, outline, net, layer, CLEARANCE, PITCH, true)
        .into_iter()
        .filter_map(|mut rings| rings.pop())
        .collect()
}

/// Un-spliced fill rings: one Vec per anchored copper island, `[outer, hole...]`.
/// Used by exporters (EasyEDA POURED) that accept a complex polygon with holes.
pub fn fill_layer_rings(data: &BoardData, outline: &geom::Outline, net: &str, layer: &str, clearance: f64) -> Vec<Vec<Vec<(f64, f64)>>> {
    fill_layer_cl(data, outline, net, layer, clearance, 0.04, false)
}

fn fill_layer_cl(data: &BoardData, outline: &geom::Outline, net: &str, layer: &str, clearance: f64, pitch: f64, splice: bool) -> Vec<Vec<Vec<(f64, f64)>>> {
    let x0 = outline.minx + EDGE_CLEARANCE;
    let y0 = outline.miny + EDGE_CLEARANCE;
    let x1 = outline.maxx - EDGE_CLEARANCE;
    let y1 = outline.maxy - EDGE_CLEARANCE;
    let w = (x1 - x0).max(0.0);
    let h = (y1 - y0).max(0.0);
    let nx = ((w / pitch).floor() as usize).max(0);
    let ny = ((h / pitch).floor() as usize).max(0);
    if nx == 0 || ny == 0 {
        return Vec::new();
    }
    // center the grid inside the inset outline
    let gx0 = x0 + (w - nx as f64 * pitch) / 2.0;
    let gy0 = y0 + (h - ny as f64 * pitch) / 2.0;
    let mut g = Grid { x0: gx0, y0: gy0, nx, ny, pitch, occ: vec![true; nx * ny], anchor: vec![false; nx * ny] };
    // conservative grid cell half-diagonal margin so filled rectangle corners
    // also respect clearance
    let cell_margin = pitch * 0.5 * std::f64::consts::SQRT_2;

    fn block_circle_grid(g: &mut Grid, cx: f64, cy: f64, r: f64, pitch: f64) {
        let nx = g.nx;
        let ny = g.ny;
        let ix0 = (((cx - r - g.x0) / pitch).floor() as isize).max(0) as usize;
        let ix1 = (((cx + r - g.x0) / pitch).ceil() as isize).min(nx as isize - 1);
        let iy0 = (((cy - r - g.y0) / pitch).floor() as isize).max(0) as usize;
        let iy1 = (((cy + r - g.y0) / pitch).ceil() as isize).min(ny as isize - 1);
        if ix1 < 0 || iy1 < 0 || ix0 >= nx || iy0 >= ny {
            return;
        }
        for iy in iy0..=iy1 as usize {
            for ix in ix0..=ix1 as usize {
                let (px, py) = g.center(ix, iy);
                if (px - cx).powi(2) + (py - cy).powi(2) <= r * r {
                    let id = iy * nx + ix;
                    g.occ[id] = false;
                }
            }
        }
    }

    // foreign pads
    for p in &data.pads {
        if p.net == net || !p.copper.iter().any(|l| l == layer) {
            continue;
        }
        let mut b = p.shape.bbox();
        let m = clearance + cell_margin;
        b = (b.0 - m, b.1 - m, b.2 + m, b.3 + m);
        let ix0 = (((b.0 - g.x0) / pitch).floor() as isize).max(0) as usize;
        let ix1 = (((b.2 - g.x0) / pitch).ceil() as isize).min(nx as isize - 1);
        let iy0 = (((b.1 - g.y0) / pitch).floor() as isize).max(0) as usize;
        let iy1 = (((b.3 - g.y0) / pitch).ceil() as isize).min(ny as isize - 1);
        if ix1 < 0 || iy1 < 0 || ix0 >= nx || iy0 >= ny {
            continue;
        }
        for iy in iy0..=iy1 as usize {
            for ix in ix0..=ix1 as usize {
                let (px, py) = g.center(ix, iy);
                if p.shape.dist_point(px, py) <= m {
                    let id = g.idx(ix, iy);
                    g.occ[id] = false;
                }
            }
        }
    }
    // foreign tracks
    for t in &data.tracks {
        if t.net == net || t.layer != layer {
            continue;
        }
        let m = t.width / 2.0 + clearance + cell_margin;
        let bx0 = t.x1.min(t.x2) - m;
        let bx1 = t.x1.max(t.x2) + m;
        let by0 = t.y1.min(t.y2) - m;
        let by1 = t.y1.max(t.y2) + m;
        let ix0 = (((bx0 - g.x0) / pitch).floor() as isize).max(0) as usize;
        let ix1 = (((bx1 - g.x0) / pitch).ceil() as isize).min(nx as isize - 1);
        let iy0 = (((by0 - g.y0) / pitch).floor() as isize).max(0) as usize;
        let iy1 = (((by1 - g.y0) / pitch).ceil() as isize).min(ny as isize - 1);
        if ix1 < 0 || iy1 < 0 || ix0 >= nx || iy0 >= ny {
            continue;
        }
        for iy in iy0..=iy1 as usize {
            for ix in ix0..=ix1 as usize {
                let (px, py) = g.center(ix, iy);
                if geom::dist_point_seg(px, py, t.x1, t.y1, t.x2, t.y2) <= m {
                    let id = g.idx(ix, iy);
                    g.occ[id] = false;
                }
            }
        }
    }
    // foreign vias (all layers)
    for v in &data.vias {
        if v.net == net {
            continue;
        }
        block_circle_grid(&mut g, v.x, v.y, v.size / 2.0 + clearance + cell_margin, pitch);
    }
    // keepouts (no copper pour)
    for z in &data.zones {
        if !z.keepout || !z.no_pour {
            continue;
        }
        if !z.layers.is_empty() && !z.layers.iter().any(|l| l == layer || l == "*.Cu") {
            continue;
        }
        if z.outline.len() < 3 {
            continue;
        }
        let (b0, b1, b2, b3) = geom::poly_bbox(&z.outline);
        let ix0 = (((b0 - g.x0) / pitch).floor() as isize).max(0) as usize;
        let ix1 = (((b2 - g.x0) / pitch).ceil() as isize).min(nx as isize - 1);
        let iy0 = (((b1 - g.y0) / pitch).floor() as isize).max(0) as usize;
        let iy1 = (((b3 - g.y0) / pitch).ceil() as isize).min(ny as isize - 1);
        if ix1 < 0 || iy1 < 0 || ix0 >= nx || iy0 >= ny {
            continue;
        }
        for iy in iy0..=iy1 as usize {
            for ix in ix0..=ix1 as usize {
                let (px, py) = g.center(ix, iy);
                if geom::point_in_poly(px, py, &z.outline) {
                    let id = g.idx(ix, iy);
                    g.occ[id] = false;
                }
            }
        }
    }

    // Mark grid cells covered by same-net copper so that islands not
    // touching any pad/via/track are discarded as dead copper.
    {
        let half = pitch * 0.5;
        for p in &data.pads {
            if p.net != net || !p.copper.iter().any(|l| l == layer) {
                continue;
            }
            let b = p.shape.bbox();
            let m = half;
            let ix0 = (((b.0 - m - g.x0) / pitch).floor() as isize).max(0) as usize;
            let ix1 = (((b.2 + m - g.x0) / pitch).ceil() as isize).min(nx as isize - 1);
            let iy0 = (((b.1 - m - g.y0) / pitch).floor() as isize).max(0) as usize;
            let iy1 = (((b.3 + m - g.y0) / pitch).ceil() as isize).min(ny as isize - 1);
            if ix1 < 0 || iy1 < 0 || ix0 >= nx || iy0 >= ny {
                continue;
            }
            for iy in iy0..=iy1 as usize {
                for ix in ix0..=ix1 as usize {
                    let (px, py) = g.center(ix, iy);
                    if p.shape.dist_point(px, py) <= m {
                        let id = g.idx(ix, iy);
                        if g.occ[id] {
                            g.anchor[id] = true;
                        }
                    }
                }
            }
        }
        for t in &data.tracks {
            if t.net != net || t.layer != layer {
                continue;
            }
            let m = t.width / 2.0 + half;
            let bx0 = t.x1.min(t.x2) - m;
            let bx1 = t.x1.max(t.x2) + m;
            let by0 = t.y1.min(t.y2) - m;
            let by1 = t.y1.max(t.y2) + m;
            let ix0 = (((bx0 - g.x0) / pitch).floor() as isize).max(0) as usize;
            let ix1 = (((bx1 - g.x0) / pitch).ceil() as isize).min(nx as isize - 1);
            let iy0 = (((by0 - g.y0) / pitch).floor() as isize).max(0) as usize;
            let iy1 = (((by1 - g.y0) / pitch).ceil() as isize).min(ny as isize - 1);
            if ix1 < 0 || iy1 < 0 || ix0 >= nx || iy0 >= ny {
                continue;
            }
            for iy in iy0..=iy1 as usize {
                for ix in ix0..=ix1 as usize {
                    let (px, py) = g.center(ix, iy);
                    if geom::dist_point_seg(px, py, t.x1, t.y1, t.x2, t.y2) <= m {
                        let id = g.idx(ix, iy);
                        if g.occ[id] {
                            g.anchor[id] = true;
                        }
                    }
                }
            }
        }
        for v in &data.vias {
            if v.net != net {
                continue;
            }
            let m = v.size / 2.0 + half;
            let ix0 = (((v.x - m - g.x0) / pitch).floor() as isize).max(0) as usize;
            let ix1 = (((v.x + m - g.x0) / pitch).ceil() as isize).min(nx as isize - 1);
            let iy0 = (((v.y - m - g.y0) / pitch).floor() as isize).max(0) as usize;
            let iy1 = (((v.y + m - g.y0) / pitch).ceil() as isize).min(ny as isize - 1);
            if ix1 < 0 || iy1 < 0 || ix0 >= nx || iy0 >= ny {
                continue;
            }
            for iy in iy0..=iy1 as usize {
                for ix in ix0..=ix1 as usize {
                    let (px, py) = g.center(ix, iy);
                    if (px - v.x).powi(2) + (py - v.y).powi(2) <= m * m {
                        let id = g.idx(ix, iy);
                        if g.occ[id] {
                            g.anchor[id] = true;
                        }
                    }
                }
            }
        }
    }

    // Convert the occupied cell grid into one filled polygon per connected
    // copper island, with holes spliced in through zero-width cuts. KiCad
    // treats every `filled_polygon` entry as a separate island, so a region
    // tiled with adjacent rectangles would be reported as disconnected; a
    // single ring per component keeps both KiCad and native DRC happy.
    grid_polygons(&g, splice)
}

fn grid_polygons(g: &Grid, splice: bool) -> Vec<Vec<Vec<(f64, f64)>>> {
    let nx = g.nx;
    let ny = g.ny;
    let occ = |ix: isize, iy: isize| -> bool {
        ix >= 0 && iy >= 0 && ix < nx as isize && iy < ny as isize && g.occ[iy as usize * nx + ix as usize]
    };
    // Component labels for occupied cells (4-neighbour connectivity).
    let mut comp = vec![usize::MAX; nx * ny];
    let mut ncomp = 0usize;
    for iy in 0..ny {
        for ix in 0..nx {
            let id = iy * nx + ix;
            if !g.occ[id] || comp[id] != usize::MAX { continue; }
            let mut stack = vec![(ix as isize, iy as isize)];
            comp[id] = ncomp;
            while let Some((cx, cy)) = stack.pop() {
                for (dx, dy) in [(1isize, 0isize), (-1, 0), (0, 1), (0, -1)] {
                    let (nx_, ny_) = (cx + dx, cy + dy);
                    if !occ(nx_, ny_) { continue; }
                    let nid = ny_ as usize * nx + nx_ as usize;
                    if comp[nid] == usize::MAX {
                        comp[nid] = ncomp;
                        stack.push((nx_, ny_));
                    }
                }
            }
            ncomp += 1;
        }
    }
    if ncomp == 0 {
        return Vec::new();
    }
    let mut comp_anchor = vec![false; ncomp];
    for id in 0..nx * ny {
        if g.anchor[id] && comp[id] != usize::MAX {
            comp_anchor[comp[id]] = true;
        }
    }
    // Boundary edges on the cell lattice. Directions: 0=E,1=S,2=W,3=N
    // (clockwise in screen coordinates, copper always on the right).
    let vw = nx + 1;
    let vh = ny + 1;
    // outgoing[v] = [(dir, adj_cell_index, used)]
    let mut outgoing: Vec<Vec<(u8, usize, bool)>> = vec![Vec::new(); vw * vh];
    let mut add_edge = |vx: usize, vy: usize, dir: u8, cell: usize| {
        outgoing[vy * vw + vx].push((dir, cell, false));
    };
    for iy in 0..ny {
        for ix in 0..nx {
            if !g.occ[iy * nx + ix] { continue; }
            let cell = iy * nx + ix;
            if !occ(ix as isize, iy as isize - 1) { add_edge(ix, iy, 0, cell); }
            if !occ(ix as isize + 1, iy as isize) { add_edge(ix + 1, iy, 1, cell); }
            if !occ(ix as isize, iy as isize + 1) { add_edge(ix + 1, iy + 1, 2, cell); }
            if !occ(ix as isize - 1, iy as isize) { add_edge(ix, iy + 1, 3, cell); }
        }
    }
    let dir_of = |from: (usize, usize), to: (usize, usize)| -> u8 {
        if to.0 > from.0 { 0 } else if to.1 > from.1 { 1 } else if to.0 < from.0 { 2 } else { 3 }
    };
    let step = |v: (usize, usize), d: u8| -> (usize, usize) {
        match d { 0 => (v.0 + 1, v.1), 1 => (v.0, v.1 + 1), 2 => (v.0 - 1, v.1), _ => (v.0, v.1 - 1) }
    };
    let mut loops: Vec<(Vec<(usize, usize)>, usize)> = Vec::new(); // (vertices, adj cell)
    for vy in 0..vh {
        for vx in 0..vw {
            loop {
                let vi = vy * vw + vx;
                let Some((d0, cell0, _)) = outgoing[vi].iter().find(|e| !e.2).cloned() else { break; };
                // consume first edge
                if let Some(e) = outgoing[vi].iter_mut().find(|e| !e.2 && e.0 == d0) { e.2 = true; }
                let start_v = (vx, vy);
                let mut cur_v = step(start_v, d0);
                let mut cur_d = d0;
                let mut pts = vec![start_v];
                let mut adj_cell = cell0;
                loop {
                    if cur_v == start_v { break; }
                    pts.push(cur_v);
                    let ci = cur_v.1 * vw + cur_v.0;
                    // choose next outgoing edge: right, straight, left, back
                    let prefs = [(cur_d + 1) % 4, cur_d, (cur_d + 3) % 4, (cur_d + 2) % 4];
                    let mut chosen: Option<(u8, usize)> = None;
                    for pd in prefs {
                        if let Some(e) = outgoing[ci].iter_mut().find(|e| !e.2 && e.0 == pd) {
                            e.2 = true;
                            chosen = Some((pd, e.1));
                            break;
                        }
                    }
                    let Some((nd, ncell)) = chosen else { break; };
                    adj_cell = ncell;
                    cur_d = nd;
                    cur_v = step(cur_v, nd);
                }
                // guard against runaway
                if pts.len() >= 3 {
                    loops.push((pts, adj_cell));
                }
            }
        }
    }
    let to_mm = |p: (usize, usize)| -> (f64, f64) {
        (g.x0 + p.0 as f64 * g.pitch, g.y0 + p.1 as f64 * g.pitch)
    };
    let area = |pts: &[(usize, usize)]| -> f64 {
        let mut a = 0.0;
        for i in 0..pts.len() {
            let (x1, y1) = (pts[i].0 as f64, pts[i].1 as f64);
            let (x2, y2) = (pts[(i + 1) % pts.len()].0 as f64, pts[(i + 1) % pts.len()].1 as f64);
            a += x1 * y2 - x2 * y1;
        }
        a * 0.5
    };
    // Group loops by component. Positive area = outer ring, negative = hole.
    let mut outers: Vec<Option<Vec<(usize, usize)>>> = vec![None; ncomp];
    let mut holes: Vec<Vec<Vec<(usize, usize)>>> = vec![Vec::new(); ncomp];
    for (pts, cell) in loops {
        let c = comp[cell];
        if c == usize::MAX { continue; }
        if area(&pts) > 0.0 {
            match &outers[c] {
                None => outers[c] = Some(pts),
                Some(old) => {
                    // Should not happen for a 4-connected component, but keep
                    // both by ignoring the redundant inner outer ring.
                    if area(&pts) > area(old) { outers[c] = Some(pts); }
                }
            }
        } else {
            holes[c].push(pts);
        }
    }
    let mut result: Vec<Vec<Vec<(f64, f64)>>> = Vec::new();
    for c in 0..ncomp {
        if !comp_anchor[c] {
            continue;
        }
        let Some(mut ring) = outers[c].take() else { continue; };
        if !splice {
            let conv = |pts: &[(usize, usize)]| -> Vec<(f64, f64)> {
                pts.iter().map(|p| (g.x0 + p.0 as f64 * g.pitch, g.y0 + p.1 as f64 * g.pitch)).collect()
            };
            let mut rings: Vec<Vec<(f64, f64)>> = vec![conv(&ring)];
            for hole in holes[c].drain(..) {
                rings.push(conv(&hole));
            }
            result.push(rings);
            continue;
        }
        // Work in lattice (f64) coordinates so bridge points can sit on edges.
        let mut r: Vec<(f64, f64)> = ring.drain(..).map(|p| (p.0 as f64, p.1 as f64)).collect();
        // Sort holes left-to-right so a leftward bridge can only hit the
        // outer ring or already spliced holes.
        holes[c].sort_by(|a, b| {
            let ax = a.iter().map(|p| p.0).min().unwrap();
            let bx = b.iter().map(|p| p.0).min().unwrap();
            ax.cmp(&bx)
        });
        for hole in holes[c].drain(..) {
            let hp: Vec<(f64, f64)> = hole.iter().map(|p| (p.0 as f64, p.1 as f64)).collect();
            // Pick midpoint of the leftmost vertical edge of the hole.
            let min_x = hp.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
            let mut pivot: Option<(f64, f64)> = None;
            for i in 0..hp.len() {
                let a = hp[i];
                let b = hp[(i + 1) % hp.len()];
                if (a.0 - min_x).abs() < 1e-9 && (b.0 - min_x).abs() < 1e-9 && (a.1 - b.1).abs() > 1e-9 {
                    pivot = Some((a.0, (a.1 + b.1) * 0.5));
                    break;
                }
            }
            let Some(pv) = pivot else { continue; };
            // Ray left from pivot to nearest vertical edge of current ring.
            let mut best: Option<(f64, usize)> = None; // (x, edge index)
            for i in 0..r.len() {
                let a = r[i];
                let b = r[(i + 1) % r.len()];
                if (a.0 - b.0).abs() < 1e-9 && a.0 < pv.0 - 1e-9 {
                    let y0 = a.1.min(b.1);
                    let y1 = a.1.max(b.1);
                    if pv.1 > y0 + 1e-9 && pv.1 < y1 - 1e-9 {
                        if best.map(|(bx, _)| a.0 > bx).unwrap_or(true) {
                            best = Some((a.0, i));
                        }
                    }
                }
            }
            let Some((qx, ei)) = best else {
                // Fallback: no clear ray hit (should be rare); skip hole.
                continue;
            };
            let q = (qx, pv.1);
            // Rotate hole ring so it starts at pivot then traverse its full loop.
            let start = hp.iter().position(|p| (p.0 - pv.0).abs() < 1e-9 && (p.1 - pv.1).abs() < 1e-9);
            let mut hseq: Vec<(f64, f64)> = Vec::new();
            if let Some(si) = start {
                for k in 1..=hp.len() {
                    hseq.push(hp[(si + k - 1) % hp.len()]);
                }
                hseq.push(pv);
            } else {
                // pivot is edge midpoint; insert it into the ring
                for i in 0..hp.len() {
                    let a = hp[i];
                    let b = hp[(i + 1) % hp.len()];
                    hseq.push(a);
                    if (a.0 - min_x).abs() < 1e-9 && (b.0 - min_x).abs() < 1e-9 && pv.1 > a.1.min(b.1) && pv.1 < a.1.max(b.1) {
                        hseq.push(pv);
                    }
                }
                let si = hseq.iter().position(|p| (p.0 - pv.0).abs() < 1e-9 && (p.1 - pv.1).abs() < 1e-9).unwrap_or(0);
                let mut rot = Vec::new();
                for k in 0..hseq.len() {
                    rot.push(hseq[(si + k) % hseq.len()]);
                }
                rot.push(pv);
                hseq = rot;
            }
            // Splice: edge ei goes r[ei] -> r[ei+1]; insert q, bridge to hole,
            // walk hole loop, back to q, then continue ring.
            let mut nr: Vec<(f64, f64)> = Vec::with_capacity(r.len() + hseq.len() + 2);
            for i in 0..=ei {
                nr.push(r[i]);
            }
            nr.push(q);
            nr.push(pv);
            nr.extend(hseq.iter().skip(1).cloned());
            nr.push(q);
            for i in (ei + 1)..r.len() {
                nr.push(r[i]);
            }
            r = nr;
        }
        // Remove duplicate consecutive points and collinear vertices.
        let mut simp: Vec<(f64, f64)> = Vec::new();
        for p in r {
            if let Some(&last) = simp.last() {
                if (last.0 - p.0).abs() < 1e-9 && (last.1 - p.1).abs() < 1e-9 { continue; }
            }
            simp.push(p);
        }
        if simp.len() > 2 && (simp[0].0 - simp[simp.len() - 1].0).abs() < 1e-9 && (simp[0].1 - simp[simp.len() - 1].1).abs() < 1e-9 {
            simp.pop();
        }
        let mut clean: Vec<(f64, f64)> = Vec::new();
        let n = simp.len();
        for i in 0..n {
            let a = simp[(i + n - 1) % n];
            let b = simp[i];
            let c = simp[(i + 1) % n];
            let collinear = ((a.0 - b.0).abs() < 1e-9 && (b.0 - c.0).abs() < 1e-9)
                || ((a.1 - b.1).abs() < 1e-9 && (b.1 - c.1).abs() < 1e-9);
            if !collinear {
                clean.push(b);
            }
        }
        if clean.len() >= 3 {
            let _ = &to_mm;
            result.push(vec![clean.into_iter().map(|p| (g.x0 + p.0 * g.pitch, g.y0 + p.1 * g.pitch)).collect::<Vec<_>>()]);
        }
    }
    result
}

fn pts_sexpr(pts: &[(f64, f64)]) -> Sexp {
    let mut v = vec![atom("pts")];
    for &(x, y) in pts {
        v.push(Sexp::call("xy", vec![atom(fmt_f(x)), atom(fmt_f(y))]));
    }
    Sexp::List(v)
}

fn build_zone(
    board: &Board,
    data: &BoardData,
    net: &str,
    layer: &str,
    polys: &[Vec<(f64, f64)>],
    outline: &geom::Outline,
) -> Sexp {
    let code = board.net_code(net).unwrap_or(0);
    let ox0 = outline.minx + EDGE_CLEARANCE * 0.9;
    let oy0 = outline.miny + EDGE_CLEARANCE * 0.9;
    let ox1 = outline.maxx - EDGE_CLEARANCE * 0.9;
    let oy1 = outline.maxy - EDGE_CLEARANCE * 0.9;
    let outline_pts = vec![(ox0, oy0), (ox1, oy0), (ox1, oy1), (ox0, oy1)];
    let mut items = vec![
        atom("zone"),
        Sexp::call("net", vec![atom(code.to_string())]),
        Sexp::call("net_name", vec![string(net)]),
        Sexp::call("layer", vec![string(layer)]),
        Sexp::call("uuid", vec![string(uuid4())]),
        Sexp::call("hatch", vec![atom("edge"), atom("0.5")]),
        Sexp::call("connect_pads", vec![atom("yes"), Sexp::call("clearance", vec![atom(fmt_f(CLEARANCE))])]),
        Sexp::call("min_thickness", vec![atom("0.25")]),
        Sexp::call("filled_areas_thickness", vec![atom("no")]),
        Sexp::call("fill", vec![atom("yes"), Sexp::call("thermal_gap", vec![atom("0.5")]), Sexp::call("thermal_bridge_width", vec![atom("0.5")])]),
        Sexp::call("polygon", vec![pts_sexpr(&outline_pts)]),
    ];
    for poly in polys {
        items.push(Sexp::List(vec![
            atom("filled_polygon"),
            Sexp::call("layer", vec![string(layer)]),
            pts_sexpr(poly),
        ]));
    }
    let _ = data;
    let _ = shape_dummy();
    Sexp::List(items)
}

fn shape_dummy() -> Shape {
    Shape { kind: PadKind::Rect, x: 0.0, y: 0.0, w: 0.0, h: 0.0, angle: 0.0, rratio: 0.0 }
}

#[allow(dead_code)]
fn _use(_: &sexpr::Sexp) {}
