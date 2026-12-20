//! Native verification of converted KiCad symbol / footprint libraries.
//!
//! Validates `.kicad_sym` and `.kicad_mod` files structurally (S-expression
//! parse, pins/pads geometry, text sizes, courtyard/body, local symbol ->
//! footprint references and pin/pad cross-checks) and, when raw EasyEDA /
//! LCSC sources (`schSvg.svg`, `pcbSvg.svg`) are supplied, compares the
//! converted result against the source pin/pad data.

use crate::sexpr::{self, Sexp};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

const MM_PER_SVG_UNIT: f64 = 0.254;
const GRID_MM: f64 = 1.27;
const GRID_TOL: f64 = 0.02;
const MIN_TEXT_SIZE: f64 = 0.8;
const PAD_OVERLAP_SHRINK: f64 = 0.03;

#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub level: String,
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct LibItemReport {
    pub kind: String,
    pub library: String,
    pub name: String,
    pub status: String,
    pub errors: usize,
    pub warnings: usize,
    pub stats: serde_json::Value,
    pub findings: Vec<Finding>,
}

impl LibItemReport {
    fn new(kind: &str, library: &str, name: &str) -> Self {
        LibItemReport {
            kind: kind.to_string(),
            library: library.to_string(),
            name: name.to_string(),
            status: "pass".to_string(),
            errors: 0,
            warnings: 0,
            stats: serde_json::json!({}),
            findings: Vec::new(),
        }
    }
    fn add(&mut self, level: &str, code: &str, msg: impl Into<String>) {
        if level == "error" {
            self.errors += 1;
        } else if level == "warning" {
            self.warnings += 1;
        }
        self.findings.push(Finding {
            level: level.to_string(),
            code: code.to_string(),
            message: msg.into(),
        });
    }
    fn error(&mut self, code: &str, msg: impl Into<String>) {
        self.add("error", code, msg);
    }
    fn warn(&mut self, code: &str, msg: impl Into<String>) {
        self.add("warning", code, msg);
    }
    fn info(&mut self, code: &str, msg: impl Into<String>) {
        self.add("info", code, msg);
    }
    fn finish(&mut self) {
        self.status = if self.errors > 0 {
            "fail".to_string()
        } else if self.warnings > 0 {
            "warn".to_string()
        } else {
            "pass".to_string()
        };
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct LibVerifyReport {
    pub ok: bool,
    pub strict: bool,
    pub errors: usize,
    pub warnings: usize,
    pub items: Vec<LibItemReport>,
    pub file_errors: Vec<String>,
}

impl LibVerifyReport {
    pub fn failed(&self) -> bool {
        !self.ok || (self.strict && self.warnings > 0)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub source: Option<PathBuf>,
    pub name: Option<String>,
    pub fp_dirs: Vec<PathBuf>,
    pub strict: bool,
}

fn arg_str<'a>(node: &'a Sexp, idx: usize) -> Option<&'a str> {
    node.as_list()?.get(idx)?.as_str()
}

fn arg_f64(node: &Sexp, idx: usize) -> Option<f64> {
    node.as_list()?.get(idx)?.as_f64()
}

fn is_hidden(node: &Sexp) -> bool {
    if let Some(h) = node.get("hide") {
        if let Some(a) = arg_str(h, 1) {
            return !a.eq_ignore_ascii_case("no");
        }
        return true;
    }
    if let Some(eff) = node.get("effects") {
        if let Some(h) = eff.get("hide") {
            if let Some(a) = arg_str(h, 1) {
                return !a.eq_ignore_ascii_case("no");
            }
            return true;
        }
    }
    false
}

/// Visible text size `(w, h)` from `(effects (font (size w h) ...))`.
fn effects_font_size(node: &Sexp) -> Option<(f64, f64)> {
    let eff = node.get("effects")?;
    let font = eff.get("font")?;
    let sz = font.get("size")?;
    let w = arg_f64(sz, 1)?;
    let h = arg_f64(sz, 2).unwrap_or(w);
    Some((w, h))
}

fn layer_of(node: &Sexp) -> Option<String> {
    node.get("layer").and_then(|l| arg_str(l, 1)).map(|s| s.to_string())
}

fn layers_of(node: &Sexp) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(l) = node.get("layers") {
        if let Some(items) = l.as_list() {
            for it in items.iter().skip(1) {
                if let Some(s) = it.as_str() {
                    out.push(s.to_string());
                }
            }
        }
    }
    out
}

fn on_grid(v: f64) -> bool {
    let r = (v / GRID_MM).round() * GRID_MM;
    (v - r).abs() <= GRID_TOL
}

fn finite(v: f64) -> bool {
    v.is_finite()
}

// ============================================================================
// Input discovery
// ============================================================================

struct Inputs {
    syms: Vec<PathBuf>,
    mods: Vec<PathBuf>,
    pretty: Vec<PathBuf>,
}

fn scan_dir(dir: &Path, depth: usize, inp: &mut Inputs) {
    if depth > 5 {
        return;
    }
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.path());
    for e in entries {
        // Do not follow symlinks while scanning directories (system symbol
        // libraries are often linked into a project library folder).
        let ft = match e.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if ft.is_symlink() {
            continue;
        }
        let p = e.path();
        if ft.is_dir() {
            let is_pretty = p.extension().map(|x| x == "pretty").unwrap_or(false);
            if is_pretty {
                inp.pretty.push(p.clone());
                if let Ok(rd2) = std::fs::read_dir(&p) {
                    let mut mods: Vec<PathBuf> = rd2
                        .flatten()
                        .map(|x| x.path())
                        .filter(|q| q.extension().map(|x| x == "kicad_mod").unwrap_or(false))
                        .collect();
                    mods.sort();
                    inp.mods.extend(mods);
                }
            } else {
                scan_dir(&p, depth + 1, inp);
            }
        } else if ft.is_file() {
            match p.extension().and_then(|x| x.to_str()) {
                Some("kicad_sym") => inp.syms.push(p),
                Some("kicad_mod") => inp.mods.push(p),
                _ => {}
            }
        }
    }
}

fn collect_inputs(paths: &[PathBuf]) -> Inputs {
    let mut inp = Inputs { syms: Vec::new(), mods: Vec::new(), pretty: Vec::new() };
    for p in paths {
        if p.is_dir() {
            if p.extension().map(|x| x == "pretty").unwrap_or(false) {
                inp.pretty.push(p.clone());
                if let Ok(rd) = std::fs::read_dir(p) {
                    let mut mods: Vec<PathBuf> = rd
                        .flatten()
                        .map(|e| e.path())
                        .filter(|q| q.extension().map(|x| x == "kicad_mod").unwrap_or(false))
                        .collect();
                    mods.sort();
                    inp.mods.extend(mods);
                }
            } else {
                scan_dir(p, 0, &mut inp);
            }
        } else {
            match p.extension().and_then(|x| x.to_str()) {
                Some("kicad_sym") => inp.syms.push(p.clone()),
                Some("kicad_mod") => inp.mods.push(p.clone()),
                _ => {}
            }
        }
    }
    inp.syms.sort();
    inp.syms.dedup();
    inp.mods.sort();
    inp.mods.dedup();
    inp
}

// ============================================================================
// Report entry point
// ============================================================================

struct Ctx {
    raw_src: Option<RawSource>,
}

pub fn verify_paths(paths: &[PathBuf], opts: &Options) -> LibVerifyReport {
    let inp = collect_inputs(paths);
    let mut rep = LibVerifyReport { ok: true, strict: opts.strict, ..Default::default() };
    if inp.syms.is_empty() && inp.mods.is_empty() {
        rep.file_errors.push("no .kicad_sym / .kicad_mod / .pretty inputs found".to_string());
        rep.ok = false;
        return rep;
    }
    let raw_src = match &opts.source {
        Some(s) => match RawSource::load(s) {
            Ok(r) => Some(r),
            Err(e) => {
                rep.file_errors.push(format!("source {}: {}", s.display(), e));
                None
            }
        },
        None => None,
    };
    let ctx = Ctx { raw_src };

    let name_filter = opts.name.as_ref().map(|n| {
        n.split(':').last().unwrap_or(n).to_string()
    });
    let mut matched_name = opts.name.is_none();

    for f in &inp.syms {
        let apply_source = opts.source.is_some()
            && (name_filter.is_some() || (inp.syms.len() == 1 && count_top_symbols(f) <= 1));
        match verify_symbol_file(f, &ctx, name_filter.as_deref(), apply_source) {
            Ok(items) => {
                for it in items {
                    if let Some(nf) = &name_filter {
                        if item_matches(&it, nf) {
                            matched_name = true;
                        }
                    }
                    rep.items.push(it);
                }
            }
            Err(e) => rep.file_errors.push(e),
        }
    }
    for f in &inp.mods {
        let apply_source = opts.source.is_some()
            && (name_filter.is_some() || inp.mods.len() == 1);
        match verify_footprint_file(f, &ctx, name_filter.as_deref(), apply_source) {
            Ok(items) => {
                for it in items {
                    if let Some(nf) = &name_filter {
                        if item_matches(&it, nf) {
                            matched_name = true;
                        }
                    }
                    rep.items.push(it);
                }
            }
            Err(e) => rep.file_errors.push(e),
        }
    }
    if let Some(nf) = &name_filter {
        if !matched_name {
            rep.file_errors.push(format!("no symbol/footprint named '{}' found", nf));
        }
    }
    // Cross-check symbols against local footprints (after all footprints were
    // collected so we can parse pad numbers directly from the files).
    cross_check_local_footprints(&mut rep, &inp, opts);
    for it in &mut rep.items {
        it.finish();
        rep.errors += it.errors;
        rep.warnings += it.warnings;
    }
    rep.ok = rep.errors == 0 && rep.file_errors.is_empty();
    rep
}

