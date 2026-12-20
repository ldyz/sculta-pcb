// Event-sourced design state + the full native Rust schematic/PCB pipeline
// (ERC, DRC, copper pour, autoroute, render, fab and 3D export).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::kicad_pcb;
use crate::kicad_sch::{self, PageSpec, SheetRef};
use crate::layout;
use crate::model::{Design, Net, Part};
use crate::render_svg;
use crate::schroute;
use crate::symlib::{self, SymLib};
use crate::util::uuid4;

// ---------------------------------------------------------------- events

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Event {
    PartAdd {
        reference: String,
        value: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        footprint: Option<String>,
        /// Explicit KiCad symbol "Lib:Name"; None -> inferred from reference+value.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        symbol: Option<String>,
    },
    PartRemove {
        reference: String,
    },
    NetSet {
        name: String,
        pins: Vec<String>,
    },
    NetRemove {
        name: String,
    },
    Board {
        width: Option<f64>,
        height: Option<f64>,
        /// Copper layer count: 2 (default) or 4.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layers: Option<u32>,
    },
    Place {
        reference: String,
        x: f64,
        y: f64,
        #[serde(default)]
        rot: f64,
        /// Placement side: "top" (default) or "bottom".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        side: Option<String>,
    },
    /// Copper pour (zone) for a net; layer defaults to "B.Cu" ("F.Cu", "both" allowed).
    Pour {
        net: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layer: Option<String>,
    },
    PourRemove {
        net: String,
    },
    /// Assign parts to a named schematic page (hierarchical sheet).
    PageSet {
        name: String,
        parts: Vec<String>,
    },
    PageRemove {
        name: String,
    },
    /// ---- native board patch ops (applied on top of the built board) ----
    TrackAdd {
        net: String,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layer: Option<String>,
    },
    TrackRemove {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        net: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tol: Option<f64>,
    },
    ViaAdd {
        net: String,
        x: f64,
        y: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drill: Option<f64>,
    },
    ViaRemove {
        x: f64,
        y: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tol: Option<f64>,
    },
    PadEdit {
        reference: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pad: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_size: Option<[f64; 2]>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<[f64; 2]>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_drill: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drill: Option<f64>,
    },
    KeepoutAdd {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        layers: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        no_pour: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        no_tracks: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        no_vias: Option<bool>,
    },
    KeepoutRemove {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tol: Option<f64>,
    },
    /// Attach / replace / remove a 3D model on a footprint.
    ModelSet {
        reference: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<[f64; 3]>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rotate: Option<[f64; 3]>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale: Option<[f64; 3]>,
    },
    /// Marker: board file currently contains routed tracks.
    Routed,
    /// Apply the native DRC-warning cleanup (silk/text/edge/isolated copper)
    /// when the board is rebuilt from events.
    DrcFix,
}

#[derive(Serialize, Clone, Debug)]
pub struct SpPart {
    pub reference: String,
    pub value: String,
    pub footprint: Option<String>,
    pub symbol: Option<String>,
}

#[derive(Default, Debug, Clone)]
pub struct State {
    pub parts: Vec<SpPart>,
    pub nets: Vec<(String, Vec<String>)>,
    pub board_size: Option<(f64, f64)>,
    pub board_layers: u32,
    pub places: Vec<(String, f64, f64, f64)>,
    /// References placed on the bottom side (B.Cu).
    pub back_sides: Vec<String>,
    /// (net, layer) copper pours; layer is "B.Cu", "F.Cu" or "both".
    pub pours: Vec<(String, String)>,
    /// (page name, part refs) for named schematic pages; unlisted parts are on root.
    pub pages: Vec<(String, Vec<String>)>,
    /// Ordered board patch operations (tracks, vias, pad edits, keepouts)
    /// replayed on top of the natively built board.
    pub board_ops: Vec<Event>,
    pub routed: bool,
    /// Native DRC-warning cleanup enabled (silk/text/edge/isolated copper).
    pub drc_fix: bool,
}

