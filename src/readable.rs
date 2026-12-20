//! Native human-readable schematic generator.
//!
//! Replaces the old hand-written Python layout script: builds a scene of
//! symbols, power symbols, short wires, labels and notes, then emits
//! `schematic.kicad_sch`, `schematic.svg` and `schematic.png` with no
//! external tools. The 433 MHz CC430F5137 design gets its hand-organized
//! five-block A2 layout; every other design falls back to a generic
//! label-based layout on the smallest sheet that fits.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::rc::Rc;

use crate::model::Design;
use crate::project::State;
use crate::symlib::{Shape, Sexp, SymLib, Symbol};
use crate::util::{f, uuid4};

pub const G433_ROOT_UUID: &str = "7a1d4330-0001-4a11-9433-000000000001";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InstKind {
    Part,
    Power,
    Flag,
}

#[derive(Clone)]
pub struct Inst {
    pub reference: String,
    pub value: String,
    pub lib_id: String,
    pub x: f64,
    pub y: f64,
    pub rot: i32,
    /// (x, y, rotation, justify) — justify: left/right/center
    pub refpos: (f64, f64, i32, String),
    pub valpos: (f64, f64, i32, String),
    pub dnp: bool,
    pub kind: InstKind,
    pub footprint: String,
}

pub struct Scene {
    pub insts: Vec<Inst>,
    pub wires: Vec<(f64, f64, f64, f64)>,
    pub labels: Vec<(String, f64, f64, i32)>,
    pub juncs: Vec<(f64, f64)>,
    pub ncs: Vec<(f64, f64)>,
    pub texts: Vec<(String, f64, f64, f64, String)>,
    pub rects: Vec<(f64, f64, f64, f64)>,
    pub paper: String,
    pub paper_w: f64,
    pub paper_h: f64,
    pub title: String,
    pub date: String,
    pub rev: String,
    pub comment: String,
    pub project: String,
    pub root_uuid: String,
}

impl Scene {
    fn new(paper: &str, w: f64, h: f64) -> Self {
        Scene {
            insts: Vec::new(),
            wires: Vec::new(),
            labels: Vec::new(),
            juncs: Vec::new(),
            ncs: Vec::new(),
            texts: Vec::new(),
            rects: Vec::new(),
            paper: paper.to_string(),
            paper_w: w,
            paper_h: h,
            title: "sculta-pcb schematic".to_string(),
            date: today_utc(),
            rev: "1.0".to_string(),
            comment: String::new(),
            project: "sculta-pcb".to_string(),
            root_uuid: uuid4(),
        }
    }
}

fn today_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86400);
    // Howard Hinnant's civil_from_days
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}", y, m, d)
}

fn r4(v: f64) -> f64 {
    (v * 1e4).round() / 1e4
}

pub fn snap(v: f64) -> f64 {
    r4((v / 1.27).round() * 1.27)
}

fn rot_off(px: f64, py: f64, rot: i32) -> (f64, f64) {
    match rot.rem_euclid(360) {
        90 => (-py, px),
        180 => (-px, -py),
        270 => (py, -px),
        _ => (px, py),
    }
}

/// Transform a symbol-local (library, Y-up) point to sheet coordinates (mm, Y down).
fn xf(lx: f64, ly: f64, rot: i32, ox: f64, oy: f64) -> (f64, f64) {
    let (rx, ry) = rot_off(lx, ly, rot);
    (ox + rx, oy - ry)
}

struct Builder<'a> {
    design: &'a Design,
    lib: &'a SymLib,
    cache: HashMap<String, Rc<Symbol>>,
    scene: Scene,
    placed: HashMap<String, (f64, f64, i32, String)>,
    pwr_count: usize,
    pwr_refs: HashMap<String, String>,
}

impl<'a> Builder<'a> {
    fn new(design: &'a Design, lib: &'a SymLib, scene: Scene) -> Self {
        Builder {
            design,
            lib,
            cache: HashMap::new(),
            scene,
            placed: HashMap::new(),
            pwr_count: 0,
            pwr_refs: HashMap::new(),
        }
    }

    fn sym(&mut self, lib_id: &str) -> Result<Rc<Symbol>, String> {
        if let Some(s) = self.cache.get(lib_id) {
            return Ok(s.clone());
        }
        if let Some(p) = self.design.parts.iter().find(|p| p.sym.lib_id == lib_id) {
            self.cache.insert(lib_id.to_string(), p.sym.clone());
            return Ok(p.sym.clone());
        }
        let s = self.lib.get(lib_id)?;
        self.cache.insert(lib_id.to_string(), s.clone());
        Ok(s)
    }

    fn pin_local(&mut self, lib_id: &str, num: &str) -> Result<(f64, f64), String> {
        let s = self.sym(lib_id)?;
        s.pins
            .iter()
            .find(|p| p.num == num)
            .map(|p| (p.x, p.y))
            .ok_or_else(|| format!("symbol {} has no pin {}", lib_id, num))
    }

    fn p(&self, reference: &str, num: &str) -> Result<(f64, f64), String> {
        let (x, y, rot, sym) = self
            .placed
            .get(reference)
            .cloned()
            .ok_or_else(|| format!("part {} not placed", reference))?;
        let s = self
            .cache
            .get(&sym)
            .cloned()
            .or_else(|| self.lib.get(&sym).ok())
            .ok_or_else(|| format!("symbol {} missing", sym))?;
        let pin = s
            .pins
            .iter()
            .find(|p| p.num == num)
            .ok_or_else(|| format!("symbol {} has no pin {}", sym, num))?;
        let (sx, sy) = xf(pin.x, pin.y, rot, x, y);
        Ok((r4(sx), r4(sy)))
    }

    fn place(
        &mut self,
        reference: &str,
        x: f64,
        y: f64,
        rot: i32,
        refpos: (f64, f64, i32, &str),
        valpos: (f64, f64, i32, &str),
        dnp: bool,
    ) -> Result<(), String> {
        let part = self
            .design
            .parts
            .iter()
            .find(|p| p.reference == reference)
            .ok_or_else(|| format!("missing part {}", reference))?;
        let lib_id = part.sym.lib_id.clone();
        let value = part.value.clone();
        let footprint = part.footprint.clone().unwrap_or_default();
        let x = snap(x);
        let y = snap(y);
        self.cache.entry(lib_id.clone()).or_insert_with(|| part.sym.clone());
        self.scene.insts.push(Inst {
            reference: reference.to_string(),
            value,
            lib_id: lib_id.clone(),
            x,
            y,
            rot,
            refpos: (refpos.0, refpos.1, refpos.2, refpos.3.to_string()),
            valpos: (valpos.0, valpos.1, valpos.2, valpos.3.to_string()),
            dnp,
            kind: InstKind::Part,
            footprint,
        });
        self.placed.insert(reference.to_string(), (x, y, rot, lib_id));
        Ok(())
    }

    fn add_power_inst(&mut self, net: &str, lib_id: &str, x: f64, y: f64, rot: i32, valpos: (f64, f64, i32, &str)) -> Result<(), String> {
        let x = snap(x);
        let y = snap(y);
        let sym = self.sym(lib_id)?;
        if sym.pins.is_empty() {
            return Err(format!("power symbol {} has no pins", lib_id));
        }
        self.pwr_count += 1;
        let reference = format!("#PWR{:03}", self.pwr_count);
        self.scene.insts.push(Inst {
            reference: reference.clone(),
            value: net.to_string(),
            lib_id: lib_id.to_string(),
            x,
            y,
            rot,
            refpos: (x, y, 0, "center".to_string()),
            valpos: (valpos.0, valpos.1, valpos.2, valpos.3.to_string()),
            dnp: false,
            kind: InstKind::Power,
            footprint: String::new(),
        });
        self.pwr_refs.insert(reference, net.to_string());
        Ok(())
    }

    fn pwr(&mut self, net: &str, x: f64, y: f64, rot: i32) -> Result<(), String> {
        let lib_id = match net {
            "GND" => "power:GND",
            "3V3" | "+3V3" => "power:+3V3",
            "VBUS" => "power:VBUS",
            other => return Err(format!("no power symbol mapping for {}", other)),
        };
        let x = snap(x);
        let y = snap(y);
        let vp = if net == "GND" {
            if rot == 0 {
                (x, y + 3.81, 0, "center")
            } else {
                (x, y - 3.81, 0, "center")
            }
        } else if rot == 0 {
            (x, y - 3.556, 0, "center")
        } else {
            (x, y + 3.556, 0, "center")
        };
        self.add_power_inst(net, lib_id, x, y, rot, vp)
    }

    fn flag(&mut self, x: f64, y: f64, rot: i32) -> Result<(), String> {
        let x = snap(x);
        let y = snap(y);
        let sym = self.sym("power:PWR_FLAG")?;
        if sym.pins.is_empty() {
            return Err("power:PWR_FLAG has no pins".to_string());
        }
        self.pwr_count += 1;
        let reference = format!("#FLG{:03}", self.pwr_count);
        self.scene.insts.push(Inst {
            reference,
            value: "PWR_FLAG".to_string(),
            lib_id: "power:PWR_FLAG".to_string(),
            x,
            y,
            rot,
            refpos: (x, y, 0, "center".to_string()),
            valpos: (x, y - 4.0, 0, "center".to_string()),
            dnp: false,
            kind: InstKind::Flag,
            footprint: String::new(),
        });
        Ok(())
    }

    fn wire(&mut self, x1: f64, y1: f64, x2: f64, y2: f64) {
        let x1 = snap(x1);
        let y1 = snap(y1);
        let x2 = snap(x2);
        let y2 = snap(y2);
        if (x1 - x2).abs() < 1e-6 && (y1 - y2).abs() < 1e-6 {
            return;
        }
        self.scene.wires.push((r4(x1), r4(y1), r4(x2), r4(y2)));
    }

    fn path(&mut self, pts: &[(f64, f64)]) {
        for w in pts.windows(2) {
            self.wire(w[0].0, w[0].1, w[1].0, w[1].1);
        }
    }

    fn lbl(&mut self, net: &str, x: f64, y: f64, rot: i32) {
        self.scene.labels.push((net.to_string(), snap(x), snap(y), rot));
    }

    fn text(&mut self, s: &str, x: f64, y: f64, size: f64, justify: &str) {
        self.scene.texts.push((s.to_string(), x, y, size, justify.to_string()));
    }

    fn box_(&mut self, x1: f64, y1: f64, x2: f64, y2: f64) {
        self.scene.rects.push((x1, y1, x2, y2));
    }

    /// Attach a short stub + power symbol / net label (or NC mark) to every pin of a placed part.
    /// Only valid for rot = 0 placements (outward vector is taken from the symbol pin angle).
    fn auto_pin(&mut self, reference: &str, num: &str) -> Result<(), String> {
        let (ox, oy, rot, lib_id) = self
            .placed
            .get(reference)
            .cloned()
            .ok_or_else(|| format!("part {} not placed", reference))?;
        let sym = self
            .cache
            .get(&lib_id)
            .cloned()
            .or_else(|| self.lib.get(&lib_id).ok())
            .ok_or_else(|| format!("symbol {} missing", lib_id))?;
        let pin = sym
            .pins
            .iter()
            .find(|p| p.num == num)
            .cloned()
            .ok_or_else(|| format!("symbol {} has no pin {}", lib_id, num))?;
        let conn = xf(pin.x, pin.y, rot, ox, oy);
        let out = crate::layout::pin_outward(&pin);
        let end = (conn.0 + out.0 * 2.54, conn.1 + out.1 * 2.54);
        match self.design.net_of_pin(reference, num).map(|n| n.name.clone()) {
            None => self.scene.ncs.push((r4(conn.0), r4(conn.1))),
            Some(net) => {
                self.wire(conn.0, conn.1, end.0, end.1);
                if let Some(plib) = power_lib_id(&net) {
                    if self.lib.get(plib).is_ok() {
                        let prot = power_rot(plib, out);
                        self.pwr(&net, end.0, end.1, prot)?;
                        return Ok(());
                    }
                }
                let lrot = if out.0 < -0.5 {
                    180
                } else if out.0 > 0.5 {
                    0
                } else if out.1 > 0.5 {
                    270
                } else {
                    90
                };
                self.lbl(&net, end.0, end.1, lrot);
            }
        }
        Ok(())
    }

