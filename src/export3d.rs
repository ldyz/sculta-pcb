//! Native 3D export: board slab + component bodies/3D models -> OBJ, binary
//! STL and a shaded isometric PNG preview. Loads KiCad's STEP (AP203/AP214
//! B-rep planar + cylindrical faces), VRML, STL and OBJ models directly.

use std::collections::HashMap;
use std::f64::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};

use crate::geom::{self, BoardData};
use crate::kicad_pcb::Board;
use crate::raster::{self, Canvas};

type V3 = [f64; 3];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    BoardTop,
    BoardBottom,
    BoardSide,
    Part(usize),
    Fallback(usize),
}

struct Mesh {
    tris: Vec<(V3, V3, V3)>,
    groups: Vec<Group>,
}

impl Mesh {
    fn new() -> Self {
        Mesh { tris: Vec::new(), groups: Vec::new() }
    }
    fn add(&mut self, a: V3, b: V3, c: V3, g: Group) {
        self.tris.push((a, b, c));
        self.groups.push(g);
    }
    fn add_mesh(&mut self, m: &Mesh, g: Group, transform: &dyn Fn(V3) -> V3) {
        for &(a, b, c) in &m.tris {
            self.add(transform(a), transform(b), transform(c), g);
        }
    }
}

// ------------------------------------------------------------ vector math

fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn add(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn mul(a: V3, s: f64) -> V3 {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: V3, b: V3) -> V3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn norm(a: V3) -> f64 {
    dot(a, a).sqrt()
}
fn unit(a: V3) -> V3 {
    let n = norm(a);
    if n < 1e-12 { [0.0, 0.0, 0.0] } else { mul(a, 1.0 / n) }
}

// ------------------------------------------------------------ model search

pub fn model_roots() -> Vec<PathBuf> {
    crate::util::model_root_dirs()
}

pub fn resolve_model_path(path: &str) -> Option<PathBuf> {
    let p = path.trim();
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(rest) = p.strip_prefix("${") {
        if let Some(end) = rest.find('}') {
            let var = &rest[..end];
            let rel = rest[end + 1..].trim_start_matches('/');
            if let Ok(v) = std::env::var(var) {
                cands.push(PathBuf::from(v).join(rel));
            }
            for r in model_roots() {
                cands.push(r.join(rel));
            }
        }
    } else {
        if Path::new(p).is_absolute() {
            cands.push(PathBuf::from(p));
        } else {
            for r in model_roots() {
                cands.push(r.join(p));
            }
        }
    }
    cands.into_iter().find(|c| c.is_file())
}

/// Search 3D model libraries by substring (case-insensitive).
pub fn search_models(query: &str, lib: &str, limit: usize) -> Vec<String> {
    let q = query.to_lowercase();
    let lf = lib.to_lowercase();
    let mut out = Vec::new();
    fn walk(dir: &Path, q: &str, lf: &str, out: &mut Vec<String>, limit: usize) {
        if out.len() >= limit {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            if out.len() >= limit {
                return;
            }
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if !lf.is_empty() && !name.to_lowercase().contains(lf) && !dir.file_name().map(|d| d.to_string_lossy().to_lowercase().contains(lf)).unwrap_or(false) {
                    continue;
                }
                walk(&p, q, lf, out, limit);
            } else {
                let lower = name.to_lowercase();
                let is_model = lower.ends_with(".step") || lower.ends_with(".stp") || lower.ends_with(".wrl") || lower.ends_with(".stl") || lower.ends_with(".obj");
                if !is_model || !lower.contains(q) {
                    continue;
                }
                let rel = p.strip_prefix(dir).ok().map(|r| r.to_string_lossy().to_string());
                let rel = rel.unwrap_or_default();
                // display as Library.3dshapes/Name.ext when nested, else path
                let idx = p.to_string_lossy().to_string();
                let short = idx
                    .find(".3dshapes/")
                    .map(|k| {
                        let start = idx[..k].rfind('/').map(|s| s + 1).unwrap_or(0);
                        idx[start..].to_string()
                    })
                    .unwrap_or_else(|| format!("{}/{}", dir.file_name().map(|d| d.to_string_lossy().to_string()).unwrap_or_default(), rel));
                out.push(short);
            }
        }
    }
    for root in model_roots() {
        if root.is_dir() {
            walk(&root, &q, &lf, &mut out, limit);
        }
        if out.len() >= limit {
            break;
        }
    }
    out.sort();
    out.dedup();
    out
}

// ------------------------------------------------------------ loaders

fn load_model(path: &Path) -> Result<Mesh, String> {
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("").to_lowercase();
    let bytes = fs::read(path).map_err(|e| format!("read {}: {}", path.display(), e))?;
    match ext.as_str() {
        "stl" => parse_stl(&bytes),
        "obj" => parse_obj(&String::from_utf8_lossy(&bytes)),
        "wrl" | "vrml" => parse_wrl(&String::from_utf8_lossy(&bytes)),
        "step" | "stp" => parse_step(&String::from_utf8_lossy(&bytes)),
        _ => Err(format!("unsupported model format: {}", ext)),
    }
}

