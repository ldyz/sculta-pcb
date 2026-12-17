use crate::layout;
use crate::model::Design;
use crate::schroute::Routes;
use crate::symlib::{Sexp, SymLib, Symbol};
use crate::util::{f, uuid4};

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

pub struct SheetRef {
    pub uuid: String,
    pub name: String,
    pub file: String,
    pub page_no: usize,
}

pub struct PageSpec<'a> {
    /// uuid written as this file's top-level uuid
    pub uuid: &'a str,
    pub design: &'a Design,
    pub pos: &'a [(f64, f64)],
    pub routes: &'a Routes,
    /// per net (same order as design.nets): emit global labels instead of local ones
    pub global: &'a [bool],
    /// instance path for symbols: "/<root>" or "/<root>/<sheet>"
    pub inst_path: &'a str,
    /// (net name, use global label) — PWR_FLAGs placed on this page
    pub flags: &'a [(String, bool)],
    /// child sheets (root page only)
    pub sheets: &'a [SheetRef],
    /// emit the root `sheet_instances` block
    pub is_root: bool,
}

/// Emit a KiCad 9 (.kicad_sch) schematic page.
pub fn write_page(spec: &PageSpec, lib: &SymLib) -> String {
    let d = spec.design;
    let pwr_flag: Option<std::rc::Rc<Symbol>> = if spec.flags.is_empty() { None } else { lib.get("power:PWR_FLAG").ok() };

    // where to put the PWR_FLAGs: below everything on the page
    let mut max_y = 0.0f64;
    for (part, &(_px, py)) in d.parts.iter().zip(spec.pos) {
        let (_minx, _maxx, miny, _maxy) = layout::symbol_extent(&part.sym);
        max_y = max_y.max(py - miny);
    }
    for (_, b) in &spec.routes.wires {
        max_y = max_y.max(b.1);
    }
    let flag_y = (max_y + 12.7).max(190.5);

    let mut s = String::new();
    s.push_str("(kicad_sch\n");
    s.push_str("\t(version 20250114)\n\t(generator \"eeschema\")\n\t(generator_version \"9.0\")\n");
    s.push_str(&format!("\t(uuid \"{}\")\n", spec.uuid));
    s.push_str("\t(paper \"A4\")\n");

    // distinct symbols
    let mut seen: Vec<&str> = Vec::new();
    for part in &d.parts {
        if !seen.contains(&part.sym.lib_id.as_str()) {
            seen.push(&part.sym.lib_id);
        }
    }
    if let Some(pf) = &pwr_flag {
        seen.push(&pf.lib_id);
    }
    s.push_str("\t(lib_symbols\n");
    for lib_id in &seen {
        let sym: &Symbol = if let Some(part) = d.parts.iter().find(|p| p.sym.lib_id == *lib_id) {
            &part.sym
        } else {
            pwr_flag.as_ref().unwrap()
        };
        s.push_str(&lib_symbol(sym));
    }
    s.push_str("\t)\n");

    // routed wires + junctions
    for (a, b) in &spec.routes.wires {
        s.push_str(&format!(
            "\t(wire (pts (xy {} {}) (xy {} {})) (stroke (width 0) (type default)) (uuid \"{}\"))\n",
            f(a.0), f(a.1), f(b.0), f(b.1), uuid4()
        ));
    }
    for (x, y) in &spec.routes.junctions {
        s.push_str(&format!(
            "\t(junction (at {} {}) (diameter 0) (color 0 0 0 0) (uuid \"{}\"))\n",
            f(*x), f(*y), uuid4()
        ));
    }

    // wires / labels / no_connects for parts
    for (part, &(px, py)) in d.parts.iter().zip(spec.pos) {
        for pin in &part.sym.pins {
            let conn = layout::pin_pos((px, py), pin);
            let out = layout::pin_outward(pin);
            let end = layout::stub_end(conn, out);
            match d.net_of_pin(&part.reference, &pin.num) {
                Some(net) => {
                    let gi = d.nets.iter().position(|n| n.name == net.name).unwrap_or(usize::MAX);
                    let is_global = spec.global.get(gi).copied().unwrap_or(false);
                    emit_wire_label(&mut s, conn, end, &net.name, is_global);
                }
                None => {
                    s.push_str(&format!("\t(no_connect (at {} {}) (uuid \"{}\"))\n", f(conn.0), f(conn.1), uuid4()));
                }
            }
        }
    }

    // PWR_FLAG instances
    let mut flag_positions: Vec<(f64, f64)> = Vec::new();
    if let Some(pf) = &pwr_flag {
        for (i, (net_name, is_global)) in spec.flags.iter().enumerate() {
            let px = 50.8 + (i as f64) * 38.1;
            let py = flag_y;
            flag_positions.push((px, py));
            if let Some(pin) = pf.pins.first() {
                let conn = layout::pin_pos((px, py), pin);
                let out = layout::pin_outward(pin);
                let end = layout::stub_end(conn, out);
                emit_wire_label(&mut s, conn, end, net_name, *is_global);
            }
        }
    }

    for (part, &(px, py)) in d.parts.iter().zip(spec.pos) {
        s.push_str(&instance(&part.reference, &part.value, &part.sym, (px, py), spec.inst_path, false));
    }
    if let Some(pf) = &pwr_flag {
        for (i, (px, py)) in flag_positions.iter().enumerate() {
            s.push_str(&instance(&format!("#FLG{:02}", i + 1), "PWR_FLAG", pf, (*px, *py), spec.inst_path, true));
        }
    }

    // child sheets
    let sheet_y = flag_y + 40.0;
    for (i, sh) in spec.sheets.iter().enumerate() {
        let sx = 50.8 + (i as f64) * 50.8;
        s.push_str(&sheet_block(sh, sx, sheet_y, spec.uuid));
    }

    if spec.is_root {
        s.push_str("\t(sheet_instances\n\t\t(path \"/\"\n\t\t\t(page \"1\")\n\t\t)\n\t)\n");
    }
    s.push_str("\t(embedded_fonts no)\n");
    s.push_str(")\n");
    s
}