    fn auto_pins(&mut self, reference: &str) -> Result<(), String> {
        let (_, _, _, lib_id) = self
            .placed
            .get(reference)
            .cloned()
            .ok_or_else(|| format!("part {} not placed", reference))?;
        let sym = self
            .cache
            .get(&lib_id)
            .cloned()
            .or_else(|| self.lib.get(&lib_id).ok())
            .ok_or_else(|| format!("symbol {} missing", lib_id))?;
        let nums: Vec<String> = sym.pins.iter().map(|p| p.num.clone()).collect();
        for n in nums {
            self.auto_pin(reference, &n)?;
        }
        Ok(())
    }

    /// Split wires at every pin connection / label / wire endpoint, then derive junctions.
    fn finish(&mut self) {
        // gather all pin connection points (instances transformed)
        let mut pin_pts: Vec<(f64, f64, String, String)> = Vec::new();
        for inst in &self.scene.insts {
            let sym = self
                .cache
                .get(&inst.lib_id)
                .cloned()
                .or_else(|| self.lib.get(&inst.lib_id).ok())
                .unwrap();
            for pin in &sym.pins {
                let (sx, sy) = xf(pin.x, pin.y, inst.rot, inst.x, inst.y);
                pin_pts.push((r4(r4(sx) * 100.0) / 100.0, r4(r4(sy) * 100.0) / 100.0, inst.reference.clone(), pin.num.clone()));
            }
        }
        let mut split: Vec<(f64, f64)> = Vec::new();
        let key100 = |v: f64| ((v * 100.0).round() / 100.0);
        for (x, y, _, _) in &pin_pts {
            split.push((*x, *y));
        }
        for (_, x, y, _) in &self.scene.labels {
            split.push((key100(*x), key100(*y)));
        }
        for (x1, y1, x2, y2) in &self.scene.wires {
            split.push((key100(*x1), key100(*y1)));
            split.push((key100(*x2), key100(*y2)));
        }
        let mut newwires = Vec::new();
        for &(x1, y1, x2, y2) in &self.scene.wires {
            if (x1 - x2).abs() < 1e-9 {
                let mut ys = vec![y1, y2];
                for (px, py) in &split {
                    if (px - x1).abs() < 1e-6 && *py > y1.min(y2) + 1e-6 && *py < y1.max(y2) - 1e-6 {
                        ys.push(*py);
                    }
                }
                ys.sort_by(|a, b| a.partial_cmp(b).unwrap());
                ys.dedup();
                for w in ys.windows(2) {
                    newwires.push((x1, w[0], x1, w[1]));
                }
            } else if (y1 - y2).abs() < 1e-9 {
                let mut xs = vec![x1, x2];
                for (px, py) in &split {
                    if (py - y1).abs() < 1e-6 && *px > x1.min(x2) + 1e-6 && *px < x1.max(x2) - 1e-6 {
                        xs.push(*px);
                    }
                }
                xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
                xs.dedup();
                for w in xs.windows(2) {
                    newwires.push((w[0], y1, w[1], y1));
                }
            } else {
                newwires.push((x1, y1, x2, y2));
            }
        }
        self.scene.wires = newwires;

        let on_seg = |px: f64, py: f64, s: (f64, f64, f64, f64)| -> bool {
            let (x1, y1, x2, y2) = s;
            if (x1 - x2).abs() < 1e-9 {
                (px - x1).abs() < 1e-6 && py >= y1.min(y2) - 1e-6 && py <= y1.max(y2) + 1e-6
            } else if (y1 - y2).abs() < 1e-9 {
                (py - y1).abs() < 1e-6 && px >= x1.min(x2) - 1e-6 && px <= x1.max(x2) + 1e-6
            } else {
                false
            }
        };
        let wires = self.scene.wires.clone();
        let mut pts: HashMap<(i64, i64), (f64, f64)> = HashMap::new();
        for &(x1, y1, x2, y2) in &wires {
            pts.insert(((x1 * 100.0).round() as i64, (y1 * 100.0).round() as i64), (key100(x1), key100(y1)));
            pts.insert(((x2 * 100.0).round() as i64, (y2 * 100.0).round() as i64), (key100(x2), key100(y2)));
        }
        for (x, y, _, _) in &pin_pts {
            pts.insert(((x * 100.0).round() as i64, (y * 100.0).round() as i64), (*x, *y));
        }
        let mut juncs: Vec<(f64, f64)> = Vec::new();
        for (p, _) in pts.iter() {
            let px = p.0 as f64 / 100.0;
            let py = p.1 as f64 / 100.0;
            let mut wset: HashSet<usize> = HashSet::new();
            for (idx, &s) in wires.iter().enumerate() {
                let ends = (key100(s.0), key100(s.1)) == (px, py) || (key100(s.2), key100(s.3)) == (px, py);
                if ends || on_seg(px, py, s) {
                    wset.insert(idx);
                }
            }
            let pins = pin_pts
                .iter()
                .filter(|(x, y, _, _)| (key100(*x), key100(*y)) == (px, py))
                .count();
            let interior = wires.iter().any(|&s| {
                on_seg(px, py, s)
                    && (key100(px), key100(py)) != (key100(s.0), key100(s.1))
                    && (key100(px), key100(py)) != (key100(s.2), key100(s.3))
            });
            if (wset.len() >= 2 && (pins >= 1 || interior || wset.len() >= 3)) || (interior && pins >= 1) {
                if wset.len() >= 3 || (pins >= 1 && !wset.is_empty() && interior) || (pins >= 1 && wset.len() >= 2) {
                    juncs.push((key100(px), key100(py)));
                }
            }
        }
        juncs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        juncs.dedup();
        self.scene.juncs = juncs;
    }
}

// =====================================================================
// 433 MHz USB-C transceiver — hand-organized 5-block A2 layout
// =====================================================================

pub fn try_433(design: &Design, lib: &SymLib) -> Option<Scene> {
    let mut sc = Scene::new("A2", 594.0, 420.0);
    sc.title = "433.92 MHz USB-C Transceiver (CC430F5137)".to_string();
    sc.date = "2026-12-18".to_string();
    sc.rev = "1.0".to_string();
    sc.comment = "Hand-organized schematic: power / USB-UART / MCU / RF / decoupling".to_string();
    sc.project = "433mhz".to_string();
    sc.root_uuid = G433_ROOT_UUID.to_string();
    let mut b = Builder::new(design, lib, sc);
    match layout_433(&mut b) {
        Ok(()) => {
            b.finish();
            Some(b.scene)
        }
        Err(_) => None,
    }
}