fn item_matches(it: &LibItemReport, nf: &str) -> bool {
    it.name == nf || it.name.rsplit(':').next() == Some(nf)
}

fn cross_check_local_footprints(rep: &mut LibVerifyReport, inp: &Inputs, opts: &Options) {
    let mut fp_pads_cache: HashMap<PathBuf, Option<Vec<String>>> = HashMap::new();
    let fp_dirs: Vec<PathBuf> = inp.pretty.iter().chain(opts.fp_dirs.iter()).cloned().collect();
    let name_opt = &opts.name;
    for it in rep.items.iter_mut() {
        if it.kind != "symbol" {
            continue;
        }
        if let Some(nf) = name_opt {
            let n = nf.split(':').last().unwrap_or(nf);
            if it.name != n && it.name.rsplit(':').next() != Some(n) {
                continue;
            }
        }
        let fp_prop = match it.stats.get("footprint").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => continue,
        };
        let Some((lib, fpname)) = fp_prop.split_once(':') else { continue };
        for d in &fp_dirs {
            if d.file_stem().and_then(|s| s.to_str()) != Some(lib) {
                continue;
            }
            let p = d.join(format!("{}.kicad_mod", fpname));
            if !p.exists() {
                it.error(
                    "footprint_missing",
                    format!("Footprint property '{}' refers to local library {} but {} does not exist", fp_prop, d.display(), p.display()),
                );
                break;
            }
            let pads_result = fp_pads_cache.entry(p.clone()).or_insert_with(|| {
                std::fs::read_to_string(&p).ok().and_then(|src| sexpr::parse(&src).ok()).map(|root| {
                    root.get_all("pad")
                        .iter()
                        .filter_map(|pd| arg_str(pd, 1).map(|s| s.to_string()))
                        .collect::<Vec<_>>()
                })
            });
            if let Some(pads) = pads_result {
                let pad_set: HashSet<&str> = pads.iter().map(|s| s.as_str()).collect();
                let pins: Vec<String> = it
                    .stats
                    .get("pin_numbers")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default();
                let missing: Vec<String> = pins
                    .iter()
                    .filter(|pn| !pn.is_empty() && !pad_set.contains(pn.as_str()))
                    .cloned()
                    .collect();
                if !missing.is_empty() {
                    it.error(
                        "symbol_pins_missing_in_footprint",
                        format!("symbol pins {} have no pad in {}: pads=[{}]", missing.join(","), fp_prop, pads.join(",")),
                    );
                }
                let extra: Vec<String> = pads
                    .iter()
                    .filter(|pd| !pd.is_empty() && !pins.iter().any(|pn| pn == *pd))
                    .cloned()
                    .collect();
                if !extra.is_empty() {
                    it.info(
                        "extra_footprint_pads",
                        format!("footprint {} has pads not present as symbol pins: {}", fp_prop, extra.join(",")),
                    );
                }
            }
            break;
        }
    }
}

// ============================================================================
// Symbol validation
// ============================================================================

const PIN_TYPES: &[&str] = &[
    "input", "output", "bidirectional", "tri_state", "passive", "free", "unspecified",
    "power_in", "power_out", "open_collector", "open_emitter", "no_connect",
];
const PIN_STYLES: &[&str] = &[
    "line", "inverted", "clock", "inverted_clock", "input_low", "clock_low",
    "output_low", "edge_clock_high", "non_logic",
];

#[derive(Clone, Debug)]
struct SymPin {
    num: String,
    name: String,
    x: f64,
    y: f64,
    angle: f64,
    length: f64,
    unit: String,
}

#[derive(Clone, Debug, Default)]
struct BBox {
    minx: f64,
    miny: f64,
    maxx: f64,
    maxy: f64,
    has: bool,
}
impl BBox {
    fn add(&mut self, x: f64, y: f64) {
        if !self.has {
            self.minx = x;
            self.maxx = x;
            self.miny = y;
            self.maxy = y;
            self.has = true;
        } else {
            self.minx = self.minx.min(x);
            self.maxx = self.maxx.max(x);
            self.miny = self.miny.min(y);
            self.maxy = self.maxy.max(y);
        }
    }
    fn add_rect(&mut self, x1: f64, y1: f64, x2: f64, y2: f64) {
        self.add(x1.min(x2), y1.min(y2));
        self.add(x1.max(x2), y1.max(y2));
    }
}

fn unit_key(sub_name: &str) -> String {
    let parts: Vec<&str> = sub_name.rsplit('_').take(2).collect();
    if parts.len() == 2 {
        format!("{}_{}", parts[1], parts[0])
    } else {
        sub_name.to_string()
    }
}

fn count_top_symbols(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| sexpr::parse(&s).ok())
        .map(|r| r.get_all("symbol").len())
        .unwrap_or(usize::MAX)
}

