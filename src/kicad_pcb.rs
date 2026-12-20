//! Native KiCad 9 `.kicad_pcb` reader / writer / patcher.
//!
//! Replaces the `python3 + pcbnew` bridge for board construction and
//! incremental board edits: `.kicad_mod` footprints are loaded directly from
//! the KiCad footprint libraries and merged into the board S-expression.
//! Unknown tokens survive a load/save round-trip untouched; UUIDs are
//! stripped from the geometry fingerprint so re-generated boards compare
//! equal.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::sexpr::{self, atom, string, Sexp};
use crate::util::{self, uuid4};

const HEADER: &str = include_str!("board_header.txt");

/// Ordered copper layer names for `n` copper layers (2..=32, even).
pub fn copper_layer_names(n: usize) -> Vec<String> {
    let n = if n < 2 { 2 } else if n % 2 == 1 { n + 1 } else { n };
    let mut out = Vec::with_capacity(n);
    out.push("F.Cu".to_string());
    for i in 1..n - 1 {
        out.push(format!("In{}.Cu", i));
    }
    out.push("B.Cu".to_string());
    out
}

/// Board header text for the requested copper layer count.
fn header_text(n: usize) -> String {
    let n = if n < 2 { 2 } else if n % 2 == 1 { n + 1 } else { n };
    if n == 2 {
        return HEADER.to_string();
    }
    let mut h = HEADER.to_string();
    let mut cu_lines = String::new();
    cu_lines.push_str("\t\t(0 \"F.Cu\" signal)\n");
    for i in 1..n - 1 {
        cu_lines.push_str(&format!("\t\t({} \"In{}.Cu\" signal)\n", 2 * (i + 1), i));
    }
    cu_lines.push_str("\t\t(2 \"B.Cu\" signal)");
    h = h.replace(
        "\t\t(0 \"F.Cu\" signal)\n\t\t(2 \"B.Cu\" signal)",
        &cu_lines,
    );
    // Stackup: total thickness 1.6 mm, 0.035 mm copper, remaining dielectric
    // split in 0.01 mm steps across n-1 layers (sums exactly to 1.6).
    let die_total_cents = ((1.6 - 0.035 * n as f64) * 100.0).round() as i64;
    let nd = n - 1;
    let mut th_cents: Vec<i64> = vec![die_total_cents / nd as i64; nd];
    let mut rem = die_total_cents - th_cents[0] * nd as i64;
    let mut k = nd / 2;
    while rem != 0 {
        if rem > 0 {
            th_cents[k % nd] += 1;
            rem -= 1;
        } else {
            th_cents[k % nd] -= 1;
            rem += 1;
        }
        k += 1;
    }
    let mut st = String::from("\t\t(stackup\n");
    st.push_str("\t\t\t(layer \"F.SilkS\" (type \"Top Silk Screen\"))\n");
    st.push_str("\t\t\t(layer \"F.Paste\" (type \"Top Solder Paste\"))\n");
    st.push_str("\t\t\t(layer \"F.Mask\" (type \"Top Solder Mask\") (thickness 0.01))\n");
    for i in 0..n {
        let name = if i == 0 { "F.Cu".to_string() } else if i == n - 1 { "B.Cu".to_string() } else { format!("In{}.Cu", i) };
        st.push_str(&format!("\t\t\t(layer \"{}\" (type \"copper\") (thickness 0.035))\n", name));
        if i < n - 1 {
            let ty = if i % 2 == 0 { "prepreg" } else { "core" };
            st.push_str(&format!(
                "\t\t\t(layer \"dielectric {}\" (type \"{}\") (thickness {:.2}) (material \"FR4\") (epsilon_r 4.5) (loss_tangent 0.02))\n",
                i + 1, ty, th_cents[i] as f64 / 100.0
            ));
        }
    }
    st.push_str("\t\t\t(layer \"B.Mask\" (type \"Bottom Solder Mask\") (thickness 0.01))\n");
    st.push_str("\t\t\t(layer \"B.Paste\" (type \"Bottom Solder Paste\"))\n");
    st.push_str("\t\t\t(layer \"B.SilkS\" (type \"Bottom Silk Screen\"))\n");
    st.push_str("\t\t\t(copper_finish \"ENIG\")\n");
    st.push_str("\t\t\t(dielectric_constraints no)\n");
    st.push_str("\t\t)\n");
    h = h.replace("\t\t(tenting front back)\n", &format!("\t\t(tenting front back)\n{}", st));
    h
}

pub struct Board {
    pub root: Sexp,
}

impl Board {
    /// Copper layer names in stack order as declared by the file's `(layers ...)`.
    pub fn copper_layers(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(layers) = self.root.get("layers") {
            for it in layers.as_list().unwrap_or(&[]).iter().skip(1) {
                if let Some(l) = it.as_list() {
                    if let Some(name) = l.get(1).and_then(|x| x.as_str()) {
                        if name.ends_with(".Cu") {
                            out.push(name.to_string());
                        }
                    }
                }
            }
        }
        if out.len() < 2 {
            out = vec!["F.Cu".into(), "B.Cu".into()];
        }
        out
    }
}

// ------------------------------------------------------------ small helpers

fn nf(v: f64) -> Sexp {
    atom(util::f(v))
}

/// Footprint `(at ...)` angle convention: (-180, 180].
pub fn norm_180(a: f64) -> f64 {
    let mut r = ((a + 180.0).rem_euclid(360.0)) - 180.0;
    if r <= -180.0 {
        r += 360.0;
    }
    if r == -0.0 {
        0.0
    } else {
        r
    }
}

/// Child primitive angle convention (KiCad writes [0, 360)).
pub fn norm_360(a: f64) -> f64 {
    let r = a.rem_euclid(360.0);
    if (r - 360.0).abs() < 1e-9 {
        0.0
    } else if r.abs() < 1e-9 {
        0.0
    } else {
        r
    }
}

fn at_vals(node: &Sexp) -> Option<(f64, f64, f64)> {
    let a = node.get("at")?.args_f64();
    if a.len() >= 2 {
        Some((a[0], a[1], a.get(2).copied().unwrap_or(0.0)))
    } else {
        None
    }
}

fn set_at(node: &mut Sexp, x: f64, y: f64, rot: f64, always_rot: bool) {
    if let Some(at) = node.get_mut("at") {
        if let Some(v) = at.as_list_mut() {
            v.truncate(1);
            v.push(nf(x));
            v.push(nf(y));
            if always_rot || rot != 0.0 {
                v.push(nf(rot));
            }
        }
    }
}

/// Mirror local footprint geometry for bottom-side placement: negate every
/// child point's y coordinate (pads, graphics, text anchors, polygons) and
/// negate child item angles, exactly like KiCad writes a flipped footprint.
fn mirror_item_local(node: &mut Sexp) {
    let Some(l) = node.as_list_mut() else { return };
    let head = l.first().and_then(|x| x.as_atom()).map(|s| s.to_string());
    match head.as_deref() {
        // 3D model offsets/rotations are kept as authored; KiCad handles the
        // bottom-side mirror when rendering the model.
        Some("model") | Some("offset") | Some("xyz") => return,
        Some("at") | Some("start") | Some("end") | Some("mid") | Some("center") | Some("xy") => {
            if l.len() >= 3 {
                if let Some(y) = l[2].as_f64() {
                    l[2] = nf(-y);
                }
            }
        }
        _ => {}
    }
    for x in l.iter_mut().skip(1) {
        mirror_item_local(x);
    }
}

/// Negate the angle of a footprint child text/pad/dimension `(at x y a)`.
/// Combined with the subsequent placement rotation this yields KiCad's
/// bottom-side convention `(placement_angle - local_angle)`.
fn mirror_child_angle(it: &mut Sexp) {
    let Some(l) = it.as_list_mut() else { return };
    let head = l.first().and_then(|x| x.as_atom()).unwrap_or("");
    if !matches!(head, "pad" | "property" | "fp_text" | "dimension") {
        return;
    }
    if let Some(at) = l.iter_mut().skip(1).find(|x| x.head() == Some("at")) {
        if let Some(a) = at.as_list_mut() {
            if a.len() >= 4 {
                if let Some(ang) = a[3].as_f64() {
                    a[3] = nf(norm_360(-ang));
                }
            }
        }
    }
}