fn parse_stl(bytes: &[u8]) -> Result<Mesh, String> {
    let mut mesh = Mesh::new();
    let is_binary = bytes.len() >= 84 && {
        let n = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as usize;
        bytes.len() == 84 + 50 * n
    };
    if is_binary {
        let n = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as usize;
        for i in 0..n {
            let off = 84 + i * 50;
            let f = |k: usize| f32::from_le_bytes([bytes[off + k], bytes[off + k + 1], bytes[off + k + 2], bytes[off + k + 3]]) as f64;
            let a = [f(12), f(16), f(20)];
            let b = [f(24), f(28), f(32)];
            let c = [f(36), f(40), f(44)];
            let g = Group::Part(0);
            mesh.add(a, b, c, g);
        }
        return Ok(mesh);
    }
    let text = String::from_utf8_lossy(bytes);
    let mut verts: Vec<V3> = Vec::new();
    let mut cur: Vec<V3> = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("vertex ") {
            let v: Vec<f64> = rest.split_whitespace().filter_map(|s| s.parse().ok()).collect();
            if v.len() >= 3 {
                cur.push([v[0], v[1], v[2]]);
                if cur.len() == 3 {
                    let g = Group::Part(0);
                    mesh.add(cur[0], cur[1], cur[2], g);
                    verts.clear();
                    cur.clear();
                }
            }
        }
        if l.starts_with("endfacet") && cur.len() == 3 {
            let g = Group::Part(0);
            mesh.add(cur[0], cur[1], cur[2], g);
            cur.clear();
        }
    }
    let _ = verts;
    Ok(mesh)
}

fn parse_obj(text: &str) -> Result<Mesh, String> {
    let mut mesh = Mesh::new();
    let mut vs: Vec<V3> = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("v ") {
            let v: Vec<f64> = rest.split_whitespace().filter_map(|s| s.parse().ok()).collect();
            if v.len() >= 3 {
                vs.push([v[0], v[1], v[2]]);
            }
        } else if let Some(rest) = l.strip_prefix("f ") {
            let idx: Vec<usize> = rest
                .split_whitespace()
                .filter_map(|t| t.split('/').next().and_then(|s| s.parse::<isize>().ok()))
                .map(|i| if i < 0 { (vs.len() as isize + i) as usize } else { (i - 1) as usize })
                .filter(|&i| i < vs.len())
                .collect();
            for k in 1..idx.len().saturating_sub(1) {
                let g = Group::Part(0);
                mesh.add(vs[idx[0]], vs[idx[k]], vs[idx[k + 1]], g);
            }
        }
    }
    Ok(mesh)
}

fn parse_wrl(text: &str) -> Result<Mesh, String> {
    // Minimal VRML 1/2 IndexedFaceSet: point [...] + coordIndex [...].
    let mut mesh = Mesh::new();
    let bytes = text.as_bytes();
    let find_block = |key: &str| -> Option<(usize, usize)> {
        let pos = text.find(key)?;
        let lb = text[pos..].find('[')? + pos;
        let mut depth = 0i32;
        let mut i = lb;
        while i < bytes.len() {
            match bytes[i] as char {
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some((lb + 1, i));
                    }
                }
                _ => {}
            }
            i += 1;
        }
        None
    };
    let (ps, pe) = find_block("point").ok_or("wrl: no point array")?;
    let vals: Vec<f64> = text[ps..pe].split(|c: char| c == ',' || c.is_whitespace()).filter_map(|s| s.parse().ok()).collect();
    let mut pts: Vec<V3> = Vec::new();
    for c in vals.chunks_exact(3) {
        pts.push([c[0], c[1], c[2]]);
    }
    if let Some((cs, ce)) = find_block("coordIndex") {
        let idx: Vec<isize> = text[cs..ce].split(|c: char| c == ',' || c.is_whitespace()).filter_map(|s| s.parse().ok()).collect();
        let mut face: Vec<usize> = Vec::new();
        for v in idx {
            if v < 0 {
                for k in 1..face.len().saturating_sub(1) {
                    let g = Group::Part(0);
                    mesh.add(pts[face[0]], pts[face[k]], pts[face[k + 1]], g);
                }
                face.clear();
            } else if (v as usize) < pts.len() {
                face.push(v as usize);
            }
        }
        for k in 1..face.len().saturating_sub(1) {
            let g = Group::Part(0);
            mesh.add(pts[face[0]], pts[face[k]], pts[face[k + 1]], g);
        }
    }
    Ok(mesh)
}

// ------------------------------------------------------------ minimal STEP reader

#[derive(Clone)]
struct StepEnt {
    typ: String,
    args: Vec<String>,
}

fn strip_step_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i += 2;
        } else {
            out.push(b[i] as char);
            i += 1;
        }
    }
    out
}