impl State {
    pub fn apply(&mut self, ev: &Event) {
        if !matches!(ev, Event::Routed | Event::DrcFix) {
            self.routed = false;
        }
        match ev {
            Event::PartAdd { reference, value, footprint, symbol } => {
                let existed = self.parts.iter().any(|p| &p.reference == reference);
                if !existed {
                    for (_, refs) in self.pages.iter_mut() {
                        refs.retain(|r| r != reference);
                    }
                }
                if let Some(p) = self.parts.iter_mut().find(|p| &p.reference == reference) {
                    p.value = value.clone();
                    p.footprint = footprint.clone();
                    p.symbol = symbol.clone();
                } else {
                    self.parts.push(SpPart {
                        reference: reference.clone(),
                        value: value.clone(),
                        footprint: footprint.clone(),
                        symbol: symbol.clone(),
                    });
                }
            }
            Event::PartRemove { reference } => {
                self.parts.retain(|p| &p.reference != reference);
                self.places.retain(|(r, ..)| r != reference);
                self.back_sides.retain(|r| r != reference);
                for (_, pins) in self.nets.iter_mut() {
                    pins.retain(|s| s.rsplit_once('.').map(|(r, _)| r) != Some(reference.as_str()));
                }
                self.nets.retain(|(_, pins)| !pins.is_empty());
                for (_, refs) in self.pages.iter_mut() {
                    refs.retain(|r| r != reference);
                }
                self.pages.retain(|(_, refs)| !refs.is_empty());
            }
            Event::NetSet { name, pins } => {
                if let Some(n) = self.nets.iter_mut().find(|(n, _)| n == name) {
                    n.1 = pins.clone();
                } else {
                    self.nets.push((name.clone(), pins.clone()));
                }
            }
            Event::NetRemove { name } => {
                self.nets.retain(|(n, _)| n != name);
            }
            Event::Board { width, height, layers } => {
                self.board_size = match (width, height) {
                    (Some(w), Some(h)) => Some((*w, *h)),
                    _ => None,
                };
                self.board_layers = match layers {
                    Some(n) if *n >= 2 && *n <= 32 => {
                        if n % 2 == 0 { *n } else { *n + 1 }
                    }
                    _ => 2,
                };
            }
            Event::Place { reference, x, y, rot, side } => {
                if let Some(p) = self.places.iter_mut().find(|(r, ..)| r == reference) {
                    p.1 = *x;
                    p.2 = *y;
                    p.3 = *rot;
                } else {
                    self.places.push((reference.clone(), *x, *y, *rot));
                }
                let back = matches!(side.as_deref(), Some("bottom") | Some("back"));
                if back {
                    if !self.back_sides.iter().any(|r| r == reference) {
                        self.back_sides.push(reference.clone());
                    }
                } else {
                    self.back_sides.retain(|r| r != reference);
                }
            }
            Event::Pour { net, layer } => {
                let l = layer.clone().unwrap_or_else(|| "B.Cu".to_string());
                if let Some(p) = self.pours.iter_mut().find(|(n, _)| n == net) {
                    p.1 = l;
                } else {
                    self.pours.push((net.clone(), l));
                }
            }
            Event::PourRemove { net } => {
                self.pours.retain(|(n, _)| n != net);
            }
            Event::PageSet { name, parts } => {
                for (_, refs) in self.pages.iter_mut() {
                    refs.retain(|r| !parts.contains(r));
                }
                if let Some(p) = self.pages.iter_mut().find(|(n, _)| n == name) {
                    p.1 = parts.clone();
                } else if !parts.is_empty() {
                    self.pages.push((name.clone(), parts.clone()));
                }
            }
            Event::PageRemove { name } => {
                self.pages.retain(|(n, _)| n != name);
            }
            Event::TrackAdd { .. }
            | Event::TrackRemove { .. }
            | Event::ViaAdd { .. }
            | Event::ViaRemove { .. }
            | Event::PadEdit { .. }
            | Event::KeepoutAdd { .. }
            | Event::KeepoutRemove { .. }
            | Event::ModelSet { .. } => {
                self.board_ops.push(ev.clone());
            }
            Event::Routed => {
                self.routed = true;
            }
            Event::DrcFix => {
                self.drc_fix = true;
            }
        }
    }

    pub fn from_events(evs: &[Event]) -> State {
        let mut s = State::default();
        for e in evs {
            s.apply(e);
        }
        s
    }

    pub fn place_of(&self, r: &str) -> Option<(f64, f64, f64)> {
        self.places.iter().find(|(x, ..)| x == r).map(|(_, x, y, rot)| (*x, *y, *rot))
    }

    pub fn is_back(&self, r: &str) -> bool {
        self.back_sides.iter().any(|x| x == r)
    }

    pub fn copper_layers(&self) -> usize {
        self.board_layers.max(2) as usize
    }

    /// Resolve symbolic names to a concrete Design (symbols loaded from KiCad libs).
    pub fn design(&self, lib: &SymLib) -> Result<Design, Vec<String>> {
        let mut errs = Vec::new();
        let mut parts = Vec::new();
        for p in &self.parts {
            let inferred = p.symbol.clone().or_else(|| {
                symlib::infer_lib_id(&p.reference, &p.value).map(|s| s.to_string())
            });
            match inferred {
                Some(lib_id) => match lib.get(&lib_id) {
                    Ok(sym) => parts.push(Part {
                        reference: p.reference.clone(),
                        value: p.value.clone(),
                        sym,
                        footprint: p.footprint.clone(),
                    }),
                    Err(e) => errs.push(e),
                },
                None => errs.push(format!("cannot infer symbol for {} ({})", p.reference, p.value)),
            }
        }
        let mut nets = Vec::new();
        for (name, pins) in &self.nets {
            let mut out = Vec::new();
            for item in pins {
                match item.rsplit_once('.') {
                    Some((r, pn)) => out.push((r.to_string(), pn.to_string())),
                    None => errs.push(format!("net {}: bad pin ref {}", name, item)),
                }
            }
            nets.push(Net { name: name.clone(), pins: out });
        }
        if errs.is_empty() {
            Ok(Design { parts, nets })
        } else {
            Err(errs)
        }
    }
}

// ---------------------------------------------------------------- workspace

pub fn events_path(dir: &Path) -> PathBuf {
    dir.join("events.jsonl")
}

pub fn append_event(dir: &Path, ev: &Event) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(events_path(dir))
        .map_err(|e| e.to_string())?;
    writeln!(f, "{}", serde_json::to_string(ev).unwrap()).map_err(|e| e.to_string())
}

pub fn load_events(dir: &Path) -> Vec<Event> {
    fs::read_to_string(events_path(dir))
        .map(|t| t.lines().filter_map(|l| serde_json::from_str::<Event>(l).ok()).collect())
        .unwrap_or_default()
}

pub fn load_state(dir: &Path) -> State {
    State::from_events(&load_events(dir))
}