fn layout_433(b: &mut Builder) -> Result<(), String> {
    let l = "left";
    let r = "right";
    let c = "center";

    // ---- Block boxes & titles ----
    b.box_(22.0, 20.0, 222.0, 128.0);
    b.text("1. USB-C POWER INPUT + 3.3V LDO", 26.0, 25.0, 2.2, l);
    b.box_(232.0, 20.0, 430.0, 128.0);
    b.text("2. USB-UART BRIDGE (CH340C)", 236.0, 25.0, 2.2, l);
    b.box_(22.0, 136.0, 338.0, 336.0);
    b.text("3. MCU CORE (CC430F5137) + CLOCK / RESET / LED", 26.0, 141.0, 2.2, l);
    b.box_(346.0, 136.0, 580.0, 336.0);
    b.text("4. 433.92 MHz RF MATCHING NETWORK + ANTENNA", 350.0, 141.0, 2.2, l);
    b.box_(22.0, 342.0, 338.0, 408.0);
    b.text("5. 3V3 DECOUPLING BANK + TEST POINTS", 26.0, 347.0, 2.2, l);

    // ================= BLOCK 1: POWER =================
    b.place("J1", 50.8, 76.2, 0, (38.1, 47.0, 0, l), (38.1, 49.5, 0, l), false)?;
    b.wire(66.04, 60.96, 152.4, 60.96);
    b.wire(114.3, 60.96, 114.3, 60.96);
    b.place("C14", 114.3, 64.77, 0, (116.84, 63.5, 0, l), (116.84, 66.0, 0, l), false)?;
    b.pwr("GND", 114.3, 68.58, 0)?;
    b.flag(127.0, 60.96, 0)?;
    b.lbl("VBUS", 134.62, 60.96, 0);
    b.place("U3", 160.02, 60.96, 0, (160.02, 50.8, 0, c), (160.02, 53.34, 0, c), false)?;
    b.pwr("GND", 160.02, 68.58, 0)?;
    b.wire(167.64, 60.96, 203.2, 60.96);
    b.place("C15", 180.34, 64.77, 0, (182.88, 63.5, 0, l), (182.88, 66.0, 0, l), false)?;
    b.pwr("GND", 180.34, 68.58, 0)?;
    b.pwr("3V3", 203.2, 60.96, 0)?;
    b.wire(66.04, 66.04, 101.6, 66.04);
    b.lbl("USB_CC", 72.39, 66.04, 0);
    b.place("R1", 101.6, 69.85, 0, (104.14, 68.58, 0, l), (104.14, 71.12, 0, l), false)?;
    b.pwr("GND", 101.6, 73.66, 0)?;
    let nc = b.p("J1", "B5")?;
    b.scene.ncs.push(nc);
    b.wire(66.04, 73.66, 76.2, 73.66);
    b.lbl("USB_DM", 76.2, 73.66, 0);
    b.wire(66.04, 78.74, 76.2, 78.74);
    b.lbl("USB_DP", 76.2, 78.74, 0);
    b.wire(43.18, 99.06, 43.18, 104.14);
    b.wire(43.18, 104.14, 50.8, 104.14);
    b.wire(50.8, 99.06, 50.8, 104.14);
    b.pwr("GND", 50.8, 104.14, 0)?;
    b.text("J1: USB-C plug, Molex 105444, straddle-mount", 38.0, 40.0, 1.5, l);
    b.text("R1=5.1k CC pulldown -> requests 5V from USB-C host", 38.0, 112.0, 1.4, l);
    b.text("U3: MCP1703A-3302E 3.3V LDO; C14/C15 = 1uF in/out", 38.0, 116.0, 1.4, l);

    // ================= BLOCK 2: USB-UART =================
    b.place("U2", 330.2, 76.2, 0, (322.58, 52.07, 0, l), (322.58, 54.61, 0, l), false)?;
    b.wire(320.04, 73.66, 307.34, 73.66);
    b.lbl("USB_DP", 307.34, 73.66, 180);
    b.wire(320.04, 76.2, 307.34, 76.2);
    b.lbl("USB_DM", 307.34, 76.2, 180);
    b.wire(340.36, 66.04, 353.06, 66.04);
    b.lbl("MCU_RXD", 353.06, 66.04, 0);
    b.wire(340.36, 68.58, 353.06, 68.58);
    b.lbl("MCU_TXD", 353.06, 68.58, 0);
    b.wire(340.36, 83.82, 353.06, 83.82);
    b.lbl("DTR_N", 353.06, 83.82, 0);
    b.wire(340.36, 86.36, 353.06, 86.36);
    b.lbl("RST", 353.06, 86.36, 0);
    b.pwr("GND", 330.2, 91.44, 0)?;
    b.place("R8", 292.1, 60.96, 270, (292.1, 58.42, 0, c), (292.1, 63.5, 0, c), false)?;
    b.wire(285.75, 60.96, 288.29, 60.96);
    b.pwr("3V3", 285.75, 60.96, 0)?;
    b.wire(295.91, 60.96, 330.2, 60.96);
    b.place("C13", 313.69, 64.77, 0, (311.15, 63.5, 0, r), (311.15, 66.04, 0, r), false)?;
    b.pwr("GND", 313.69, 68.58, 0)?;
    b.lbl("USB_3V3", 302.26, 60.96, 0);
    for pn in ["15", "7", "8", "9", "10", "11", "12"] {
        let nc = b.p("U2", pn)?;
        b.scene.ncs.push(nc);
    }
    b.text("U2: CH340C (SOIC-16), 3.3V mode: VCC & V3 tied to USB_3V3 via R8 0R", 236.0, 112.0, 1.4, l);
    b.text("R8=0R; C13=100nF decoupling on USB_3V3", 236.0, 116.0, 1.4, l);

    // ================= BLOCK 3: MCU =================
    b.place("U1", 170.18, 228.6, 0, (132.08, 187.96, 0, l), (132.08, 190.5, 0, l), false)?;
    let p9 = b.p("U1", "7")?;
    b.path(&[p9, (162.56, 180.34), (137.16, 180.34)]);
    b.place("C9", 137.16, 176.53, 180, (130.81, 175.26, 0, r), (130.81, 177.8, 0, r), false)?;
    b.pwr("GND", 137.16, 172.72, 180)?;
    b.lbl("VCORE", 153.67, 180.34, 0);
    b.flag(149.86, 180.34, 0)?;
    for x in [165.1, 170.18, 172.72, 175.26] {
        b.wire(x, 193.04, x, 185.42);
    }
    b.wire(167.64, 193.04, 167.64, 190.5);
    b.pwr("GND", 167.64, 190.5, 180)?;
    b.wire(165.1, 185.42, 175.26, 185.42);
    b.wire(170.18, 185.42, 170.18, 180.34);
    b.pwr("3V3", 170.18, 180.34, 0)?;
    b.wire(167.64, 264.16, 167.64, 269.24);
    b.wire(170.18, 264.16, 170.18, 269.24);
    b.wire(167.64, 269.24, 170.18, 269.24);
    b.pwr("GND", 167.64, 269.24, 0)?;
    // RST circuit
    let _p40 = b.p("U1", "40")?;
    b.wire(154.94, 203.2, 101.6, 203.2);
    b.place("R3", 119.38, 199.39, 180, (124.46, 196.85, 0, l), (124.46, 201.93, 0, l), false)?;
    b.pwr("3V3", 119.38, 195.58, 0)?;
    b.place("C10", 109.22, 207.01, 0, (111.76, 205.74, 0, l), (111.76, 208.28, 0, l), false)?;
    b.pwr("GND", 109.22, 210.82, 0)?;
    b.place("TP1", 101.6, 203.2, 0, (101.6, 194.31, 0, c), (101.6, 196.85, 0, c), false)?;
    b.lbl("RST", 143.51, 203.2, 0);
    // TEST / auto-reset circuit
    b.wire(154.94, 220.98, 104.14, 220.98);
    b.wire(104.14, 220.98, 104.14, 231.14);
    b.wire(104.14, 220.98, 96.52, 220.98);
    b.wire(96.52, 220.98, 96.52, 220.98);
    b.place("TP2", 96.52, 220.98, 0, (96.52, 212.09, 0, c), (96.52, 214.63, 0, c), false)?;
    b.place("R7", 119.38, 217.17, 180, (124.46, 214.63, 0, l), (124.46, 219.71, 0, l), false)?;
    b.pwr("3V3", 119.38, 213.36, 0)?;
    b.lbl("TEST", 134.62, 220.98, 0);
    b.place("Q1", 101.6, 236.22, 0, (106.68, 234.95, 0, l), (106.68, 237.49, 0, l), false)?;
    b.pwr("GND", 104.14, 241.3, 0)?;
    b.wire(96.52, 236.22, 82.55, 236.22);
    b.lbl("TBASE", 88.9, 236.22, 0);
    b.place("R5", 78.74, 236.22, 90, (78.74, 233.68, 0, c), (78.74, 238.76, 0, c), false)?;
    b.wire(74.93, 236.22, 57.15, 236.22);
    b.place("R6", 64.77, 232.41, 180, (69.85, 229.87, 0, l), (69.85, 234.95, 0, l), false)?;
    b.pwr("3V3", 64.77, 228.6, 0)?;
    b.lbl("DTR_N", 57.15, 236.22, 180);
    b.text("Auto-reset: DTR_N->R5->Q1 base; TEST pulled up by R7; RST driven by U2 RTS", 34.0, 171.0, 1.4, l);
    // crystal
    b.place("Y1", 96.52, 284.48, 0, (96.52, 275.59, 0, c), (96.52, 278.13, 0, c), false)?;
    let p26 = b.p("U1", "26")?;
    let p25 = b.p("U1", "25")?;
    b.path(&[p26, (114.3, 256.54), (114.3, 284.48), (100.33, 284.48)]);
    b.place("C12", 106.68, 288.29, 0, (109.22, 287.02, 0, l), (109.22, 289.56, 0, l), false)?;
    b.pwr("GND", 106.68, 292.1, 0)?;
    b.lbl("XTAL_OUT", 139.7, 256.54, 0);
    b.path(&[p25, (139.7, 259.08), (139.7, 297.18), (78.74, 297.18), (78.74, 284.48), (92.71, 284.48)]);
    b.place("C11", 86.36, 288.29, 0, (80.01, 287.02, 0, r), (80.01, 289.56, 0, r), false)?;
    b.pwr("GND", 86.36, 292.1, 0)?;
    b.lbl("XTAL_IN", 146.05, 259.08, 0);
    b.wire(96.52, 289.56, 96.52, 294.64);
    b.pwr("GND", 96.52, 294.64, 0)?;
    b.text("Y1: 26 MHz crystal; C11/C12=27pF load caps", 34.0, 305.0, 1.4, l);
    // LED
    let _p13 = b.p("U1", "13")?;
    b.wire(185.42, 210.82, 199.39, 210.82);
    b.place("R4", 203.2, 210.82, 90, (203.2, 208.28, 0, c), (203.2, 213.36, 0, c), false)?;
    b.wire(207.01, 210.82, 215.9, 210.82);
    b.place("D1", 219.71, 210.82, 180, (219.71, 206.35, 0, c), (219.71, 215.29, 0, c), false)?;
    b.wire(223.52, 210.82, 231.14, 210.82);
    b.wire(231.14, 210.82, 231.14, 215.9);
    b.pwr("GND", 231.14, 215.9, 0)?;
    b.lbl("LED_DRV", 190.5, 210.82, 0);
    b.lbl("LED_A", 212.09, 210.82, 0);
    b.text("D1: status LED (P1.0 high = ON)", 191.0, 195.0, 1.4, l);
    // RBIAS
    b.wire(185.42, 256.54, 200.66, 256.54);
    b.place("R2", 200.66, 260.35, 0, (203.2, 259.08, 0, l), (203.2, 261.62, 0, l), false)?;
    b.pwr("GND", 200.66, 264.16, 0)?;
    b.lbl("RBIAS", 193.04, 256.54, 0);
    // UART labels
    b.wire(185.42, 226.06, 195.58, 226.06);
    b.lbl("MCU_TXD", 195.58, 226.06, 0);
    b.wire(185.42, 223.52, 195.58, 223.52);
    b.lbl("MCU_RXD", 195.58, 223.52, 0);
    // RF pin labels
    b.wire(185.42, 203.2, 198.12, 203.2);
    b.lbl("RF_P_IN", 198.12, 203.2, 0);
    b.wire(185.42, 205.74, 198.12, 205.74);
    b.lbl("RF_N_IN", 198.12, 205.74, 0);
    for pn in [
        "35", "36", "37", "38", "21", "20", "19", "18", "17", "16", "15", "14", "44", "43",
        "12", "11", "10", "9", "4", "3", "2", "1", "48", "47", "46", "24", "23",
    ] {
        let nc = b.p("U1", pn)?;
        b.scene.ncs.push(nc);
    }

    // ================= BLOCK 4: RF =================
    b.lbl("RF_P_IN", 360.68, 210.0, 0);
    b.wire(360.68, 210.0, 372.11, 210.0);
    b.place("L1", 375.92, 210.0, 90, (375.92, 207.46, 0, c), (375.92, 212.54, 0, c), false)?;
    b.lbl("RF_N_IN", 360.68, 250.0, 0);
    b.wire(360.68, 250.0, 372.11, 250.0);
    b.place("L2", 375.92, 250.0, 90, (375.92, 252.54, 0, c), (375.92, 257.62, 0, c), false)?;
    b.wire(379.73, 210.0, 400.05, 210.0);
    b.place("C17", 403.86, 210.0, 90, (403.86, 207.46, 0, c), (403.86, 212.54, 0, c), false)?;
    b.lbl("RF_P_B", 388.62, 210.0, 0);
    b.wire(386.08, 210.0, 386.08, 226.19);
    b.place("C16", 386.08, 230.0, 180, (383.54, 228.73, 0, r), (383.54, 231.27, 0, r), false)?;
    b.wire(386.08, 233.81, 386.08, 250.0);
    b.wire(379.73, 250.0, 411.48, 250.0);
    b.lbl("RF_N_A", 390.83, 250.0, 0);
    b.wire(398.78, 250.0, 398.78, 255.27);
    b.place("C18", 398.78, 259.08, 0, (401.32, 257.81, 0, l), (401.32, 260.35, 0, l), false)?;
    b.pwr("GND", 398.78, 262.89, 0)?;
    b.wire(393.7, 210.0, 393.7, 219.71);
    b.place("L3", 393.7, 223.52, 0, (396.24, 222.25, 0, l), (396.24, 224.79, 0, l), false)?;
    b.wire(393.7, 227.33, 393.7, 232.41);
    b.lbl("RF_L3", 393.7, 229.87, 90);
    b.place("C19", 393.7, 236.22, 0, (396.24, 234.95, 0, l), (396.24, 237.49, 0, l), false)?;
    b.pwr("GND", 393.7, 240.03, 0)?;
    b.place("L4", 411.48, 226.19, 180, (414.02, 224.92, 0, l), (414.02, 227.46, 0, l), false)?;
    b.wire(411.48, 230.0, 411.48, 250.0);
    b.wire(411.48, 222.38, 411.48, 210.0);
    b.wire(407.67, 210.0, 421.64, 210.0);
    b.lbl("RF_C", 415.29, 210.0, 0);
    b.place("C20", 425.45, 210.0, 90, (425.45, 207.46, 0, c), (425.45, 212.54, 0, c), false)?;
    b.lbl("RF_C2", 434.34, 210.0, 0);
    b.wire(429.26, 210.0, 440.69, 210.0);
    b.place("L5", 444.5, 210.0, 90, (444.5, 207.46, 0, c), (444.5, 212.54, 0, c), false)?;
    b.wire(448.31, 210.0, 466.09, 210.0);
    b.lbl("RF_D", 453.39, 210.0, 0);
    b.wire(457.2, 210.0, 457.2, 214.63);
    b.place("C21", 457.2, 218.44, 0, (459.74, 217.17, 0, l), (459.74, 219.71, 0, l), false)?;
    b.pwr("GND", 457.2, 222.25, 0)?;
    b.place("L6", 469.9, 210.0, 90, (469.9, 207.46, 0, c), (469.9, 212.54, 0, c), false)?;
    b.wire(473.71, 210.0, 483.87, 210.0);
    b.lbl("RF_E", 478.79, 210.0, 0);
    b.place("C22", 487.68, 210.0, 90, (487.68, 207.46, 0, c), (487.68, 212.54, 0, c), false)?;
    b.wire(491.49, 210.0, 530.86, 210.0);
    b.lbl("ANT", 506.73, 210.0, 0);
    b.wire(500.38, 210.0, 500.38, 217.17);
    b.place("L7", 500.38, 220.98, 0, (502.92, 219.71, 0, l), (502.92, 222.25, 0, l), true)?;
    b.pwr("GND", 500.38, 224.79, 0)?;
    b.place("ANT1", 535.94, 210.0, 180, (535.94, 203.2, 0, c), (535.94, 216.0, 0, c), false)?;
    b.text("ANT1: 17.3 cm (lambda/4) wire as internal helix (15T, ~4 mm OD); L7 TBD = DNP (optional match)", 350.0, 302.0, 1.5, l);
    b.text("Topology: L1/L2 input series, C16 shunt, C17/L4/L3/C19 + C20/L5/C21/L6/C22 match", 350.0, 308.0, 1.5, l);
    b.text("Values: L1/L2 16nH, L3/L4 27nH, L5 47nH, L6 51nH, C16 2.7pF, C17/C18 3.9pF,", 350.0, 314.0, 1.5, l);
    b.text("C19/C20/C22 220pF, C21 4.7pF", 350.0, 320.0, 1.5, l);

    // ================= BLOCK 5: DECOUPLING + TP =================
    let busy = 373.38;
    b.pwr("3V3", 33.02, busy, 0)?;
    let mut prev = 33.02;
    for i in 0..8 {
        let reference = format!("C{}", i + 1);
        let x = 40.64 + i as f64 * 15.24;
        b.wire(prev, busy, x, busy);
        prev = x;
        b.place(
            &reference,
            x,
            busy + 3.81,
            0,
            (x + 1.27, busy + 2.54, 0, l),
            (x + 1.27, busy + 5.08, 0, l),
            false,
        )?;
        b.pwr("GND", x, busy + 7.62, 0)?;
    }
    b.place("TP3", 213.36, busy, 0, (213.36, busy - 10.16, 0, c), (213.36, busy - 7.62, 0, c), false)?;
    b.wire(213.36, busy, 223.52, busy);
    b.pwr("3V3", 223.52, busy, 0)?;
    b.place("TP4", 238.76, busy, 0, (238.76, busy - 10.16, 0, c), (238.76, busy - 7.62, 0, c), false)?;
    b.wire(238.76, busy, 247.65, busy);
    b.pwr("GND", 247.65, busy, 0)?;
    b.flag(243.84, busy, 0)?;
    b.text("Place C1-C8 close to U1 VCC/AVCC/VSS pins", 34.0, 399.0, 1.3, l);
    Ok(())
}