fn sheet_block(sh: &SheetRef, sx: f64, sy: f64, root_uuid: &str) -> String {
    let w = 25.4;
    let h = 20.32;
    let mut s = String::new();
    s.push_str("\t(sheet\n");
    s.push_str(&format!("\t\t(at {} {})\n\t\t(size {} {})\n", f(sx), f(sy), f(w), f(h)));
    s.push_str("\t\t(exclude_from_sim no)\n\t\t(in_bom yes)\n\t\t(on_board yes)\n\t\t(dnp no)\n\t\t(fields_autoplaced yes)\n");
    s.push_str("\t\t(stroke (width 0.1524) (type solid))\n\t\t(fill (color 0 0 0 0.0000))\n");
    s.push_str(&format!("\t\t(uuid \"{}\")\n", sh.uuid));
    s.push_str(&format!(
        "\t\t(property \"Sheetname\" \"{}\" (at {} {} 0) (effects (font (size 1.27 1.27)) (justify left bottom)))\n",
        esc(&sh.name),
        f(sx),
        f(sy - 0.6151)
    ));
    s.push_str(&format!(
        "\t\t(property \"Sheetfile\" \"{}\" (at {} {} 0) (effects (font (size 1.27 1.27)) (justify left top)))\n",
        esc(&sh.file),
        f(sx),
        f(sy + h + 0.4201)
    ));
    s.push_str(&format!(
        "\t\t(instances\n\t\t\t(project \"sculta-pcb\"\n\t\t\t\t(path \"/{}\"\n\t\t\t\t\t(page \"{}\")\n\t\t\t\t)\n\t\t\t)\n\t\t)\n",
        root_uuid, sh.page_no
    ));
    s.push_str("\t)\n");
    s
}

