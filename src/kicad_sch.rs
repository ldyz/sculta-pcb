use crate::layout;
use crate::model::{Design, Net};
use crate::symlib::{Sexp, SymLib, Symbol};
use crate::util::{f, uuid4};

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Emit a KiCad 9 (.kicad_sch) schematic:
///  - lib_symbols are the real KiCad library blocks (renamed to <lib>:<name>)
///  - each connected pin gets a short wire stub + local label with the net name
///  - unconnected pins get a no_connect flag
///  - nets containing power_in pins get a PWR_FLAG so ERC sees them driven
pub fn write(d: &Design, pos: &[(f64, f64)], lib: &SymLib) -> String {
    let root = uuid4();

    // nets that contain a power_in pin need a PWR_FLAG
    let mut flag_nets: Vec<&Net> = Vec::new();
    for net in &d.nets {
        let mut need = false;
        for (r, p) in &net.pins {
            if let Some(part) = d.part(r) {
                if let Some(pin) = part.sym.pins.iter().find(|x| &x.num == p) {
                    if pin.ptype == "power_in" {
                        need = true;
                    }
                }
            }
        }
        if need {
            flag_nets.push(net);
        }
    }
    let pwr_flag: Option<std::rc::Rc<Symbol>> = if flag_nets.is_empty() { None } else { lib.get("power:PWR_FLAG").ok() };

    let mut s = String::new();
    s.push_str("(kicad_sch\n");
    s.push_str("\t(version 20250114)\n\t(generator \"eeschema\")\n\t(generator_version \"9.0\")\n");
    s.push_str(&format!("\t(uuid \"{}\")\n", root));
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

    // wires / labels / no_connects for parts
    for (part, &(px, py)) in d.parts.iter().zip(pos) {
        for pin in &part.sym.pins {
            let conn = layout::pin_pos((px, py), pin);
            let out = layout::pin_outward(pin);
            let end = layout::stub_end(conn, out);
            match d.net_of_pin(&part.reference, &pin.num) {
                Some(net) => emit_wire_label(&mut s, conn, end, &net.name),
                None => {
                    s.push_str(&format!("\t(no_connect (at {} {}) (uuid \"{}\"))\n", f(conn.0), f(conn.1), uuid4()));
                }
            }
        }
    }

    // PWR_FLAG instances
    let mut flag_positions: Vec<((f64, f64), &Net)> = Vec::new();
    if let Some(pf) = &pwr_flag {
        for (i, net) in flag_nets.iter().enumerate() {
            let px = 50.8 + (i as f64) * 38.1;
            let py = 190.5;
            flag_positions.push(((px, py), net));
            if let Some(pin) = pf.pins.first() {
                let conn = layout::pin_pos((px, py), pin);
                let out = layout::pin_outward(pin);
                let end = layout::stub_end(conn, out);
                emit_wire_label(&mut s, conn, end, &net.name);
            }
        }
    }

    for (part, &(px, py)) in d.parts.iter().zip(pos) {
        s.push_str(&instance(&part.reference, &part.value, &part.sym, (px, py), &root));
    }
    if let Some(pf) = &pwr_flag {
        for ((px, py), _) in &flag_positions {
            s.push_str(&instance("PWR_FLAG", "PWR_FLAG", pf, (*px, *py), &root));
        }
    }

    s.push_str("\t(sheet_instances\n\t\t(path \"/\"\n\t\t\t(page \"1\")\n\t\t)\n\t)\n");
    s.push_str("\t(embedded_fonts no)\n");
    s.push_str(")\n");
    s
}

fn emit_wire_label(s: &mut String, conn: (f64, f64), end: (f64, f64), net_name: &str) {
    s.push_str(&format!(
        "\t(wire (pts (xy {} {}) (xy {} {})) (stroke (width 0) (type default)) (uuid \"{}\"))\n",
        f(conn.0), f(conn.1), f(end.0), f(end.1), uuid4()
    ));
    s.push_str(&format!(
        "\t(label \"{}\" (at {} {} 0) (effects (font (size 1.27 1.27)) (justify left bottom)) (uuid \"{}\"))\n",
        esc(net_name), f(end.0), f(end.1), uuid4()
    ));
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

fn instance(reference: &str, value: &str, sym: &Symbol, origin: (f64, f64), root: &str) -> String {
    let (px, py) = origin;
    let (minx, _maxx, miny, maxy) = layout::symbol_extent(sym);
    let top = py - maxy;
    let bottom = py - miny;
    let mut s = String::new();
    s.push_str("\t(symbol\n");
    s.push_str(&format!("\t\t(lib_id \"{}\")\n", sym.lib_id));
    s.push_str(&format!("\t\t(at {} {} 0)\n", f(px), f(py)));
    s.push_str("\t\t(unit 1)\n\t\t(exclude_from_sim no)\n\t\t(in_bom yes)\n\t\t(on_board yes)\n\t\t(dnp no)\n");
    s.push_str(&format!("\t\t(uuid \"{}\")\n", uuid4()));
    s.push_str(&format!(
        "\t\t(property \"Reference\" \"{}\" (at {} {} 0) (effects (font (size 1.27 1.27)) (justify left)))\n",
        esc(reference), f(px + minx), f(top - 1.2)
    ));
    s.push_str(&format!(
        "\t\t(property \"Value\" \"{}\" (at {} {} 0) (effects (font (size 1.27 1.27)) (justify left)))\n",
        esc(value), f(px + minx), f(bottom + 3.0)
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
        "\t\t(instances\n\t\t\t(project \"sculta-pcb\"\n\t\t\t\t(path \"/{}\"\n\t\t\t\t\t(reference \"{}\")\n\t\t\t\t\t(unit 1)\n\t\t\t\t)\n\t\t\t)\n\t\t)\n",
        root, esc(reference)
    ));
    s.push_str("\t)\n");
    s
}