/// KiCad normalizes bottom-side text/property angles to [0, 180); pads keep
/// the full [0, 360) range.
fn normalize_back_text_angles(fp: &mut Sexp) {
    let Some(v) = fp.as_list_mut() else { return };
    for it in v.iter_mut().skip(1) {
        let h = it.head().unwrap_or("");
        if !matches!(h, "property" | "fp_text" | "dimension") {
            continue;
        }
        if let Some(at) = it.get_mut("at") {
            if let Some(l) = at.as_list_mut() {
                if l.len() >= 4 {
                    if let Some(a) = l[3].as_f64() {
                        let n = norm_360(a);
                        let a2 = if n >= 180.0 { n - 180.0 } else { n };
                        l[3] = nf(a2);
                    }
                }
            }
        }
    }
}

/// Add `rot` to the angle of every child `(at x y [a])` (pads, properties,
/// fp_text) — what pcbnew writes when a footprint is placed rotated.
fn rotate_child_angles(fp: &mut Sexp, rot: f64) {
    let Some(items) = fp.as_list_mut() else { return };
    for it in items.iter_mut().skip(1) {
        let is_child = matches!(
            it.head(),
            Some("pad") | Some("property") | Some("fp_text") | Some("dimension")
        );
        if !is_child {
            continue;
        }
        if let Some(at) = it.get_mut("at") {
            if let Some(v) = at.as_list_mut() {
                if v.len() >= 4 {
                    if let Some(a) = v[3].as_f64() {
                        v[3] = nf(norm_360(a + rot));
                    }
                } else if v.len() == 3 && rot != 0.0 {
                    v.push(nf(norm_360(rot)));
                }
            }
        }
    }
}

fn ensure_uuid(node: &mut Sexp) {
    let Some(v) = node.as_list_mut() else { return };
    if v.iter().any(|x| x.head() == Some("uuid")) {
        return;
    }
    v.push(Sexp::call("uuid", vec![string(uuid4())]));
}

/// Recursively add uuids to footprint children that lack one (pads, property,
/// fp_* graphics).
/// For any text item (`property` / `fp_text`) on a bottom layer, add
/// `(justify mirror)` to its effects so KiCad treats it as mirrored on the
/// back side (flipping the footprint only swaps layer names).
fn ensure_mirror(node: &mut Sexp) {
    if matches!(node.head(), Some("property") | Some("fp_text")) {
        let on_back = node
            .get("layer")
            .and_then(|l| l.as_list())
            .and_then(|l| l.get(1))
            .and_then(|s| s.as_str())
            .map(|s| s.starts_with("B."))
            .unwrap_or(false);
        if on_back {
            let has_eff = node.get("effects").is_some();
            if has_eff {
                let already = node
                    .get("effects")
                    .and_then(|e| e.get("justify"))
                    .and_then(|j| j.as_list())
                    .map(|l| l.iter().skip(1).any(|x| x.as_atom() == Some("mirror")))
                    .unwrap_or(false);
                if !already {
                    if let Some(eff) = node.get_mut("effects") {
                        match eff.get_mut("justify") {
                            Some(j) => {
                                if let Some(l) = j.as_list_mut() {
                                    l.push(atom("mirror"));
                                }
                            }
                            None => {
                                if let Some(l) = eff.as_list_mut() {
                                    l.push(Sexp::call("justify", vec![atom("mirror")]));
                                }
                            }
                        }
                    }
                }
            } else if let Some(l) = node.as_list_mut() {
                l.push(Sexp::call(
                    "effects",
                    vec![Sexp::call("justify", vec![atom("mirror")])],
                ));
            }
        }
    }
    if let Some(v) = node.as_list_mut() {
        for x in v.iter_mut().skip(1) {
            ensure_mirror(x);
        }
    }
}

fn ensure_child_uuids(fp: &mut Sexp) {
    let Some(v) = fp.as_list_mut() else { return };
    for it in v.iter_mut().skip(1) {
        let h = it.head().unwrap_or("");
        if matches!(
            h,
            "pad" | "property" | "fp_line" | "fp_rect" | "fp_circle" | "fp_arc" | "fp_poly" | "fp_curve" | "fp_text"
        ) {
            ensure_uuid(it);
        }
    }
}

// ------------------------------------------------------------ board basics

impl Board {
    pub fn parse(s: &str) -> Result<Board, String> {
        let root = sexpr::parse(s)?;
        if root.head() != Some("kicad_pcb") {
            return Err("not a kicad_pcb file".to_string());
        }
        Ok(Board { root })
    }

    pub fn load(path: &Path) -> Result<Board, String> {
        let txt = fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        Board::parse(&txt)
    }

    pub fn to_text(&self) -> String {
        sexpr::write(&self.root)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        fs::write(path, self.to_text()).map_err(|e| format!("{}: {}", path.display(), e))
    }

    pub(crate) fn items(&self) -> &[Sexp] {
        self.root.as_list().map(|v| &v[1..]).unwrap_or(&[])
    }

    pub(crate) fn items_mut(&mut self) -> &mut Vec<Sexp> {
        let v = self.root.as_list_mut().expect("kicad_pcb root");
        if v.is_empty() {
            v.push(atom("kicad_pcb"));
        }
        v
    }

    /// Insert a top-level item before `(embedded_fonts ...)` (keeps KiCad's
    /// usual tail ordering).
    pub(crate) fn add_item(&mut self, item: Sexp) {
        let v = self.items_mut();
        if let Some(pos) = v.iter().position(|x| x.head() == Some("embedded_fonts")) {
            v.insert(pos, item);
        } else {
            v.push(item);
        }
    }

    // ---- nets

    pub fn nets(&self) -> Vec<(i32, String)> {
        let mut out = Vec::new();
        for it in self.items() {
            if it.head() == Some("net") {
                let l = it.as_list().unwrap_or(&[]);
                if l.len() >= 3 {
                    if let (Some(c), Some(n)) = (l[1].as_f64(), l[2].as_str()) {
                        out.push((c as i32, n.to_string()));
                    }
                }
            }
        }
        out
    }

    pub fn net_code(&self, name: &str) -> Option<i32> {
        self.nets().into_iter().find(|(_, n)| n == name).map(|(c, _)| c)
    }

    pub fn net_name(&self, code: i32) -> String {
        self.nets()
            .into_iter()
            .find(|(c, _)| *c == code)
            .map(|(_, n)| n)
            .unwrap_or_default()
    }

    fn set_net_table(&mut self, names: &[String]) {
        // remove existing (net ...) top-level entries
        self.items_mut().retain(|x| x.head() != Some("net"));
        // insert after setup (or at index 1)
        let mut pos = 1 + self.items().iter().take_while(|x| x.head() != Some("net")).count();
        // keep header children first: place right after (setup ...)
        if let Some(i) = self.items().iter().position(|x| x.head() == Some("setup")) {
            pos = 1 + i + 1;
        }
        let mut rows = Vec::with_capacity(names.len() + 1);
        rows.push(Sexp::call("net", vec![atom("0"), string("")]));
        for (i, n) in names.iter().enumerate() {
            rows.push(Sexp::call("net", vec![atom((i + 1).to_string()), string(n)]));
        }
        let v = self.items_mut();
        for (k, r) in rows.into_iter().enumerate() {
            v.insert(pos + k, r);
        }
    }

    /// Find a net's code, adding a new code if missing.
    pub fn ensure_net(&mut self, name: &str) -> i32 {
        if let Some(c) = self.net_code(name) {
            return c;
        }
        let next = self.nets().iter().map(|(c, _)| *c).max().unwrap_or(0) + 1;
        // insert after the last (net ...) entry
        let items = self.items();
        let last_net = items.iter().rposition(|x| x.head() == Some("net"));
        let item = Sexp::call("net", vec![atom(next.to_string()), string(name)]);
        let v = self.items_mut();
        match last_net {
            Some(i) => v.insert(1 + i + 1, item),
            None => v.insert(1, item),
        }
        next
    }

    // ---- item counters

    pub fn count(&self, head: &str) -> usize {
        self.items().iter().filter(|x| x.head() == Some(head)).count()
    }

    pub fn footprint_refs(&self) -> Vec<String> {
        self.items()
            .iter()
            .filter(|x| x.head() == Some("footprint"))
            .filter_map(footprint_ref)
            .collect()
    }