pub fn undo(dir: &Path, n: usize) -> Result<usize, String> {
    let mut evs = load_events(dir);
    let keep = evs.len().saturating_sub(n);
    evs.truncate(keep);
    let content: String = evs.iter().map(|e| format!("{}\n", serde_json::to_string(e).unwrap())).collect();
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    fs::write(events_path(dir), content).map_err(|e| e.to_string())?;
    Ok(keep)
}

pub fn outdir_of(dir: &Path) -> PathBuf {
    dir.join("out")
}

// ---------------------------------------------------------------- schematic

/// Validate + write schematic files (SVG renders + KiCad schematics, one file
/// per page; multi-page designs get a root sheet with child sheets).
/// Returns a compact summary.
pub fn write_schematic(st: &State, lib: &SymLib, outdir: &Path) -> Result<String, Vec<String>> {
    use std::collections::{HashMap, HashSet};

    if st.pages.is_empty() {
        return crate::readable::generate(st, lib, outdir);
    }
    let design = st.design(lib)?;
    let rep = design.check();
    if !rep.errors.is_empty() {
        return Err(rep.errors);
    }
    fs::create_dir_all(outdir).map_err(|e| vec![e.to_string()])?;

    // ---- page assignment
    let mut part_page: HashMap<String, usize> = HashMap::new(); // page index among named pages
    let mut named: Vec<(String, Vec<String>)> = Vec::new();
    for (name, refs) in &st.pages {
        let mut v: Vec<String> = Vec::new();
        for r in refs {
            if design.parts.iter().any(|p| &p.reference == r) && !part_page.contains_key(r) && !v.contains(r) {
                v.push(r.clone());
            }
        }
        if v.is_empty() {
            continue;
        }
        for r in &v {
            part_page.insert(r.clone(), named.len());
        }
        named.push((name.clone(), v));
    }
    let multi = !named.is_empty();
    let root_refs: Vec<String> = design.parts.iter().filter(|p| !part_page.contains_key(&p.reference)).map(|p| p.reference.clone()).collect();

    // page list: (name, file_stem, refs, page_no). index 0 = root.
    let mut pages: Vec<(String, String, Vec<String>, usize)> = Vec::new();
    pages.push(("root".to_string(), "schematic".to_string(), root_refs, 1));
    let mut used_stems: HashSet<String> = HashSet::new();
    used_stems.insert("schematic".to_string());
    for (i, (name, refs)) in named.iter().enumerate() {
        let mut stem: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
        if stem.is_empty() {
            stem = format!("p{}", i + 2);
        }
        let mut cand = format!("schematic_{}", stem);
        let mut k = 2;
        while used_stems.contains(&cand) {
            cand = format!("schematic_{}_{}", stem, k);
            k += 1;
        }
        used_stems.insert(cand.clone());
        pages.push((name.clone(), cand, refs.clone(), i + 2));
    }

    // net page spans + power_in info (over the full design)
    let page_index_of = |r: &str| -> usize { part_page.get(r).map(|i| i + 1).unwrap_or(0) };
    let net_pages: Vec<HashSet<usize>> = design
        .nets
        .iter()
        .map(|n| n.pins.iter().map(|(r, _)| page_index_of(r)).collect())
        .collect();
    let net_power_in: Vec<bool> = design
        .nets
        .iter()
        .map(|n| {
            n.pins.iter().any(|(r, p)| {
                design
                    .part(r)
                    .and_then(|part| part.sym.pins.iter().find(|x| &x.num == p))
                    .map(|pin| pin.ptype == "power_in")
                    .unwrap_or(false)
            })
        })
        .collect();
    // PWR_FLAGs go on the root page for every net with a power_in pin
    let root_flags: Vec<(String, bool)> = design
        .nets
        .iter()
        .enumerate()
        .filter(|(i, _)| net_power_in[*i])
        .map(|(_, n)| (n.name.clone(), multi))
        .collect();

    // uuids for pages (root + children); child uuid doubles as the file's top-level uuid
    let uuids: Vec<String> = (0..pages.len()).map(|_| uuid4()).collect();
    let root_uuid = uuids[0].clone();
    let sheets: Vec<SheetRef> = if pages.len() > 1 {
        (1..pages.len())
            .map(|i| SheetRef {
                uuid: uuids[i].clone(),
                name: pages[i].0.clone(),
                file: format!("{}.kicad_sch", pages[i].1),
                page_no: pages[i].3,
            })
            .collect()
    } else {
        Vec::new()
    };

    // remove stale schematic outputs from earlier runs (page set may have changed)
    if let Ok(rd) = fs::read_dir(outdir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("schematic") && (name.ends_with(".svg") || name.ends_with(".kicad_sch")) {
                let _ = fs::remove_file(e.path());
            }
        }
    }

    // ---- per page: build sub-design, layout, route, write svg + kicad_sch
    for (pi, (pname, stem, refs, _pno)) in pages.iter().enumerate() {
        let pset: HashSet<&str> = refs.iter().map(|s| s.as_str()).collect();
        let parts: Vec<Part> = design
            .parts
            .iter()
            .filter(|p| pset.contains(p.reference.as_str()))
            .map(|p| Part { reference: p.reference.clone(), value: p.value.clone(), sym: p.sym.clone(), footprint: p.footprint.clone() })
            .collect();
        let mut nets: Vec<Net> = Vec::new();
        let mut global: Vec<bool> = Vec::new();
        for (ni, n) in design.nets.iter().enumerate() {
            let pins: Vec<(String, String)> = n.pins.iter().filter(|(r, _)| pset.contains(r.as_str())).cloned().collect();
            if pins.is_empty() {
                continue;
            }
            nets.push(Net { name: n.name.clone(), pins });
            global.push(multi && (net_pages[ni].len() >= 2 || net_power_in[ni]));
        }
        let pdes = Design { parts, nets };
        let pos = layout::place(&pdes);
        let routes = schroute::route(&pdes, &pos);
        fs::write(outdir.join(format!("{}.svg", stem)), render_svg::render(&pdes, &pos, &routes)).map_err(|e| vec![e.to_string()])?;
        let inst_path = if pi == 0 { format!("/{}", root_uuid) } else { format!("/{}/{}", root_uuid, uuids[pi]) };
        let flags: &[(String, bool)] = if pi == 0 { &root_flags } else { &[] };
        let spec = PageSpec {
            uuid: &uuids[pi],
            design: &pdes,
            pos: &pos,
            routes: &routes,
            global: &global,
            inst_path: &inst_path,
            flags,
            sheets: if pi == 0 { &sheets } else { &[] },
            is_root: pi == 0,
        };
        fs::write(outdir.join(format!("{}.kicad_sch", stem)), kicad_sch::write_page(&spec, lib)).map_err(|e| vec![e.to_string()])?;
        let _ = pname;
    }

    let mut summ = design_summary(&design, &rep.warnings);
    if multi {
        let names: Vec<String> = pages.iter().map(|p| format!("{}({})", p.0, p.2.len())).collect();
        summ.push_str(&format!("pages: {}\n", names.join(" ")));
    }
    Ok(summ)
}