// =====================================================================
// CC1101 + CH552G USB-C transceiver — hand-organized 5-block A2 layout
// =====================================================================

pub fn try_cc1101(design: &Design, lib: &SymLib) -> Option<Scene> {
    let is_cc1101 = design
        .parts
        .iter()
        .any(|p| p.reference == "U1" && p.sym.lib_id == "Custom:CC1101");
    if !is_cc1101 {
        return None;
    }
    let mut sc = Scene::new("A2", 594.0, 420.0);
    sc.title = "433.92 MHz USB-C Transceiver (CC1101 + CH552G)".to_string();
    sc.date = today_utc();
    sc.rev = "1.0".to_string();
    sc.comment = "Hand-organized schematic: power / USB MCU / CC1101 core / RF match / decoupling".to_string();
    sc.project = "433mhz-cc1101".to_string();
    sc.root_uuid = "7a1d4330-0002-4a11-9433-000000000002".to_string();
    let mut b = Builder::new(design, lib, sc);
    match layout_cc1101(&mut b) {
        Ok(()) => {
            b.finish();
            Some(b.scene)
        }
        Err(_) => None,
    }
}

fn layout_cc1101(b: &mut Builder) -> Result<(), String> {
    let l = "left";
    let r = "right";
    let c = "center";
    let place = |b: &mut Builder, r_: &str, x: f64, y: f64| -> Result<(), String> {
        let (rx, ry) = if matches!(r_, "D1") {
            (x, y - 9.0)
        } else if r_.starts_with("TP") || r_.starts_with("ANT") {
            (x, y - 6.0)
        } else {
            (x + 2.6, y - 1.5)
        };
        let (vx, vy) = if matches!(r_, "D1") {
            (x, y - 6.5)
        } else if r_.starts_with("TP") || r_.starts_with("ANT") {
            (x, y + 6.5)
        } else {
            (x + 2.6, y + 1.5)
        };
        b.place(r_, x, y, 0, (rx, ry, 0, l), (vx, vy, 0, l), false)
    };

    // ---- Block boxes & titles ----
    b.box_(18.0, 18.0, 185.0, 132.0);
    b.text("1. USB-C PLUG + 5V/3.3V LDO", 22.0, 23.0, 2.2, l);
    b.box_(192.0, 18.0, 397.0, 132.0);
    b.text("2. CH552G USB MCU + LED + TEST POINT", 196.0, 23.0, 2.2, l);
    b.box_(192.0, 140.0, 397.0, 336.0);
    b.text("3. CC1101 RF CORE + 26 MHz CRYSTAL / RBIAS", 196.0, 145.0, 2.2, l);
    b.box_(405.0, 140.0, 582.0, 334.0);
    b.text("4. 433.92 MHz RF MATCHING + ANTENNA", 409.0, 145.0, 2.2, l);
    b.box_(18.0, 342.0, 338.0, 408.0);
    b.text("5. 3V3 DECOUPLING + TEST POINTS + POWER FLAGS", 22.0, 347.0, 2.2, l);

    // ================= BLOCK 1: POWER =================
    b.place("J1", 58.0, 82.0, 0, (58.0, 47.0, 0, c), (58.0, 50.0, 0, c), false)?;
    b.auto_pins("J1")?;
    b.place("U3", 128.0, 60.0, 0, (128.0, 45.0, 0, c), (128.0, 48.0, 0, c), false)?;
    b.auto_pins("U3")?;
    place(b, "R1", 95.0, 45.0)?;
    b.auto_pins("R1")?;
    place(b, "C14", 110.0, 108.0)?;
    b.auto_pins("C14")?;
    place(b, "C15", 145.0, 108.0)?;
    b.auto_pins("C15")?;
    b.text("J1: Hanxia HX TYPE C-M 24P RA-QCHT (LCSC C55200594) USB-C male plug", 22.0, 113.0, 1.4, l);
    b.text("R1=5.1k CC1 pulldown -> 5V request; U3=MCP1703A-3302E; C14/C15=1uF", 22.0, 118.0, 1.4, l);
    b.text("VBUS/3V3/GND nets use power symbols; unused plug pins are no-connect", 22.0, 123.0, 1.4, l);

    // ================= BLOCK 2: CH552G MCU =================
    b.place("U2", 280.0, 68.0, 0, (280.0, 48.0, 0, c), (280.0, 51.0, 0, c), false)?;
    b.auto_pins("U2")?;
    for (r_, x, y) in [
        ("R4", 210.0, 60.0),
        ("R5", 210.0, 88.0),
        ("R6", 230.0, 60.0),
        ("R7", 230.0, 88.0),
        ("R8", 250.0, 60.0),
        ("R9", 250.0, 88.0),
        ("C16", 215.0, 116.0),
        ("C17", 245.0, 116.0),
        ("C18", 275.0, 116.0),
        ("R3", 330.0, 92.0),
    ] {
        place(b, r_, x, y)?;
        b.auto_pins(r_)?;
    }
    b.place("D1", 338.0, 58.0, 0, (338.0, 47.0, 0, c), (338.0, 50.5, 0, c), false)?;
    b.auto_pins("D1")?;
    b.place("TP1", 370.0, 62.0, 0, (370.0, 54.0, 0, c), (370.0, 68.0, 0, c), false)?;
    b.auto_pins("TP1")?;
    b.text("U2: CH552G SOIC-16; R4/R6/R8=1k SPI series, R5/R7/R9=2k pulldowns", 196.0, 122.0, 1.4, l);
    b.text("D1 status LED via R3=1k from VBUS; C16/C17/C18 decouple VBUS/CH552_V33", 196.0, 127.0, 1.4, l);

    // ================= BLOCK 3: CC1101 CORE =================
    b.place("U1", 290.0, 238.0, 0, (290.0, 203.0, 0, c), (290.0, 206.0, 0, c), false)?;
    b.auto_pins("U1")?;
    b.place("Y1", 352.0, 205.0, 0, (352.0, 189.0, 0, c), (352.0, 192.0, 0, c), false)?;
    b.auto_pins("Y1")?;
    place(b, "C8", 322.0, 274.0)?;
    b.auto_pins("C8")?;
    place(b, "C9", 375.0, 274.0)?;
    b.auto_pins("C9")?;
    place(b, "R2", 348.0, 282.0)?;
    b.auto_pins("R2")?;
    place(b, "C7", 232.0, 300.0)?;
    b.auto_pins("C7")?;
    b.text("U1: CC1101RGPR VQFN-20; SPI + GDO0/GDO2 to CH552G via net labels", 196.0, 318.0, 1.4, l);
    b.text("Y1: 26 MHz 15pF crystal, C8/C9=27pF; R2=56k RBIAS; C7=100nF DCOUPL", 196.0, 323.0, 1.4, l);

    // ================= BLOCK 4: RF MATCH =================
    for (r_, x, y) in [
        ("L1", 430.0, 176.0),
        ("L2", 430.0, 207.0),
        ("L3", 430.0, 238.0),
        ("L4", 430.0, 269.0),
        ("L5", 430.0, 300.0),
        ("C1", 470.0, 176.0),
        ("C2", 470.0, 207.0),
        ("C3", 470.0, 238.0),
        ("C4", 470.0, 269.0),
        ("C5", 470.0, 300.0),
        ("C6", 510.0, 176.0),
    ] {
        place(b, r_, x, y)?;
        b.auto_pins(r_)?;
    }
    b.place("ANT1", 538.0, 225.0, 0, (538.0, 214.0, 0, c), (538.0, 234.0, 0, c), false)?;
    b.auto_pins("ANT1")?;
    b.text("TI SWRS061I Fig.10/Table21: L1/L2 27nH, L3 22nH, L4 27nH; L5 TBD DNP", 409.0, 321.0, 1.3, l);
    b.text("C1/C2 3.9pF, C3/C6 220pF, C4 8.2pF, C5 5.6pF; ANT1 = internal helix", 409.0, 326.0, 1.3, l);

    // ================= BLOCK 5: DECOUPLING + TP + FLAGS =================
    for (r_, x, y) in [
        ("C10", 55.0, 378.0),
        ("C11", 85.0, 378.0),
        ("C12", 115.0, 378.0),
        ("C13", 145.0, 378.0),
    ] {
        place(b, r_, x, y)?;
        b.auto_pins(r_)?;
    }
    b.place("TP2", 205.0, 380.0, 0, (205.0, 372.0, 0, c), (205.0, 386.0, 0, c), false)?;
    b.auto_pins("TP2")?;
    b.place("TP3", 240.0, 380.0, 0, (240.0, 372.0, 0, c), (240.0, 386.0, 0, c), false)?;
    b.auto_pins("TP3")?;
    for (idx, net) in ["VBUS", "GND", "3V3"].iter().enumerate() {
        let x = 280.0 + idx as f64 * 20.0;
        let y = 372.0;
        b.flag(x, y, 0)?;
        b.wire(x, y, x, y + 3.81);
        b.lbl(net, x, y + 3.81, 270);
    }
    b.text("Place C10-C13 close to U1/U2 supply pins; TP2=3V3, TP3=GND", 22.0, 404.0, 1.3, l);
    Ok(())
}