fn verify_symbol_file(path: &Path, ctx: &Ctx, name_filter: Option<&str>, apply_source: bool) -> Result<Vec<LibItemReport>, String> {
    let src = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    let root = sexpr::parse(&src).map_err(|e| format!("parse {}: {}", path.display(), e))?;
    if root.head() != Some("kicad_symbol_lib") {
        return Err(format!("{}: root is not (kicad_symbol_lib ...)", path.display()));
    }
    let lib = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
    let mut items = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let top_syms = root.get_all("symbol");
    if top_syms.is_empty() {
        return Err(format!("{}: no (symbol ...) entries", path.display()));
    }
    for (si, sym) in top_syms.iter().enumerate() {
        let name = arg_str(sym, 1).unwrap_or("").to_string();
        if let Some(nf) = name_filter {
            if name != nf {
                continue;
            }
        }
        let mut it = LibItemReport::new("symbol", &path.display().to_string(), &name);
        it.name = if lib.is_empty() { name.clone() } else { format!("{}:{}", lib, name) };
        // Remove the full prefix for later filters; keep display id in name.
        let base_name = name.clone();

        if name.is_empty() {
            it.error("symbol_name_missing", format!("symbol #{} has an empty name", si + 1));
        } else if !seen_names.insert(name.clone()) {
            it.error("symbol_duplicate_name", format!("duplicate symbol name '{}'", name));
        }
        if root.get("version").is_none() {
            it.warn("version_missing", "library has no (version ...)");
        }

        // Properties
        let mut footprint_prop = String::new();
        let mut has_ref = false;
        let mut has_val = false;
        for prop in sym.get_all("property") {
            let pname = arg_str(prop, 1).unwrap_or("");
            let pval = arg_str(prop, 2).unwrap_or("");
            if let Some((w, h)) = effects_font_size(prop) {
                if !is_hidden(prop) && (w.min(h) + 1e-9 < MIN_TEXT_SIZE) {
                    it.warn(
                        "property_text_too_small",
                        format!("property '{}' font size {}x{} is below {} mm", pname, w, h, MIN_TEXT_SIZE),
                    );
                }
            }
            match pname {
                "Reference" => {
                    has_ref = true;
                    if pval.trim().is_empty() {
                        it.error("reference_empty", "Reference property is empty");
                    }
                }
                "Value" => {
                    has_val = true;
                    if pval.trim().is_empty() {
                        it.error("value_empty", "Value property is empty");
                    }
                }
                "Footprint" => {
                    footprint_prop = pval.to_string();
                    if !pval.is_empty() {
                        match pval.split_once(':') {
                            Some((l, n)) if !l.is_empty() && !n.is_empty() => {}
                            _ => it.error(
                                "footprint_property_format",
                                format!("Footprint property '{}' is not in 'Lib:Name' format", pval),
                            ),
                        }
                    }
                }
                _ => {}
            }
        }
        if !has_ref {
            it.error("reference_missing", "symbol has no Reference property");
        }
        if !has_val {
            it.error("value_missing", "symbol has no Value property");
        }

        // Pins and body shapes from top-level and sub-symbols
        let mut pins: Vec<SymPin> = Vec::new();
        let mut body = BBox::default();
        let mut shape_count = 0usize;
        let mut sub_units: BTreeSet<String> = BTreeSet::new();

        let parse_pin_list = |node: &Sexp, unit: &str, pins: &mut Vec<SymPin>, it: &mut LibItemReport| {
            for p in node.get_all("pin") {
                let ptype = arg_str(p, 1).unwrap_or("").to_string();
                let style = arg_str(p, 2).unwrap_or("").to_string();
                if !PIN_TYPES.contains(&ptype.as_str()) {
                    it.error("pin_type_invalid", format!("pin has invalid electrical type '{}'", ptype));
                }
                if !PIN_STYLES.contains(&style.as_str()) {
                    it.error("pin_style_invalid", format!("pin has invalid graphic style '{}'", style));
                }
                let at = p.get("at");
                let (x, y, angle) = match at {
                    Some(a) => (
                        arg_f64(a, 1),
                        arg_f64(a, 2),
                        arg_f64(a, 3).unwrap_or(0.0),
                    ),
                    None => (None, None, 0.0),
                };
                let (Some(x), Some(y)) = (x, y) else {
                    it.error("pin_at_missing", format!("pin {} has no valid (at x y) coordinate", arg_str(p, 1).unwrap_or("?")));
                    continue;
                };
                if !finite(x) || !finite(y) || !finite(angle) {
                    it.error("pin_at_invalid", "pin (at ...) contains a non-finite number");
                    continue;
                }
                let length = p
                    .get("length")
                    .and_then(|l| arg_f64(l, 1))
                    .unwrap_or(0.0);
                if length <= 0.0 {
                    it.warn("pin_length_zero", format!("pin at ({:.3},{:.3}) has zero/negative length", x, y));
                }
                let pnum = p
                    .get("number")
                    .and_then(|n| arg_str(n, 1))
                    .unwrap_or("")
                    .to_string();
                let pname = p
                    .get("name")
                    .and_then(|n| arg_str(n, 1))
                    .unwrap_or("~")
                    .to_string();
                if pnum.trim().is_empty() {
                    it.error("pin_number_missing", format!("pin '{}' at ({:.3},{:.3}) has no number", pname, x, y));
                }
                if pname.trim().is_empty() {
                    it.warn("pin_name_empty", format!("pin {} has an empty name", pnum));
                }
                if !on_grid(x) || !on_grid(y) {
                    it.warn(
                        "pin_off_grid",
                        format!("pin {} at ({:.3},{:.3}) is off the {:.2}mm grid", pnum, x, y, GRID_MM),
                    );
                }
                pins.push(SymPin {
                    num: pnum,
                    name: pname,
                    x,
                    y,
                    angle,
                    length,
                    unit: unit.to_string(),
                });
            }
        };

        parse_pin_list(sym, "0", &mut pins, &mut it);
        for sub in sym.get_all("symbol") {
            let sub_name = arg_str(sub, 1).unwrap_or("").to_string();
            let uk = unit_key(&sub_name);
            sub_units.insert(uk.clone());
            parse_pin_list(sub, &uk, &mut pins, &mut it);
            for r in sub.get_all("rectangle") {
                if let (Some(st), Some(en)) = (r.get("start"), r.get("end")) {
                    if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                        arg_f64(st, 1),
                        arg_f64(st, 2),
                        arg_f64(en, 1),
                        arg_f64(en, 2),
                    ) {
                        body.add_rect(x1, y1, x2, y2);
                        shape_count += 1;
                    }
                }
            }
            for pl in sub.get_all("polyline") {
                if let Some(pts) = pl.get("pts") {
                    for xy in pts.get_all("xy") {
                        if let (Some(x), Some(y)) = (arg_f64(xy, 1), arg_f64(xy, 2)) {
                            body.add(x, y);
                        }
                    }
                    shape_count += 1;
                }
            }
            for c in sub.get_all("circle") {
                if let (Some(ct), Some(rad)) = (c.get("center"), c.get("radius")) {
                    if let (Some(x), Some(y), Some(r)) = (
                        arg_f64(ct, 1),
                        arg_f64(ct, 2),
                        arg_f64(rad, 1),
                    ) {
                        body.add_rect(x - r, y - r, x + r, y + r);
                        shape_count += 1;
                    }
                }
            }
            for a in sub.get_all("arc") {
                let mut ok = false;
                for k in ["start", "mid", "end"] {
                    if let Some(pt) = a.get(k) {
                        if let (Some(x), Some(y)) = (arg_f64(pt, 1), arg_f64(pt, 2)) {
                            body.add(x, y);
                            ok = true;
                        }
                    }
                }
                if ok {
                    shape_count += 1;
                }
            }
        }

        if pins.is_empty() {
            it.warn("no_pins", format!("symbol '{}' has no pins", base_name));
        }
        if shape_count == 0 {
            it.warn("no_body_graphics", format!("symbol '{}' has no body graphics", base_name));
        }

        // Duplicate pin numbers within the same unit, duplicate positions.
        let mut seen_num: HashMap<(String, String), usize> = HashMap::new();
        let mut seen_pos: HashMap<(String, i64, i64), String> = HashMap::new();
        for p in &pins {
            if p.num.is_empty() {
                continue;
            }
            let key = (p.unit.clone(), p.num.clone());
            if let Some(_prev) = seen_num.insert(key, 1) {
                it.error(
                    "pin_duplicate_number",
                    format!("unit {} has duplicate pin number '{}'", p.unit, p.num),
                );
            }
            let px = (p.x * 1000.0).round() as i64;
            let py = (p.y * 1000.0).round() as i64;
            let pk = (p.unit.clone(), px, py);
            if let Some(prev) = seen_pos.get(&pk) {
                if prev != &p.num {
                    it.error(
                        "pin_position_overlap",
                        format!("pins {} and {} share position ({:.3},{:.3}) in unit {}", prev, p.num, p.x, p.y, p.unit),
                    );
                } else {
                    it.warn(
                        "pin_duplicate_position",
                        format!("pin {} appears twice at ({:.3},{:.3}) in unit {}", p.num, p.x, p.y, p.unit),
                    );
                }
            } else {
                seen_pos.insert(pk, p.num.clone());
            }
        }

        // Pin inner ends should touch the body outline/bbox (if a body exists).
        if body.has {
            let mut off_body = Vec::new();
            for p in &pins {
                let a = p.angle.to_radians();
                let ix = p.x + p.length * a.cos();
                let iy = p.y + p.length * a.sin();
                let tol = 0.75;
                let inside = ix >= body.minx - tol
                    && ix <= body.maxx + tol
                    && iy >= body.miny - tol
                    && iy <= body.maxy + tol;
                if !inside {
                    off_body.push(format!(
                        "{}@({:.2},{:.2}->{:.2},{:.2})",
                        p.num, p.x, p.y, ix, iy
                    ));
                }
            }
            if !off_body.is_empty() {
                it.warn(
                    "pin_not_on_body",
                    format!(
                        "{} pin(s) inner end far from body bbox ({:.2},{:.2})-({:.2},{:.2}): {}",
                        off_body.len(),
                        body.minx,
                        body.miny,
                        body.maxx,
                        body.maxy,
                        off_body.join(" ")
                    ),
                );
            }
        }

        // Raw EasyEDA source comparison
        if apply_source {
            if let Some(raw) = &ctx.raw_src {
                if let Some(svg) = &raw.sch_svg {
                    compare_symbol_source(&mut it, svg, &pins, &base_name);
                }
            }
        }

        let pnums: Vec<String> = pins.iter().map(|p| p.num.clone()).collect();
        it.stats = serde_json::json!({
            "pins": pins.len(),
            "units": sub_units.len().max(1),
            "body_shapes": shape_count,
            "footprint": footprint_prop,
            "pin_numbers": pnums,
        });
        items.push(it);
    }
    if items.is_empty() && name_filter.is_none() {
        return Err(format!("{}: no symbols", path.display()));
    }
    Ok(items)
}

// ============================================================================
// Footprint validation
// ============================================================================

const PAD_TYPES: &[&str] = &["smd", "thru_hole", "np_thru_hole", "connect"];
const PAD_SHAPES: &[&str] = &["rect", "roundrect", "circle", "oval", "trapezoid", "custom"];