fn split_top(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut cur = String::new();
    for c in s.chars() {
        match c {
            '\'' => {
                in_str = !in_str;
                cur.push(c);
            }
            '(' | '[' if !in_str => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' if !in_str => {
                depth -= 1;
                cur.push(c);
            }
            ',' if depth == 0 && !in_str => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

fn step_refs(s: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'#' {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 {
                if let Ok(v) = s[i + 1..j].parse::<u32>() {
                    out.push(v);
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

fn step_floats(s: &str) -> Vec<f64> {
    // strip single-quoted strings
    let mut clean = String::new();
    let mut in_str = false;
    for c in s.chars() {
        if c == '\'' {
            in_str = !in_str;
            continue;
        }
        if !in_str {
            clean.push(c);
        }
    }
    let mut out = Vec::new();
    let b = clean.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() || ((b[i] == b'-' || b[i] == b'+' || b[i] == b'.') && i + 1 < b.len() && (b[i + 1].is_ascii_digit() || b[i + 1] == b'.')) {
            let start = i;
            while i < b.len() && (b[i].is_ascii_digit() || matches!(b[i], b'.' | b'e' | b'E' | b'+' | b'-')) {
                // stop '-'/'+' unless directly after e/E
                if (b[i] == b'+' || b[i] == b'-') && i > start && !matches!(b[i - 1], b'e' | b'E') {
                    break;
                }
                i += 1;
            }
            if let Ok(v) = clean[start..i].parse::<f64>() {
                out.push(v);
            }
        } else {
            i += 1;
        }
    }
    out
}

fn step_bool(s: &str) -> bool {
    s.trim().eq_ignore_ascii_case(".T.")
}

struct StepFile {
    ents: HashMap<u32, StepEnt>,
}

impl StepFile {
    fn parse(text: &str) -> StepFile {
        let clean = strip_step_comments(text);
        let mut ents = HashMap::new();
        let mut cur = String::new();
        let mut in_str = false;
        for stmt in clean.split(';') {
            // split already cuts at semicolons; strings rarely contain them
            cur.clear();
            for c in stmt.chars() {
                if c == '\'' {
                    in_str = !in_str;
                }
                cur.push(c);
            }
            let t = cur.trim();
            if !t.starts_with('#') {
                continue;
            }
            let t = &t[1..];
            let Some(eq) = t.find('=') else { continue };
            let Ok(id) = t[..eq].trim().parse::<u32>() else { continue };
            let rest = t[eq + 1..].trim();
            let Some(lp) = rest.find('(') else { continue };
            let typ = rest[..lp].trim().to_uppercase();
            let Some(rp) = rest.rfind(')') else { continue };
            let args = split_top(&rest[lp + 1..rp]);
            ents.insert(id, StepEnt { typ, args });
        }
        let _ = in_str;
        StepFile { ents }
    }
    fn get(&self, id: u32) -> Option<&StepEnt> {
        self.ents.get(&id)
    }
    fn point(&self, id: u32) -> Option<V3> {
        let e = self.get(id)?;
        if e.typ != "CARTESIAN_POINT" {
            return None;
        }
        let vals = e.args.iter().flat_map(|a| step_floats(a).into_iter()).collect::<Vec<_>>();
        if vals.len() >= 3 { Some([vals[0], vals[1], vals[2]]) } else { None }
    }
    fn direction(&self, id: u32) -> Option<V3> {
        let e = self.get(id)?;
        if e.typ != "DIRECTION" {
            return None;
        }
        let vals = e.args.iter().flat_map(|a| step_floats(a).into_iter()).collect::<Vec<_>>();
        if vals.len() >= 3 { Some(unit([vals[0], vals[1], vals[2]])) } else { None }
    }
    fn axis2(&self, id: u32) -> Option<(V3, V3, V3)> {
        let e = self.get(id)?;
        // AXIS2_PLACEMENT_3D('',#loc,#axis,#refdir)
        let refs = step_refs(&e.args.join(","));
        let p = self.point(*refs.get(0)?)?;
        let z = refs.get(1).and_then(|&r| self.direction(r)).unwrap_or([0.0, 0.0, 1.0]);
        let mut x = refs.get(2).and_then(|&r| self.direction(r)).unwrap_or([1.0, 0.0, 0.0]);
        if refs.len() < 3 {
            // derive arbitrary perpendicular
            let helper = if z[0].abs() < 0.9 { [1.0, 0.0, 0.0] } else { [0.0, 1.0, 0.0] };
            x = unit(cross(helper, z));
        }
        let y = unit(cross(z, x));
        Some((p, x, y))
    }
    fn vertex(&self, id: u32) -> Option<V3> {
        let e = self.get(id)?;
        let r = step_refs(&e.args.join(","));
        self.point(*r.first()?)
    }
    fn edge_points(&self, ec_id: u32, orient: bool) -> Option<Vec<V3>> {
        let ec = self.get(ec_id)?;
        if ec.typ != "EDGE_CURVE" {
            return None;
        }
        let refs = step_refs(&ec.args.join(","));
        let v1 = refs.get(0).and_then(|&r| self.vertex(r))?;
        let v2 = refs.get(1).and_then(|&r| self.vertex(r))?;
        let curve_id = *refs.get(2)?;
        let same = ec.args.last().map(|s| step_bool(s)).unwrap_or(true);
        let (start, end) = if orient { (v1, v2) } else { (v2, v1) };
        if let Some(curve) = self.get(curve_id) {
            if curve.typ == "CIRCLE" {
                let cr = step_refs(&curve.args.join(","));
                if let (Some(&ax_id), Some(vals)) = (cr.first(), Some(step_floats(&curve.args.join(",")))) {
                    if let Some((c, x, y)) = self.axis2(ax_id) {
                        let r = *vals.last().unwrap_or(&0.5);
                        let ang = |p: V3| -> f64 {
                            let d = sub(p, c);
                            d[0] * x[0] + d[1] * x[1] + d[2] * x[2] == 0.0;
                            let px = dot(d, x);
                            let py = dot(d, y);
                            py.atan2(px)
                        };
                        let a0 = ang(start);
                        let a1 = ang(end);
                        let ccw = same == orient;
                        let mut delta = if ccw {
                            (a1 - a0).rem_euclid(2.0 * PI)
                        } else {
                            -((a0 - a1).rem_euclid(2.0 * PI))
                        };
                        if a0.abs() < 1e-9 && a1.abs() < 1e-9 {
                            delta = if ccw { 2.0 * PI } else { -2.0 * PI };
                        }
                        if (start[0] - end[0]).abs() < 1e-9 && (start[1] - end[1]).abs() < 1e-9 && (start[2] - end[2]).abs() < 1e-9 {
                            delta = if ccw { 2.0 * PI } else { -2.0 * PI };
                        }
                        let steps = ((delta.abs() / (PI / 16.0)).ceil() as usize).max(1).min(64);
                        let mut pts = Vec::with_capacity(steps + 1);
                        for k in 0..=steps {
                            let t = a0 + delta * (k as f64 / steps as f64);
                            let (s, co) = t.sin_cos();
                            pts.push([c[0] + r * (co * x[0] + s * y[0]), c[1] + r * (co * x[1] + s * y[1]), c[2] + r * (co * x[2] + s * y[2])]);
                        }
                        return Some(pts);
                    }
                }
            }
        }
        Some(vec![start, end])
    }
    fn loop_points(&self, loop_id: u32) -> Vec<V3> {
        let mut pts = Vec::new();
        let Some(le) = self.get(loop_id) else { return pts };
        for r in step_refs(&le.args.join(",")) {
            let Some(oe) = self.get(r) else { continue };
            if oe.typ != "ORIENTED_EDGE" {
                continue;
            }
            let refs = step_refs(&oe.args.join(","));
            // ORIENTED_EDGE('',*,*,#edge,.T.)
            let edge_id = refs.last().copied().unwrap_or(0);
            let orient = oe.args.last().map(|s| step_bool(s)).unwrap_or(true);
            if let Some(mut ep) = self.edge_points(edge_id, orient) {
                if !pts.is_empty() && ((pts.last().unwrap()[0] - ep[0][0]).powi(2) + (pts.last().unwrap()[1] - ep[0][1]).powi(2) + (pts.last().unwrap()[2] - ep[0][2]).powi(2)).sqrt() < 1e-7 {
                    ep.remove(0);
                }
                pts.extend(ep);
            }
        }
        // drop duplicate closing point (polygon triangulation closes implicitly)
        while pts.len() > 1 {
            let a = pts[0];
            let b = *pts.last().unwrap();
            if ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt() < 1e-6 {
                pts.pop();
            } else {
                break;
            }
        }
        pts
    }
}

fn poly_area_3d(p: &[V3], normal: V3) -> f64 {
    let mut acc = 0.0;
    for i in 0..p.len() {
        let a = p[i];
        let b = p[(i + 1) % p.len()];
        acc += cross(a, b)[0] * normal[0] + cross(a, b)[1] * normal[1] + cross(a, b)[2] * normal[2];
    }
    acc * 0.5
}

fn newell_normal(p: &[V3]) -> V3 {
    let mut n = [0.0, 0.0, 0.0];
    for i in 0..p.len() {
        let a = p[i];
        let b = p[(i + 1) % p.len()];
        n[0] += (a[1] - b[1]) * (a[2] + b[2]);
        n[1] += (a[2] - b[2]) * (a[0] + b[0]);
        n[2] += (a[0] - b[0]) * (a[1] + b[1]);
    }
    unit(n)
}

/// Ear-clip a simple 2D polygon; returns index triples.
fn ear_clip(pts: &[(f64, f64)]) -> Vec<(usize, usize, usize)> {
    let n = pts.len();
    if n < 3 {
        return Vec::new();
    }
    let area = {
        let mut a = 0.0;
        for i in 0..n {
            let (x1, y1) = pts[i];
            let (x2, y2) = pts[(i + 1) % n];
            a += x1 * y2 - x2 * y1;
        }
        a
    };
    let ccw = area >= 0.0;
    let mut idx: Vec<usize> = (0..n).collect();
    if !ccw {
        idx.reverse();
    }
    let cross2 = |a: (f64, f64), b: (f64, f64), c: (f64, f64)| -> f64 {
        (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
    };
    let inside = |p: (f64, f64), a: (f64, f64), b: (f64, f64), c: (f64, f64)| -> bool {
        cross2(a, b, p) >= -1e-12 && cross2(b, c, p) >= -1e-12 && cross2(c, a, p) >= -1e-12
    };
    let mut out = Vec::new();
    let mut guard = 0usize;
    while idx.len() > 3 && guard < n * n {
        guard += 1;
        let m = idx.len();
        let mut ear = None;
        for i in 0..m {
            let ia = idx[(i + m - 1) % m];
            let ib = idx[i];
            let ic = idx[(i + 1) % m];
            let (a, b, c) = (pts[ia], pts[ib], pts[ic]);
            if cross2(a, b, c) <= 1e-12 {
                continue;
            }
            let mut ok = true;
            for &j in &idx {
                if j == ia || j == ib || j == ic {
                    continue;
                }
                if inside(pts[j], a, b, c) {
                    ok = false;
                    break;
                }
            }
            if ok {
                ear = Some((i, ia, ib, ic));
                break;
            }
        }
        let Some((i, ia, ib, ic)) = ear else { break };
        out.push((ia, ib, ic));
        idx.remove(i);
    }
    if idx.len() == 3 {
        out.push((idx[0], idx[1], idx[2]));
    }
    out
}

fn resample_closed(ring: &[V3], n: usize) -> Vec<V3> {
    if ring.is_empty() {
        return Vec::new();
    }
    let mut lens = Vec::with_capacity(ring.len());
    let mut total = 0.0;
    for i in 0..ring.len() {
        let a = ring[i];
        let b = ring[(i + 1) % ring.len()];
        let l = norm(sub(b, a));
        lens.push(l);
        total += l;
    }
    if total < 1e-12 {
        return vec![ring[0]; n];
    }
    let mut out = Vec::with_capacity(n);
    let mut seg = 0usize;
    let mut acc = 0.0;
    for k in 0..n {
        let target = total * k as f64 / n as f64;
        while seg < ring.len() - 1 && acc + lens[seg] < target {
            acc += lens[seg];
            seg += 1;
        }
        let f = if lens[seg] > 1e-12 { ((target - acc) / lens[seg]).clamp(0.0, 1.0) } else { 0.0 };
        let a = ring[seg];
        let b = ring[(seg + 1) % ring.len()];
        out.push([a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f, a[2] + (b[2] - a[2]) * f]);
    }
    out
}

fn parse_step(text: &str) -> Result<Mesh, String> {
    let sf = StepFile::parse(text);
    let mut mesh = Mesh::new();
    for (&fid, fe) in &sf.ents {
        if fe.typ != "ADVANCED_FACE" {
            continue;
        }
        let refs = step_refs(&fe.args.join(","));
        // args: name, bounds-set, surface, same_sense -> surface is the last ref
        let Some(&surf_id) = refs.last() else { continue };
        let bounds_args = fe.args.get(1).cloned().unwrap_or_default();
        let bound_ids = step_refs(&bounds_args);
        let mut outer: Option<Vec<V3>> = None;
        let mut loops: Vec<Vec<V3>> = Vec::new();
        for bid in bound_ids {
            let Some(be) = sf.get(bid) else { continue };
            let brefs = step_refs(&be.args.join(","));
            let Some(&lid) = brefs.first() else { continue };
            let pts = sf.loop_points(lid);
            if pts.len() < 3 {
                continue;
            }
            if be.typ == "FACE_OUTER_BOUND" || outer.is_none() {
                if be.typ == "FACE_OUTER_BOUND" {
                    outer = Some(pts.clone());
                } else if outer.is_none() {
                    outer = Some(pts.clone());
                }
            }
            loops.push(pts);
        }
        let Some(outer_pts) = outer else { continue };
        let surf = sf.get(surf_id);
        let styp = surf.map(|s| s.typ.as_str()).unwrap_or("");
        if styp == "CYLINDRICAL_SURFACE" {
            // stitch the two boundary loops (top/bottom) when present
            if loops.len() >= 2 {
                let n = 32usize;
                let a = resample_closed(&loops[0], n);
                let b = resample_closed(&loops[1], n);
                for i in 0..n {
                    let j = (i + 1) % n;
                    let g = Group::Part(0);
                    mesh.add(a[i], a[j], b[j], g);
                    mesh.add(a[i], b[j], b[i], g);
                }
            }
            continue;
        }
        // planar (or fallback): project and ear-clip the outer loop
        let nrm = newell_normal(&outer_pts);
        if norm(nrm) < 0.5 {
            continue;
        }
        let u = unit(sub(outer_pts[1], outer_pts[0]));
        let v = unit(cross(nrm, u));
        let p0 = outer_pts[0];
        let proj: Vec<(f64, f64)> = outer_pts.iter().map(|p| {
            let d = sub(*p, p0);
            (dot(d, u), dot(d, v))
        }).collect();
        let tris = ear_clip(&proj);
        let empty = tris.is_empty();
        let g = Group::Part(0);
        for (a, b, c) in tris {
            mesh.add(outer_pts[a], outer_pts[b], outer_pts[c], g);
        }
        if empty && outer_pts.len() >= 3 {
            // degenerate: fan
            for k in 1..outer_pts.len() - 1 {
                mesh.add(outer_pts[0], outer_pts[k], outer_pts[k + 1], g);
            }
        }
        let _ = fid;
    }
    if mesh.tris.is_empty() {
        return Err("STEP: no tessellatable faces".into());
    }
    Ok(mesh)
}

// ------------------------------------------------------------ board assembly

fn box_mesh(min: V3, max: V3) -> Mesh {
    let mut m = Mesh::new();
    let p = [
        [min[0], min[1], min[2]],
        [max[0], min[1], min[2]],
        [max[0], max[1], min[2]],
        [min[0], max[1], min[2]],
        [min[0], min[1], max[2]],
        [max[0], min[1], max[2]],
        [max[0], max[1], max[2]],
        [min[0], max[1], max[2]],
    ];
    let quads = [
        (0, 1, 2, 3), (4, 5, 6, 7), (0, 1, 5, 4), (1, 2, 6, 5), (2, 3, 7, 6), (3, 0, 4, 7),
    ];
    for (a, b, c, d) in quads {
        m.tris.push((p[a], p[b], p[c]));
        m.tris.push((p[a], p[c], p[d]));
    }
    m
}

fn rot3(p: V3, rx: f64, ry: f64, rz: f64) -> V3 {
    let (sx, cx) = rx.to_radians().sin_cos();
    let (sy, cy) = ry.to_radians().sin_cos();
    let (sz, cz) = rz.to_radians().sin_cos();
    let (x, y, z) = (p[0], p[1], p[2]);
    let y1 = y * cx - z * sx;
    let z1 = y * sx + z * cx;
    let x2 = x * cy + z1 * sy;
    let z2 = -x * sy + z1 * cy;
    let x3 = x2 * cz - y1 * sz;
    let y3 = x2 * sz + y1 * cz;
    [x3, y3, z2]
}

fn fallback_height(data: &BoardData, reference: &str) -> f64 {
    let pkg = data.places.iter().find(|p| p.reference == reference).map(|p| p.package.to_lowercase()).unwrap_or_default();
    let r = reference.trim_end_matches(|c: char| c.is_ascii_digit());
    let p = format!("{} {}", pkg, r.to_lowercase());
    if p.contains("usb") || p.contains("conn") || p.contains("j") && pkg.contains("usb") {
        3.2
    } else if p.contains("vqfn") || p.contains("qfn") || p.contains("dfn") {
        0.9
    } else if p.contains("soic") || p.contains("sop") || p.contains("tssop") {
        1.75
    } else if p.contains("sot-23") || p.contains("sot23") || p.contains("sot") {
        1.1
    } else if p.contains("crystal") || p.contains("3225") || p.contains("xtal") {
        0.8
    } else if p.contains("to-220") || p.contains("to220") {
        10.0
    } else if p.contains("led") {
        0.6
    } else {
        0.55
    }
}

fn part_pad_bbox(data: &BoardData, reference: &str) -> Option<(f64, f64, f64, f64)> {
    let mut bb: Option<(f64, f64, f64, f64)> = None;
    for pad in data.pads.iter().filter(|p| p.reference == reference) {
        let s = &pad.shape;
        let (hw, hh) = (s.w / 2.0, s.h / 2.0);
        let (a, b) = (s.angle.to_radians().sin_cos());
        let ex = (hw * b).abs() + (hh * a).abs();
        let ey = (hw * a).abs() + (hh * b).abs();
        let x0 = s.x - ex;
        let x1 = s.x + ex;
        let y0 = s.y - ey;
        let y1 = s.y + ey;
        bb = Some(match bb {
            None => (x0, x1, y0, y1),
            Some(q) => (q.0.min(x0), q.1.max(x1), q.2.min(y0), q.3.max(y1)),
        });
    }
    bb
}

fn build_scene(data: &BoardData) -> Mesh {
    let mut mesh = Mesh::new();
    let (minx, miny, maxx, maxy) = match &data.outline {
        Some(o) => (o.minx, o.miny, o.maxx, o.maxy),
        None => (0.0, 0.0, 40.0, 30.0),
    };
    let th = data.thickness.max(0.8);
    // Board slab: board coords (x, y, z) -> 3D (x, -y, z); top z=0, bottom z=-th.
    let p = |x: f64, y: f64, z: f64| -> V3 { [x, -y, z] };
    let c = [
        p(minx, miny, -th),
        p(maxx, miny, -th),
        p(maxx, maxy, -th),
        p(minx, maxy, -th),
        p(minx, miny, 0.0),
        p(maxx, miny, 0.0),
        p(maxx, maxy, 0.0),
        p(minx, maxy, 0.0),
    ];
    // top and bottom
    mesh.add(c[4], c[6], c[5], Group::BoardTop);
    mesh.add(c[4], c[7], c[6], Group::BoardTop);
    mesh.add(c[0], c[1], c[2], Group::BoardBottom);
    mesh.add(c[0], c[2], c[3], Group::BoardBottom);
    let sides = [(0, 1, 5, 4), (1, 2, 6, 5), (2, 3, 7, 6), (3, 0, 4, 7)];
    for (a, b, cc, d) in sides {
        mesh.add(c[a], c[b], c[cc], Group::BoardSide);
        mesh.add(c[a], c[cc], c[d], Group::BoardSide);
    }

    // Group models by reference
    let mut models_by_ref: HashMap<String, Vec<&geom::ModelRef>> = HashMap::new();
    for m in &data.models {
        models_by_ref.entry(m.reference.clone()).or_default().push(m);
    }
    let mut cache: HashMap<PathBuf, Result<Mesh, String>> = HashMap::new();
    let mut fallback_idx = 0usize;
    for (pi, place) in data.places.iter().enumerate() {
        let mut placed = false;
        let bottom = place.side == "bottom";
        if let Some(refs) = models_by_ref.get(&place.reference) {
            for mr in refs {
                let Some(path) = resolve_model_path(&mr.path) else { continue };
                let m = cache.entry(path.clone()).or_insert_with(|| load_model(&path));
                if let Ok(m) = m {
                    if !m.tris.is_empty() {
                        let g = Group::Part(pi);
                        let (ox, oy, oz) = mr.offset;
                        let (rx, ry, rz) = mr.rotate;
                        let (sx, sy, sz) = mr.scale;
                        let (fx, fy, frot) = (place.x, place.y, place.rot);
                        let bottom = bottom;
                        let th = th;
                        mesh.add_mesh(m, g, &|q: V3| {
                            // model local (x right, y up, z out of board) -> scaled/rotated/offset
                            let mut p = [q[0] * sx, q[1] * sy, q[2] * sz];
                            p = rot3(p, rx, ry, rz);
                            p = [p[0] + ox, p[1] + oy, p[2] + oz];
                            // to board local: board y is down, so ly = -my
                            let (lx, ly) = (p[0], -p[1]);
                            let r = -frot.to_radians();
                            let (s, co) = r.sin_cos();
                            let rx2 = lx * co - ly * s;
                            let ry2 = lx * s + ly * co;
                            let (wx, wy) = (fx + rx2, fy + ry2);
                            if bottom {
                                // mirror across board bottom plane
                                [wx, -wy, -th - p[2]]
                            } else {
                                [wx, -wy, p[2]]
                            }
                        });
                        placed = true;
                    }
                }
            }
        }
        if !placed {
            let bb = part_pad_bbox(data, &place.reference).unwrap_or((place.x - 1.0, place.x + 1.0, place.y - 1.0, place.y + 1.0));
            let (x0, x1, y0, y1) = bb;
            let h = fallback_height(data, &place.reference);
            let g = Group::Fallback(pi);
            let _ = fallback_idx;
            fallback_idx += 1;
            let z0 = if bottom { -th - h } else { 0.0 };
            let z1 = if bottom { -th } else { h };
            let m = box_mesh([x0, -y1, z0], [x1, -y0, z1]);
            mesh.add_mesh(&m, g, &|q| q);
        }
    }
    mesh
}

// ------------------------------------------------------------ writers

fn write_obj(mesh: &Mesh, path: &Path) -> Result<(), String> {
    let mut s = String::from("# sculta-pcb 3D export\no sculta_pcb\n");
    for (i, &(a, b, c)) in mesh.tris.iter().enumerate() {
        let base = i * 3 + 1;
        s.push_str(&format!("v {:.5} {:.5} {:.5}\n", a[0], a[1], a[2]));
        s.push_str(&format!("v {:.5} {:.5} {:.5}\n", b[0], b[1], b[2]));
        s.push_str(&format!("v {:.5} {:.5} {:.5}\n", c[0], c[1], c[2]));
        s.push_str(&format!("f {} {} {}\n", base, base + 1, base + 2));
    }
    fs::write(path, s).map_err(|e| e.to_string())
}

fn write_stl(mesh: &Mesh, path: &Path) -> Result<(), String> {
    let mut buf: Vec<u8> = Vec::with_capacity(84 + mesh.tris.len() * 50);
    let mut header = [0u8; 80];
    let h = b"sculta-pcb binary STL";
    header[..h.len()].copy_from_slice(h);
    buf.extend_from_slice(&header);
    buf.extend_from_slice(&(mesh.tris.len() as u32).to_le_bytes());
    for &(a, b, c) in &mesh.tris {
        let n = unit(cross(sub(b, a), sub(c, a)));
        for v in [n, a, b, c] {
            for x in v {
                buf.extend_from_slice(&(x as f32).to_le_bytes());
            }
        }
        buf.extend_from_slice(&0u16.to_le_bytes());
    }
    fs::write(path, buf).map_err(|e| e.to_string())
}

fn group_color(g: Group) -> [f64; 3] {
    match g {
        Group::BoardTop => [0.10, 0.45, 0.22],
        Group::BoardBottom => [0.08, 0.33, 0.17],
        Group::BoardSide => [0.75, 0.68, 0.35],
        Group::Part(k) | Group::Fallback(k) => {
            const PAL: [[f64; 3]; 8] = [
                [0.16, 0.18, 0.20],
                [0.24, 0.25, 0.28],
                [0.31, 0.29, 0.27],
                [0.20, 0.24, 0.32],
                [0.36, 0.36, 0.39],
                [0.28, 0.22, 0.18],
                [0.18, 0.32, 0.28],
                [0.34, 0.32, 0.24],
            ];
            PAL[k % PAL.len()]
        }
    }
}

fn render_png(mesh: &Mesh, path: &Path) -> Result<(), String> {
    let (w, h) = (1100usize, 850usize);
    let mut canvas = Canvas::new(w, h, [245, 245, 248]);
    // orthographic isometric camera
    let view = unit([0.55, -0.75, 0.62]);
    let up_hint = [0.0, 0.0, 1.0];
    let right = unit(cross(up_hint, view));
    let up = unit(cross(view, right));
    let mut minx = f64::INFINITY;
    let mut maxx = f64::NEG_INFINITY;
    let mut miny = f64::INFINITY;
    let mut maxy = f64::NEG_INFINITY;
    for &(a, b, c) in &mesh.tris {
        for p in [a, b, c] {
            let rx = dot(p, right);
            let ry = dot(p, up);
            minx = minx.min(rx);
            maxx = maxx.max(rx);
            miny = miny.min(ry);
            maxy = maxy.max(ry);
        }
    }
    let pad = 40.0;
    let scale = ((w as f64 - 2.0 * pad) / (maxx - minx).max(1e-6)).min((h as f64 - 2.0 * pad) / (maxy - miny).max(1e-6));
    let ox = (w as f64 - (maxx - minx) * scale) / 2.0 - minx * scale;
    let oy = (h as f64 - (maxy - miny) * scale) / 2.0 - miny * scale;
    // screen-space projected coords: (x, y, depth) with larger depth = closer
    let proj = |p: V3| -> (f64, f64, f64) { (ox + dot(p, right) * scale, (oy + dot(p, up) * scale), dot(p, view)) };
    let light = unit([0.35, -0.45, 0.82]);
    let mut zbuf = vec![f64::NEG_INFINITY; w * h];
    for (i, &(a, b, c)) in mesh.tris.iter().enumerate() {
        let n = unit(cross(sub(b, a), sub(c, a)));
        let n = if dot(n, view) < 0.0 { mul(n, -1.0) } else { n };
        let l = (0.34 + 0.66 * dot(n, light).max(0.0)).clamp(0.18, 1.0);
        let base = group_color(mesh.groups[i]);
        let col = [(base[0] * l * 255.0) as i32, (base[1] * l * 255.0) as i32, (base[2] * l * 255.0) as i32];
        let (ax, ay, az) = proj(a);
        let (bx, by, bz) = proj(b);
        let (cx, cy, cz) = proj(c);
        let minx = ax.min(bx).min(cx).floor().max(0.0) as usize;
        let maxx = ax.max(bx).max(cx).ceil().min(w as f64) as usize;
        let miny = ay.min(by).min(cy).floor().max(0.0) as usize;
        let maxy = ay.max(by).max(cy).ceil().min(h as f64) as usize;
        let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
        if area.abs() < 1e-9 {
            continue;
        }
        let inv = 1.0 / area;
        let mut hit = false;
        for y in miny..maxy {
            let py = y as f64 + 0.5;
            for x in minx..maxx {
                let px = x as f64 + 0.5;
                let w0 = ((bx - px) * (cy - py) - (by - py) * (cx - px)) * inv;
                let w1 = ((cx - px) * (ay - py) - (cy - py) * (ax - px)) * inv;
                let w2 = 1.0 - w0 - w1;
                if w0 < -1e-6 || w1 < -1e-6 || w2 < -1e-6 {
                    continue;
                }
                let z = w0 * az + w1 * bz + w2 * cz;
                let idx = y * w + x;
                if z > zbuf[idx] {
                    zbuf[idx] = z;
                    let off = idx * 3;
                    canvas.px[off] = col[0].clamp(0, 255) as u8;
                    canvas.px[off + 1] = col[1].clamp(0, 255) as u8;
                    canvas.px[off + 2] = col[2].clamp(0, 255) as u8;
                    hit = true;
                }
            }
        }
        let _ = hit;
    }
    raster::save_png(path, &canvas)
}

/// Export board 3D scene to OBJ, binary STL and shaded PNG preview.
/// Returns the written file paths.
pub fn export_3d(board: &Board, outdir: &Path, prefix: &str) -> Result<Vec<String>, String> {
    let data = geom::extract(board);
    fs::create_dir_all(outdir).map_err(|e| e.to_string())?;
    let mesh = build_scene(&data);
    let obj = outdir.join(format!("{}_3d.obj", prefix));
    let stl = outdir.join(format!("{}_3d.stl", prefix));
    let png = outdir.join(format!("{}_3d.png", prefix));
    write_obj(&mesh, &obj)?;
    write_stl(&mesh, &stl)?;
    render_png(&mesh, &png)?;
    Ok(vec![
        format!("{} ({} tris)", obj.display(), mesh.tris.len()),
        stl.display().to_string(),
        png.display().to_string(),
    ])
}

/// Load + tessellate a single model file (for inspection / tests).
pub fn model_stats(path: &Path) -> Result<(usize, V3, V3), String> {
    let m = load_model(path)?;
    let mut mn = [f64::INFINITY; 3];
    let mut mx = [f64::NEG_INFINITY; 3];
    for &(a, b, c) in &m.tris {
        for p in [a, b, c] {
            for k in 0..3 {
                mn[k] = mn[k].min(p[k]);
                mx[k] = mx[k].max(p[k]);
            }
        }
    }
    let mut max_edge = 0.0f64;
    for &(a, b, c) in &m.tris {
        max_edge = max_edge.max(norm(sub(b, a))).max(norm(sub(c, b))).max(norm(sub(a, c)));
    }
    eprintln!("max_edge={:.3}", max_edge);
    Ok((m.tris.len(), mn, mx))
}