// =====================================================================
// Generic label-based readable layout (all other designs)
// =====================================================================

fn power_lib_id(net: &str) -> Option<&'static str> {
    match net {
        "GND" => Some("power:GND"),
        "3V3" | "+3V3" | "3.3V" => Some("power:+3V3"),
        "VBUS" => Some("power:VBUS"),
        "5V" | "+5V" => Some("power:+5V"),
        "VCC" => Some("power:VCC"),
        "VDD" => Some("power:VDD"),
        "VSS" => Some("power:VSS"),
        "+12V" | "12V" => Some("power:+12V"),
        _ => None,
    }
}

/// Resolve a net name to a power symbol that actually exists in the symbol library.
fn power_lib_for(net: &str, lib: &SymLib) -> Option<String> {
    if let Some(p) = power_lib_id(net) {
        if lib.get(p).is_ok() {
            return Some(p.to_string());
        }
    }
    let bare = net.trim_start_matches('+');
    for cand in [format!("power:{}", net), format!("power:+{}", bare)] {
        if lib.get(&cand).is_ok() {
            return Some(cand);
        }
    }
    None
}

fn power_vp(plib: &str, end: (f64, f64), rot: i32) -> (f64, f64) {
    // Value offset in the symbol's own frame: ground symbols put it below the pin,
    // supply arrows above it; rotate that offset together with the symbol.
    let ly = if plib == "power:GND" { -4.445 } else { 4.445 };
    xf(0.0, ly, rot, end.0, end.1)
}

#[derive(Clone)]
enum PinAtt {
    Nc {
        cx: f64,
        cy: f64,
    },
    Pwr {
        cx: f64,
        cy: f64,
        ex: f64,
        ey: f64,
        lib_id: String,
        rot: i32,
        vx: f64,
        vy: f64,
        net: String,
    },
    Label {
        cx: f64,
        cy: f64,
        ex: f64,
        ey: f64,
        rot: i32,
        net: String,
    },
}

/// One part together with the sheet-space footprint of its symbol, stubs,
/// power symbols / net labels and its reference/value texts.
#[derive(Clone)]
struct Cell {
    part: usize,
    gx0: f64,
    gy0: f64,
    rp: (f64, f64),
    vp: (f64, f64),
    atts: Vec<PinAtt>,
    w: f64,
    h: f64,
}

fn inc(b: &mut (f64, f64, f64, f64), x0: f64, y0: f64, x1: f64, y1: f64) {
    b.0 = b.0.min(x0);
    b.1 = b.1.min(y0);
    b.2 = b.2.max(x1);
    b.3 = b.3.max(y1);
}

fn build_cell(design: &Design, lib: &SymLib, pi: usize) -> Cell {
    let part = &design.parts[pi];
    let (mnx, mxx, mny, mxy) = crate::layout::symbol_extent(&part.sym);
    // sheet-space bbox relative to part origin: (min_x, min_y, max_x, max_y)
    let mut bb = (mnx - 0.4, -mxy - 0.4, mxx + 0.4, -mny + 0.4);
    let mut atts = Vec::new();
    for pin in &part.sym.pins {
        let conn = (pin.x, -pin.y);
        let out_v = crate::layout::pin_outward(pin);
        let end = (conn.0 + out_v.0 * 2.54, conn.1 + out_v.1 * 2.54);
        inc(&mut bb, conn.0 - 0.5, conn.1 - 0.5, conn.0 + 0.5, conn.1 + 0.5);
        match design.net_of_pin(&part.reference, &pin.num) {
            None => {
                inc(&mut bb, conn.0 - 1.0, conn.1 - 1.0, conn.0 + 1.0, conn.1 + 1.0);
                atts.push(PinAtt::Nc { cx: conn.0, cy: conn.1 });
            }
            Some(net) => {
                let netname = net.name.clone();
                if let Some(plib) = power_lib_for(&netname, lib) {
                    if let Ok(psym) = lib.get(&plib) {
                        let prot = power_rot(&plib, out_v);
                        let (p0, p1, p2, p3) = crate::layout::symbol_extent(&psym);
                        for (lx, ly) in [(p0, p2), (p0, p3), (p1, p2), (p1, p3)] {
                            let (x, y) = xf(lx, ly, prot, end.0, end.1);
                            inc(&mut bb, x - 0.5, y - 0.5, x + 0.5, y + 0.5);
                        }
                        let (vx, vy) = power_vp(&plib, end, prot);
                        let tw = netname.chars().count() as f64 * 0.95 + 0.6;
                        inc(&mut bb, vx - tw / 2.0, vy - 1.1, vx + tw / 2.0, vy + 1.1);
                        atts.push(PinAtt::Pwr {
                            cx: conn.0,
                            cy: conn.1,
                            ex: end.0,
                            ey: end.1,
                            lib_id: plib,
                            rot: prot,
                            vx,
                            vy,
                            net: netname,
                        });
                        continue;
                    }
                }
                let lrot = if out_v.0 < -0.5 {
                    180
                } else if out_v.0 > 0.5 {
                    0
                } else if out_v.1 > 0.5 {
                    270
                } else {
                    90
                };
                let lw = netname.chars().count() as f64 * 0.95 + 0.6;
                match lrot {
                    180 => inc(&mut bb, end.0 - lw, end.1 - 1.5, end.0 + 0.4, end.1 + 1.5),
                    0 => inc(&mut bb, end.0 - 0.4, end.1 - 1.5, end.0 + lw, end.1 + 1.5),
                    90 => inc(&mut bb, end.0 - 1.5, end.1 - lw, end.0 + 1.5, end.1 + 0.4),
                    _ => inc(&mut bb, end.0 - 1.5, end.1 - 0.4, end.0 + 1.5, end.1 + lw),
                }
                atts.push(PinAtt::Label {
                    cx: conn.0,
                    cy: conn.1,
                    ex: end.0,
                    ey: end.1,
                    rot: lrot,
                    net: netname,
                });
            }
        }
    }
    // reference above, value below the pin/label bbox
    let ref_w = part.reference.chars().count() as f64 * 0.95 + 0.6;
    let val_w = part.value.chars().count() as f64 * 0.95 + 0.6;
    let field_w = ref_w.max(val_w);
    let rp = (bb.0, bb.1 - 1.5);
    let vp = (bb.0, bb.3 + 1.5);
    let raw = (bb.0, bb.1 - 2.4, bb.2.max(bb.0 + field_w), bb.3 + 2.4);
    let g = 1.27;
    let gx0 = (raw.0 / g).floor() * g;
    let gy0 = (raw.1 / g).floor() * g;
    let gx1 = (raw.2 / g).ceil() * g;
    let gy1 = (raw.3 / g).ceil() * g;
    Cell {
        part: pi,
        gx0,
        gy0,
        rp,
        vp,
        atts,
        w: gx1 - gx0,
        h: gy1 - gy0,
    }
}

const CELL_GAP: f64 = 2.54;
const BLOCK_PAD: f64 = 3.81;
const BLOCK_TITLE_H: f64 = 6.35;
const BLOCK_GAP: f64 = 5.08;
const SHEET_MX: f64 = 15.24;
const SHEET_MY: f64 = 20.32;
const SHEET_BOTTOM: f64 = 60.96;

enum BlockKind {
    Parts(Vec<Cell>),
    Flags(Vec<String>),
}

struct Block {
    title: String,
    kind: BlockKind,
    pos: Vec<(f64, f64)>,
    w: f64,
    h: f64,
}

fn finish_block(title: String, kind: BlockKind, sizes: Vec<(f64, f64)>) -> Block {
    let max_cell_w = sizes.iter().map(|s| s.0).fold(0.0f64, f64::max);
    let area: f64 = sizes.iter().map(|s| s.0 * s.1).sum();
    // aim for roughly 2:1 rows inside each block
    let target = (area * 2.0).sqrt().max(max_cell_w).max(12.7);
    let mut x = 0.0;
    let mut y = 0.0;
    let mut row_h = 0.0f64;
    let mut cw = 0.0f64;
    let mut pos = Vec::with_capacity(sizes.len());
    for &(w, h) in &sizes {
        if x > 0.0 && x + w > target + 1e-6 {
            x = 0.0;
            y += row_h + CELL_GAP;
            row_h = 0.0;
        }
        pos.push((x, y));
        x += w + CELL_GAP;
        cw = cw.max(x - CELL_GAP);
        row_h = row_h.max(h);
    }
    let ch = if sizes.is_empty() { 0.0 } else { y + row_h };
    let title_w = title.chars().count() as f64 * 1.15 + 2.0 * BLOCK_PAD + 2.0;
    let g = 1.27;
    let w = (((cw + 2.0 * BLOCK_PAD).max(title_w)) / g).ceil() * g;
    let h = ((BLOCK_TITLE_H + ch + BLOCK_PAD) / g).ceil() * g;
    Block {
        title,
        kind,
        pos,
        w,
        h,
    }
}

/// Shelf-pack blocks into rows no wider than target_w. Returns positions stored from (0,0),
/// overall width and height (relative to the packing origin).
fn pack_blocks_w(blocks: &[Block], target_w: f64) -> (Vec<(f64, f64)>, f64, f64) {
    let mut x = 0.0;
    let mut y = 0.0;
    let mut row_h = 0.0f64;
    let mut max_w = 0.0f64;
    let mut pos = Vec::with_capacity(blocks.len());
    for b in blocks {
        if x > 0.0 && x + b.w > target_w + 1e-6 {
            x = 0.0;
            y += row_h + BLOCK_GAP;
            row_h = 0.0;
        }
        pos.push((x, y));
        x += b.w + BLOCK_GAP;
        max_w = max_w.max(x - BLOCK_GAP);
        row_h = row_h.max(b.h);
    }
    (pos, max_w, y + row_h)
}

fn pack_blocks(blocks: &[Block], pw: f64, ph: f64) -> Option<(Vec<(f64, f64)>, f64, f64)> {
    let uw = pw - 2.0 * SHEET_MX;
    let uh = ph - SHEET_MY - SHEET_BOTTOM;
    if uw <= 0.0 || uh <= 0.0 {
        return None;
    }
    let (rel, max_w, total_h) = pack_blocks_w(blocks, uw);
    if max_w <= uw + 1e-6 && total_h <= uh + 1e-6 {
        let pos = rel
            .into_iter()
            .map(|(x, y)| (SHEET_MX + x, SHEET_MY + y))
            .collect();
        Some((pos, max_w, total_h))
    } else {
        None
    }
}

fn trunc_val(v: &str) -> String {
    let s: String = v.chars().take(22).collect();
    if v.chars().count() > 22 {
        format!("{}...", s)
    } else {
        s
    }
}