#[derive(Clone, Debug)]
struct PadInfo {
    num: String,
    ptype: String,
    shape: String,
    x: f64,
    y: f64,
    rot: f64,
    w: f64,
    h: f64,
    drill: Option<(f64, f64)>,
    layers: Vec<String>,
}

impl PadInfo {
    fn has_layer(&self, want: &str) -> bool {
        self.layers.iter().any(|l| l == want || l == "*.Cu" && want.ends_with(".Cu") || l == "*.Mask" && want.ends_with(".Mask"))
    }
    fn has_copper(&self) -> bool {
        self.layers.iter().any(|l| l == "*.Cu" || l.ends_with(".Cu"))
    }
    fn has_mask(&self) -> bool {
        self.layers.iter().any(|l| l == "*.Mask" || l.ends_with(".Mask"))
    }
    fn is_f_cu(&self) -> bool {
        self.has_layer("F.Cu")
    }
    fn is_b_cu(&self) -> bool {
        self.has_layer("B.Cu")
    }
}

fn parse_pad(p: &Sexp) -> Result<PadInfo, String> {
    let num = arg_str(p, 1).unwrap_or("").to_string();
    let ptype = arg_str(p, 2).unwrap_or("").to_string();
    let shape = arg_str(p, 3).unwrap_or("").to_string();
    let at = p.get("at").ok_or_else(|| format!("pad '{}' missing (at ...)", num))?;
    let x = arg_f64(at, 1).ok_or_else(|| format!("pad '{}' bad at.x", num))?;
    let y = arg_f64(at, 2).ok_or_else(|| format!("pad '{}' bad at.y", num))?;
    let rot = arg_f64(at, 3).unwrap_or(0.0);
    let sz = p.get("size").ok_or_else(|| format!("pad '{}' missing (size ...)", num))?;
    let w = arg_f64(sz, 1).ok_or_else(|| format!("pad '{}' bad size.w", num))?;
    let h = arg_f64(sz, 2).ok_or_else(|| format!("pad '{}' bad size.h", num))?;
    let mut drill = None;
    if let Some(d) = p.get("drill") {
        if let Some(items) = d.as_list() {
            let mut nums = Vec::new();
            let mut oval = false;
            for it in items.iter().skip(1) {
                if let Some(a) = it.as_atom() {
                    if a == "oval" {
                        oval = true;
                    } else if let Ok(v) = a.parse::<f64>() {
                        nums.push(v);
                    }
                } else if let Some(v) = it.as_f64() {
                    nums.push(v);
                }
            }
            if nums.len() >= 2 && oval {
                drill = Some((nums[0], nums[1]));
            } else if let Some(v) = nums.first() {
                drill = Some((*v, *v));
            }
        }
    }
    Ok(PadInfo {
        num,
        ptype,
        shape,
        x,
        y,
        rot,
        w,
        h,
        drill,
        layers: layers_of(p),
    })
}

fn rotate_pt(x: f64, y: f64, deg: f64) -> (f64, f64) {
    let a = deg.to_radians();
    let (s, c) = a.sin_cos();
    (x * c - y * s, x * s + y * c)
}

/// Convex polygon approximation of a pad shape, shrunk by `shrink` on each
/// side (so merely touching pads do not count as overlapping).
fn pad_poly(p: &PadInfo, shrink: f64) -> Vec<(f64, f64)> {
    let mut local: Vec<(f64, f64)> = Vec::new();
    match p.shape.as_str() {
        "circle" => {
            let r = p.w.min(p.h) / 2.0 - shrink;
            if r <= 0.0 {
                return local;
            }
            for i in 0..16 {
                let a = (i as f64) * std::f64::consts::TAU / 16.0;
                local.push((r * a.cos(), r * a.sin()));
            }
        }
        "oval" => {
            let w = p.w - 2.0 * shrink;
            let h = p.h - 2.0 * shrink;
            if w <= 0.0 || h <= 0.0 {
                return local;
            }
            if w >= h {
                let r = h / 2.0;
                let hl = (w - h) / 2.0;
                let n = 8;
                for i in 0..=n {
                    let a = -std::f64::consts::FRAC_PI_2
                        + (i as f64) * std::f64::consts::PI / (n as f64);
                    local.push((hl + r * a.cos(), r * a.sin()));
                }
                for i in 0..=n {
                    let a = std::f64::consts::FRAC_PI_2
                        + (i as f64) * std::f64::consts::PI / (n as f64);
                    local.push((-hl + r * a.cos(), r * a.sin()));
                }
            } else {
                let r = w / 2.0;
                let hl = (h - w) / 2.0;
                let n = 8;
                for i in 0..=n {
                    let a = (i as f64) * std::f64::consts::PI / (n as f64);
                    local.push((r * a.cos(), hl + r * a.sin()));
                }
                for i in 0..=n {
                    let a = std::f64::consts::PI + (i as f64) * std::f64::consts::PI / (n as f64);
                    local.push((r * a.cos(), -hl + r * a.sin()));
                }
            }
        }
        _ => {
            let w = p.w - 2.0 * shrink;
            let h = p.h - 2.0 * shrink;
            if w <= 0.0 || h <= 0.0 {
                return local;
            }
            let (hw, hh) = (w / 2.0, h / 2.0);
            local.push((-hw, -hh));
            local.push((hw, -hh));
            local.push((hw, hh));
            local.push((-hw, hh));
        }
    }
    local
        .into_iter()
        .map(|(lx, ly)| {
            let (rx, ry) = rotate_pt(lx, ly, p.rot);
            (p.x + rx, p.y + ry)
        })
        .collect()
}

fn polys_overlap(a: &[(f64, f64)], b: &[(f64, f64)]) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    for poly in [a, b] {
        for i in 0..poly.len() {
            let p1 = poly[i];
            let p2 = poly[(i + 1) % poly.len()];
            let ex = p2.0 - p1.0;
            let ey = p2.1 - p1.1;
            let len = (ex * ex + ey * ey).sqrt();
            if len < 1e-9 {
                continue;
            }
            let nx = -ey / len;
            let ny = ex / len;
            let mut amin = f64::INFINITY;
            let mut amax = f64::NEG_INFINITY;
            for p in a {
                let d = p.0 * nx + p.1 * ny;
                amin = amin.min(d);
                amax = amax.max(d);
            }
            let mut bmin = f64::INFINITY;
            let mut bmax = f64::NEG_INFINITY;
            for p in b {
                let d = p.0 * nx + p.1 * ny;
                bmin = bmin.min(d);
                bmax = bmax.max(d);
            }
            if amax <= bmin + 1e-9 || bmax <= amin + 1e-9 {
                return false;
            }
        }
    }
    true
}

fn pad_bbox(p: &PadInfo) -> BBox {
    let poly = pad_poly(p, 0.0);
    let mut bb = BBox::default();
    for (x, y) in poly {
        bb.add(x, y);
    }
    if !bb.has {
        bb.add(p.x, p.y);
    }
    bb
}

fn collect_graphics_bbox(root: &Sexp, layer: &str) -> Option<BBox> {
    let mut bb = BBox::default();
    let mut count = 0usize;
    for g in root.as_list()? {
        let head = g.head().unwrap_or("");
        if !(head.starts_with("fp_") || head.starts_with("gr_")) {
            continue;
        }
        if layer_of(g).as_deref() != Some(layer) {
            continue;
        }
        match head {
            "fp_rect" | "gr_rect" => {
                if let (Some(st), Some(en)) = (g.get("start"), g.get("end")) {
                    if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                        arg_f64(st, 1),
                        arg_f64(st, 2),
                        arg_f64(en, 1),
                        arg_f64(en, 2),
                    ) {
                        bb.add_rect(x1, y1, x2, y2);
                        count += 1;
                    }
                }
            }
            "fp_line" | "gr_line" => {
                if let (Some(st), Some(en)) = (g.get("start"), g.get("end")) {
                    if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                        arg_f64(st, 1),
                        arg_f64(st, 2),
                        arg_f64(en, 1),
                        arg_f64(en, 2),
                    ) {
                        bb.add(x1, y1);
                        bb.add(x2, y2);
                        count += 1;
                    }
                }
            }
            "fp_poly" | "gr_poly" => {
                if let Some(pts) = g.get("pts") {
                    for xy in pts.get_all("xy") {
                        if let (Some(x), Some(y)) = (arg_f64(xy, 1), arg_f64(xy, 2)) {
                            bb.add(x, y);
                            count += 1;
                        }
                    }
                }
            }
            "fp_circle" | "gr_circle" => {
                if let (Some(ct), Some(en)) = (g.get("center"), g.get("end")) {
                    if let (Some(x), Some(y), Some(ex), Some(ey)) = (
                        arg_f64(ct, 1),
                        arg_f64(ct, 2),
                        arg_f64(en, 1),
                        arg_f64(en, 2),
                    ) {
                        let r = ((ex - x).powi(2) + (ey - y).powi(2)).sqrt();
                        bb.add_rect(x - r, y - r, x + r, y + r);
                        count += 1;
                    }
                }
            }
            "fp_arc" | "gr_arc" => {
                let mut ok = false;
                for k in ["start", "mid", "end"] {
                    if let Some(pt) = g.get(k) {
                        if let (Some(x), Some(y)) = (arg_f64(pt, 1), arg_f64(pt, 2)) {
                            bb.add(x, y);
                            ok = true;
                        }
                    }
                }
                if ok {
                    count += 1;
                }
            }
            _ => {}
        }
    }
    if count > 0 {
        Some(bb)
    } else {
        None
    }
}

