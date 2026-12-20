//! Native manufacturing export: RS-274X Gerbers, Excellon drill, position
//! CSV, BOM and a native ZIP writer (no kicad-cli, no zip binary).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::geom::{self, BoardData, GKind};
use crate::kicad_pcb::Board;
use crate::raster;

pub fn crc32_fast(data: &[u8]) -> u32 {
    raster::crc32(data)
}

/// Build a ZIP archive (stored / method 0) from (name, bytes) pairs.
pub fn zip_store(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    let mut offsets: Vec<u32> = Vec::new();
    for (name, data) in files {
        offsets.push(out.len() as u32);
        let crc = crc32_fast(data);
        let nlen = name.len() as u16;
        let size = data.len() as u32;
        out.extend_from_slice(&0x04034b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&nlen.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
    }
    for ((name, data), off) in files.iter().zip(offsets.iter()) {
        let crc = crc32_fast(data);
        let size = data.len() as u32;
        central.extend_from_slice(&0x02014b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&off.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_off = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x06054b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

struct Gerber {
    defs: Vec<String>,
    axes: String,
    cur_ap: u32,
    aps: BTreeMap<(i64, char), u32>,
    next_ap: u32,
}

impl Gerber {
    fn new() -> Self {
        Gerber { defs: Vec::new(), axes: String::new(), cur_ap: 0, aps: BTreeMap::new(), next_ap: 10 }
    }
    fn coord(x: f64, y: f64) -> String {
        let xi = (x * 1e6).round() as i64;
        let yi = (-y * 1e6).round() as i64;
        format!("X{}Y{}", xi, yi)
    }
    fn ensure_ap(&mut self, dia: f64) {
        let dia = dia.max(0.01);
        let key = ((dia * 1e6).round() as i64, 'C');
        let code = if let Some(&c) = self.aps.get(&key) {
            c
        } else {
            let c = self.next_ap;
            self.next_ap += 1;
            self.aps.insert(key, c);
            self.defs.push(format!("%ADD{}C,{:.6}*%\n", c, dia));
            c
        };
        if self.cur_ap != code {
            self.axes.push_str(&format!("D{}*\n", code));
            self.cur_ap = code;
        }
    }
    fn line(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, width: f64) {
        self.ensure_ap(width);
        self.axes.push_str(&format!("{}D02*\n{}D01*\n", Self::coord(x1, y1), Self::coord(x2, y2)));
    }
    fn flash(&mut self, x: f64, y: f64, dia: f64) {
        self.ensure_ap(dia);
        self.axes.push_str(&format!("{}D03*\n", Self::coord(x, y)));
    }
    fn region(&mut self, pts: &[(f64, f64)]) {
        if pts.len() < 3 {
            return;
        }
        self.axes.push_str("G36*\n");
        self.axes.push_str(&format!("{}D02*\n", Self::coord(pts[0].0, pts[0].1)));
        for p in pts.iter().skip(1) {
            self.axes.push_str(&format!("{}D01*\n", Self::coord(p.0, p.1)));
        }
        self.axes.push_str(&format!("{}D01*\n", Self::coord(pts[0].0, pts[0].1)));
        self.axes.push_str("G37*\n");
    }
    fn render(self, path: &Path, file_function: &str) -> Result<(), String> {
        let mut s = String::new();
        s.push_str("%FSLAX46Y46*%\n%MOMM*%\n");
        s.push_str("%TF.GenerationSoftware,sculta-pcb,native,0.1*%\n");
        s.push_str(&format!("%TF.FileFunction,{}*%\n", file_function));
        s.push_str("%LPD*%\nG01*\n");
        s.push_str(&self.defs.join(""));
        s.push_str(&self.axes);
        s.push_str("M02*\n");
        fs::write(path, s).map_err(|e| format!("{}: {}", path.display(), e))
    }
}

fn copper_layer(data: &BoardData, layer: &str, file_fn: &str, path: &Path) -> Result<(), String> {
    let mut g = Gerber::new();
    for f in &data.fills {
        if f.layer == layer {
            g.region(&f.pts);
        }
    }
    for t in &data.tracks {
        if t.layer == layer {
            g.line(t.x1, t.y1, t.x2, t.y2, t.width);
        }
    }
    for p in &data.pads {
        if p.copper.iter().any(|l| l == layer) {
            g.region(&p.shape.polygon());
        }
    }
    // through-vias appear on every copper layer
    for v in &data.vias {
        g.flash(v.x, v.y, v.size);
    }
    g.render(path, file_fn)
}

fn mask_layer(data: &BoardData, layer: &str, file_fn: &str, path: &Path) -> Result<(), String> {
    let mut g = Gerber::new();
    for p in &data.pads {
        if p.mask.iter().any(|l| l == layer) {
            g.region(&p.shape.polygon());
        }
    }
    g.render(path, file_fn)
}

fn text_pixels(t: &geom::Text) -> Vec<(f64, f64, f64)> {
    let sc = (t.size * 0.95 / 7.0).max(0.05);
    let cw = 6.0 * sc;
    let chars: Vec<char> = t.text.chars().collect();
    let total = cw * chars.len() as f64;
    let x0 = t.x - total / 2.0;
    let y0 = t.y - t.size / 2.0;
    let mut out = Vec::new();
    for (ci, ch) in chars.iter().enumerate() {
        let rows = raster::glyph(*ch);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if bits & (1 << (4 - rx)) != 0 {
                    let px = x0 + ci as f64 * cw + rx as f64 * sc;
                    let py = y0 + ry as f64 * sc;
                    out.push((px, py, sc * 0.9));
                }
            }
        }
    }
    out
}

fn silk_layer(data: &BoardData, top: bool, file_fn: &str, path: &Path) -> Result<(), String> {
    let mut g = Gerber::new();
    let want: &[&str] = if top { &["F.SilkS", "F.Silkscreen"] } else { &["B.SilkS", "B.Silkscreen"] };
    for gr in &data.graphics {
        if !want.iter().any(|w| *w == gr.layer) {
            continue;
        }
        let w = gr.width.max(0.12);
        match gr.kind {
            GKind::Line => {
                if gr.pts.len() >= 2 {
                    g.line(gr.pts[0].0, gr.pts[0].1, gr.pts[1].0, gr.pts[1].1, w);
                }
            }
            GKind::Rect | GKind::Poly | GKind::Arc => {
                for i in 0..gr.pts.len() {
                    let a = gr.pts[i];
                    let b = gr.pts[(i + 1) % gr.pts.len()];
                    g.line(a.0, a.1, b.0, b.1, w);
                }
            }
            GKind::Circle => {
                if gr.pts.len() >= 2 {
                    let (cx, cy) = gr.pts[0];
                    let r = gr.pts[1].0;
                    let n = 24;
                    for i in 0..n {
                        let a0 = 2.0 * std::f64::consts::PI * i as f64 / n as f64;
                        let a1 = 2.0 * std::f64::consts::PI * (i + 1) as f64 / n as f64;
                        g.line(cx + r * a0.cos(), cy + r * a0.sin(), cx + r * a1.cos(), cy + r * a1.sin(), w);
                    }
                }
            }
        }
    }
    for t in &data.texts {
        if !want.iter().any(|w| *w == t.layer) {
            continue;
        }
        for (px, py, sz) in text_pixels(t) {
            let pts = vec![(px, py), (px + sz, py), (px + sz, py + sz), (px, py + sz)];
            g.region(&pts);
        }
    }
    g.render(path, file_fn)
}

fn edge_layer(data: &BoardData, path: &Path) -> Result<(), String> {
    let mut g = Gerber::new();
    let mut any = false;
    for gr in &data.graphics {
        if gr.layer != "Edge.Cuts" {
            continue;
        }
        any = true;
        let w = gr.width.max(0.1);
        match gr.kind {
            GKind::Line | GKind::Arc => {
                if gr.pts.len() >= 2 {
                    g.line(gr.pts[0].0, gr.pts[0].1, gr.pts[1].0, gr.pts[1].1, w);
                }
            }
            GKind::Rect | GKind::Poly => {
                for i in 0..gr.pts.len() {
                    let a = gr.pts[i];
                    let b = gr.pts[(i + 1) % gr.pts.len()];
                    g.line(a.0, a.1, b.0, b.1, w);
                }
            }
            GKind::Circle => {
                if gr.pts.len() >= 2 {
                    let (cx, cy) = gr.pts[0];
                    let r = gr.pts[1].0;
                    let n = 48;
                    for i in 0..n {
                        let a0 = 2.0 * std::f64::consts::PI * i as f64 / n as f64;
                        let a1 = 2.0 * std::f64::consts::PI * (i + 1) as f64 / n as f64;
                        g.line(cx + r * a0.cos(), cy + r * a0.sin(), cx + r * a1.cos(), cy + r * a1.sin(), w);
                    }
                }
            }
        }
    }
    if !any {
        if let Some(o) = &data.outline {
            for i in 0..4 {
                let a = o.pts[i];
                let b = o.pts[(i + 1) % 4];
                g.line(a.0, a.1, b.0, b.1, 0.1);
            }
        }
    }
    g.render(path, "Profile,NP")
}

fn drill_file(data: &BoardData, path: &Path) -> Result<(), String> {
    let mut holes: Vec<(f64, f64, f64)> = Vec::new();
    for v in &data.vias {
        if v.drill > 0.0 {
            holes.push((v.x, v.y, v.drill));
        }
    }
    for p in &data.pads {
        if p.drill > 0.0 {
            holes.push((p.shape.x, p.shape.y, p.drill));
        }
    }
    let mut tools: BTreeMap<i64, (f64, Vec<(f64, f64)>)> = BTreeMap::new();
    for (x, y, d) in holes {
        let key = (d * 1000.0).round() as i64;
        tools.entry(key).or_insert_with(|| (d, Vec::new())).1.push((x, y));
    }
    let mut s = String::new();
    s.push_str("M48\n; DRILL file {sculta-pcb native} METRIC\nFMAT,2\nMETRIC\n");
    let mut order: Vec<(i64, f64, Vec<(f64, f64)>)> = tools.into_iter().map(|(k, (d, v))| (k, d, v)).collect();
    order.sort_by_key(|x| x.0);
    for (i, (_, d, _)) in order.iter().enumerate() {
        s.push_str(&format!("T{}C{:.3}\n", i + 1, d));
    }
    s.push_str("%\nG90\nG05\n");
    for (i, (_, _, coords)) in order.iter().enumerate() {
        s.push_str(&format!("T{}\n", i + 1));
        for (x, y) in coords {
            s.push_str(&format!("X{:.3}Y{:.3}\n", x, -y));
        }
    }
    s.push_str("M30\n");
    fs::write(path, s).map_err(|e| format!("{}: {}", path.display(), e))
}

fn csv_esc(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

pub fn export_fab_files(board: &Board, outdir: &Path, bom_rows: Option<&[(String, String, String)]>) -> Result<Vec<String>, String> {
    let fab = outdir.join("fab");
    let _ = fs::remove_dir_all(&fab);
    fs::create_dir_all(&fab).map_err(|e| e.to_string())?;
    let data = geom::extract(board);
    let layers = data.copper_layers.clone();
    let nlayers = layers.len();
    let mut copper_attrs: Vec<serde_json::Value> = Vec::new();
    for (i, layer) in layers.iter().enumerate() {
        let (fname, ffn) = if i == 0 {
            ("board-F_Cu.gtl".to_string(), "Copper,L1,Top".to_string())
        } else if i == nlayers - 1 {
            (format!("board-{}.gbl", layer.replace('.', "_")), format!("Copper,L{},Bot", i + 1))
        } else {
            (format!("board-{}.g{}", layer.replace('.', "_"), i), format!("Copper,L{},Inr", i + 1))
        };
        copper_layer(&data, layer, &ffn, &fab.join(&fname))?;
        copper_attrs.push(serde_json::json!({
            "Path": fname, "FileFunction": ffn, "FilePolarity": "Positive"
        }));
    }
    mask_layer(&data, "F.Mask", "Soldermask,Top", &fab.join("board-F_Mask.gts"))?;
    mask_layer(&data, "B.Mask", "Soldermask,Bot", &fab.join("board-B_Mask.gbs"))?;
    silk_layer(&data, true, "Legend,Top", &fab.join("board-F_Silkscreen.gto"))?;
    silk_layer(&data, false, "Legend,Bot", &fab.join("board-B_Silkscreen.gbo"))?;
    edge_layer(&data, &fab.join("board-Edge_Cuts.gm1"))?;
    drill_file(&data, &fab.join("board.drl"))?;

    // pos.csv
    let mut pos = String::from("Ref,Val,Package,PosX,PosY,Rot,Side\n");
    for p in &data.places {
        pos.push_str(&format!(
            "{},{},{},{:.6},{:.6},{:.6},{}\n",
            csv_esc(&p.reference),
            csv_esc(&p.value),
            csv_esc(&p.package),
            p.x,
            p.y,
            p.rot,
            p.side
        ));
    }
    fs::write(fab.join("pos.csv"), pos).map_err(|e| e.to_string())?;

    // bom.csv
    let mut bom = String::from("Reference,Value,Footprint\n");
    if let Some(rows) = bom_rows {
        for (r, v, fp) in rows {
            bom.push_str(&format!("{},{},{}\n", r, v, fp));
        }
    } else {
        for p in &data.places {
            bom.push_str(&format!("{},{},{}\n", p.reference, p.value, p.package));
        }
    }
    fs::write(fab.join("bom.csv"), bom).map_err(|e| e.to_string())?;

    // job file (minimal Gerber job JSON)
    let mut attrs = copper_attrs;
    attrs.extend([
        serde_json::json!({"Path": "board-F_Mask.gts", "FileFunction": "Soldermask,Top", "FilePolarity": "Negative"}),
        serde_json::json!({"Path": "board-B_Mask.gbs", "FileFunction": "Soldermask,Bot", "FilePolarity": "Negative"}),
        serde_json::json!({"Path": "board-F_Silkscreen.gto", "FileFunction": "Legend,Top", "FilePolarity": "Positive"}),
        serde_json::json!({"Path": "board-B_Silkscreen.gbo", "FileFunction": "Legend,Bot", "FilePolarity": "Positive"}),
        serde_json::json!({"Path": "board-Edge_Cuts.gm1", "FileFunction": "Profile,NP", "FilePolarity": "Positive"}),
    ]);
    let job = serde_json::json!({
        "Header": {
            "GenerationSoftware": {"Vendor": "sculta-pcb", "Application": "sculta-pcb", "Version": "0.1"},
            "FileFormat": "Gerber",
            "FileFunction": "PCB"
        },
        "GeneralSpecs": {
            "LayerNumber": nlayers
        },
        "FilesAttributes": attrs
    });
    fs::write(fab.join("board-job.gbrjob"), serde_json::to_string_pretty(&job).unwrap_or_default()).map_err(|e| e.to_string())?;

    // native zip
    let mut names: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(&fab) {
        for e in rd.flatten() {
            names.push(e.file_name().to_string_lossy().to_string());
        }
    }
    names.sort();
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for n in names {
        if let Ok(bytes) = fs::read(fab.join(&n)) {
            files.push((format!("fab/{}", n), bytes));
        }
    }
    let zip = outdir.join("board_fab.zip");
    fs::write(&zip, zip_store(&files)).map_err(|e| e.to_string())?;
    Ok(vec![zip.to_string_lossy().to_string(), fab.to_string_lossy().to_string()])
}
