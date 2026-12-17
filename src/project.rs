// Event-sourced design state + the full schematic/PCB pipeline built on
// kicad-cli / pcbnew (bridge.py) / Freerouting.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::kicad_sch;
use crate::layout;
use crate::model::{Design, Net, Part};
use crate::render_svg;
use crate::symlib::{self, SymLib};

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
    },
    Place {
        reference: String,
        x: f64,
        y: f64,
        #[serde(default)]
        rot: f64,
    },
    /// Marker: board file currently contains routed tracks.
    Routed,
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
    pub places: Vec<(String, f64, f64, f64)>,
    pub routed: bool,
}

impl State {
    pub fn apply(&mut self, ev: &Event) {
        if !matches!(ev, Event::Routed) {
            self.routed = false;
        }
        match ev {
            Event::PartAdd { reference, value, footprint, symbol } => {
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
                for (_, pins) in self.nets.iter_mut() {
                    pins.retain(|s| s.rsplit_once('.').map(|(r, _)| r) != Some(reference.as_str()));
                }
                self.nets.retain(|(_, pins)| !pins.is_empty());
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
            Event::Board { width, height } => {
                self.board_size = match (width, height) {
                    (Some(w), Some(h)) => Some((*w, *h)),
                    _ => None,
                };
            }
            Event::Place { reference, x, y, rot } => {
                if let Some(p) = self.places.iter_mut().find(|(r, ..)| r == reference) {
                    p.1 = *x;
                    p.2 = *y;
                    p.3 = *rot;
                } else {
                    self.places.push((reference.clone(), *x, *y, *rot));
                }
            }
            Event::Routed => {
                self.routed = true;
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

/// Validate + write out/schematic.svg and out/schematic.kicad_sch. Returns compact summary.
pub fn write_schematic(st: &State, lib: &SymLib, outdir: &Path) -> Result<String, Vec<String>> {
    let design = st.design(lib)?;
    let rep = design.check();
    if !rep.errors.is_empty() {
        return Err(rep.errors);
    }
    fs::create_dir_all(outdir).map_err(|e| vec![e.to_string()])?;
    let pos = layout::place(&design);
    fs::write(outdir.join("schematic.svg"), render_svg::render(&design, &pos)).map_err(|e| vec![e.to_string()])?;
    fs::write(outdir.join("schematic.kicad_sch"), kicad_sch::write(&design, &pos, lib)).map_err(|e| vec![e.to_string()])?;
    Ok(design_summary(&design, &rep.warnings))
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

#[derive(Serialize, Debug, Default, Clone)]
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

/// `kicad-cli sch erc --format json` on a .kicad_sch.
pub fn run_erc(sch: &Path) -> Result<ErcReport, String> {
    let out = sch.with_extension("erc.json");
    let o = Command::new("kicad-cli")
        .args([
            "sch",
            "erc",
            "--format",
            "json",
            "-o",
            out.to_str().unwrap(),
            sch.to_str().unwrap(),
        ])
        .output()
        .map_err(|e| format!("kicad-cli: {}", e))?;
    if !o.status.success() {
        return Err(format!("kicad-cli sch erc failed: {}", String::from_utf8_lossy(&o.stderr)));
    }
    let txt = fs::read_to_string(&out).map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(&txt).map_err(|e| e.to_string())?;
    let mut rep = ErcReport::default();
    if let Some(sheets) = v.get("sheets").and_then(|s| s.as_array()) {
        for sheet in sheets {
            if let Some(vs) = sheet.get("violations").and_then(|x| x.as_array()) {
                for vio in vs {
                    let sev = vio.get("severity").and_then(|x| x.as_str()).unwrap_or("");
                    let ty = vio.get("type").and_then(|x| x.as_str()).unwrap_or("");
                    let desc = vio.get("description").and_then(|x| x.as_str()).unwrap_or("");
                    if sev == "error" {
                        rep.errors += 1;
                    } else {
                        rep.warnings += 1;
                    }
                    if rep.details.len() < 8 {
                        rep.details.push(format!("{}: {}", ty, desc));
                    }
                }
            }
        }
    }
    Ok(rep)
}

// ---------------------------------------------------------------- bridge

fn bridge_path() -> &'static str {
    static P: OnceLock<String> = OnceLock::new();
    P.get_or_init(|| {
        let p = std::env::temp_dir().join(format!("sculta-pcb-bridge-{}.py", std::process::id()));
        let _ = fs::write(&p, include_str!("bridge.py"));
        p.to_string_lossy().to_string()
    })
}

fn bridge(args: &[&str]) -> Result<serde_json::Value, String> {
    let o = Command::new("python3")
        .arg(bridge_path())
        .args(args)
        .output()
        .map_err(|e| format!("python3: {}", e))?;
    let so = String::from_utf8_lossy(&o.stdout);
    let v: serde_json::Value = serde_json::from_str(so.trim())
        .map_err(|e| format!("bridge output not JSON ({}): {}", e, so.chars().take(400).collect::<String>()))?;
    if !o.status.success() || v.get("ok").and_then(|x| x.as_bool()) != Some(true) {
        return Err(format!(
            "bridge failed: {}\n{}",
            v.get("error").and_then(|x| x.as_str()).unwrap_or("unknown error"),
            String::from_utf8_lossy(&o.stderr).chars().take(300).collect::<String>()
        ));
    }
    Ok(v)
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

/// Build out/board.kicad_pcb from the design state. Returns placed positions.
pub fn build_board(st: &State, lib: &SymLib, outdir: &Path) -> Result<BoardReport, String> {
    let design = st.design(lib).map_err(|e| e.join("\n"))?;
    let rep = design.check();
    if !rep.errors.is_empty() {
        return Err(rep.errors.join("\n"));
    }
    fs::create_dir_all(outdir).map_err(|e| e.to_string())?;
    let board = outdir.join("board.kicad_pcb");

    let mut parts_json: Vec<serde_json::Value> = Vec::new();
    for p in &design.parts {
        let (flib, ffp) = resolve_footprint(p)?;
        let mut obj = serde_json::json!({
            "ref": p.reference, "value": p.value, "lib": flib, "fp": ffp
        });
        if let Some((x, y, rot)) = st.place_of(&p.reference) {
            obj["x"] = serde_json::json!(x);
            obj["y"] = serde_json::json!(y);
            obj["rot"] = serde_json::json!(rot);
        }
        parts_json.push(obj);
    }
    let nets_json: Vec<serde_json::Value> = design
        .nets
        .iter()
        .map(|n| {
            serde_json::json!({
                "name": n.name,
                "pins": n.pins.iter().map(|(r, p)| serde_json::json!([r, p])).collect::<Vec<_>>()
            })
        })
        .collect();
    let mut spec = serde_json::json!({
        "out": board.to_string_lossy(),
        "parts": parts_json,
        "nets": nets_json,
    });
    if let Some((w, h)) = st.board_size {
        spec["width"] = serde_json::json!(w);
        spec["height"] = serde_json::json!(h);
    }
    let spec_path = outdir.join("board_spec.json");
    fs::write(&spec_path, serde_json::to_string_pretty(&spec).unwrap()).map_err(|e| e.to_string())?;

    let v = bridge(&["build_board", "--spec", spec_path.to_str().unwrap()])?;
    let report: BoardReport = serde_json::from_value(serde_json::json!({
        "parts": v["parts"].clone(), "width": v["width"], "height": v["height"]
    }))
    .map_err(|e| format!("board report parse: {}", e))?;
    Ok(report)
}

// ---------------------------------------------------------------- drc

#[derive(Serialize, Debug, Clone, Default)]
pub struct DrcReport {
    pub errors: usize,
    pub warnings: usize,
    pub unconnected: usize,
    pub categories: BTreeMap<String, usize>,
    pub samples: Vec<String>,
}

impl DrcReport {
    pub fn clean(&self) -> bool {
        self.errors == 0 && self.unconnected == 0
    }
}

pub fn run_drc(board: &Path, workdir: &Path) -> Result<DrcReport, String> {
    let out = workdir.join("drc.json");
    let o = Command::new("kicad-cli")
        .args([
            "pcb",
            "drc",
            "--format",
            "json",
            "--output",
            out.to_str().unwrap(),
            board.to_str().unwrap(),
        ])
        .output()
        .map_err(|e| format!("kicad-cli: {}", e))?;
    if !o.status.success() {
        return Err(format!("kicad-cli pcb drc failed: {}", String::from_utf8_lossy(&o.stderr)));
    }
    let txt = fs::read_to_string(&out).map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(&txt).map_err(|e| e.to_string())?;
    let mut rep = DrcReport::default();
    if let Some(vs) = v.get("violations").and_then(|x| x.as_array()) {
        for vio in vs {
            let sev = vio.get("severity").and_then(|x| x.as_str()).unwrap_or("error");
            let ty = vio.get("type").and_then(|x| x.as_str()).unwrap_or("?");
            let desc = vio.get("description").and_then(|x| x.as_str()).unwrap_or("");
            *rep.categories.entry(ty.to_string()).or_insert(0) += 1;
            if sev == "error" {
                rep.errors += 1;
            } else {
                rep.warnings += 1;
            }
            if rep.samples.len() < 6 && sev == "error" {
                rep.samples.push(format!("{}: {}", ty, desc));
            }
        }
    }
    rep.unconnected = v.get("unconnected_items").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0);
    Ok(rep)
}

// ---------------------------------------------------------------- routing

#[derive(Serialize, Debug, Clone)]
pub struct RouteReport {
    pub routed: bool,
    pub unrouted: usize,
    pub seconds: f64,
    pub drc: DrcReport,
}

fn find_freerouting() -> Result<String, String> {
    if let Ok(p) = std::env::var("SCULTA_PCB_FREEROUTING") {
        if !p.is_empty() {
            return Ok(p);
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = fs::read_dir(format!("{}/.local/share/easyeda-mcp/routers", home)) {
        for e in rd.flatten() {
            for name in ["freerouting-cli", "freerouting"] {
                let p = e.path().join(name);
                if p.exists() {
                    cands.push(p);
                }
            }
        }
    }
    cands.sort();
    if let Some(c) = cands.pop() {
        return Ok(c.to_string_lossy().to_string());
    }
    for n in ["freerouting-cli", "freerouting"] {
        if Command::new(n).arg("-h").output().is_ok() {
            return Ok(n.to_string());
        }
    }
    Err("freerouting not found (set SCULTA_PCB_FREEROUTING)".to_string())
}

pub fn route_board(board: &Path, outdir: &Path) -> Result<RouteReport, String> {
    let dsn = outdir.join("board.dsn");
    let ses = outdir.join("board.ses");
    let _ = fs::remove_file(&ses);
    bridge(&["export_dsn", "--board", board.to_str().unwrap(), "--dsn", dsn.to_str().unwrap()])?;

    let fr = find_freerouting()?;
    let t0 = Instant::now();
    let o = Command::new("timeout")
        .args([
            "180",
            &fr,
            "-de",
            dsn.to_str().unwrap(),
            "-do",
            ses.to_str().unwrap(),
            "-mp",
            "30",
            "-l",
            "en",
        ])
        .output()
        .map_err(|e| format!("freerouting: {}", e))?;
    if !ses.exists() {
        let tail: String = String::from_utf8_lossy(&o.stdout).chars().rev().take(400).collect::<String>().chars().rev().collect();
        return Err(format!("freerouting produced no .ses (status {:?})\n{}", o.status, tail));
    }
    bridge(&["import_ses", "--board", board.to_str().unwrap(), "--ses", ses.to_str().unwrap()])?;
    let drc = run_drc(board, outdir)?;
    let routed = drc.clean();
    Ok(RouteReport {
        routed,
        unrouted: drc.unconnected,
        seconds: t0.elapsed().as_secs_f64(),
        drc,
    })
}

// ---------------------------------------------------------------- fab / render

pub fn render_board(board: &Path, outdir: &Path) -> Result<Vec<String>, String> {
    let svg = outdir.join("board.svg");
    let o = Command::new("kicad-cli")
        .args([
            "pcb",
            "export",
            "svg",
            "-o",
            svg.to_str().unwrap(),
            "-l",
            "F.Cu,B.Cu,Edge.Cuts,F.Silkscreen",
            "--page-size-mode",
            "2",
            "--exclude-drawing-sheet",
            board.to_str().unwrap(),
        ])
        .output()
        .map_err(|e| format!("kicad-cli: {}", e))?;
    if !o.status.success() {
        return Err(format!("pcb export svg failed: {}", String::from_utf8_lossy(&o.stderr)));
    }
    let mut outs = vec![svg.to_string_lossy().to_string()];
    let png = outdir.join("board.png");
    if Command::new("rsvg-convert")
        .args(["-w", "1400", svg.to_str().unwrap(), "-o", png.to_str().unwrap()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        outs.push(png.to_string_lossy().to_string());
    }
    Ok(outs)
}

pub fn export_fab(st: &State, board: &Path, outdir: &Path) -> Result<Vec<String>, String> {
    let fab = outdir.join("fab");
    let _ = fs::remove_dir_all(&fab);
    fs::create_dir_all(&fab).map_err(|e| e.to_string())?;
    let run = |args: &[&str]| -> Result<(), String> {
        let o = Command::new("kicad-cli").args(args).output().map_err(|e| e.to_string())?;
        if !o.status.success() {
            return Err(format!("kicad-cli {} failed: {}", args.join(" "), String::from_utf8_lossy(&o.stderr)));
        }
        Ok(())
    };
    run(&[
        "pcb",
        "export",
        "gerbers",
        "-o",
        &format!("{}/", fab.to_string_lossy()),
        "-l",
        "F.Cu,B.Cu,F.Silkscreen,B.Silkscreen,F.Mask,B.Mask,Edge.Cuts",
        board.to_str().unwrap(),
    ])?;
    run(&[
        "pcb",
        "export",
        "drill",
        "-o",
        &format!("{}/", fab.to_string_lossy()),
        board.to_str().unwrap(),
    ])?;
    let pos = fab.join("pos.csv");
    run(&[
        "pcb",
        "export",
        "pos",
        "--format",
        "csv",
        "--units",
        "mm",
        "-o",
        pos.to_str().unwrap(),
        board.to_str().unwrap(),
    ])?;
    // BOM
    let mut bom = String::from("Reference,Value,Footprint\n");
    for p in &st.parts {
        let fp = p.footprint.clone().unwrap_or_default();
        bom.push_str(&format!("{},{},{}\n", p.reference, p.value, fp));
    }
    fs::write(fab.join("bom.csv"), bom).map_err(|e| e.to_string())?;
    // zip
    let zip = outdir.join("board_fab.zip");
    let _ = fs::remove_file(&zip);
    let st = Command::new("zip")
        .args(["-qr", zip.to_str().unwrap(), "fab"])
        .current_dir(outdir)
        .status()
        .map_err(|e| e.to_string())?;
    let mut outs: Vec<String> = Vec::new();
    if st.success() {
        outs.push(zip.to_string_lossy().to_string());
    }
    outs.push(fab.to_string_lossy().to_string());
    Ok(outs)
}