    fn find_footprint_mut(&mut self, reference: &str) -> Option<&mut Sexp> {
        let v = self.root.as_list_mut()?;
        for it in v.iter_mut().skip(1) {
            if it.head() == Some("footprint") && footprint_ref(it).as_deref() == Some(reference) {
                return Some(it);
            }
        }
        None
    }

    // ---- boards patch ops

    pub fn track_add(&mut self, net: &str, x1: f64, y1: f64, x2: f64, y2: f64, w: f64, layer: &str) {
        let code = self.ensure_net(net);
        let seg = Sexp::List(vec![
            atom("segment"),
            Sexp::call("start", vec![nf(x1), nf(y1)]),
            Sexp::call("end", vec![nf(x2), nf(y2)]),
            Sexp::call("width", vec![nf(w)]),
            Sexp::call("layer", vec![string(layer)]),
            Sexp::call("net", vec![atom(code.to_string())]),
            Sexp::call("uuid", vec![string(uuid4())]),
        ]);
        self.add_item(seg);
    }

    /// Remove all top-level routed copper (segments, arcs, vias); pours stay.
    pub fn clear_tracks_vias(&mut self) {
        let v = self.root.as_list_mut().unwrap();
        v.retain(|it| !matches!(it.head(), Some("segment") | Some("arc") | Some("via")));
    }

    pub fn track_remove(
        &mut self,
        net: Option<&str>,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        tol: f64,
    ) -> usize {
        let want_code = net.and_then(|n| self.net_code(n));
        let v = self.root.as_list_mut().unwrap();
        let before = v.len();
        v.retain(|it| {
            if it.head() != Some("segment") && it.head() != Some("arc") {
                return true;
            }
            if let Some(wc) = want_code {
                let c = it.get("net").and_then(|x| x.args_f64().first().copied()).unwrap_or(-1.0) as i32;
                if c != wc {
                    return true;
                }
            }
            let (Some(s), Some(e)) = (it.get("start"), it.get("end")) else { return true };
            let (sa, ea) = (s.args_f64(), e.args_f64());
            if sa.len() < 2 || ea.len() < 2 {
                return true;
            }
            let fwd = (sa[0] - x1).abs() <= tol
                && (sa[1] - y1).abs() <= tol
                && (ea[0] - x2).abs() <= tol
                && (ea[1] - y2).abs() <= tol;
            let rev = (sa[0] - x2).abs() <= tol
                && (sa[1] - y2).abs() <= tol
                && (ea[0] - x1).abs() <= tol
                && (ea[1] - y1).abs() <= tol;
            !(fwd || rev)
        });
        before - v.len()
    }

    pub fn via_add(&mut self, net: &str, x: f64, y: f64, size: f64, drill: f64) {
        let code = self.ensure_net(net);
        let via = Sexp::List(vec![
            atom("via"),
            Sexp::call("at", vec![nf(x), nf(y)]),
            Sexp::call("size", vec![nf(size)]),
            Sexp::call("drill", vec![nf(drill)]),
            Sexp::call("layers", vec![string("F.Cu"), string("B.Cu")]),
            Sexp::call("net", vec![atom(code.to_string())]),
            Sexp::call("uuid", vec![string(uuid4())]),
        ]);
        self.add_item(via);
    }

    pub fn via_remove(&mut self, x: f64, y: f64, tol: f64) -> usize {
        let v = self.root.as_list_mut().unwrap();
        let before = v.len();
        v.retain(|it| {
            if it.head() != Some("via") {
                return true;
            }
            match at_vals(it) {
                Some((ax, ay, _)) => !((ax - x).abs() <= tol && (ay - y).abs() <= tol),
                None => true,
            }
        });
        before - v.len()
    }

    /// Edit pad geometry on a footprint. Selectors (all optional) narrow the
    /// set of pads; `size` / `drill` are the new values.
    pub fn pad_edit(
        &mut self,
        reference: &str,
        pad_number: Option<&str>,
        from_size: Option<(f64, f64)>,
        size: Option<(f64, f64)>,
        from_drill: Option<f64>,
        drill: Option<f64>,
    ) -> usize {
        let Some(fp) = self.find_footprint_mut(reference) else { return 0 };
        let mut n = 0;
        let Some(items) = fp.as_list_mut() else { return 0 };
        for it in items.iter_mut() {
            if it.head() != Some("pad") {
                continue;
            }
            let num = it
                .as_list()
                .and_then(|l| l.get(1))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(want) = pad_number {
                if num != want {
                    continue;
                }
            }
            let cur_size = it
                .get("size")
                .map(|s| s.args_f64())
                .filter(|a| a.len() >= 2)
                .map(|a| (a[0], a[1]));
            if let Some((fa, fb)) = from_size {
                match cur_size {
                    Some((a, b)) if (a - fa).abs() <= 1e-3 && (b - fb).abs() <= 1e-3 => {}
                    _ => continue,
                }
            }
            let cur_drill = it
                .get("drill")
                .map(|s| s.args_f64())
                .filter(|a| !a.is_empty())
                .map(|a| a[0]);
            if let Some(fd) = from_drill {
                match cur_drill {
                    Some(d) if (d - fd).abs() <= 1e-3 => {}
                    _ => continue,
                }
            }
            if size.is_none() && drill.is_none() {
                continue;
            }
            if let Some((a, b)) = size {
                if let Some(sz) = it.get_mut("size") {
                    if let Some(v) = sz.as_list_mut() {
                        v.truncate(1);
                        v.push(nf(a));
                        v.push(nf(b));
                    }
                }
            }
            if let Some(d) = drill {
                if let Some(dr) = it.get_mut("drill") {
                    if let Some(v) = dr.as_list_mut() {
                        v.truncate(1);
                        v.push(nf(d));
                    }
                }
            }
            n += 1;
        }
        n
    }

    /// Replace (or, with path None, remove) the 3D model(s) of a footprint.
    pub fn model_set(
        &mut self,
        reference: &str,
        path: Option<&str>,
        offset: [f64; 3],
        rotate: [f64; 3],
        scale: [f64; 3],
    ) -> bool {
        let Some(fp) = self.find_footprint_mut(reference) else { return false };
        let Some(items) = fp.as_list_mut() else { return false };
        items.retain(|it| it.head() != Some("model"));
        if let Some(p) = path {
            let xyz = |v: [f64; 3]| Sexp::call("xyz", vec![nf(v[0]), nf(v[1]), nf(v[2])]);
            items.push(Sexp::List(vec![
                atom("model"),
                string(p),
                Sexp::call("offset", vec![xyz(offset)]),
                Sexp::call("scale", vec![xyz(scale)]),
                Sexp::call("rotate", vec![xyz(rotate)]),
            ]));
        }
        true
    }

    /// Rectangular rule-area keepout (no copper pour by default) on the given
    /// layers.
    pub fn keepout_add(
        &mut self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        layers: &[String],
        no_pour: bool,
        no_tracks: bool,
        no_vias: bool,
    ) -> Result<(), String> {
        if layers.is_empty() {
            return Err("keepout: no layers".to_string());
        }
        let layers_node = if layers.len() == 1 {
            Sexp::call("layer", vec![string(&layers[0])])
        } else {
            let mut v = vec![atom("layers")];
            for l in layers {
                v.push(string(l));
            }
            Sexp::List(v)
        };
        let allowed = |ok: bool| if ok { atom("allowed") } else { atom("not_allowed") };
        let pts = Sexp::call(
            "pts",
            vec![
                Sexp::call("xy", vec![nf(x1), nf(y1)]),
                Sexp::call("xy", vec![nf(x2), nf(y1)]),
                Sexp::call("xy", vec![nf(x2), nf(y2)]),
                Sexp::call("xy", vec![nf(x1), nf(y2)]),
            ],
        );
        let zone = Sexp::List(vec![
            atom("zone"),
            Sexp::call("net", vec![atom("0")]),
            Sexp::call("net_name", vec![string("")]),
            layers_node,
            Sexp::call("uuid", vec![string(uuid4())]),
            Sexp::call("hatch", vec![atom("edge"), atom("0.5")]),
            Sexp::call("connect_pads", vec![Sexp::call("clearance", vec![atom("0")])]),
            Sexp::call("min_thickness", vec![atom("0.25")]),
            Sexp::call("filled_areas_thickness", vec![atom("no")]),
            Sexp::List(vec![
                atom("keepout"),
                Sexp::call("tracks", vec![allowed(!no_tracks)]),
                Sexp::call("vias", vec![allowed(!no_vias)]),
                Sexp::call("pads", vec![atom("allowed")]),
                Sexp::call("copperpour", vec![allowed(!no_pour)]),
                Sexp::call("footprints", vec![atom("allowed")]),
            ]),
            Sexp::call("placement", vec![Sexp::call("enabled", vec![atom("no")]), Sexp::call("sheetname", vec![string("")])]),
            Sexp::call(
                "fill",
                vec![
                    Sexp::call("thermal_gap", vec![atom("0.5")]),
                    Sexp::call("thermal_bridge_width", vec![atom("0.5")]),
                ],
            ),
            Sexp::call("polygon", vec![pts]),
        ]);
        self.add_item(zone);
        Ok(())
    }