pub fn design_summary(design: &Design, warnings: &[String]) -> String {
    let mut s = format!(
        "OK parts={} nets={} errors=0 warnings={}\n",
        design.parts.len(),
        design.nets.len(),
        warnings.len()
    );
    for w in warnings {
        s.push_str(&format!("WARN: {}\n", w));
    }
    for p in &design.parts {
        let pins: Vec<String> = p
            .sym
            .pins
            .iter()
            .map(|pd| {
                format!(
                    "{}.{}={}",
                    p.reference,
                    pd.num,
                    design.net_of_pin(&p.reference, &pd.num).map(|n| n.name.as_str()).unwrap_or("-")
                )
            })
            .collect();
        s.push_str(&format!("  {} {} ({}) pins: {}\n", p.reference, p.value, p.sym.lib_id, pins.join(" ")));
    }
    s
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct ErcReport {
    pub errors: usize,
    pub warnings: usize,
    pub details: Vec<String>,
}

impl ErcReport {
    pub fn ok(&self) -> bool {
        self.errors == 0
    }
}

/// Hash of all schematic*.kicad_sch files in the output dir (uuids stripped).
/// ERC on the root file checks the whole hierarchy, so every page is hashed.
fn schematic_hash(dir: &Path) -> String {
    let mut names: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with("schematic") && n.ends_with(".kicad_sch") {
                names.push(n);
            }
        }
    }
    names.sort();
    let mut all = String::new();
    for n in names {
        all.push_str(&fs::read_to_string(dir.join(&n)).unwrap_or_default());
        all.push('\0');
    }
    crate::util::content_hash(&all)
}

#[derive(Serialize, Deserialize)]
struct ErcCache {
    hash: String,
    report: ErcReport,
}

/// Native ERC over the design state: netlist validity (duplicate refs,
/// unknown parts/pins, pins in two nets, single-pin nets, unconnected pins)
/// plus power-input drive checks. Cached by schematic content hash.
pub fn run_erc(st: &State, lib: &SymLib, dir: &Path) -> Result<ErcReport, String> {
    let hash = schematic_hash(dir);
    let cache = dir.join("schematic.erc.cache.json");
    if let Ok(txt) = fs::read_to_string(&cache) {
        if let Ok(c) = serde_json::from_str::<ErcCache>(&txt) {
            if c.hash == hash {
                return Ok(c.report);
            }
        }
    }
    let mut rep = ErcReport::default();
    let push = |rep: &mut ErcReport, err: bool, msg: String| {
        if err {
            rep.errors += 1;
        } else {
            rep.warnings += 1;
        }
        if rep.details.len() < 24 {
            rep.details.push(msg);
        }
    };
    match st.design(lib) {
        Err(errs) => {
            for e in errs {
                push(&mut rep, true, format!("design: {}", e));
            }
        }
        Ok(d) => {
            let chk = d.check();
            for e in chk.errors {
                push(&mut rep, true, e);
            }
            for w in chk.warnings {
                push(&mut rep, false, w);
            }
            // electrical rule: a net with power_in pins should be driven by a
            // power_out pin or a PWR_FLAG.
            for net in &d.nets {
                let mut driven = false;
                let mut pwr_in: Vec<String> = Vec::new();
                for (r, pin) in &net.pins {
                    let Some(part) = d.part(r) else { continue };
                    let is_flag = part.sym.lib_id.contains("PWR_FLAG");
                    if is_flag {
                        driven = true;
                        continue;
                    }
                    if let Some(pd) = part.sym.pins.iter().find(|x| &x.num == pin) {
                        if pd.ptype == "power_out" {
                            driven = true;
                        }
                        if pd.ptype == "power_in" {
                            pwr_in.push(format!("{}.{}", r, pin));
                        }
                    }
                }
                if !pwr_in.is_empty() && !driven {
                    push(
                        &mut rep,
                        false,
                        format!("power_in_undriven: net {} pins {}", net.name, pwr_in.join(",")),
                    );
                }
                // two different output pins on the same net: warning
                let mut outs = Vec::new();
                for (r, pin) in &net.pins {
                    if let Some(part) = d.part(r) {
                        if let Some(pd) = part.sym.pins.iter().find(|x| &x.num == pin) {
                            if pd.ptype == "output" || pd.ptype == "power_out" {
                                outs.push(format!("{}.{}", r, pin));
                            }
                        }
                    }
                }
                if outs.len() > 1 && !driven {
                    push(&mut rep, false, format!("multiple_outputs: net {} pins {}", net.name, outs.join(",")));
                }
            }
        }
    }
    let _ = fs::write(&cache, serde_json::to_string(&ErcCache { hash, report: rep.clone() }).unwrap_or_default());
    Ok(rep)
}