fn verify_footprint_file(path: &Path, ctx: &Ctx, name_filter: Option<&str>, apply_source: bool) -> Result<Vec<LibItemReport>, String> {
    let src = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    let root = sexpr::parse(&src).map_err(|e| format!("parse {}: {}", path.display(), e))?;
    if root.head() != Some("footprint") {
        return Err(format!("{}: root is not (footprint ...)", path.display()));
    }
    let name = arg_str(&root, 1).unwrap_or("").to_string();
    let base_name = name.rsplit(':').next().unwrap_or(&name).to_string();
    if let Some(nf) = name_filter {
        if base_name != nf && name != nf {
            return Ok(Vec::new());
        }
    }
    let lib = path
        .parent()
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let display_name = if lib.is_empty() { base_name.clone() } else { format!("{}:{}", lib, base_name) };
    let mut it = LibItemReport::new("footprint", &path.display().to_string(), &display_name);

    if name.is_empty() {
        it.error("name_missing", "footprint has an empty name");
    }
    if name.contains(':') {
        it.error("name_has_library_prefix", format!("footprint name '{}' must not contain ':'", name));
    }
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        if !name.is_empty() && stem != name {
            it.warn(
                "filename_mismatch",
                format!("file name '{}' differs from footprint name '{}'", stem, name),
            );
        }
    }
    if root.get("version").is_none() {
        it.warn("version_missing", "footprint has no (version ...)");
    }
    match layer_of(&root) {
        Some(l) if l == "F.Cu" || l == "B.Cu" => {}
        Some(l) => it.warn("layer_unusual", format!("footprint layer is '{}'", l)),
        None => it.error("layer_missing", "footprint has no (layer ...)"),
    }

    // Reference / Value (new property format or legacy fp_text)
    let mut has_ref = false;
    let mut has_val = false;
    let check_text = |it: &mut LibItemReport, kind: &str, val: &str, node: &Sexp, layer: Option<String>| {
        if val.trim().is_empty() && kind == "Reference" {
            it.error("reference_empty", "Reference text is empty");
        }
        if is_hidden(node) {
            return;
        }
        if let Some(l) = &layer {
            if l == "F.SilkS" || l == "B.SilkS" {
                if let Some((w, h)) = effects_font_size(node) {
                    if w.min(h) + 1e-9 < MIN_TEXT_SIZE {
                        it.warn(
                            "silk_text_too_small",
                            format!(
                                "{} text on {} has font size {}x{} below {} mm",
                                kind, l, w, h, MIN_TEXT_SIZE
                            ),
                        );
                    }
                }
            }
        }
    };
    for prop in root.get_all("property") {
        let pname = arg_str(prop, 1).unwrap_or("");
        let pval = arg_str(prop, 2).unwrap_or("");
        match pname {
            "Reference" => {
                has_ref = true;
                check_text(&mut it, "Reference", pval, prop, layer_of(prop));
            }
            "Value" => {
                has_val = true;
                if pval.trim().is_empty() {
                    it.error("value_empty", "Value property is empty");
                }
                check_text(&mut it, "Value", pval, prop, layer_of(prop));
            }
            _ => {}
        }
    }
    for ft in root.get_all("fp_text") {
        let kind = arg_str(ft, 1).unwrap_or("");
        let val = arg_str(ft, 2).unwrap_or("");
        match kind {
            "reference" => {
                has_ref = true;
                check_text(&mut it, "Reference", val, ft, layer_of(ft));
            }
            "value" => {
                has_val = true;
                check_text(&mut it, "Value", val, ft, layer_of(ft));
            }
            _ => {}
        }
    }
    if !has_ref {
        it.error("reference_missing", "footprint has no Reference text/property");
        it.warn("no_silkscreen_reference", "footprint has no visible Reference placeholder");
    } else if let Some(l) = footprint_ref_layer(&root) {
        if l != "F.SilkS" && l != "B.SilkS" && l != "F.Fab" {
            it.warn("reference_layer_unusual", format!("Reference layer is '{}'", l));
        }
    }
    if !has_val {
        it.warn("value_missing", "footprint has no Value text/property");
    }

    // Pads
    let mut pads: Vec<PadInfo> = Vec::new();
    for p in root.get_all("pad") {
        let pnum = arg_str(p, 1).unwrap_or("").to_string();
        let ptype = arg_str(p, 2).unwrap_or("").to_string();
        let shape = arg_str(p, 3).unwrap_or("").to_string();
        if !PAD_TYPES.contains(&ptype.as_str()) {
            it.error("pad_type_invalid", format!("pad '{}' has invalid type '{}'", pnum, ptype));
        }
        if !PAD_SHAPES.contains(&shape.as_str()) {
            it.error("pad_shape_invalid", format!("pad '{}' has invalid shape '{}'", pnum, shape));
        }
        match parse_pad(p) {
            Ok(pd) => {
                if !finite(pd.x) || !finite(pd.y) || !finite(pd.w) || !finite(pd.h) || !finite(pd.rot) {
                    it.error("pad_number_invalid", format!("pad '{}' has non-finite numbers", pd.num));
                }
                if pd.w <= 0.0 || pd.h <= 0.0 {
                    it.error(
                        "pad_size_invalid",
                        format!("pad '{}' has non-positive size {}x{}", pd.num, pd.w, pd.h),
                    );
                }
                if pd.w > 1000.0 || pd.h > 1000.0 {
                    it.warn("pad_size_unusual", format!("pad '{}' has unusual size {}x{}", pd.num, pd.w, pd.h));
                }
                if pd.layers.is_empty() {
                    it.error("pad_layers_missing", format!("pad '{}' has no (layers ...)", pd.num));
                } else if !pd.has_copper() {
                    it.warn("pad_no_copper_layer", format!("pad '{}' has no copper layer", pd.num));
                }
                match pd.ptype.as_str() {
                    "smd" => {
                        if pd.drill.is_some() {
                            it.warn("smd_pad_has_drill", format!("smd pad '{}' has a drill", pd.num));
                        }
                        if !pd.has_mask() {
                            it.warn("smd_pad_no_mask", format!("smd pad '{}' has no solder mask layer", pd.num));
                        }
                    }
                    "thru_hole" | "np_thru_hole" => {
                        match pd.drill {
                            None => it.error("thru_hole_missing_drill", format!("{} pad '{}' has no (drill ...)", pd.ptype, pd.num)),
                            Some((dw, dh)) => {
                                if dw <= 0.0 || dh <= 0.0 {
                                    it.error("drill_invalid", format!("pad '{}' has non-positive drill {}x{}", pd.num, dw, dh));
                                } else if (dw - dh).abs() > 1e-9 {
                                    // Oval slot: compare each axis with the pad size.
                                    if dw >= pd.w - 1e-6 || dh >= pd.h - 1e-6 {
                                        it.error(
                                            "drill_exceeds_pad",
                                            format!(
                                                "pad '{}' slot drill {}x{} does not fit pad size {}x{} (no annular ring)",
                                                pd.num, dw, dh, pd.w, pd.h
                                            ),
                                        );
                                    } else {
                                        let ring = ((pd.w - dw) / 2.0).min((pd.h - dh) / 2.0);
                                        if ring < 0.15 - 1e-9 {
                                            it.warn(
                                                "annular_ring_small",
                                                format!(
                                                    "pad '{}' annular ring {:.3}mm is below 0.15mm (size {}x{}, drill {}x{})",
                                                    pd.num, ring, pd.w, pd.h, dw, dh
                                                ),
                                            );
                                        }
                                    }
                                } else {
                                    let min_size = pd.w.min(pd.h);
                                    if dw >= min_size - 1e-6 {
                                        it.error(
                                            "drill_exceeds_pad",
                                            format!(
                                                "pad '{}' drill {} does not fit pad size {}x{} (no annular ring)",
                                                pd.num, dw, pd.w, pd.h
                                            ),
                                        );
                                    } else if (min_size - dw) / 2.0 < 0.15 - 1e-9 {
                                        it.warn(
                                            "annular_ring_small",
                                            format!(
                                                "pad '{}' annular ring {:.3}mm is below 0.15mm (size {}x{}, drill {})",
                                                pd.num, (min_size - dw) / 2.0, pd.w, pd.h, dw
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
                pads.push(pd);
            }
            Err(e) => it.error("pad_parse", e),
        }
    }
    if pads.is_empty() {
        it.error("no_pads", "footprint has no pads");
    }

    // Duplicate pad numbers / overlapping pads
    let mut by_num: HashMap<&str, usize> = HashMap::new();
    for p in &pads {
        *by_num.entry(p.num.as_str()).or_insert(0) += 1;
    }
    let unique_nums = by_num.len();
    let mut exact: HashMap<String, usize> = HashMap::new();
    for p in &pads {
        let key = format!(
            "{}|{}|{}|{:.4}|{:.4}|{:.4}|{:.4}",
            p.num, p.ptype, p.shape, p.x, p.y, p.w, p.h
        );
        *exact.entry(key).or_insert(0) += 1;
    }
    for (k, cnt) in &exact {
        if *cnt > 1 {
            let num = k.split('|').next().unwrap_or("?");
            it.error(
                "pad_duplicate",
                format!("pad '{}' appears {} times at the same position/size", num, cnt),
            );
        }
    }
    let mut overlap_count = 0usize;
    for i in 0..pads.len() {
        let a = &pads[i];
        for j in (i + 1)..pads.len() {
            let b = &pads[j];
            if !a.has_copper() || !b.has_copper() {
                continue;
            }
            let same_copper = (a.is_f_cu() && b.is_f_cu()) || (a.is_b_cu() && b.is_b_cu());
            if !same_copper {
                continue;
            }
            let pa = pad_poly(a, PAD_OVERLAP_SHRINK);
            let pb = pad_poly(b, PAD_OVERLAP_SHRINK);
            if polys_overlap(&pa, &pb) {
                overlap_count += 1;
                if overlap_count <= 12 {
                    let level = if a.num != b.num { "error" } else { "warning" };
                    it.add(
                        level,
                        "pad_overlap",
                        format!(
                            "pads '{}' ({:.2},{:.2} {}x{}) and '{}' ({:.2},{:.2} {}x{}) overlap on copper",
                            a.num, a.x, a.y, a.w, a.h, b.num, b.x, b.y, b.w, b.h
                        ),
                    );
                }
            }
        }
    }
    if overlap_count > 12 {
        it.error("pad_overlap_more", format!("{} more overlapping pad pairs omitted", overlap_count - 12));
    }

    // Body / courtyard graphics
    let fab = collect_graphics_bbox(&root, "F.Fab");
    let crtyd = collect_graphics_bbox(&root, "F.CrtYd");
    if fab.is_none() {
        it.warn("no_fab_body", "footprint has no F.Fab outline graphics");
    }
    let mut court_overflow_max: f64 = 0.0;
    let mut court_bad_pads: Vec<String> = Vec::new();
    match &crtyd {
        None => it.warn("no_courtyard", "footprint has no F.CrtYd courtyard graphics"),
        Some(bb) => {
            for p in &pads {
                let pb = pad_bbox(p);
                if !pb.has {
                    continue;
                }
                let over = (bb.minx - pb.minx)
                    .max(pb.maxx - bb.maxx)
                    .max(bb.miny - pb.miny)
                    .max(pb.maxy - bb.maxy);
                if over > 0.01 {
                    court_overflow_max = court_overflow_max.max(over);
                    if court_bad_pads.len() < 8 {
                        court_bad_pads.push(format!("'{}'({:.2}mm)", p.num, over));
                    }
                }
            }
            if court_overflow_max > 0.01 {
                it.warn(
                    "pad_outside_courtyard",
                    format!(
                        "{} pad(s) extend outside F.CrtYd by up to {:.2}mm: {}",
                        court_bad_pads.len(),
                        court_overflow_max,
                        court_bad_pads.join(", ")
                    ),
                );
            }
        }
    }

    // Raw EasyEDA source comparison
    if apply_source {
        if let Some(raw) = &ctx.raw_src {
            if let Some(svg) = &raw.pcb_svg {
                compare_footprint_source(&mut it, svg, &pads, &base_name);
            }
        }
    }

    it.stats = serde_json::json!({
        "pads": pads.len(),
        "unique_pad_numbers": unique_nums,
        "thru_hole_pads": pads.iter().filter(|p| p.ptype == "thru_hole" || p.ptype == "np_thru_hole").count(),
        "smd_pads": pads.iter().filter(|p| p.ptype == "smd").count(),
        "has_fab": fab.is_some(),
        "has_courtyard": crtyd.is_some(),
        "pad_numbers": pads.iter().map(|p| p.num.clone()).collect::<Vec<_>>(),
    });
    Ok(vec![it])
}

fn footprint_ref_layer(root: &Sexp) -> Option<String> {
    for prop in root.get_all("property") {
        if arg_str(prop, 1) == Some("Reference") {
            return layer_of(prop);
        }
    }
    for ft in root.get_all("fp_text") {
        if arg_str(ft, 1) == Some("reference") {
            return layer_of(ft);
        }
    }
    None
}

// ============================================================================
// Raw EasyEDA SVG source comparison
// ============================================================================

struct RawSource {
    sch_svg: Option<String>,
    pcb_svg: Option<String>,
}

impl RawSource {
    fn load(path: &Path) -> Result<Self, String> {
        if path.is_dir() {
            let sch = std::fs::read_to_string(path.join("schSvg.svg")).ok();
            let pcb = std::fs::read_to_string(path.join("pcbSvg.svg")).ok();
            if sch.is_none() && pcb.is_none() {
                return Err("directory has no schSvg.svg or pcbSvg.svg".to_string());
            }
            return Ok(RawSource { sch_svg: sch, pcb_svg: pcb });
        }
        let src = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        if src.contains("part_pad") {
            Ok(RawSource { sch_svg: None, pcb_svg: Some(src) })
        } else if src.contains("part_pin") {
            Ok(RawSource { sch_svg: Some(src), pcb_svg: None })
        } else {
            Err("SVG file has neither part_pin nor part_pad groups".to_string())
        }
    }
}

fn html_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::new();
    let b: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < b.len() {
        if b[i] == '&' {
            if let Some(semi_rel) = b[i..].iter().position(|&c| c == ';') {
                let entity: String = b[i + 1..i + semi_rel].iter().collect();
                let repl = match entity.as_str() {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some(' '),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => {
                        entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                if let Some(c) = repl {
                    out.push(c);
                    i += semi_rel + 1;
                    continue;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// Find an attribute `name="value"` in an XML/SVG tag header.
fn svg_attr(tag: &str, name: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let nb = name.as_bytes();
    let mut i = 0usize;
    while i + nb.len() <= bytes.len() {
        if &bytes[i..i + nb.len()] == nb {
            let boundary_before = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_' || bytes[i - 1] == b'-');
            if boundary_before {
                let mut j = i + nb.len();
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'=' {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                        let q = bytes[j];
                        let start = j + 1;
                        if let Some(rel) = bytes[start..].iter().position(|&c| c == q) {
                            let val = &tag[start..start + rel];
                            return Some(html_unescape(val));
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// Iterate over `<g ...>` headers (start offset, header string, body end offset).
fn svg_groups(svg: &str, want_partid: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = svg.as_bytes();
    let mut pos = 0usize;
    while pos + 2 < bytes.len() {
        let Some(rel) = svg[pos..].find("<g") else { break };
        let start = pos + rel;
        let after = start + 2;
        if after < bytes.len() {
            let c = bytes[after] as char;
            if !(c.is_whitespace() || c == '>' || c == '/') {
                pos = start + 2;
                continue;
            }
        }
        let Some(gt_rel) = svg[start..].find('>') else { break };
        let hdr_end = start + gt_rel + 1;
        let hdr = &svg[start..hdr_end];
        let header = &hdr[..hdr.len().saturating_sub(1)];
        let matches = match want_partid {
            None => true,
            Some(pid) => svg_attr(header, "c_partid").as_deref() == Some(pid),
        };
        if matches {
            if let Some(end_rel) = svg[hdr_end..].find("</g>") {
                let end = hdr_end + end_rel;
                out.push(svg[start..end].to_string());
                pos = end + 4;
                continue;
            }
        }
        pos = hdr_end;
    }
    out
}

fn easy_origin(svg: &str) -> Option<(f64, f64)> {
    let bytes = svg.as_bytes();
    let mut pos = 0usize;
    let mut fallback: Option<(f64, f64)> = None;
    while pos + 2 < bytes.len() {
        let Some(rel) = svg[pos..].find("<g") else { break };
        let start = pos + rel;
        let after = start + 2;
        if after < bytes.len() {
            let c = bytes[after] as char;
            if !(c.is_whitespace() || c == '>' || c == '/') {
                pos = start + 2;
                continue;
            }
        }
        let Some(gt_rel) = svg[start..].find('>') else { break };
        let hdr_end = start + gt_rel + 1;
        let hdr = &svg[start..hdr_end];
        if let Some(o) = svg_attr(hdr, "c_origin") {
            if let Some((xs, ys)) = o.split_once(',') {
                if let (Ok(x), Ok(y)) = (xs.trim().parse::<f64>(), ys.trim().parse::<f64>()) {
                    if fallback.is_none() {
                        fallback = Some((x, y));
                    }
                    let has_para = svg_attr(hdr, "c_para").is_some();
                    if has_para {
                        return Some((x, y));
                    }
                }
            }
        }
        pos = hdr_end;
    }
    fallback
}

fn round4(v: f64) -> f64 {
    (v * 10000.0).round() / 10000.0
}

struct RawPadInfo {
    num: String,
    layer: String,
    ptype: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    rot: f64,
}

fn parse_raw_pads(svg: &str) -> Result<Vec<RawPadInfo>, String> {
    let Some((ox, oy)) = easy_origin(svg) else {
        return Err("cannot find component origin c_origin in EasyEDA PCB SVG".to_string());
    };
    let groups = svg_groups(svg, Some("part_pad"));
    let mut raw: Vec<RawPadInfo> = Vec::new();
    for g in groups {
        let Some(gt_rel) = g.find('>') else { continue };
        let hdr = &g[..gt_rel];
        let Some(num) = svg_attr(hdr, "number") else { continue };
        let layer = svg_attr(hdr, "layerid").unwrap_or_else(|| "1".to_string());
        let Some(o) = svg_attr(hdr, "c_origin") else { continue };
        let Some((xs, ys)) = o.split_once(',') else { continue };
        let (Ok(cx), Ok(cy)) = (xs.trim().parse::<f64>(), ys.trim().parse::<f64>()) else { continue };
        let x = round4((cx - ox) * MM_PER_SVG_UNIT);
        let y = round4((cy - oy) * MM_PER_SVG_UNIT);
        let w = svg_attr(hdr, "c_width").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0) * MM_PER_SVG_UNIT;
        let h = svg_attr(hdr, "c_height").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0) * MM_PER_SVG_UNIT;
        let rot = svg_attr(hdr, "c_rotation")
            .and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or(0.0)
            .round();
        raw.push(RawPadInfo { num, layer, ptype: String::new(), x, y, w, h, rot });
    }
    // Shell pads: same number on top (1) and through-hole (11) -> S<num>
    let top: HashSet<String> = raw.iter().filter(|p| p.layer == "1").map(|p| p.num.clone()).collect();
    let th: HashSet<String> = raw.iter().filter(|p| p.layer == "11").map(|p| p.num.clone()).collect();
    let dup: HashSet<String> = top.intersection(&th).cloned().collect();
    for p in raw.iter_mut() {
        if dup.contains(&p.num) {
            p.num = format!("S{}", p.num);
        }
        p.ptype = match p.layer.as_str() {
            "11" => "thru_hole".to_string(),
            _ => "smd".to_string(),
        };
    }
    raw.retain(|p| matches!(p.layer.as_str(), "1" | "2" | "11"));
    Ok(raw)
}

fn compare_footprint_source(it: &mut LibItemReport, svg: &str, pads: &[PadInfo], _name: &str) {
    let raw = match parse_raw_pads(svg) {
        Ok(r) => r,
        Err(e) => {
            it.error("source_parse", format!("EasyEDA PCB SVG: {}", e));
            return;
        }
    };
    if raw.is_empty() {
        it.warn("source_no_pads", "EasyEDA PCB SVG has no usable part_pad groups");
        return;
    }
    // Multiset compare (number, pad type)
    let mut exp_count: BTreeMap<(String, String), usize> = BTreeMap::new();
    for r in &raw {
        *exp_count.entry((r.num.clone(), r.ptype.clone())).or_insert(0) += 1;
    }
    let mut act_count: BTreeMap<(String, String), usize> = BTreeMap::new();
    for p in pads {
        let pt = if p.ptype == "np_thru_hole" { "thru_hole".to_string() } else { p.ptype.clone() };
        *act_count.entry((p.num.clone(), pt)).or_insert(0) += 1;
    }
    for ((num, pt), n) in &exp_count {
        let got = act_count.get(&(num.clone(), pt.clone())).copied().unwrap_or(0);
        if got < *n {
            it.error(
                "source_pad_missing",
                format!("EasyEDA source pad '{}' ({}) missing from footprint (expected {}, got {})", num, pt, n, got),
            );
        }
    }
    for ((num, pt), n) in &act_count {
        let want = exp_count.get(&(num.clone(), pt.clone())).copied().unwrap_or(0);
        if *n > want {
            it.error(
                "source_pad_extra",
                format!("footprint pad '{}' ({}) not in EasyEDA source (expected {}, got {})", num, pt, want, n),
            );
        }
    }

    // Match individual pads by (num, ptype) queue and compare geometry.
    let mut queues: HashMap<(String, String), Vec<&RawPadInfo>> = HashMap::new();
    for r in &raw {
        queues
            .entry((r.num.clone(), r.ptype.clone()))
            .or_default()
            .push(r);
    }
    let mut used: HashMap<(String, String), usize> = HashMap::new();
    let mut pos_bad = 0usize;
    let mut size_bad = 0usize;
    let mut layer_bad = 0usize;
    let mut rot_bad = 0usize;
    for p in pads {
        let pt = if p.ptype == "np_thru_hole" { "thru_hole".to_string() } else { p.ptype.clone() };
        let key = (p.num.clone(), pt.clone());
        let Some(q) = queues.get(&key) else { continue };
        let idx = *used.get(&key).unwrap_or(&0);
        if idx >= q.len() {
            continue;
        }
        used.insert(key.clone(), idx + 1);
        let r = q[idx];
        let tol = 0.06;
        if (p.x - r.x).abs() > tol || (p.y - r.y).abs() > tol {
            pos_bad += 1;
            if pos_bad <= 8 {
                it.error(
                    "source_pad_position_mismatch",
                    format!(
                        "pad '{}' ({}) at ({:.3},{:.3}) differs from EasyEDA ({:.3},{:.3})",
                        p.num, pt, p.x, p.y, r.x, r.y
                    ),
                );
            }
        }
        if (p.w - r.w).abs() > 0.08 || (p.h - r.h).abs() > 0.08 {
            size_bad += 1;
            if size_bad <= 8 {
                it.error(
                    "source_pad_size_mismatch",
                    format!(
                        "pad '{}' ({}) size {:.3}x{:.3} differs from EasyEDA {:.3}x{:.3}",
                        p.num, pt, p.w, p.h, r.w, r.h
                    ),
                );
            }
        }
        let layer_ok = match r.layer.as_str() {
            "1" => p.is_f_cu(),
            "2" => p.is_b_cu(),
            "11" => p.has_copper(),
            _ => true,
        };
        if !layer_ok {
            layer_bad += 1;
            if layer_bad <= 8 {
                it.error(
                    "source_pad_layer_mismatch",
                    format!(
                        "pad '{}' layers {:?} do not match EasyEDA layer {}",
                        p.num, p.layers, r.layer
                    ),
                );
            }
        }
        let dr = {
            let mut d = (p.rot.rem_euclid(360.0) - r.rot.rem_euclid(360.0)).abs();
            if d > 180.0 {
                d = 360.0 - d;
            }
            d
        };
        if dr > 1.0 {
            rot_bad += 1;
            if rot_bad <= 8 {
                it.error(
                    "source_pad_rotation_mismatch",
                    format!(
                        "pad '{}' rotation {:.0} differs from EasyEDA {:.0}",
                        p.num,
                        p.rot.rem_euclid(360.0),
                        r.rot.rem_euclid(360.0)
                    ),
                );
            }
        }
    }
    if pos_bad > 8 {
        it.error("source_pad_position_mismatch_more", format!("{} more position mismatches omitted", pos_bad - 8));
    }
    if size_bad > 8 {
        it.error("source_pad_size_mismatch_more", format!("{} more size mismatches omitted", size_bad - 8));
    }
    if layer_bad > 8 {
        it.error("source_pad_layer_mismatch_more", format!("{} more layer mismatches omitted", layer_bad - 8));
    }
    if rot_bad > 8 {
        it.error("source_pad_rotation_mismatch_more", format!("{} more rotation mismatches omitted", rot_bad - 8));
    }
    it.info(
        "source_checked",
        format!("EasyEDA PCB SVG: {} source pads compared, {} footprint pads", raw.len(), pads.len()),
    );
}

#[derive(Clone, Debug)]
struct RawPin {
    num: String,
    name: String,
    x: f64,
    y: f64,
    angle: f64,
}

fn strip_tags_unescape(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    html_unescape(&out).trim().to_string()
}

fn looks_like_pin_num(t: &str) -> bool {
    let chars: Vec<char> = t.chars().collect();
    if chars.is_empty() || chars.len() > 5 {
        return false;
    }
    let mut i = 0;
    let mut prefix = 0;
    while i < chars.len() && chars[i].is_ascii_alphabetic() {
        prefix += 1;
        i += 1;
    }
    if prefix > 2 || i >= chars.len() {
        return false;
    }
    let digits = chars.len() - i;
    if digits == 0 || digits > 3 {
        return false;
    }
    chars[i..].iter().all(|c| c.is_ascii_digit())
}

fn parse_raw_pins(svg: &str) -> Result<Vec<RawPin>, String> {
    let Some((ox, oy)) = easy_origin(svg) else {
        return Err("cannot find component origin c_origin in EasyEDA schematic SVG".to_string());
    };
    let groups = svg_groups(svg, Some("part_pin"));
    let mut pins: Vec<RawPin> = Vec::new();
    for (gi, g) in groups.iter().enumerate() {
        let Some(gt_rel) = g.find('>') else { continue };
        let hdr = &g[..gt_rel];
        let Some(o) = svg_attr(hdr, "c_origin") else { continue };
        let Some((xs, ys)) = o.split_once(',') else { continue };
        let (Ok(px), Ok(py)) = (xs.trim().parse::<f64>(), ys.trim().parse::<f64>()) else { continue };
        let mut texts: Vec<String> = Vec::new();
        let mut pos = 0usize;
        while let Some(rel) = g[pos..].find("<text") {
            let start = pos + rel;
            let Some(gt) = g[start..].find('>') else { break };
            let body_start = start + gt + 1;
            if let Some(close) = g[body_start..].find("</text>") {
                let t = strip_tags_unescape(&g[body_start..body_start + close]);
                if !t.is_empty() {
                    texts.push(t);
                }
                pos = body_start + close + 7;
            } else {
                break;
            }
        }
        let mut num = svg_attr(hdr, "c_spicepin").unwrap_or_default();
        if num.trim().is_empty() {
            num = texts
                .iter()
                .find(|t| looks_like_pin_num(t))
                .cloned()
                .unwrap_or_else(|| format!("P{}", gi + 1));
        }
        let mut pname = texts
            .iter()
            .find(|t| t.as_str() != num.as_str())
            .cloned()
            .unwrap_or_else(|| num.clone());
        if pname == "EH" {
            let orig = num.clone();
            pname = format!("SHIELD{}", orig);
            num = format!("S{}", orig);
        }
        let x = round4((px - ox) * MM_PER_SVG_UNIT);
        let y = round4(-(py - oy) * MM_PER_SVG_UNIT);
        let rot = svg_attr(hdr, "c_rotation")
            .and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or(0.0);
        let angle = ((rot + 180.0).round() as i64).rem_euclid(360) as f64;
        pins.push(RawPin { num, name: pname, x, y, angle });
    }
    Ok(pins)
}

fn compare_symbol_source(it: &mut LibItemReport, svg: &str, pins: &[SymPin], _name: &str) {
    let raw = match parse_raw_pins(svg) {
        Ok(r) => r,
        Err(e) => {
            it.error("source_parse", format!("EasyEDA schematic SVG: {}", e));
            return;
        }
    };
    if raw.is_empty() {
        it.warn("source_no_pins", "EasyEDA schematic SVG has no usable part_pin groups");
        return;
    }
    // Multiset by pin number
    let mut exp: HashMap<&str, usize> = HashMap::new();
    for r in &raw {
        *exp.entry(r.num.as_str()).or_insert(0) += 1;
    }
    let mut act: HashMap<&str, usize> = HashMap::new();
    for p in pins {
        *act.entry(p.num.as_str()).or_insert(0) += 1;
    }
    for (num, n) in &exp {
        let got = act.get(num).copied().unwrap_or(0);
        if got < *n {
            it.error(
                "source_pin_missing",
                format!("EasyEDA source pin '{}' missing from symbol (expected {}, got {})", num, n, got),
            );
        }
    }
    for (num, n) in &act {
        let want = exp.get(num).copied().unwrap_or(0);
        if *n > want {
            it.error(
                "source_pin_extra",
                format!("symbol pin '{}' not in EasyEDA source (expected {}, got {})", num, want, n),
            );
        }
    }
    // Match by number queue, checking name + position
    let mut queues: HashMap<&str, Vec<&RawPin>> = HashMap::new();
    for r in &raw {
        queues.entry(r.num.as_str()).or_default().push(r);
    }
    let mut used: HashMap<&str, usize> = HashMap::new();
    let mut name_bad = 0usize;
    let mut pos_bad = 0usize;
    let mut ang_bad = 0usize;
    for p in pins {
        let Some(q) = queues.get(p.num.as_str()) else { continue };
        let idx = *used.get(p.num.as_str()).unwrap_or(&0);
        if idx >= q.len() {
            continue;
        }
        used.insert(p.num.as_str(), idx + 1);
        let r = q[idx];
        if p.name != r.name {
            name_bad += 1;
            if name_bad <= 8 {
                it.error(
                    "source_pin_name_mismatch",
                    format!("pin '{}' name '{}' differs from EasyEDA '{}'", p.num, p.name, r.name),
                );
            }
        }
        if (p.x - r.x).abs() > 0.05 || (p.y - r.y).abs() > 0.05 {
            pos_bad += 1;
            if pos_bad <= 8 {
                it.error(
                    "source_pin_position_mismatch",
                    format!(
                        "pin '{}' at ({:.3},{:.3}) differs from EasyEDA ({:.3},{:.3})",
                        p.num, p.x, p.y, r.x, r.y
                    ),
                );
            }
        }
        let da = {
            let mut d = (p.angle.rem_euclid(360.0) - r.angle.rem_euclid(360.0)).abs();
            if d > 180.0 {
                d = 360.0 - d;
            }
            d
        };
        if da > 1.0 {
            ang_bad += 1;
            if ang_bad <= 8 {
                it.error(
                    "source_pin_angle_mismatch",
                    format!(
                        "pin '{}' angle {:.0} differs from EasyEDA expected {:.0}",
                        p.num,
                        p.angle.rem_euclid(360.0),
                        r.angle.rem_euclid(360.0)
                    ),
                );
            }
        }
    }
    if name_bad > 8 {
        it.error("source_pin_name_mismatch_more", format!("{} more pin name mismatches omitted", name_bad - 8));
    }
    if pos_bad > 8 {
        it.error("source_pin_position_mismatch_more", format!("{} more pin position mismatches omitted", pos_bad - 8));
    }
    if ang_bad > 8 {
        it.error("source_pin_angle_mismatch_more", format!("{} more pin angle mismatches omitted", ang_bad - 8));
    }
    it.info(
        "source_checked",
        format!("EasyEDA schematic SVG: {} source pins compared, {} symbol pins", raw.len(), pins.len()),
    );
}

// ============================================================================
// Human formatting
// ============================================================================

pub fn format_report(rep: &LibVerifyReport, verbose: bool) -> String {
    let mut out = String::new();
    let status = if rep.ok {
        if rep.warnings > 0 { "PASS (warnings)" } else { "PASS" }
    } else {
        "FAIL"
    };
    out.push_str(&format!(
        "lib-verify: {} — {} item(s), {} error(s), {} warning(s)\n",
        status,
        rep.items.len(),
        rep.errors,
        rep.warnings
    ));
    for fe in &rep.file_errors {
        out.push_str(&format!("  file error: {}\n", fe));
    }
    for it in &rep.items {
        let st = it.status.to_uppercase();
        out.push_str(&format!(
            "  [{}] {} ({}) {} — {} error(s), {} warning(s)\n",
            it.kind, it.name, it.library, st, it.errors, it.warnings
        ));
        if verbose {
            for f in &it.findings {
                let mark = match f.level.as_str() {
                    "error" => "ERROR",
                    "warning" => "WARN",
                    _ => "INFO",
                };
                out.push_str(&format!("      {} [{}] {}\n", mark, f.code, f.message));
            }
        }
    }
    out
}