    pub fn keepout_remove(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, tol: f64) -> usize {
        let v = self.root.as_list_mut().unwrap();
        let before = v.len();
        v.retain(|z| {
            if z.head() != Some("zone") || !z.has("keepout") {
                return true;
            }
            let mut xs: Vec<f64> = Vec::new();
            let mut ys: Vec<f64> = Vec::new();
            for xy in z.get("polygon").and_then(|p| p.get("pts")).map(|p| p.get_all("xy")).unwrap_or_default() {
                let a = xy.args_f64();
                if a.len() >= 2 {
                    xs.push(a[0]);
                    ys.push(a[1]);
                }
            }
            let same = xs.len() == 4
                && (xs.iter().cloned().fold(f64::INFINITY, f64::min) - x1).abs() <= tol
                && (xs.iter().cloned().fold(f64::NEG_INFINITY, f64::max) - x2).abs() <= tol
                && (ys.iter().cloned().fold(f64::INFINITY, f64::min) - y1).abs() <= tol
                && (ys.iter().cloned().fold(f64::NEG_INFINITY, f64::max) - y2).abs() <= tol;
            !same
        });
        before - v.len()
    }
}

pub fn footprint_ref(fp: &Sexp) -> Option<String> {
    for p in fp.get_all("property") {
        if let Some(l) = p.as_list() {
            if l.get(1).and_then(|x| x.as_str()) == Some("Reference") {
                if let Some(v) = l.get(2).and_then(|x| x.as_str()) {
                    return Some(v.to_string());
                }
            }
        }
    }
    // KiCad 5 and older: (fp_text reference R1 ...)
    for p in fp.get_all("fp_text") {
        if let Some(l) = p.as_list() {
            if l.get(1).and_then(|x| x.as_str()).map(|s| s.eq_ignore_ascii_case("reference")).unwrap_or(false) {
                if let Some(v) = l.get(2).and_then(|x| x.as_str()) {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

pub fn footprint_value(fp: &Sexp) -> Option<String> {
    for p in fp.get_all("property") {
        if let Some(l) = p.as_list() {
            if l.get(1).and_then(|x| x.as_str()) == Some("Value") {
                if let Some(v) = l.get(2).and_then(|x| x.as_str()) {
                    return Some(v.to_string());
                }
            }
        }
    }
    for p in fp.get_all("fp_text") {
        if let Some(l) = p.as_list() {
            if l.get(1).and_then(|x| x.as_str()).map(|s| s.eq_ignore_ascii_case("value")).unwrap_or(false) {
                if let Some(v) = l.get(2).and_then(|x| x.as_str()) {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

// ------------------------------------------------------------ fingerprint

fn q(v: f64) -> String {
    let r = (v * 1e4).round() / 1e4;
    if r == 0.0 {
        "0".to_string()
    } else {
        format!("{}", r)
    }
}

fn ang(a: f64) -> String {
    q(a.rem_euclid(360.0))
}

fn collect_layers(node: &Sexp, out: &mut Vec<String>) {
    if let Some(l) = node.get("layer") {
        if let Some(s) = l.as_list().and_then(|v| v.get(1)).and_then(|x| x.as_str()) {
            out.push(s.to_string());
        }
    }
    if let Some(ls) = node.get("layers") {
        if let Some(v) = ls.as_list() {
            for x in v.iter().skip(1) {
                if let Some(s) = x.as_str() {
                    out.push(s.to_string());
                }
            }
        }
    }
}

/// Canonical, UUID-free geometry lines describing a board. Two boards built
/// by different pipelines (pcbnew vs. native Rust) produce the same lines
/// when their electrical/mechanical geometry is identical. Filled zone
/// polygons are derived data and intentionally excluded.
pub fn geometry_lines(board: &Board) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();

    for it in board.items() {
        match it.head() {
            Some("footprint") => {
                let r = footprint_ref(it).unwrap_or_default();
                let v = footprint_value(it).unwrap_or_default();
                let layer = it.get("layer").and_then(|x| x.as_list()).and_then(|l| l.get(1)).and_then(|x| x.as_str()).unwrap_or("");
                let (x, y, rot) = at_vals(it).unwrap_or((0.0, 0.0, 0.0));
                out.push(format!("FP {} {} {} @ {},{} {}", r, v, layer, q(x), q(y), ang(rot)));
                let mut pads = Vec::new();
                for pad in it.get_all("pad") {
                    let l = pad.as_list().unwrap_or(&[]);
                    let num = l.get(1).and_then(|x| x.as_str()).unwrap_or("");
                    let ptype = l.get(2).and_then(|x| x.as_str()).unwrap_or("");
                    let shape = l.get(3).and_then(|x| x.as_str()).unwrap_or("");
                    let (px, py, pa) = at_vals(pad).unwrap_or((0.0, 0.0, 0.0));
                    let sz = pad.get("size").map(|s| s.args_f64()).unwrap_or_default();
                    let dr = pad.get("drill").map(|s| s.args_f64()).unwrap_or_default();
                    let net = pad
                        .get("net")
                        .and_then(|n| n.as_list())
                        .and_then(|l| l.get(2))
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    pads.push(format!(
                        "PAD {} {} {} {} at {},{} {} size {} drill {} net {}",
                        r,
                        num,
                        ptype,
                        shape,
                        q(px),
                        q(py),
                        ang(pa),
                        sz.iter().map(|v| q(*v)).collect::<Vec<_>>().join("x"),
                        dr.iter().map(|v| q(*v)).collect::<Vec<_>>().join("x"),
                        net
                    ));
                }
                pads.sort();
                out.extend(pads);
            }
            Some("segment") => {
                let s = it.get("start").map(|x| x.args_f64()).unwrap_or_default();
                let e = it.get("end").map(|x| x.args_f64()).unwrap_or_default();
                if s.len() < 2 || e.len() < 2 {
                    continue;
                }
                let w = it.get("width").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.0);
                let layer = it.get("layer").and_then(|x| x.as_list()).and_then(|l| l.get(1)).and_then(|x| x.as_str()).unwrap_or("");
                let code = it.get("net").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.0) as i32;
                let net = board.net_name(code);
                out.push(seg_key(&net, layer, s[0], s[1], e[0], e[1], w));
            }
            Some("via") => {
                let (x, y, _) = at_vals(it).unwrap_or((0.0, 0.0, 0.0));
                let sz = it.get("size").and_then(|s| s.args_f64().first().copied()).unwrap_or(0.0);
                let dr = it.get("drill").and_then(|s| s.args_f64().first().copied()).unwrap_or(0.0);
                let code = it.get("net").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.0) as i32;
                let net = board.net_name(code);
                out.push(via_key(&net, x, y, sz, dr));
            }
            Some("zone") => {
                let code = it.get("net").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.0) as i32;
                let net = if code != 0 { board.net_name(code) } else { String::new() };
                let mut layers = Vec::new();
                collect_layers(it, &mut layers);
                layers.sort();
                let mut pts = Vec::new();
                for xy in it.get("polygon").and_then(|p| p.get("pts")).map(|p| p.get_all("xy")).unwrap_or_default() {
                    let a = xy.args_f64();
                    if a.len() >= 2 {
                        pts.push(format!("{},{}", q(a[0]), q(a[1])));
                    }
                }
                let ko = if let Some(k) = it.get("keepout") {
                    let f = |key: &str| -> String {
                        k.get(key)
                            .and_then(|x| x.as_list())
                            .and_then(|l| l.get(1))
                            .and_then(|x| x.as_str())
                            .unwrap_or("?")
                            .to_string()
                    };
                    format!(
                        " keepout(tracks={},vias={},pads={},pour={},footprints={})",
                        f("tracks"),
                        f("vias"),
                        f("pads"),
                        f("copperpour"),
                        f("footprints")
                    )
                } else {
                    String::new()
                };
                out.push(format!("ZONE {} [{}] pts [{}]{}", net, layers.join(","), pts.join(";"), ko));
            }
            Some("gr_rect") | Some("gr_line") | Some("gr_arc") | Some("gr_circle") | Some("gr_poly") => {
                let mut layers = Vec::new();
                collect_layers(it, &mut layers);
                if !layers.iter().any(|l| l == "Edge.Cuts") {
                    continue;
                }
                out.push(format!("EDGE {}", canon(it)));
            }
            _ => {}
        }
    }
    out.sort();
    out
}

/// Canonical text for an S-expression (numbers rounded, uuids dropped).
fn canon(node: &Sexp) -> String {
    match node {
        Sexp::Atom(s) => {
            if let Ok(v) = s.parse::<f64>() {
                q(v)
            } else {
                s.clone()
            }
        }
        Sexp::Str(s) => format!("\"{}\"", s),
        Sexp::List(v) => {
            let mut parts = Vec::new();
            for x in v {
                if x.head() == Some("uuid") {
                    continue;
                }
                parts.push(canon(x));
            }
            format!("({})", parts.join(" "))
        }
    }
}

/// Canonical line for a track segment (shared by fingerprint and snapshot).
pub fn seg_key(net: &str, layer: &str, x1: f64, y1: f64, x2: f64, y2: f64, w: f64) -> String {
    let a = (q(x1), q(y1));
    let b = (q(x2), q(y2));
    let (p, r) = if (a.0.as_str(), a.1.as_str()) <= (b.0.as_str(), b.1.as_str()) { (a, b) } else { (b, a) };
    format!("SEG {} {} w {} ({},{})-({},{})", net, layer, q(w), p.0, p.1, r.0, r.1)
}

pub fn via_key(net: &str, x: f64, y: f64, size: f64, drill: f64) -> String {
    format!("VIA {} @ {},{} size {} drill {}", net, q(x), q(y), q(size), q(drill))
}

pub fn keepout_key(k: &KeepoutInfo) -> String {
    let mut layers = k.layers.clone();
    layers.sort();
    format!(
        "KO [{}] ({},{})-({},{}) pour={} tracks={} vias={}",
        layers.join(","),
        q(k.x1),
        q(k.y1),
        q(k.x2),
        q(k.y2),
        !k.no_pour,
        !k.no_tracks,
        !k.no_vias
    )
}

pub fn fingerprint(board: &Board) -> String {
    let lines = geometry_lines(board);
    util::content_hash(&lines.join("\n"))
}

/// Human-readable difference between two boards' geometry lines.
pub fn diff_summary(a: &Board, b: &Board) -> String {
    use std::collections::BTreeMap;
    let la = geometry_lines(a);
    let lb = geometry_lines(b);
    let (mut ma, mut mb) = (BTreeMap::new(), BTreeMap::new());
    for l in &la {
        *ma.entry(l.clone()).or_insert(0usize) += 1;
    }
    for l in &lb {
        *mb.entry(l.clone()).or_insert(0usize) += 1;
    }
    let mut only_a = Vec::new();
    let mut only_b = Vec::new();
    for (k, n) in &ma {
        let m = mb.get(k).copied().unwrap_or(0);
        for _ in 0..n.saturating_sub(m) {
            only_a.push(k.clone());
        }
    }
    for (k, n) in &mb {
        let m = ma.get(k).copied().unwrap_or(0);
        for _ in 0..n.saturating_sub(m) {
            only_b.push(k.clone());
        }
    }
    if only_a.is_empty() && only_b.is_empty() {
        return "identical geometry".to_string();
    }
    let kind = |l: &str| l.split(' ').next().unwrap_or("?").to_string();
    let count = |v: &Vec<String>, k: &str| v.iter().filter(|l| kind(l) == k).count();
    let mut s = String::new();
    s.push_str(&format!(
        "A-only {} B-only {} (FP {}/{}, PAD {}/{}, SEG {}/{}, VIA {}/{}, ZONE {}/{}, EDGE {}/{})\n",
        only_a.len(),
        only_b.len(),
        count(&only_a, "FP"),
        count(&only_b, "FP"),
        count(&only_a, "PAD"),
        count(&only_b, "PAD"),
        count(&only_a, "SEG"),
        count(&only_b, "SEG"),
        count(&only_a, "VIA"),
        count(&only_b, "VIA"),
        count(&only_a, "ZONE"),
        count(&only_b, "ZONE"),
        count(&only_a, "EDGE"),
        count(&only_b, "EDGE"),
    ));
    for (tag, v) in [("A-only", &only_a), ("B-only", &only_b)] {
        for l in v.iter().take(8) {
            s.push_str(&format!("  {} {}\n", tag, l));
        }
        if v.len() > 8 {
            s.push_str(&format!("  ... {} more {}\n", v.len() - 8, tag));
        }
    }
    s
}

// ------------------------------------------------------------ build

pub struct PartSpec {
    pub reference: String,
    pub value: String,
    pub lib: String,
    pub fp: String,
    pub place: Option<(f64, f64, f64)>,
    /// Place footprint on the bottom side (B.Cu) instead of top.
    pub back: bool,
}

pub struct NetSpec {
    pub name: String,
    pub pins: Vec<(String, String)>,
}

pub fn footprint_root() -> PathBuf {
    crate::util::footprint_dir()
}

fn extra_fp_roots() -> Vec<PathBuf> {
    std::env::var("SCULTA_PCB_FP_EXTRA")
        .ok()
        .map(|s| s.split(':').filter(|x| !x.is_empty()).map(PathBuf::from).collect())
        .unwrap_or_default()
}

fn load_mod(fp_root: &Path, lib: &str, fp: &str) -> Result<Sexp, String> {
    let libdir = format!("{}.pretty", lib);
    let fname = format!("{}.kicad_mod", fp);
    let mut cands: Vec<PathBuf> = extra_fp_roots()
        .into_iter()
        .map(|r| r.join(&libdir).join(&fname))
        .collect();
    cands.push(fp_root.join(&libdir).join(&fname));
    for p in cands {
        if p.exists() {
            let txt = fs::read_to_string(&p).map_err(|e| format!("footprint not found {}: {}", p.display(), e))?;
            return sexpr::parse(&txt).map_err(|e| format!("{}: {}", p.display(), e));
        }
    }
    Err(format!("footprint not found {}: {}", fp_root.join(&libdir).join(&fname).display(), "missing"))
}

/// Local (unrotated) bounding box of a footprint: courtyard (F/B.CrtYd) when
/// present, otherwise pads plus non-text graphics (silk/fab outlines).
fn local_bbox(fp: &Sexp) -> (f64, f64, f64, f64) {
    fn add_prim(bb: &mut (f64, f64, f64, f64), it: &Sexp) {
        macro_rules! add_point {
            ($x:expr, $y:expr) => {{
                let (x, y): (f64, f64) = ($x, $y);
                bb.0 = bb.0.min(x);
                bb.1 = bb.1.max(x);
                bb.2 = bb.2.min(y);
                bb.3 = bb.3.max(y);
            }};
        }
        macro_rules! add_box {
            ($cx:expr, $cy:expr, $hw:expr, $hh:expr) => {{
                let (cx, cy, hw, hh): (f64, f64, f64, f64) = ($cx, $cy, $hw, $hh);
                add_point!(cx - hw, cy - hh);
                add_point!(cx + hw, cy + hh);
            }};
        }
        match it.head() {
            Some("pad") => {
                if let Some((x, y, a)) = at_vals(it) {
                    let s = it.get("size").map(|s| s.args_f64()).unwrap_or_default();
                    let (w, h) = (s.first().copied().unwrap_or(0.0), s.get(1).copied().unwrap_or(0.0));
                    let rot = norm_360(a);
                    let (hw, hh) = if ((rot / 90.0).round() as i64).rem_euclid(2) == 1 { (h, w) } else { (w, h) };
                    add_box!(x, y, hw / 2.0, hh / 2.0);
                }
            }
            Some("fp_line") | Some("gr_line") => {
                for k in ["start", "end"] {
                    if let Some(a) = it.get(k).map(|x| x.args_f64()) {
                        if a.len() >= 2 {
                            add_point!(a[0], a[1]);
                        }
                    }
                }
            }
            Some("fp_rect") | Some("fp_arc") | Some("gr_rect") | Some("gr_arc") => {
                for k in ["start", "mid", "end"] {
                    if let Some(a) = it.get(k).map(|x| x.args_f64()) {
                        if a.len() >= 2 {
                            add_point!(a[0], a[1]);
                        }
                    }
                }
            }
            Some("fp_circle") | Some("gr_circle") => {
                if let (Some(c), Some(e)) = (it.get("center").map(|x| x.args_f64()), it.get("end").map(|x| x.args_f64())) {
                    if c.len() >= 2 && e.len() >= 2 {
                        let r = ((c[0] - e[0]).powi(2) + (c[1] - e[1]).powi(2)).sqrt();
                        add_box!(c[0], c[1], r, r);
                    }
                }
            }
            Some("fp_poly") | Some("gr_poly") => {
                for xy in it.get("pts").map(|p| p.get_all("xy")).unwrap_or_default() {
                    let a = xy.args_f64();
                    if a.len() >= 2 {
                        add_point!(a[0], a[1]);
                    }
                }
            }
            _ => {}
        }
    }
    let is_courtyard = |it: &Sexp| -> bool {
        it.get("layer")
            .map(|l| l.as_list().and_then(|v| v.get(1)).and_then(|x| x.as_str()).map(|s| s.ends_with(".CrtYd")).unwrap_or(false))
            .unwrap_or(false)
    };
    let mut crt = (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);
    for it in fp.as_list().unwrap_or(&[]).iter().skip(1) {
        if is_courtyard(it) {
            add_prim(&mut crt, it);
        }
    }
    if crt.0.is_finite() {
        return crt;
    }
    let mut bb = (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);
    for it in fp.as_list().unwrap_or(&[]).iter().skip(1) {
        match it.head() {
            Some("pad") | Some("fp_line") | Some("fp_rect") | Some("fp_arc") | Some("fp_circle") | Some("fp_poly") | Some("gr_line") | Some("gr_rect") | Some("gr_arc") | Some("gr_circle") | Some("gr_poly") => add_prim(&mut bb, it),
            _ => {}
        }
    }
    if !bb.0.is_finite() {
        bb = (-1.0, 1.0, -1.0, 1.0);
    }
    bb
}

/// Local bounding box of pad copper only (for board-edge clearance checks).
fn local_copper_bbox(fp: &Sexp) -> (f64, f64, f64, f64) {
    let mut bb = (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);
    for it in fp.as_list().unwrap_or(&[]).iter().skip(1) {
        if it.head() != Some("pad") {
            continue;
        }
        if let Some((x, y, a)) = at_vals(it) {
            let s = it.get("size").map(|s| s.args_f64()).unwrap_or_default();
            let (w, h) = (s.first().copied().unwrap_or(0.0), s.get(1).copied().unwrap_or(0.0));
            let rot = norm_360(a);
            let (hw, hh) = if ((rot / 90.0).round() as i64).rem_euclid(2) == 1 { (h, w) } else { (w, h) };
            bb.0 = bb.0.min(x - hw / 2.0);
            bb.1 = bb.1.max(x + hw / 2.0);
            bb.2 = bb.2.min(y - hh / 2.0);
            bb.3 = bb.3.max(y + hh / 2.0);
        }
    }
    if bb.0.is_finite() {
        bb
    } else {
        local_bbox(fp)
    }
}

/// Local pad origins: (pin number, x, y) from a `.kicad_mod` S-expression.
pub fn local_pads(fp: &Sexp) -> Vec<(String, f64, f64)> {
    let mut out = Vec::new();
    for it in fp.as_list().unwrap_or(&[]).iter().skip(1) {
        if it.head() != Some("pad") {
            continue;
        }
        let num = it.as_list().and_then(|l| l.get(1)).and_then(|x| x.as_str()).unwrap_or("").to_string();
        if let Some((x, y, _)) = at_vals(it) {
            out.push((num, x, y));
        }
    }
    out
}

/// Prepare a footprint for board embedding: rename, reference/value, nets,
/// uuid, placement and rotation.
fn prepare_footprint(
    mut fp: Sexp,
    lib: &str,
    name: &str,
    reference: &str,
    value: &str,
    x: f64,
    y: f64,
    rot: f64,
    pin_net: &HashMap<(String, String), (i32, String)>,
    back: bool,
) -> Result<Sexp, String> {
    let items = fp.as_list_mut().ok_or("bad footprint sexpr")?;
    if items.len() < 2 {
        return Err(format!("bad footprint {}", name));
    }
    items[1] = string(format!("{}:{}", lib, name));
    // drop version / generator (pcbnew does the same when embedding)
    items.retain(|x| !matches!(x.head(), Some("version") | Some("generator")));

    // set Reference / Value properties
    for it in items.iter_mut().skip(1) {
        let head = it.head().unwrap_or("").to_string();
        if head == "property" {
            let Some(l) = it.as_list_mut() else { continue };
            let key = l.get(1).and_then(|x| x.as_str()).unwrap_or("").to_string();
            if key == "Reference" && l.len() > 2 {
                l[2] = string(reference);
            } else if key == "Value" && l.len() > 2 {
                l[2] = string(value);
            }
        } else if head == "fp_text" {
            let Some(l) = it.as_list_mut() else { continue };
            let key = l.get(1).and_then(|x| x.as_str()).unwrap_or("").to_string();
            if key.eq_ignore_ascii_case("reference") && l.len() > 2 {
                l[2] = string(reference);
            } else if key.eq_ignore_ascii_case("value") && l.len() > 2 {
                l[2] = string(value);
            }
        }
    }

    // bottom-side placement: mirror footprint to B.Cu by swapping layer names
    // (local coordinates stay unchanged; KiCad mirrors the footprint when on B.Cu)
    if back {
        fn swap_layer_name(n: &str) -> String {
            match n {
                "F.Cu" => "B.Cu".into(),
                "B.Cu" => "F.Cu".into(),
                "F.Paste" => "B.Paste".into(),
                "B.Paste" => "F.Paste".into(),
                "F.Mask" => "B.Mask".into(),
                "B.Mask" => "F.Mask".into(),
                "F.SilkS" => "B.SilkS".into(),
                "B.SilkS" => "F.SilkS".into(),
                "F.Fab" => "B.Fab".into(),
                "B.Fab" => "F.Fab".into(),
                "F.CrtYd" => "B.CrtYd".into(),
                "B.CrtYd" => "F.CrtYd".into(),
                "F.Adhes" => "B.Adhes".into(),
                "B.Adhes" => "F.Adhes".into(),
                other => other.to_string(),
            }
        }
        fn swap_layers(node: &mut Sexp) {
            if let Some(v) = node.as_list_mut() {
                if matches!(v.first().and_then(|x| x.as_str()), Some("layer") | Some("layers")) {
                    for x in v.iter_mut().skip(1) {
                        if let Some(n) = x.as_str() {
                            let s = swap_layer_name(n);
                            if s != n {
                                *x = string(s);
                            }
                        }
                    }
                }
                for x in v.iter_mut().skip(1) {
                    swap_layers(x);
                }
            }
        }
        // force top-level footprint layer first even if absent
        if !items.iter().any(|x| x.head() == Some("layer")) {
            items.insert(1, Sexp::call("layer", vec![string("F.Cu")]));
        }
        for it in items.iter_mut().skip(1) {
            swap_layers(it);
            mirror_item_local(it);
            mirror_child_angle(it);
            ensure_mirror(it);
        }
    }

    // ensure layer present, insert uuid + at right after it
    let has_layer = items.iter().any(|x| x.head() == Some("layer"));
    if !has_layer {
        items.insert(1, Sexp::call("layer", vec![string("F.Cu")]));
    }
    let layer_pos = items.iter().position(|x| x.head() == Some("layer")).unwrap_or(0);
    let rot_s = norm_180(rot);
    let mut at_args = vec![nf(x), nf(y)];
    if rot_s != 0.0 {
        at_args.push(nf(rot_s));
    }
    items.insert(layer_pos + 1, Sexp::call("at", at_args));
    items.insert(layer_pos + 1, Sexp::call("uuid", vec![string(uuid4())]));

    // pads: assign nets, rotate child angles
    for it in items.iter_mut().skip(1) {
        if it.head() != Some("pad") {
            continue;
        }
        let num = it.as_list().and_then(|l| l.get(1)).and_then(|x| x.as_str()).unwrap_or("").to_string();
        if let Some((code, net)) = pin_net.get(&(reference.to_string(), num)) {
            let net_node = Sexp::call("net", vec![atom(code.to_string()), string(net)]);
            if let Some(v) = it.as_list_mut() {
                if let Some(pos) = v.iter().position(|x| x.head() == Some("uuid")) {
                    v.insert(pos, net_node);
                } else {
                    v.push(net_node);
                }
            }
        }
    }
    rotate_child_angles(&mut fp, rot_s);
    if back {
        normalize_back_text_angles(&mut fp);
    }
    ensure_child_uuids(&mut fp);
    Ok(fp)
}

fn edge_rect(w: f64, h: f64) -> Sexp {
    Sexp::List(vec![
        atom("gr_rect"),
        Sexp::call("start", vec![atom("0"), atom("0")]),
        Sexp::call("end", vec![nf(w), nf(h)]),
        Sexp::List(vec![
            atom("stroke"),
            Sexp::call("width", vec![atom("0.1")]),
            Sexp::call("type", vec![atom("default")]),
        ]),
        Sexp::call("fill", vec![atom("no")]),
        Sexp::call("layer", vec![string("Edge.Cuts")]),
        Sexp::call("uuid", vec![string(uuid4())]),
    ])
}

pub struct BuildResult {
    pub board: Board,
    /// Final placement of every part (explicit + auto-placed).
    pub places: Vec<(String, f64, f64, f64)>,
    pub width: f64,
    pub height: f64,
}

/// Native auto-placement for PartSpecs: loads each footprint for bbox+pads
/// and runs the HPWL/overlap annealing placer. Returns (reference, x, y, rot).
pub fn autoplace(
    parts: &[PartSpec],
    nets: &[NetSpec],
    board_size: Option<(f64, f64)>,
    fp_root: &Path,
) -> Result<Vec<(String, f64, f64, f64)>, String> {
    let ref_index: HashMap<String, usize> = parts.iter().enumerate().map(|(i, p)| (p.reference.clone(), i)).collect();
    let mut ap_parts = Vec::with_capacity(parts.len());
    for p in parts {
        let m = load_mod(fp_root, &p.lib, &p.fp)?;
        ap_parts.push(crate::autoplace::PlacePart {
            reference: p.reference.clone(),
            package: format!("{}:{}", p.lib, p.fp),
            bbox: local_bbox(&m),
            copper: local_copper_bbox(&m),
            pads: local_pads(&m),
            fixed: p.place,
        });
    }
    let mut ap_nets: Vec<crate::autoplace::PlaceNet> = Vec::new();
    for n in nets {
        let pins: Vec<(usize, String)> = n
            .pins
            .iter()
            .filter_map(|(r, pin)| ref_index.get(r).map(|&idx| (idx, pin.clone())))
            .collect();
        if pins.len() >= 2 {
            ap_nets.push(crate::autoplace::PlaceNet { name: n.name.clone(), pins });
        }
    }
    let pos = crate::autoplace::auto_place(&ap_parts, &ap_nets, board_size);
    Ok(parts
        .iter()
        .enumerate()
        .map(|(i, p)| (p.reference.clone(), pos[i].0, pos[i].1, pos[i].2))
        .collect())
}

/// Build a complete 2-layer `.kicad_pcb` from parts + nets (pure Rust, no pcbnew).
pub fn build_board(
    parts: &[PartSpec],
    nets: &[NetSpec],
    board_size: Option<(f64, f64)>,
    fp_root: &Path,
) -> Result<BuildResult, String> {
    build_board_layers(parts, nets, board_size, fp_root, 2)
}

/// Build a complete `.kicad_pcb` with `copper_layers` copper layers (2..=32, even).
pub fn build_board_layers(
    parts: &[PartSpec],
    nets: &[NetSpec],
    board_size: Option<(f64, f64)>,
    fp_root: &Path,
    copper_layers: usize,
) -> Result<BuildResult, String> {
    let mut pin_net: HashMap<(String, String), (i32, String)> = HashMap::new();
    for (i, n) in nets.iter().enumerate() {
        let code = (i + 1) as i32;
        for (r, p) in &n.pins {
            pin_net.insert((r.clone(), p.clone()), (code, n.name.clone()));
        }
    }
    let net_names: Vec<String> = nets.iter().map(|n| n.name.clone()).collect();

    // load all footprints first (for bboxes + auto placement)
    let mut mods: Vec<Sexp> = Vec::with_capacity(parts.len());
    let mut bboxes = Vec::with_capacity(parts.len());
    for p in parts {
        let m = load_mod(fp_root, &p.lib, &p.fp)?;
        bboxes.push(local_bbox(&m));
        mods.push(m);
    }

    // placement: explicit placements stay fixed; the rest go through the
    // native HPWL + overlap simulated-annealing placer.
    let ref_index: HashMap<String, usize> = parts.iter().enumerate().map(|(i, p)| (p.reference.clone(), i)).collect();
    let mut ap_parts: Vec<crate::autoplace::PlacePart> = Vec::with_capacity(parts.len());
    for (i, p) in parts.iter().enumerate() {
        ap_parts.push(crate::autoplace::PlacePart {
            reference: p.reference.clone(),
            package: format!("{}:{}", p.lib, p.fp),
            bbox: bboxes[i],
            copper: local_copper_bbox(&mods[i]),
            pads: local_pads(&mods[i]),
            fixed: p.place,
        });
    }
    let mut ap_nets: Vec<crate::autoplace::PlaceNet> = Vec::new();
    for n in nets {
        let mut pins = Vec::new();
        for (r, pin) in &n.pins {
            if let Some(&idx) = ref_index.get(r) {
                pins.push((idx, pin.clone()));
            }
        }
        if pins.len() >= 2 {
            ap_nets.push(crate::autoplace::PlaceNet { name: n.name.clone(), pins });
        }
    }
    ap_nets.sort_by(|a, b| a.name.cmp(&b.name));
    let places = crate::autoplace::auto_place(&ap_parts, &ap_nets, board_size);

    // board size
    let (w_spec, h_spec) = match board_size {
        Some((w, h)) => (w, h),
        None => {
            let mut mx = 0.0f64;
            let mut my = 0.0f64;
            for (i, (x, y, _)) in places.iter().enumerate() {
                let (_, maxx, _, maxy) = bboxes[i];
                mx = mx.max(x + maxx);
                my = my.max(y + maxy);
            }
            (mx + 5.0, my + 5.0)
        }
    };

    // assemble
    let header = sexpr::parse(&format!("{}\n)", header_text(copper_layers)))?;
    let mut board = Board { root: header };
    board.set_net_table(&net_names);

    for (i, p) in parts.iter().enumerate() {
        let (x, y, rot) = places[i];
        let fp = prepare_footprint(
            mods[i].clone(),
            &p.lib,
            &p.fp,
            &p.reference,
            &p.value,
            x,
            y,
            rot,
            &pin_net,
            p.back,
        )?;
        board.add_item(fp);
    }
    board.add_item(edge_rect(w_spec, h_spec));
    board.add_item(Sexp::call("embedded_fonts", vec![atom("no")]));

    Ok(BuildResult {
        board,
        places: parts
            .iter()
            .enumerate()
            .map(|(i, p)| (p.reference.clone(), places[i].0, places[i].1, places[i].2))
            .collect(),
        width: w_spec,
        height: h_spec,
    })
}

// ------------------------------------------------------------ introspection for snapshot

#[derive(Debug, Clone)]
pub struct SegInfo {
    pub net: String,
    pub layer: String,
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
    pub width: f64,
}

#[derive(Debug, Clone)]
pub struct ViaInfo {
    pub net: String,
    pub x: f64,
    pub y: f64,
    pub size: f64,
    pub drill: f64,
}

#[derive(Debug, Clone)]
pub struct KeepoutInfo {
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
    pub layers: Vec<String>,
    pub no_pour: bool,
    pub no_tracks: bool,
    pub no_vias: bool,
}

impl Board {
    pub fn segments(&self) -> Vec<SegInfo> {
        let mut out = Vec::new();
        for it in self.items() {
            if it.head() != Some("segment") {
                continue;
            }
            let s = it.get("start").map(|x| x.args_f64()).unwrap_or_default();
            let e = it.get("end").map(|x| x.args_f64()).unwrap_or_default();
            if s.len() < 2 || e.len() < 2 {
                continue;
            }
            let code = it.get("net").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.0) as i32;
            out.push(SegInfo {
                net: self.net_name(code),
                layer: it
                    .get("layer")
                    .and_then(|x| x.as_list())
                    .and_then(|l| l.get(1))
                    .and_then(|x| x.as_str())
                    .unwrap_or("F.Cu")
                    .to_string(),
                x1: s[0],
                y1: s[1],
                x2: e[0],
                y2: e[1],
                width: it.get("width").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.2),
            });
        }
        out
    }

    pub fn vias(&self) -> Vec<ViaInfo> {
        let mut out = Vec::new();
        for it in self.items() {
            if it.head() != Some("via") {
                continue;
            }
            let (x, y, _) = at_vals(it).unwrap_or((0.0, 0.0, 0.0));
            let code = it.get("net").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.0) as i32;
            out.push(ViaInfo {
                net: self.net_name(code),
                x,
                y,
                size: it.get("size").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.6),
                drill: it.get("drill").and_then(|x| x.args_f64().first().copied()).unwrap_or(0.3),
            });
        }
        out
    }

    pub fn keepouts(&self) -> Vec<KeepoutInfo> {
        let mut out = Vec::new();
        for it in self.items() {
            if it.head() != Some("zone") {
                continue;
            }
            let Some(k) = it.get("keepout") else { continue };
            let mut xs = Vec::new();
            let mut ys = Vec::new();
            for xy in it.get("polygon").and_then(|p| p.get("pts")).map(|p| p.get_all("xy")).unwrap_or_default() {
                let a = xy.args_f64();
                if a.len() >= 2 {
                    xs.push(a[0]);
                    ys.push(a[1]);
                }
            }
            if xs.is_empty() {
                continue;
            }
            let mut layers = Vec::new();
            collect_layers(it, &mut layers);
            let st = |key: &str| -> String {
                k.get(key)
                    .and_then(|x| x.as_list())
                    .and_then(|l| l.get(1))
                    .and_then(|x| x.as_str())
                    .unwrap_or("allowed")
                    .to_string()
            };
            out.push(KeepoutInfo {
                x1: xs.iter().cloned().fold(f64::INFINITY, f64::min),
                y1: ys.iter().cloned().fold(f64::INFINITY, f64::min),
                x2: xs.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
                y2: ys.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
                layers,
                no_pour: st("copperpour") == "not_allowed",
                no_tracks: st("tracks") == "not_allowed",
                no_vias: st("vias") == "not_allowed",
            });
        }
        out
    }

    /// Pad edits in `self` relative to a clean library-built `base` board.
    /// Returns (reference, pad_number, from_size, to_size, from_drill, to_drill)
    /// deduplicated.
    pub fn pad_edits_vs(&self, base: &Board) -> Vec<(String, String, Option<(f64, f64)>, Option<(f64, f64)>, Option<f64>, Option<f64>)> {
        use std::collections::BTreeMap;
        // (ref, pad_num, local_at_key) -> (size, drill)
        type Key = (String, String, String);
        fn pads_of(b: &Board) -> BTreeMap<Key, ((f64, f64), f64)> {
            let mut m = BTreeMap::new();
            for fp in b.items().iter().filter(|x| x.head() == Some("footprint")) {
                let r = footprint_ref(fp).unwrap_or_default();
                for pad in fp.get_all("pad") {
                    let num = pad.as_list().and_then(|l| l.get(1)).and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let (x, y, a) = at_vals(pad).unwrap_or((0.0, 0.0, 0.0));
                    // local position key (ignore angle, which depends on footprint rotation)
                    let key = (r.clone(), num, format!("{},{}", q(x), q(y)));
                    let sz = pad.get("size").map(|s| s.args_f64()).unwrap_or_default();
                    let sz = (sz.first().copied().unwrap_or(0.0), sz.get(1).copied().unwrap_or(0.0));
                    let dr = pad.get("drill").and_then(|s| s.args_f64().first().copied()).unwrap_or(0.0);
                    let _ = a;
                    m.insert(key, (sz, dr));
                }
            }
            m
        }
        let base_p = pads_of(base);
        let cur_p = pads_of(self);
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for (k, (csz, cdr)) in &cur_p {
            let Some((bsz, bdr)) = base_p.get(k) else { continue };
            let size_changed = (csz.0 - bsz.0).abs() > 1e-3 || (csz.1 - bsz.1).abs() > 1e-3;
            let drill_changed = (cdr - bdr).abs() > 1e-3;
            if !size_changed && !drill_changed {
                continue;
            }
            let dedupe = (k.0.clone(), k.1.clone(), size_changed, drill_changed, q(csz.0), q(csz.1), q(*bdr), q(*cdr));
            if !seen.insert(dedupe.clone()) {
                continue;
            }
            out.push((
                k.0.clone(),
                k.1.clone(),
                if size_changed { Some(*bsz) } else { None },
                if size_changed { Some(*csz) } else { None },
                if drill_changed { Some(*bdr) } else { None },
                if drill_changed { Some(*cdr) } else { None },
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_board() -> Board {
        Board::parse(&format!("{}\n)\n", HEADER)).unwrap()
    }

    #[test]
    fn angle_normalization() {
        assert_eq!(norm_180(270.0), -90.0);
        assert_eq!(norm_180(-90.0), -90.0);
        assert_eq!(norm_180(180.0), 180.0);
        assert_eq!(norm_180(-180.0), 180.0);
        assert_eq!(norm_360(-90.0), 270.0);
        assert_eq!(norm_360(360.0), 0.0);
    }

    #[test]
    fn patch_ops_roundtrip() {
        let base = tiny_board();
        let fp0 = fingerprint(&base);
        let mut b = tiny_board();
        let gnd = b.ensure_net("GND");
        assert!(gnd > 0);
        assert_eq!(b.net_name(gnd), "GND");
        b.track_add("GND", 1.0, 2.0, 3.0, 4.0, 0.25, "F.Cu");
        b.via_add("GND", 5.0, 6.0, 0.6, 0.3);
        b.keepout_add(1.0, 1.0, 4.0, 3.0, &["F.Cu".to_string(), "B.Cu".to_string()], true, false, true).unwrap();
        assert_eq!(b.segments().len(), 1);
        assert_eq!(b.vias().len(), 1);
        assert_eq!(b.keepouts().len(), 1);
        assert_ne!(fingerprint(&b), fp0);

        // load/save round trip preserves everything
        let p = std::env::temp_dir().join("sculta_pcb_patch_test.kicad_pcb");
        b.save(&p).unwrap();
        let mut r = Board::load(&p).unwrap();
        assert_eq!(r.to_text(), b.to_text());
        assert_eq!(fingerprint(&r), fingerprint(&b));
        let _ = std::fs::remove_file(&p);

        // removals (track endpoints may be given reversed)
        let mut r2 = r;
        assert_eq!(r2.track_remove(Some("GND"), 3.0, 4.0, 1.0, 2.0, 0.02), 1);
        assert_eq!(r2.via_remove(5.0, 6.0, 0.02), 1);
        assert_eq!(r2.keepout_remove(1.0, 1.0, 4.0, 3.0, 0.02), 1);
        assert_eq!(r2.segments().len(), 0);
        assert_eq!(r2.vias().len(), 0);
        assert_eq!(r2.keepouts().len(), 0);
        assert_eq!(fingerprint(&r2), fp0);
    }
}
