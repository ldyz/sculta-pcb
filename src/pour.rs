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
const CLEARANCE: f64 = 0.2;

struct Grid {
    x0: f64,
    y0: f64,
    nx: usize,
    ny: usize,
    occ: Vec<bool>,
}

impl Grid {
    fn idx(&self, ix: usize, iy: usize) -> usize {
        iy * self.nx + ix
    }
    fn center(&self, ix: usize, iy: usize) -> (f64, f64) {
        (self.x0 + (ix as f64 + 0.5) * PITCH, self.y0 + (iy as f64 + 0.5) * PITCH)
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
            if layer != "F.Cu" && layer != "B.Cu" {
                return Err(format!("pour: unsupported layer {}", layer));
            }
            let rects = fill_layer(&data, &outline, net, layer);
            let zone = build_zone(board, &data, net, layer, &rects, &outline);
            board.add_item(zone);
            done.push(format!("{}@{} ({} polys)", net, layer, rects.len()));
        }
    }
    Ok(done)
}

fn fill_layer(data: &BoardData, outline: &geom::Outline, net: &str, layer: &str) -> Vec<(f64, f64, f64, f64)> {
    let x0 = outline.minx + EDGE_CLEARANCE;
    let y0 = outline.miny + EDGE_CLEARANCE;
    let x1 = outline.maxx - EDGE_CLEARANCE;
    let y1 = outline.maxy - EDGE_CLEARANCE;
    let w = (x1 - x0).max(0.0);
    let h = (y1 - y0).max(0.0);
    let nx = ((w / PITCH).floor() as usize).max(0);
    let ny = ((h / PITCH).floor() as usize).max(0);
    if nx == 0 || ny == 0 {
        return Vec::new();
    }
    // center the grid inside the inset outline
    let gx0 = x0 + (w - nx as f64 * PITCH) / 2.0;
    let gy0 = y0 + (h - ny as f64 * PITCH) / 2.0;
    let mut g = Grid { x0: gx0, y0: gy0, nx, ny, occ: vec![true; nx * ny] };
    // conservative grid cell half-diagonal margin so filled rectangle corners
    // also respect clearance
    let cell_margin = PITCH * 0.5 * std::f64::consts::SQRT_2;

    fn block_circle_grid(g: &mut Grid, cx: f64, cy: f64, r: f64) {
        let nx = g.nx;
        let ny = g.ny;
        let ix0 = (((cx - r - g.x0) / PITCH).floor() as isize).max(0) as usize;
        let ix1 = (((cx + r - g.x0) / PITCH).ceil() as isize).min(nx as isize - 1);
        let iy0 = (((cy - r - g.y0) / PITCH).floor() as isize).max(0) as usize;
        let iy1 = (((cy + r - g.y0) / PITCH).ceil() as isize).min(ny as isize - 1);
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
        let m = CLEARANCE + cell_margin;
        b = (b.0 - m, b.1 - m, b.2 + m, b.3 + m);
        let ix0 = (((b.0 - g.x0) / PITCH).floor() as isize).max(0) as usize;
        let ix1 = (((b.2 - g.x0) / PITCH).ceil() as isize).min(nx as isize - 1);
        let iy0 = (((b.1 - g.y0) / PITCH).floor() as isize).max(0) as usize;
        let iy1 = (((b.3 - g.y0) / PITCH).ceil() as isize).min(ny as isize - 1);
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
        let m = t.width / 2.0 + CLEARANCE + cell_margin;
        let bx0 = t.x1.min(t.x2) - m;
        let bx1 = t.x1.max(t.x2) + m;
        let by0 = t.y1.min(t.y2) - m;
        let by1 = t.y1.max(t.y2) + m;
        let ix0 = (((bx0 - g.x0) / PITCH).floor() as isize).max(0) as usize;
        let ix1 = (((bx1 - g.x0) / PITCH).ceil() as isize).min(nx as isize - 1);
        let iy0 = (((by0 - g.y0) / PITCH).floor() as isize).max(0) as usize;
        let iy1 = (((by1 - g.y0) / PITCH).ceil() as isize).min(ny as isize - 1);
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
        block_circle_grid(&mut g, v.x, v.y, v.size / 2.0 + CLEARANCE + cell_margin);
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
        let ix0 = (((b0 - g.x0) / PITCH).floor() as isize).max(0) as usize;
        let ix1 = (((b2 - g.x0) / PITCH).ceil() as isize).min(nx as isize - 1);
        let iy0 = (((b1 - g.y0) / PITCH).floor() as isize).max(0) as usize;
        let iy1 = (((b3 - g.y0) / PITCH).ceil() as isize).min(ny as isize - 1);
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

    // Merge occupied cells into vertical-extended rectangles.
    let mut used = vec![false; nx * ny];
    let mut rects: Vec<(f64, f64, f64, f64)> = Vec::new();
    for iy in 0..ny {
        for ix in 0..nx {
            let id = g.idx(ix, iy);
            if !g.occ[id] || used[id] {
                continue;
            }
            // horizontal run
            let mut w = 0usize;
            while ix + w < nx {
                let j = g.idx(ix + w, iy);
                if !g.occ[j] || used[j] {
                    break;
                }
                w += 1;
            }
            // extend down while the full segment is free
            let mut h = 1usize;
            'ext: while iy + h < ny {
                for k in 0..w {
                    let j = g.idx(ix + k, iy + h);
                    if !g.occ[j] || used[j] {
                        break 'ext;
                    }
                }
                h += 1;
            }
            for yy in iy..iy + h {
                for xx in ix..ix + w {
                    let j = g.idx(xx, yy);
                    used[j] = true;
                }
            }
            let rx0 = g.x0 + ix as f64 * PITCH;
            let ry0 = g.y0 + iy as f64 * PITCH;
            let rx1 = rx0 + w as f64 * PITCH;
            let ry1 = ry0 + h as f64 * PITCH;
            // merge with previous rect of identical x-range directly above
            let mut merged = false;
            for r in rects.iter_mut().rev() {
                if (r.0 - rx0).abs() < 1e-9 && (r.2 - rx1).abs() < 1e-9 && (r.3 - ry0).abs() < 1e-6 {
                    r.3 = ry1;
                    merged = true;
                    break;
                }
                if r.1 < ry0 - 1e-6 {
                    break;
                }
            }
            if !merged {
                rects.push((rx0, ry0, rx1, ry1));
            }
        }
    }
    rects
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
    rects: &[(f64, f64, f64, f64)],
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
    for &(x0, y0, x1, y1) in rects {
        let pts = vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
        items.push(Sexp::List(vec![
            atom("filled_polygon"),
            Sexp::call("layer", vec![string(layer)]),
            pts_sexpr(&pts),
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