pub fn generic(design: &Design, lib: &SymLib) -> Result<Scene, String> {
    let n = design.parts.len();

    // classify nets: supply rails become power symbols, everything else wires parts together
    let mut is_power = vec![false; design.nets.len()];
    let mut power_net_names: Vec<String> = Vec::new();
    for (ni, net) in design.nets.iter().enumerate() {
        if power_lib_for(&net.name, lib).is_some() {
            is_power[ni] = true;
            let has_power_out = net.pins.iter().any(|(r, p)| {
                design
                    .part(r)
                    .and_then(|part| part.sym.pins.iter().find(|x| &x.num == p))
                    .map(|pin| pin.ptype == "power_out")
                    .unwrap_or(false)
            });
            if !has_power_out && !power_net_names.contains(&net.name) {
                power_net_names.push(net.name.clone());
            }
        }
    }

    // signal connectivity between parts
    let mut adj = vec![vec![0usize; n]; n];
    for (ni, net) in design.nets.iter().enumerate() {
        if is_power[ni] {
            continue;
        }
        let mut idx: Vec<usize> = Vec::new();
        for (r, _) in &net.pins {
            if let Some(i) = design.parts.iter().position(|p| &p.reference == r) {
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
    let deg = |i: usize| adj[i].iter().sum::<usize>();

    // ---- functional block grouping ------------------------------------
    let pin_count = |i: usize| design.parts[i].sym.pins.len();
    // IC-like parts (>= 5 pins) anchor functional blocks; if none, the best-connected part does
    let mut hubs: Vec<usize> = (0..n).filter(|&i| pin_count(i) >= 5).collect();
    if hubs.is_empty() {
        if let Some(h) = (0..n)
            .filter(|&i| deg(i) > 0)
            .max_by_key(|&i| (deg(i), pin_count(i)))
        {
            hubs.push(h);
        }
    }
    hubs.sort_by(|&a, &b| design.parts[a].reference.cmp(&design.parts[b].reference));
    let mut owner: Vec<Option<usize>> = vec![None; n];
    for &h in &hubs {
        owner[h] = Some(h);
    }
    // assign non-hub parts: direct hub links first, then propagate along passive chains
    for _ in 0..n {
        let mut changed = false;
        for i in 0..n {
            if owner[i].is_some() {
                continue;
            }
            let mut scores: Vec<(usize, usize)> = Vec::new(); // (hub, score)
            for &h in &hubs {
                let w = adj[i][h];
                if w > 0 {
                    scores.push((h, w * 4));
                }
            }
            for j in 0..n {
                if owner[j].is_some() && owner[j] != Some(j) && adj[i][j] > 0 {
                    if let Some(h) = owner[j] {
                        if let Some(e) = scores.iter_mut().find(|e| e.0 == h) {
                            e.1 += adj[i][j];
                        } else {
                            scores.push((h, adj[i][j]));
                        }
                    }
                }
            }
            if !scores.is_empty() {
                let mut best = scores[0];
                for &(h, sc) in scores.iter().skip(1) {
                    if sc > best.1
                        || (sc == best.1
                            && (pin_count(h) > pin_count(best.0)
                                || (pin_count(h) == pin_count(best.0)
                                    && design.parts[h].reference < design.parts[best.0].reference)))
                    {
                        best = (h, sc);
                    }
                }
                owner[i] = Some(best.0);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let cells: Vec<Cell> = (0..n).map(|i| build_cell(design, lib, i)).collect();
    let mut blocks: Vec<Block> = Vec::new();
    const MAX_BLOCK: usize = 9;
    let push_cells_block = |blocks: &mut Vec<Block>, title: String, idxs: &[usize]| {
        let cs: Vec<Cell> = idxs.iter().map(|&i| cells[i].clone()).collect();
        let sizes: Vec<(f64, f64)> = cs.iter().map(|c| (c.w, c.h)).collect();
        blocks.push(finish_block(title, BlockKind::Parts(cs), sizes));
    };

    // hub groups, biggest first
    let mut groups: Vec<(usize, Vec<usize>)> = hubs
        .iter()
        .map(|&h| {
            let mut keyed: Vec<(usize, usize)> = (0..n)
                .filter(|&i| i != h && owner[i] == Some(h))
                .map(|c| {
                    let score = adj[c][h] * 4
                        + (0..n)
                            .filter(|&j| j != h && j != c && owner[j] == Some(h))
                            .map(|j| adj[c][j])
                            .sum::<usize>();
                    (c, score)
                })
                .collect();
            keyed.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| design.parts[a.0].reference.cmp(&design.parts[b.0].reference))
            });
            let members: Vec<usize> = keyed.into_iter().map(|x| x.0).collect();
            (h, members)
        })
        .collect();
    groups.sort_by(|a, b| {
        b.1.len()
            .cmp(&a.1.len())
            .then_with(|| design.parts[a.0].reference.cmp(&design.parts[b.0].reference))
    });

    for (h, members) in &groups {
        let hp = &design.parts[*h];
        if members.len() + 1 <= MAX_BLOCK {
            let mut idxs = vec![*h];
            idxs.extend(members.iter().cloned());
            push_cells_block(
                &mut blocks,
                format!(
                    "{} {} +{}",
                    hp.reference,
                    trunc_val(&hp.value),
                    members.len()
                ),
                &idxs,
            );
            continue;
        }
        let mut rem = members.clone();
        let mut first = true;
        let mut grouped: Vec<usize> = Vec::new();
        let mut cont_no = 0;
        while !rem.is_empty() {
            cont_no += 1;
            let mut idxs = Vec::new();
            if first {
                idxs.push(*h);
                first = false;
            } else {
                let mut seed_pos = 0;
                let mut seed_score = 0usize;
                for (pi, &c) in rem.iter().enumerate() {
                    let sc = adj[c][*h] * 4
                        + grouped.iter().map(|&p| adj[c][p]).sum::<usize>();
                    if sc > seed_score
                        || (sc == seed_score
                            && design.parts[c].reference
                                < design.parts[rem[seed_pos]].reference)
                    {
                        seed_score = sc;
                        seed_pos = pi;
                    }
                }
                idxs.push(rem.remove(seed_pos));
            }
            while idxs.len() < MAX_BLOCK && !rem.is_empty() {
                let mut best_pos = 0;
                let mut best_w = 0usize;
                for (pi, &c) in rem.iter().enumerate() {
                    let w: usize = idxs.iter().map(|&b| adj[c][b]).sum();
                    if w > best_w
                        || (w == best_w
                            && design.parts[c].reference
                                < design.parts[rem[best_pos]].reference)
                    {
                        best_w = w;
                        best_pos = pi;
                    }
                }
                idxs.push(rem.remove(best_pos));
            }
            let title = if cont_no == 1 {
                format!(
                    "{} {} +{}",
                    hp.reference,
                    trunc_val(&hp.value),
                    idxs.len() - 1
                )
            } else {
                format!("{} cont. {}", hp.reference, cont_no)
            };
            grouped.extend(idxs.iter().skip(if cont_no == 1 { 1 } else { 0 }).cloned());
            push_cells_block(&mut blocks, title, &idxs);
        }
    }

    // unassigned parts: isolated passives form their own blocks, power-only parts go to support
    let mut left_singles: Vec<usize> = Vec::new();
    let mut left_other: Vec<usize> = Vec::new();
    for i in 0..n {
        if owner[i].is_some() {
            continue;
        }
        if deg(i) == 0 {
            left_singles.push(i);
        } else {
            left_other.push(i);
        }
    }
    let mut lseen = vec![false; n];
    let mut leftover_blocks: Vec<Vec<usize>> = Vec::new();
    for &i in &left_other {
        if lseen[i] {
            continue;
        }
        let mut stack = vec![i];
        lseen[i] = true;
        let mut comp = Vec::new();
        while let Some(u) = stack.pop() {
            comp.push(u);
            for &v in &left_other {
                if !lseen[v] && adj[u][v] > 0 {
                    lseen[v] = true;
                    stack.push(v);
                }
            }
        }
        comp.sort_by(|&a, &b| design.parts[a].reference.cmp(&design.parts[b].reference));
        leftover_blocks.push(comp);
    }
    leftover_blocks.sort_by(|a, b| b.len().cmp(&a.len()));
    for comp in leftover_blocks {
        if comp.len() <= MAX_BLOCK {
            if comp.len() == 1 {
                let p = &design.parts[comp[0]];
                push_cells_block(
                    &mut blocks,
                    format!("{} {}", p.reference, trunc_val(&p.value)),
                    &comp,
                );
            } else {
                let refs: Vec<String> = comp
                    .iter()
                    .take(3)
                    .map(|&i| design.parts[i].reference.clone())
                    .collect();
                push_cells_block(
                    &mut blocks,
                    format!("{} +{}", refs.join(" "), comp.len() - refs.len()),
                    &comp,
                );
            }
            continue;
        }
        let mut rem = comp;
        while !rem.is_empty() {
            let mut seed_pos = 0;
            let mut seed_w = 0usize;
            for (pi, &c) in rem.iter().enumerate() {
                let w: usize = rem.iter().map(|&j| adj[c][j]).sum();
                if w > seed_w {
                    seed_w = w;
                    seed_pos = pi;
                }
            }
            let idxs = {
                let mut v = vec![rem.remove(seed_pos)];
                while v.len() < MAX_BLOCK && !rem.is_empty() {
                    let mut best_pos = 0;
                    let mut best_w = 0usize;
                    for (pi, &c) in rem.iter().enumerate() {
                        let w: usize = v.iter().map(|&b| adj[c][b]).sum();
                        if w > best_w {
                            best_w = w;
                            best_pos = pi;
                        }
                    }
                    v.push(rem.remove(best_pos));
                }
                v
            };
            let refs: Vec<String> = idxs
                .iter()
                .take(3)
                .map(|&i| design.parts[i].reference.clone())
                .collect();
            push_cells_block(
                &mut blocks,
                format!("{} +{}", refs.join(" "), idxs.len().saturating_sub(refs.len())),
                &idxs,
            );
        }
    }
    left_singles.sort_by(|&a, &b| design.parts[a].reference.cmp(&design.parts[b].reference));
    for (si, chunk) in left_singles.chunks(MAX_BLOCK).enumerate() {
        if chunk.is_empty() {
            continue;
        }
        let title = if left_singles.len() > MAX_BLOCK {
            format!("Power and support {}", si + 1)
        } else {
            "Power and support".to_string()
        };
        push_cells_block(&mut blocks, title, chunk);
    }
    if !power_net_names.is_empty() && lib.get("power:PWR_FLAG").is_ok() {
        let mut sizes = Vec::new();
        for net in &power_net_names {
            let l = net.chars().count() as f64 * 0.95;
            let w = (((l.max(10.16) + 3.81) / 1.27).ceil()) * 1.27;
            // PWR_FLAG graphic + its value text sit above the pin, label extends below
            let h = (((5.08 + 3.81 + l + 2.54) / 1.27).ceil()) * 1.27;
            sizes.push((w, h));
        }
        blocks.push(finish_block(
            "Power flags".to_string(),
            BlockKind::Flags(power_net_names.clone()),
            sizes,
        ));
    }

    // pick the smallest landscape sheet that holds every block
    let papers: [(&'static str, f64, f64); 5] = [
        ("A4", 297.0, 210.0),
        ("A3", 420.0, 297.0),
        ("A2", 594.0, 420.0),
        ("A1", 841.0, 594.0),
        ("A0", 1189.0, 841.0),
    ];
    let mut chosen: Option<(&'static str, f64, f64, Vec<(f64, f64)>)> = None;
    for (name, pw, ph) in papers {
        if let Some((pos, _, _)) = pack_blocks(&blocks, pw, ph) {
            chosen = Some((name, pw, ph, pos));
            break;
        }
    }
    let (paper_name, pw, ph, positions) = match chosen {
        Some(c) => c,
        None => {
            let total_area: f64 = blocks.iter().map(|b| b.w * b.h).sum();
            let max_bw = blocks.iter().map(|b| b.w).fold(0.0f64, f64::max);
            let target_w = (total_area * 1.6).sqrt().max(max_bw).max(300.0);
            let (rel, max_w, total_h) = pack_blocks_w(&blocks, target_w);
            let pos = rel
                .into_iter()
                .map(|(x, y)| (SHEET_MX + x, SHEET_MY + y))
                .collect();
            let pw = (max_w + 2.0 * SHEET_MX).max(420.0).ceil();
            let ph = (total_h + SHEET_MY + SHEET_BOTTOM).max(297.0).ceil();
            ("User", pw, ph, pos)
        }
    };

    let mut sc = Scene::new(paper_name, pw, ph);
    sc.comment = format!("{} parts, {} nets", design.parts.len(), design.nets.len());
    let mut b = Builder::new(design, lib, sc);
    for (bi, blk) in blocks.iter().enumerate() {
        let (bx, by) = positions[bi];
        b.box_(bx, by, bx + blk.w, by + blk.h);
        b.text(&blk.title, bx + BLOCK_PAD, by + 4.32, 2.0, "left");
        match &blk.kind {
            BlockKind::Parts(cs) => {
                for (ci, cell) in cs.iter().enumerate() {
                    let (cx, cy) = blk.pos[ci];
                    let px = bx + BLOCK_PAD + cx - cell.gx0;
                    let py = by + BLOCK_TITLE_H + cy - cell.gy0;
                    let part = &design.parts[cell.part];
                    b.place(
                        &part.reference,
                        px,
                        py,
                        0,
                        (px + cell.rp.0, py + cell.rp.1, 0, "left"),
                        (px + cell.vp.0, py + cell.vp.1, 0, "left"),
                        false,
                    )?;
                    for att in &cell.atts {
                        match att {
                            PinAtt::Nc { cx, cy } => {
                                b.scene.ncs.push((r4(px + cx), r4(py + cy)));
                            }
                            PinAtt::Pwr {
                                cx,
                                cy,
                                ex,
                                ey,
                                lib_id,
                                rot,
                                vx,
                                vy,
                                net,
                            } => {
                                b.wire(px + cx, py + cy, px + ex, py + ey);
                                b.add_power_inst(
                                    net,
                                    lib_id,
                                    px + ex,
                                    py + ey,
                                    *rot,
                                    (px + vx, py + vy, 0, "center"),
                                )?;
                            }
                            PinAtt::Label {
                                cx,
                                cy,
                                ex,
                                ey,
                                rot,
                                net,
                            } => {
                                b.wire(px + cx, py + cy, px + ex, py + ey);
                                b.lbl(net, px + ex, py + ey, *rot);
                            }
                        }
                    }
                }
            }
            BlockKind::Flags(nets) => {
                for (fi, net) in nets.iter().enumerate() {
                    let (cx, cy) = blk.pos[fi];
                    let x = bx + BLOCK_PAD + cx;
                    let y = by + BLOCK_TITLE_H + 5.08 + cy;
                    b.flag(x, y, 0)?;
                    b.wire(x, y, x, y + 3.81);
                    b.lbl(net, x, y + 3.81, 270);
                }
            }
        }
    }
    b.finish();
    Ok(b.scene)
}

fn power_rot(lib_id: &str, out: (f64, f64)) -> i32 {
    // GND / PWR_FLAG graphics extend downward at rot 0; supply symbols upward.
    let down_at_zero = lib_id == "power:GND" || lib_id == "power:PWR_FLAG";
    if down_at_zero {
        if out.1 > 0.5 {
            0
        } else if out.1 < -0.5 {
            180
        } else if out.0 > 0.5 {
            90
        } else {
            270
        }
    } else if out.1 < -0.5 {
        0
    } else if out.1 > 0.5 {
        180
    } else if out.0 > 0.5 {
        270
    } else {
        90
    }
}

// =====================================================================
// KiCad .kicad_sch emitter
// =====================================================================

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn lib_symbol_block(sym: &Symbol) -> String {
    let mut block = sym.block.clone();
    if let Sexp::List(items) = &mut block {
        if items.len() > 1 {
            items[1] = Sexp::Str(sym.lib_id.clone());
        }
    }
    format!("\t\t{}\n", block.dump())
}

fn inst_pins(sym: &Symbol) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for p in &sym.pins {
        if !v.contains(&p.num) {
            v.push(p.num.clone());
        }
    }
    v
}

pub fn emit_kicad_sch(sc: &Scene, lib: &SymLib) -> Result<String, String> {
    let used: Vec<String> = BTreeSet::from_iter(sc.insts.iter().map(|i| i.lib_id.clone())).into_iter().collect();
    let mut syms: HashMap<String, Rc<Symbol>> = HashMap::new();
    for lid in &used {
        let s = lib.get(lid).map_err(|e| format!("lib symbol {}: {}", lid, e))?;
        syms.insert(lid.clone(), s);
    }
    let mut out = String::new();
    out.push_str("(kicad_sch\n");
    out.push_str("\t(version 20250114)\n");
    out.push_str("\t(generator \"eeschema\")\n");
    out.push_str("\t(generator_version \"9.0\")\n");
    out.push_str(&format!("\t(uuid \"{}\")\n", sc.root_uuid));
    if sc.paper == "User" {
        out.push_str(&format!("\t(paper \"User\" {} {})\n", f(sc.paper_w), f(sc.paper_h)));
    } else {
        out.push_str(&format!("\t(paper \"{}\")\n", sc.paper));
    }
    out.push_str("\t(title_block\n");
    out.push_str(&format!("\t\t(title \"{}\")\n", esc(&sc.title)));
    out.push_str(&format!("\t\t(date \"{}\")\n", esc(&sc.date)));
    out.push_str(&format!("\t\t(rev \"{}\")\n", esc(&sc.rev)));
    if !sc.comment.is_empty() {
        out.push_str(&format!("\t\t(comment 1 \"{}\")\n", esc(&sc.comment)));
    }
    out.push_str("\t)\n");
    out.push_str("\t(lib_symbols\n");
    for lid in &used {
        out.push_str(&lib_symbol_block(&syms[lid]));
    }
    out.push_str("\t)\n");
    for (x1, y1, x2, y2) in &sc.rects {
        out.push_str(&format!(
            "\t(rectangle (start {} {}) (end {} {}) (stroke (width 0.1524) (type dash)) (fill (type none)) (uuid \"{}\"))\n",
            f(*x1), f(*y1), f(*x2), f(*y2), uuid4()
        ));
    }
    for (x1, y1, x2, y2) in &sc.wires {
        out.push_str(&format!(
            "\t(wire (pts (xy {} {}) (xy {} {})) (stroke (width 0) (type default)) (uuid \"{}\"))\n",
            f(*x1), f(*y1), f(*x2), f(*y2), uuid4()
        ));
    }
    for (x, y) in &sc.juncs {
        out.push_str(&format!("\t(junction (at {} {}) (diameter 0) (color 0 0 0 0) (uuid \"{}\"))\n", f(*x), f(*y), uuid4()));
    }
    for (x, y) in &sc.ncs {
        out.push_str(&format!("\t(no_connect (at {} {}) (uuid \"{}\"))\n", f(*x), f(*y), uuid4()));
    }
    for (net, x, y, rot) in &sc.labels {
        let just = if *rot == 180 { "right bottom" } else { "left bottom" };
        out.push_str(&format!(
            "\t(label \"{}\" (at {} {} {}) (effects (font (size 1.27 1.27)) (justify {})) (uuid \"{}\"))\n",
            esc(net), f(*x), f(*y), rot, just, uuid4()
        ));
    }
    for (s, x, y, size, justify) in &sc.texts {
        out.push_str(&format!(
            "\t(text \"{}\" (exclude_from_sim no) (at {} {} 0) (effects (font (size {} {})) (justify {} bottom)) (uuid \"{}\"))\n",
            esc(s), f(*x), f(*y), f(*size), f(*size), justify, uuid4()
        ));
    }
    for inst in &sc.insts {
        let sym = &syms[&inst.lib_id];
        out.push_str("\t(symbol\n");
        out.push_str(&format!("\t\t(lib_id \"{}\")\n", inst.lib_id));
        out.push_str(&format!("\t\t(at {} {} {})\n", f(inst.x), f(inst.y), inst.rot));
        out.push_str("\t\t(unit 1)\n\t\t(exclude_from_sim no)\n");
        out.push_str(&format!("\t\t(in_bom {})\n", if inst.kind == InstKind::Part { "yes" } else { "no" }));
        out.push_str(&format!("\t\t(on_board {})\n", if inst.kind == InstKind::Flag { "no" } else { "yes" }));
        out.push_str(&format!("\t\t(dnp {})\n", if inst.dnp { "yes" } else { "no" }));
        out.push_str(&format!("\t\t(uuid \"{}\")\n", uuid4()));

        let mut prop = |name: &str, val: &str, pos: (f64, f64, i32, &str), hide: bool| {
            let (mut px, py, mut prot, pjust) = pos;
            if inst.kind == InstKind::Part && (inst.rot == 90 || inst.rot == 270) && (name == "Reference" || name == "Value") && prot == 0 {
                prot = 90;
            }
            px = px;
            let just = if pjust == "center" { String::new() } else { format!(" (justify {})", pjust) };
            let hide_s = if hide { " (hide yes)" } else { "" };
            out.push_str(&format!(
                "\t\t(property \"{}\" \"{}\" (at {} {} {}) (effects (font (size 1.27 1.27)){}{}))\n",
                name, esc(val), f(px), f(py), prot, just, hide_s
            ));
        };
        let rp = (inst.refpos.0, inst.refpos.1, inst.refpos.2, inst.refpos.3.as_str());
        let vp = (inst.valpos.0, inst.valpos.1, inst.valpos.2, inst.valpos.3.as_str());
        match inst.kind {
            InstKind::Part => {
                prop("Reference", &inst.reference, rp, false);
                prop("Value", &inst.value, vp, false);
            }
            InstKind::Power | InstKind::Flag => {
                prop("Reference", &inst.reference, rp, true);
                prop("Value", &inst.value, vp, false);
            }
        }
        prop("Footprint", &inst.footprint, (inst.x, inst.y, 0, "center"), true);
        prop("Datasheet", "~", (inst.x, inst.y, 0, "center"), true);
        for pn in inst_pins(sym) {
            out.push_str(&format!("\t\t(pin \"{}\" (uuid \"{}\"))\n", esc(&pn), uuid4()));
        }
        out.push_str(&format!(
            "\t\t(instances (project \"{}\" (path \"/{}\" (reference \"{}\") (unit 1))))\n",
            esc(&sc.project), sc.root_uuid, esc(&inst.reference)
        ));
        out.push_str("\t)\n");
    }
    out.push_str("\t(sheet_instances (path \"/\" (page \"1\")))\n");
    out.push_str("\t(embedded_fonts no)\n");
    out.push_str(")\n");
    Ok(out)
}

// =====================================================================
// SVG emitter (native, readable KiCad-style light schematic)
// =====================================================================

fn svg_esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

struct SvgText<'a> {
    out: &'a mut String,
}

fn push_text(
    out: &mut String,
    x: f64,
    y: f64,
    s: &str,
    size: f64,
    color: &str,
    anchor: &str,
    rot_deg: i32,
    bold: bool,
) {
    if s.is_empty() {
        return;
    }
    let weight = if bold { " font-weight=\"bold\"" } else { "" };
    let tr = if rot_deg.rem_euclid(360) != 0 {
        format!(" transform=\"rotate({} {} {})\"", -rot_deg, f(x), f(y))
    } else {
        String::new()
    };
    out.push_str(&format!(
        "<text x=\"{}\" y=\"{}\" font-family=\"sculta-stroke, monospace\" font-size=\"{}\" fill=\"{}\" text-anchor=\"{}\"{}{}>{}</text>\n",
        f(x), f(y), f(size), color, anchor, weight, tr, svg_esc(s)
    ));
}

fn emit_svg(sc: &Scene, lib: &SymLib) -> Result<String, String> {
    let w = sc.paper_w;
    let h = sc.paper_h;
    let scale = 6.0;
    let mut out = String::new();
    out.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {} {}\" width=\"{}\" height=\"{}\">\n",
        f(w), f(h), f(w * scale), f(h * scale)
    ));
    out.push_str(&format!("<rect x=\"0\" y=\"0\" width=\"{}\" height=\"{}\" fill=\"#fbfaf4\"/>\n", f(w), f(h)));
    // sheet frame + title block
    let m = 10.0;
    out.push_str(&format!(
        "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"none\" stroke=\"#8a1111\" stroke-width=\"0.35\"/>\n",
        f(m), f(m), f(w - 2.0 * m), f(h - 2.0 * m)
    ));
    out.push_str(&format!(
        "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"none\" stroke=\"#8a1111\" stroke-width=\"0.2\"/>\n",
        f(m + 1.5), f(m + 1.5), f(w - 2.0 * m - 3.0), f(h - 2.0 * m - 3.0)
    ));
    // title block (bottom right)
    let tbw = 190.0;
    let tbh = 46.0;
    let tbx = w - m - tbw;
    let tby = h - m - tbh;
    out.push_str(&format!(
        "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"#fdfcf7\" stroke=\"#8a1111\" stroke-width=\"0.3\"/>\n",
        f(tbx), f(tby), f(tbw), f(tbh)
    ));
    for k in 1..4 {
        let yy = tby + k as f64 * tbh / 4.0;
        out.push_str(&format!(
            "<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"#8a1111\" stroke-width=\"0.2\"/>\n",
            f(tbx), f(yy), f(tbx + tbw), f(yy)
        ));
    }
    out.push_str(&format!(
        "<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"#8a1111\" stroke-width=\"0.2\"/>\n",
        f(tbx + 130.0), f(tby + tbh * 0.5), f(tbx + 130.0), f(tby + tbh)
    ));
    push_text(&mut out, tbx + 3.0, tby + 9.0, &sc.title, 3.2, "#111111", "start", 0, true);
    push_text(&mut out, tbx + 3.0, tby + 18.0, &format!("Sheet: /   Date: {}", sc.date), 2.0, "#333333", "start", 0, false);
    push_text(&mut out, tbx + 3.0, tby + 27.0, &sc.comment, 1.6, "#333333", "start", 0, false);
    push_text(&mut out, tbx + 3.0, tby + 39.0, "sculta-pcb", 1.8, "#555555", "start", 0, false);
    push_text(&mut out, tbx + 133.0, tby + 39.0, &format!("Rev: {}", sc.rev), 2.0, "#111111", "start", 0, true);
    push_text(&mut out, tbx + 3.0, tby + 44.0, "KiCad-style schematic (native sculta-pcb)", 1.3, "#777777", "start", 0, false);

    // section boxes
    for (x1, y1, x2, y2) in &sc.rects {
        out.push_str(&format!(
            "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"none\" stroke=\"#8a1111\" stroke-width=\"0.25\" stroke-dasharray=\"1.5 1.0\"/>\n",
            f(*x1), f(*y1), f((x2 - x1).abs()), f((y2 - y1).abs())
        ));
    }
    // wires
    for (x1, y1, x2, y2) in &sc.wires {
        out.push_str(&format!(
            "<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"#008000\" stroke-width=\"0.25\" stroke-linecap=\"round\"/>\n",
            f(*x1), f(*y1), f(*x2), f(*y2)
        ));
    }
    for (x, y) in &sc.juncs {
        out.push_str(&format!("<circle cx=\"{}\" cy=\"{}\" r=\"0.48\" fill=\"#008000\" stroke=\"none\"/>\n", f(*x), f(*y)));
    }
    for (x, y) in &sc.ncs {
        let d = 0.62;
        out.push_str(&format!(
            "<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"#0000c0\" stroke-width=\"0.28\"/>\n<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"#0000c0\" stroke-width=\"0.28\"/>\n",
            f(x - d), f(y - d), f(x + d), f(y + d), f(x - d), f(y + d), f(x + d), f(y - d)
        ));
    }
    // labels
    for (net, x, y, rot) in &sc.labels {
        let (anchor, r) = match rot.rem_euclid(360) {
            180 => ("end", 0),
            90 => ("start", 90),
            270 => ("start", 270),
            _ => ("start", 0),
        };
        push_text(&mut out, *x, *y, net, 1.45, "#0000b8", anchor, r, false);
    }
    // free texts
    for (s, x, y, size, justify) in &sc.texts {
        let anchor = if justify == "center" { "middle" } else if justify == "right" { "end" } else { "start" };
        let bold = *size >= 2.0;
        let color = if bold { "#0b1f6b" } else { "#141a5e" };
        push_text(&mut out, *x, *y, s, *size, color, anchor, 0, bold);
    }
    // symbols
    for inst in &sc.insts {
        let sym = lib.get(&inst.lib_id)?;
        let ox = inst.x;
        let oy = inst.y;
        let rot = inst.rot;
        // shapes
        for sh in &sym.shapes {
            match sh {
                Shape::Rect { x1, y1, x2, y2 } => {
                    let pts = [
                        xf(*x1, *y1, rot, ox, oy),
                        xf(*x2, *y1, rot, ox, oy),
                        xf(*x2, *y2, rot, ox, oy),
                        xf(*x1, *y2, rot, ox, oy),
                    ];
                    let fill = if matches!(inst.kind, InstKind::Part) { "#fff5c8" } else { "none" };
                    let pts_s = pts.iter().map(|(x, y)| format!("{},{}", f(*x), f(*y))).collect::<Vec<_>>().join(" ");
                    out.push_str(&format!(
                        "<polygon points=\"{}\" fill=\"{}\" stroke=\"#8a1111\" stroke-width=\"0.28\" stroke-linejoin=\"round\"/>\n",
                        pts_s, fill
                    ));
                }
                Shape::Poly(pts) => {
                    let tp: Vec<(f64, f64)> = pts.iter().map(|(x, y)| xf(*x, *y, rot, ox, oy)).collect();
                    let pts_s = tp.iter().map(|(x, y)| format!("{},{}", f(*x), f(*y))).collect::<Vec<_>>().join(" ");
                    out.push_str(&format!(
                        "<polyline points=\"{}\" fill=\"none\" stroke=\"#8a1111\" stroke-width=\"0.28\" stroke-linejoin=\"round\" stroke-linecap=\"round\"/>\n",
                        pts_s
                    ));
                }
                Shape::Circle { x, y, r } => {
                    let (cx, cy) = xf(*x, *y, rot, ox, oy);
                    out.push_str(&format!(
                        "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"none\" stroke=\"#8a1111\" stroke-width=\"0.28\"/>\n",
                        f(cx), f(cy), f(*r)
                    ));
                }
            }
        }
        // pins
        for pin in &sym.pins {
            let rad = pin.angle.to_radians();
            let bl = (pin.x + rad.cos() * pin.length, pin.y + rad.sin() * pin.length);
            let conn = xf(pin.x, pin.y, rot, ox, oy);
            let body = xf(bl.0, bl.1, rot, ox, oy);
            out.push_str(&format!(
                "<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"#8a1111\" stroke-width=\"0.22\" stroke-linecap=\"round\"/>\n",
                f(conn.0), f(conn.1), f(body.0), f(body.1)
            ));
            if inst.kind == InstKind::Part && pin.length > 0.5 {
                let dx = conn.0 - body.0;
                let dy = conn.1 - body.1;
                let len = (dx * dx + dy * dy).sqrt();
                if len > 1e-6 {
                    let ux = dx / len;
                    let uy = dy / len;
                    let pin_rot = if dx.abs() >= dy.abs() { 0 } else { 90 };
                    // pin number: above the line near its middle
                    let mx = (conn.0 + body.0) / 2.0;
                    let my = (conn.1 + body.1) / 2.0;
                    let nx = -uy;
                    let ny = ux;
                    if !pin.num.is_empty() {
                        let (px, py) = if pin_rot == 0 {
                            (mx + nx * 0.55, my + ny * 0.55 + 0.35)
                        } else {
                            (mx + nx * 0.55, my + ny * 0.55 + 0.35)
                        };
                        push_text(&mut out, px, py, &pin.num, 0.95, "#8a1111", "middle", pin_rot, false);
                    }
                    // pin name: inside body end
                    if sym.show_pin_names && !pin.name.is_empty() && pin.name != "~" {
                        let off = sym.pin_name_offset.max(0.5);
                        let ix = body.0 - ux * off;
                        let iy = body.1 - uy * off;
                        let anchor_s = if pin_rot == 0 { if dx < 0.0 { "start" } else { "end" } } else { if pin_rot == 90 { if dy > 0.0 { "start" } else { "end" } } else { "middle" } };
                        let name = pin.name.replace("~{", "").replace('}', "").replace('~', "");
                        let baseline_y = if pin_rot == 0 { iy + 0.42 } else { iy };
                        push_text(&mut out, ix, baseline_y, &name, 1.15, "#8a1111", anchor_s, pin_rot, false);
                    }
                }
            }
        }
        // properties Reference / Value
        let draw_prop = |out: &mut String, text: &str, pos: &(f64, f64, i32, String), is_part: bool| {
            if text.is_empty() {
                return;
            }
            let (mut px, py, mut prot, pjust) = pos.clone();
            if is_part && (rot == 90 || rot == 270) && prot == 0 {
                prot = 90;
            }
            let anchor = if pjust == "center" { "middle" } else if pjust == "right" { "end" } else { "start" };
            // property justification is vertically centered in KiCad
            let baseline = if prot.rem_euclid(360) == 0 { py + 0.42 * 1.27 } else { py };
            let color = if matches!(inst.kind, InstKind::Power | InstKind::Flag) { "#8a1111" } else { "#00807c" };
            let bold = is_part;
            push_text(out, px, baseline, text, 1.32, color, anchor, prot, bold);
            px = px;
        };
        match inst.kind {
            InstKind::Part => {
                draw_prop(&mut out, &inst.reference, &inst.refpos, true);
                draw_prop(&mut out, &inst.value, &inst.valpos, true);
            }
            InstKind::Power | InstKind::Flag => {
                draw_prop(&mut out, &inst.value, &inst.valpos, false);
            }
        }
    }
    out.push_str("</svg>\n");
    Ok(out)
}

// =====================================================================
// public entrypoint
// =====================================================================

pub fn generate(st: &State, lib: &SymLib, outdir: &Path) -> Result<String, Vec<String>> {
    let design = st.design(lib)?;
    let rep = design.check();
    if !rep.errors.is_empty() {
        return Err(rep.errors);
    }
    fs::create_dir_all(outdir).map_err(|e| vec![e.to_string()])?;
    let force_generic = std::env::var("SCULTA_PCB_SCH_GENERIC").ok().as_deref() == Some("1");
    let scene = if force_generic {
        generic(&design, lib).map_err(|e| vec![e])?
    } else {
        match try_cc1101(&design, lib).or_else(|| try_433(&design, lib)) {
            Some(s) => s,
            None => generic(&design, lib).map_err(|e| vec![e])?,
        }
    };
    let ksch = emit_kicad_sch(&scene, lib).map_err(|e| vec![e])?;
    fs::write(outdir.join("schematic.kicad_sch"), ksch).map_err(|e| vec![e.to_string()])?;
    let svg = emit_svg(&scene, lib).map_err(|e| vec![e])?;
    fs::write(outdir.join("schematic.svg"), svg).map_err(|e| vec![e.to_string()])?;
    // PNG via the built-in rasterizer (2400 px wide)
    let _ = crate::raster::svg_file_to_png(&outdir.join("schematic.svg"), &outdir.join("schematic.png"), 3742, [251, 250, 244]);
    let mut summ = crate::project::design_summary(&design, &rep.warnings);
    summ.push_str(&format!(
        "readable schematic: {} blocks, {} symbols, {} wires, {} labels, {} no-connects ({} paper)\n",
        scene.rects.len(),
        scene.insts.len(),
        scene.wires.len(),
        scene.labels.len(),
        scene.ncs.len(),
        scene.paper
    ));
    Ok(summ)
}