// ---------------------------------------------------------------- board

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BoardPart {
    pub r#ref: String, // serde rename below
    pub x: f64,
    pub y: f64,
    pub rot: f64,
}

impl BoardPart {
    pub fn reference(&self) -> &str {
        &self.r#ref
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct BoardReport {
    pub parts: Vec<BoardPart>,
    pub width: f64,
    pub height: f64,
}

fn resolve_footprint(part: &Part) -> Result<(String, String), String> {
    if let Some(fp) = &part.footprint {
        match fp.split_once(':') {
            Some((l, n)) => return Ok((l.to_string(), n.to_string())),
            None => return Err(format!("part {}: bad footprint `{}` (expected Lib:Name)", part.reference, fp)),
        }
    }
    if let Some((l, n)) = symlib::default_footprint(&part.sym.lib_id) {
        return Ok((l.to_string(), n.to_string()));
    }
    if let Some(fp) = &part.sym.footprint {
        if let Some((l, n)) = fp.split_once(':') {
            return Ok((l.to_string(), n.to_string()));
        }
    }
    Err(format!(
        "part {}: no default footprint for {} — add fp=Lib:Name (use fp_search to find one)",
        part.reference, part.sym.lib_id
    ))
}

/// Apply DB-style board patch events (tracks / vias / pad edits / keepouts)
/// to a board in event order. Fully native — no pcbnew.
pub fn apply_board_ops(board: &mut kicad_pcb::Board, ops: &[Event]) -> Result<(), String> {
    for ev in ops {
        match ev {
            Event::TrackAdd { net, x1, y1, x2, y2, width, layer } => {
                board.track_add(
                    net,
                    *x1,
                    *y1,
                    *x2,
                    *y2,
                    width.unwrap_or(0.2),
                    layer.as_deref().unwrap_or("F.Cu"),
                );
            }
            Event::TrackRemove { x1, y1, x2, y2, net, tol } => {
                board.track_remove(net.as_deref(), *x1, *y1, *x2, *y2, tol.unwrap_or(0.02));
            }
            Event::ViaAdd { net, x, y, size, drill } => {
                board.via_add(net, *x, *y, size.unwrap_or(0.6), drill.unwrap_or(0.3));
            }
            Event::ViaRemove { x, y, tol } => {
                board.via_remove(*x, *y, tol.unwrap_or(0.02));
            }
            Event::PadEdit { reference, pad, from_size, size, from_drill, drill } => {
                let fs = from_size.map(|a| (a[0], a[1]));
                let ns = size.map(|a| (a[0], a[1]));
                board.pad_edit(reference, pad.as_deref(), fs, ns, *from_drill, *drill);
            }
            Event::KeepoutAdd { x1, y1, x2, y2, layers, no_pour, no_tracks, no_vias } => {
                let ls: Vec<String> = if layers.is_empty() {
                    vec!["F.Cu".to_string(), "B.Cu".to_string()]
                } else {
                    layers.clone()
                };
                board.keepout_add(
                    *x1,
                    *y1,
                    *x2,
                    *y2,
                    &ls,
                    no_pour.unwrap_or(true),
                    no_tracks.unwrap_or(false),
                    no_vias.unwrap_or(false),
                )?;
            }
            Event::KeepoutRemove { x1, y1, x2, y2, tol } => {
                board.keepout_remove(*x1, *y1, *x2, *y2, tol.unwrap_or(0.02));
            }
            Event::ModelSet { reference, path, offset, rotate, scale } => {
                board.model_set(
                    reference,
                    path.as_deref(),
                    offset.unwrap_or([0.0, 0.0, 0.0]),
                    rotate.unwrap_or([0.0, 0.0, 0.0]),
                    scale.unwrap_or([1.0, 1.0, 1.0]),
                );
            }
            _ => {}
        }
    }
    Ok(())
}

/// Build the board in memory from the event state (design + patch ops).
/// Returns the board plus auto-placed positions.
fn build_board_inner(
    st: &State,
    lib: &SymLib,
) -> Result<(kicad_pcb::Board, Vec<(String, f64, f64, f64)>, f64, f64), String> {
    let design = st.design(lib).map_err(|e| e.join("\n"))?;
    let rep = design.check();
    if !rep.errors.is_empty() {
        return Err(rep.errors.join("\n"));
    }
    let mut parts: Vec<kicad_pcb::PartSpec> = Vec::with_capacity(design.parts.len());
    for p in &design.parts {
        let (flib, ffp) = resolve_footprint(p)?;
        parts.push(kicad_pcb::PartSpec {
            reference: p.reference.clone(),
            value: p.value.clone(),
            lib: flib,
            fp: ffp,
            place: st.place_of(&p.reference),
            back: st.is_back(&p.reference),
        });
    }
    let nets: Vec<kicad_pcb::NetSpec> = design
        .nets
        .iter()
        .map(|n| kicad_pcb::NetSpec { name: n.name.clone(), pins: n.pins.clone() })
        .collect();
    let root = kicad_pcb::footprint_root();
    let res = kicad_pcb::build_board_layers(&parts, &nets, st.board_size, &root, st.copper_layers())?;
    let mut board = res.board;
    apply_board_ops(&mut board, &st.board_ops)?;
    if st.drc_fix {
        let _ = crate::drcfix::fix_board(&mut board);
    }
    Ok((board, res.places, res.width, res.height))
}

/// Flattened board geometry for a design state (used by viewer event replay).
/// Prefixes without a `board` event get a synthesized preview board with
/// parts in a grid; after the board exists, parts without a `place` event yet
/// are moved far off-board instead of triggering auto-placement. Either way
/// an event prefix stays fast and shows parts appearing one by one.
pub fn board_data(st: &State, lib: &SymLib) -> Result<crate::geom::BoardData, String> {
    let mut preview = st.clone();
    // Drop parts that are still missing a resolvable symbol/footprint in this
    // prefix (e.g. an antenna placeholder later removed), and prune their pins.
    let mut valid: std::collections::HashSet<String> = std::collections::HashSet::new();
    for p in &preview.parts {
        let one = State {
            parts: vec![p.clone()],
            ..State::default()
        };
        if let Ok(d) = one.design(lib) {
            if let Some(dp) = d.parts.first() {
                if resolve_footprint(dp).is_ok() {
                    valid.insert(p.reference.clone());
                }
            }
        }
    }
    preview.parts.retain(|p| valid.contains(&p.reference));
    for (_, pins) in preview.nets.iter_mut() {
        pins.retain(|item| item.rsplit_once('.').map(|(r, _)| valid.contains(r)).unwrap_or(false));
    }
    if preview.board_size.is_none() {
        let n = preview.parts.len().max(1);
        let cols = ((n as f64).sqrt().ceil() as usize).clamp(4, 10);
        let rows = (n + cols - 1) / cols;
        let step = 10.0;
        let mut w = cols as f64 * step + 4.0;
        let mut h = rows as f64 * step + 4.0;
        let mut grid = 0usize;
        for p in preview.parts.clone() {
            if !preview.places.iter().any(|(r, ..)| r == &p.reference) {
                let x = 2.0 + (grid % cols) as f64 * step + 3.0;
                let y = 2.0 + (grid / cols) as f64 * step + 3.0;
                preview.places.push((p.reference.clone(), x, y, 0.0));
                w = w.max(x + 8.0);
                h = h.max(y + 8.0);
                grid += 1;
            }
        }
        for (_, x, y, _) in &preview.places {
            w = w.max(*x + 8.0);
            h = h.max(*y + 8.0);
        }
        preview.board_size = Some((w.max(20.0), h.max(20.0)));
    } else {
        let mut hidden = 0usize;
        for p in &preview.parts {
            if !preview.places.iter().any(|(r, ..)| r == &p.reference) {
                let x = 1000.0 + (hidden % 16) as f64 * 10.0;
                let y = 1000.0 + (hidden / 16) as f64 * 10.0;
                preview.places.push((p.reference.clone(), x, y, 0.0));
                hidden += 1;
            }
        }
    }
    let (board, _places, _w, _h) = build_board_inner(&preview, lib)?;
    Ok(crate::geom::extract(&board))
}

/// Build the board object from event state without applying the drc_fix
/// marker. Used by `drc-fix --dir` so it can report the fixes it applies.
pub fn build_board_unfixed(st: &State, lib: &SymLib) -> Result<kicad_pcb::Board, String> {
    let mut s = st.clone();
    s.drc_fix = false;
    let (board, _places, _w, _h) = build_board_inner(&s, lib)?;
    Ok(board)
}

/// Build out/board.kicad_pcb natively from the design state (Rust only; the
/// python/pcbnew bridge is no longer used for board construction).
pub fn build_board(st: &State, lib: &SymLib, outdir: &Path) -> Result<BoardReport, String> {
    let (board, places, width, height) = build_board_inner(st, lib)?;
    fs::create_dir_all(outdir).map_err(|e| e.to_string())?;
    board.save(&outdir.join("board.kicad_pcb"))?;
    Ok(BoardReport {
        parts: places
            .into_iter()
            .map(|(r, x, y, rot)| BoardPart { r#ref: r, x, y, rot })
            .collect(),
        width,
        height,
    })
}

/// Build a board from raw parts/nets/footprints without loading schematic
/// symbols (for imported KiCad PCB placement datasets and board-only flows).
pub fn build_board_raw(st: &State, outdir: &Path) -> Result<BoardReport, String> {
    let mut parts: Vec<kicad_pcb::PartSpec> = Vec::with_capacity(st.parts.len());
    for p in &st.parts {
        let fp = p
            .footprint
            .as_ref()
            .ok_or_else(|| format!("part {}: footprint required in --no-schematic mode", p.reference))?;
        let (lib, name) = fp
            .split_once(':')
            .ok_or_else(|| format!("part {}: bad footprint `{}` (expected Lib:Name)", p.reference, fp))?;
        parts.push(kicad_pcb::PartSpec {
            reference: p.reference.clone(),
            value: p.value.clone(),
            lib: lib.to_string(),
            fp: name.to_string(),
            place: st.place_of(&p.reference),
            back: st.is_back(&p.reference),
        });
    }
    let mut nets: Vec<kicad_pcb::NetSpec> = Vec::new();
    for (name, pins) in &st.nets {
        let mut out = Vec::new();
        for item in pins {
            if let Some((r, pn)) = item.rsplit_once('.') {
                out.push((r.to_string(), pn.to_string()));
            }
        }
        nets.push(kicad_pcb::NetSpec { name: name.clone(), pins: out });
    }
    let root = kicad_pcb::footprint_root();
    let res = kicad_pcb::build_board_layers(&parts, &nets, st.board_size, &root, st.copper_layers())?;
    let mut board = res.board;
    apply_board_ops(&mut board, &st.board_ops)?;
    fs::create_dir_all(outdir).map_err(|e| e.to_string())?;
    board.save(&outdir.join("board.kicad_pcb"))?;
    Ok(BoardReport {
        parts: res
            .places
            .into_iter()
            .map(|(r, x, y, rot)| BoardPart { r#ref: r, x, y, rot })
            .collect(),
        width: res.width,
        height: res.height,
    })
}

/// Native auto-placement only (does not write the board): returns final
/// (reference, x, y, rot) for every part. `include_placed` re-places parts
/// that already have explicit place events too.
pub fn autoplace_state(st: &State, lib: &SymLib, include_placed: bool) -> Result<Vec<(String, f64, f64, f64)>, String> {
    let design = st.design(lib).map_err(|e| e.join("\n"))?;
    let rep = design.check();
    if !rep.errors.is_empty() {
        return Err(rep.errors.join("\n"));
    }
    let root = kicad_pcb::footprint_root();
    let mut parts: Vec<kicad_pcb::PartSpec> = Vec::with_capacity(design.parts.len());
    for p in &design.parts {
        let (flib, ffp) = resolve_footprint(p)?;
        parts.push(kicad_pcb::PartSpec {
            reference: p.reference.clone(),
            value: p.value.clone(),
            lib: flib,
            fp: ffp,
            place: if include_placed { None } else { st.place_of(&p.reference) },
            back: st.is_back(&p.reference),
        });
    }
    let nets: Vec<kicad_pcb::NetSpec> = design
        .nets
        .iter()
        .map(|n| kicad_pcb::NetSpec { name: n.name.clone(), pins: n.pins.clone() })
        .collect();
    let places = kicad_pcb::autoplace(&parts, &nets, st.board_size, &root)?;
    Ok(places)
}

// ---------------------------------------------------------------- replay / snapshot

/// Rebuild the board from the event log and compare its geometry fingerprint
/// with the workspace's `out/board.kicad_pcb`. Pours (zone fill) still go
/// through pcbnew as a fill engine; everything else is native.
pub fn replay_board(st: &State, lib: &SymLib, outdir: &Path) -> Result<String, String> {
    let (board, _places, _w, _h) = build_board_inner(st, lib)?;
    fs::create_dir_all(outdir).map_err(|e| e.to_string())?;
    let replay_path = outdir.join("board_replay.kicad_pcb");
    board.save(&replay_path)?;
    if !st.pours.is_empty() {
        apply_pours(&replay_path, &st.pours)?;
    }
    let replayed = kicad_pcb::Board::load(&replay_path)?;
    let current_path = outdir.join("board.kicad_pcb");
    let mut s = String::new();
    s.push_str(&format!(
        "replay fingerprint: {}\n",
        kicad_pcb::fingerprint(&replayed)
    ));
    if !current_path.exists() {
        s.push_str(&format!("no current board at {} — replay written to {}\n", current_path.display(), replay_path.display()));
        return Ok(s);
    }
    let current = kicad_pcb::Board::load(&current_path)?;
    let fp_cur = kicad_pcb::fingerprint(&current);
    s.push_str(&format!("current fingerprint: {}\n", fp_cur));
    if fp_cur == kicad_pcb::fingerprint(&replayed) {
        s.push_str("MATCH: event replay reproduces the current board geometry\n");
    } else {
        s.push_str("MISMATCH:\n");
        s.push_str(&kicad_pcb::diff_summary(&current, &replayed));
    }
    Ok(s)
}

/// Compute the patch events needed to turn the event-built board into the
/// current `out/board.kicad_pcb` (tracks, vias, keepouts, pad edits).
pub fn snapshot_events(st: &State, lib: &SymLib, outdir: &Path) -> Result<Vec<Event>, String> {
    let (base, _places, _w, _h) = build_board_inner(st, lib)?;
    let current_path = outdir.join("board.kicad_pcb");
    let cur = kicad_pcb::Board::load(&current_path)?;

    // multiset of existing geometry lines in the base (event-built) board
    let mut have: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for l in kicad_pcb::geometry_lines(&base) {
        *have.entry(l).or_insert(0) += 1;
    }
    let mut take = |line: &str| -> bool {
        if let Some(n) = have.get_mut(line) {
            if *n > 0 {
                *n -= 1;
                return false; // already present in base
            }
        }
        true
    };

    let mut out = Vec::new();
    // pad edits: compare current pads against the event-built board (which
    // already includes any pad_edit events recorded so far)
    for (reference, pad, from_size, size, from_drill, drill) in cur.pad_edits_vs(&base) {
        out.push(Event::PadEdit {
            reference,
            pad: Some(pad),
            from_size: from_size.map(|(a, b)| [a, b]),
            size: size.map(|(a, b)| [a, b]),
            from_drill,
            drill,
        });
    }
    for k in cur.keepouts() {
        if take(&kicad_pcb::keepout_key(&k)) {
            out.push(Event::KeepoutAdd {
                x1: k.x1,
                y1: k.y1,
                x2: k.x2,
                y2: k.y2,
                layers: k.layers,
                no_pour: Some(k.no_pour),
                no_tracks: Some(k.no_tracks),
                no_vias: Some(k.no_vias),
            });
        }
    }
    for sg in cur.segments() {
        let key = kicad_pcb::seg_key(&sg.net, &sg.layer, sg.x1, sg.y1, sg.x2, sg.y2, sg.width);
        if take(&key) {
            out.push(Event::TrackAdd {
                net: sg.net,
                x1: sg.x1,
                y1: sg.y1,
                x2: sg.x2,
                y2: sg.y2,
                width: Some(sg.width),
                layer: Some(sg.layer),
            });
        }
    }
    for v in cur.vias() {
        let key = kicad_pcb::via_key(&v.net, v.x, v.y, v.size, v.drill);
        if take(&key) {
            out.push(Event::ViaAdd {
                net: v.net,
                x: v.x,
                y: v.y,
                size: Some(v.size),
                drill: Some(v.drill),
            });
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- drc

pub use crate::drc::DrcReport;

#[derive(Serialize, Deserialize)]
struct DrcCache {
    hash: String,
    report: DrcReport,
}

/// Native DRC on the board's actual geometry (clearance, widths, via sizes,
/// edge clearance, hole-to-hole, connectivity). Cached by content hash.
pub fn run_drc(board: &Path, workdir: &Path) -> Result<DrcReport, String> {
    let hash = crate::util::content_hash(&fs::read_to_string(board).unwrap_or_default());
    let cache = workdir.join("drc.cache.json");
    if let Ok(txt) = fs::read_to_string(&cache) {
        if let Ok(c) = serde_json::from_str::<DrcCache>(&txt) {
            if c.hash == hash {
                return Ok(c.report);
            }
        }
    }
    let brd = kicad_pcb::Board::load(board)?;
    let data = crate::geom::extract(&brd);
    let rep = crate::drc::check(&data);
    let _ = fs::write(&cache, serde_json::to_string(&DrcCache { hash, report: rep.clone() }).unwrap_or_default());
    Ok(rep)
}

// ---------------------------------------------------------------- routing

#[derive(Serialize, Debug, Clone)]
pub struct RouteReport {
    pub routed: bool,
    pub unrouted: usize,
    pub seconds: f64,
    pub drc: DrcReport,
    pub failed_nets: Vec<String>,
}

/// Add and fill copper pours natively on an existing board.
pub fn apply_pours(board: &Path, pours: &[(String, String)]) -> Result<Vec<String>, String> {
    let mut brd = kicad_pcb::Board::load(board)?;
    let done = crate::pour::apply_pours(&mut brd, pours)?;
    brd.save(board)?;
    Ok(done)
}

/// Native autoroute: clears previous tracks/vias, routes on a 0.1 mm grid,
/// fills pours, saves and runs native DRC.
pub fn route_board(board: &Path, outdir: &Path, pours: &[(String, String)]) -> Result<RouteReport, String> {
    route_board_opts(board, outdir, pours, true)
}

/// Like `route_board`; `clear_existing=false` keeps track/via patch events
/// (manual board edits) and treats them as fixed obstacles for the router.
pub fn route_board_opts(board: &Path, outdir: &Path, pours: &[(String, String)], clear_existing: bool) -> Result<RouteReport, String> {
    let t0 = Instant::now();
    let mut brd = kicad_pcb::Board::load(board)?;
    if clear_existing {
        brd.clear_tracks_vias();
    }
    let outlines = crate::pour::add_zone_outlines(&mut brd, pours)?;
    let res = crate::autoroute::autoroute(&mut brd)?;
    if outlines > 0 {
        crate::pour::remove_zone_outlines(&mut brd);
    }
    brd.save(board)?;
    let _ = outdir;
    if !pours.is_empty() {
        apply_pours(board, pours)?;
    }
    let drc = run_drc(board, outdir)?;
    let routed = drc.clean();
    Ok(RouteReport {
        routed,
        unrouted: drc.unconnected.max(res.unrouted),
        seconds: t0.elapsed().as_secs_f64(),
        drc,
        failed_nets: res.nets_failed,
    })
}

// ---------------------------------------------------------------- fab / render

pub fn render_board(board: &Path, outdir: &Path) -> Result<Vec<String>, String> {
    let brd = kicad_pcb::Board::load(board)?;
    let data = crate::geom::extract(&brd);
    crate::render_pcb::write_board_render(&data, outdir, "board.svg", "board.png", 1400)
}

pub fn export_fab(st: &State, board: &Path, outdir: &Path) -> Result<Vec<String>, String> {
    let brd = kicad_pcb::Board::load(board)?;
    let bom: Vec<(String, String, String)> = st
        .parts
        .iter()
        .map(|p| (p.reference.clone(), p.value.clone(), p.footprint.clone().unwrap_or_default()))
        .collect();
    crate::fab::export_fab_files(&brd, outdir, Some(&bom))
}
