use crate::model::Design;
use crate::symlib::{Pin, Shape, Symbol};

/// Deterministic grid layout, grid-aligned to 1.27 mm. Sheet coords: mm, Y down.
/// Parts are ordered greedily so strongly connected parts sit next to each other
/// (start from the most connected part, repeatedly pick the unplaced part that
/// shares the most nets with the already placed ones).
pub fn place(d: &Design) -> Vec<(f64, f64)> {
    let cols = 4;
    let n = d.parts.len();
    let mut adj = vec![vec![0usize; n]; n];
    for net in &d.nets {
        let mut idx: Vec<usize> = Vec::new();
        for (r, _) in &net.pins {
            if let Some(i) = d.parts.iter().position(|p| &p.reference == r) {
                if !idx.contains(&i) {
                    idx.push(i);
                }
            }
        }
        for a in 0..idx.len() {
            for b in 0..idx.len() {
                if a != b {
                    adj[idx[a]][idx[b]] += 1;
                }
            }
        }
    }
    let mut order: Vec<usize> = Vec::with_capacity(n);
    let mut used = vec![false; n];
    // seed: highest total connectivity, first wins ties
    let mut seed = 0;
    for i in 1..n {
        if adj[i].iter().sum::<usize>() > adj[seed].iter().sum::<usize>() {
            seed = i;
        }
    }
    if n > 0 {
        order.push(seed);
        used[seed] = true;
    }
    while order.len() < n {
        let mut best: Option<(usize, usize)> = None; // (weight, index)
        for i in 0..n {
            if used[i] {
                continue;
            }
            let w: usize = order.iter().map(|&j| adj[i][j]).sum();
            if best.map(|(bw, _)| w > bw).unwrap_or(true) {
                best = Some((w, i));
            }
        }
        if let Some((_, i)) = best {
            order.push(i);
            used[i] = true;
        } else {
            break;
        }
    }
    let mut pos = vec![(0.0, 0.0); n];
    for (slot, &part_idx) in order.iter().enumerate() {
        let c = (slot % cols) as f64;
        let r = (slot / cols) as f64;
        pos[part_idx] = (50.8 + c * 63.5, 63.5 + r * 63.5);
    }
    pos
}

/// Connection point of a pin on the sheet (mm, Y down).
pub fn pin_pos(origin: (f64, f64), pin: &Pin) -> (f64, f64) {
    (origin.0 + pin.x, origin.1 - pin.y)
}

/// Unit vector pointing outward from the pin's connection point (sheet coords, Y down).
pub fn pin_outward(pin: &Pin) -> (f64, f64) {
    let a = pin.angle.to_radians();
    (-a.cos(), a.sin())
}

pub const STUB: f64 = 2.54;

pub fn stub_end(conn: (f64, f64), outward: (f64, f64)) -> (f64, f64) {
    (conn.0 + outward.0 * STUB, conn.1 + outward.1 * STUB)
}

/// Bounding box of a symbol in lib space (Y up): (min_x, max_x, min_y, max_y).
pub fn symbol_extent(sym: &Symbol) -> (f64, f64, f64, f64) {
    let mut minx = f64::INFINITY;
    let mut maxx = f64::NEG_INFINITY;
    let mut miny = f64::INFINITY;
    let mut maxy = f64::NEG_INFINITY;
    for p in &sym.pins {
        minx = minx.min(p.x);
        maxx = maxx.max(p.x);
        miny = miny.min(p.y);
        maxy = maxy.max(p.y);
    }
    for sh in &sym.shapes {
        match sh {
            Shape::Rect { x1, y1, x2, y2 } => {
                minx = minx.min(*x1).min(*x2);
                maxx = maxx.max(*x1).max(*x2);
                miny = miny.min(*y1).min(*y2);
                maxy = maxy.max(*y1).max(*y2);
            }
            Shape::Poly(pts) => {
                for (x, y) in pts {
                    minx = minx.min(*x);
                    maxx = maxx.max(*x);
                    miny = miny.min(*y);
                    maxy = maxy.max(*y);
                }
            }
            Shape::Circle { x, y, r } => {
                minx = minx.min(x - r);
                maxx = maxx.max(x + r);
                miny = miny.min(y - r);
                maxy = maxy.max(y + r);
            }
        }
    }
    (minx, maxx, miny, maxy)
}