fn emit_wire_label(s: &mut String, conn: (f64, f64), end: (f64, f64), net_name: &str, global: bool) {
    s.push_str(&format!(
        "\t(wire (pts (xy {} {}) (xy {} {})) (stroke (width 0) (type default)) (uuid \"{}\"))\n",
        f(conn.0), f(conn.1), f(end.0), f(end.1), uuid4()
    ));
    if global {
        s.push_str(&format!(
            "\t(global_label \"{}\" (shape passive) (at {} {} 0) (effects (font (size 1.27 1.27)) (justify left bottom)) (uuid \"{}\")\n\t\t(property \"Intersheetrefs\" \"${{INTERSHEET_REFS}}\" (at {} {} 0) (effects (font (size 1.27 1.27)) (hide yes)))\n\t)\n",
            esc(net_name), f(end.0), f(end.1), uuid4(), f(end.0), f(end.1)
        ));
    } else {
        s.push_str(&format!(
            "\t(label \"{}\" (at {} {} 0) (effects (font (size 1.27 1.27)) (justify left bottom)) (uuid \"{}\"))\n",
            esc(net_name), f(end.0), f(end.1), uuid4()
        ));
    }
}

/// Embed the real KiCad symbol block, renamed to its full lib_id.
fn lib_symbol(sym: &Symbol) -> String {
    let mut block = sym.block.clone();
    if let Sexp::List(items) = &mut block {
        if items.len() > 1 {
            items[1] = Sexp::Str(sym.lib_id.clone());
        }
    }
    format!("\t\t{}\n", block.dump())
}

fn instance(reference: &str, value: &str, sym: &Symbol, origin: (f64, f64), inst_path: &str, hidden: bool) -> String {
    let (px, py) = origin;
    let (minx, _maxx, miny, maxy) = layout::symbol_extent(sym);
    let top = py - maxy;
    let bottom = py - miny;
    let hide = if hidden { " (hide yes)" } else { "" };
    let mut s = String::new();
    s.push_str("\t(symbol\n");
    s.push_str(&format!("\t\t(lib_id \"{}\")\n", sym.lib_id));
    s.push_str(&format!("\t\t(at {} {} 0)\n", f(px), f(py)));
    s.push_str("\t\t(unit 1)\n\t\t(exclude_from_sim no)\n\t\t(in_bom yes)\n\t\t(on_board yes)\n\t\t(dnp no)\n");
    s.push_str(&format!("\t\t(uuid \"{}\")\n", uuid4()));
    s.push_str(&format!(
        "\t\t(property \"Reference\" \"{}\" (at {} {} 0) (effects (font (size 1.27 1.27)) (justify left){}))\n",
        esc(reference), f(px + minx), f(top - 1.2), hide
    ));
    s.push_str(&format!(
        "\t\t(property \"Value\" \"{}\" (at {} {} 0) (effects (font (size 1.27 1.27)) (justify left){}))\n",
        esc(value), f(px + minx), f(bottom + 3.0), hide
    ));
    s.push_str(&format!(
        "\t\t(property \"Footprint\" \"\" (at {} {} 0) (effects (font (size 1.27 1.27)) (hide yes)))\n",
        f(px), f(py)
    ));
    s.push_str(&format!(
        "\t\t(property \"Datasheet\" \"~\" (at {} {} 0) (effects (font (size 1.27 1.27)) (hide yes)))\n",
        f(px), f(py)
    ));
    for pin in &sym.pins {
        s.push_str(&format!("\t\t(pin \"{}\" (uuid \"{}\"))\n", pin.num, uuid4()));
    }
    s.push_str(&format!(
        "\t\t(instances\n\t\t\t(project \"sculta-pcb\"\n\t\t\t\t(path \"{}\"\n\t\t\t\t\t(reference \"{}\")\n\t\t\t\t\t(unit 1)\n\t\t\t\t)\n\t\t\t)\n\t\t)\n",
        inst_path, esc(reference)
    ));
    s.push_str("\t)\n");
    s
}
