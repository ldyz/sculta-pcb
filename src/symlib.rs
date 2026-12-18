// S-expression parser + loader for KiCad .kicad_sym symbol libraries.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

#[derive(Debug, Clone)]
pub enum Sexp {
    Atom(String),
    Str(String),
    List(Vec<Sexp>),
}

impl Sexp {
    pub fn list(&self) -> Option<&[Sexp]> {
        match self {
            Sexp::List(v) => Some(v),
            _ => None,
        }
    }
    pub fn head(&self) -> Option<&str> {
        match self.list()?.first()? {
            Sexp::Atom(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Sexp::Atom(s) | Sexp::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn str_at(&self, i: usize) -> Option<&str> {
        self.list()?.get(i)?.as_str()
    }
    pub fn find(&self, head: &str) -> Option<&Sexp> {
        self.list()?.iter().find(|x| x.head() == Some(head))
    }
    pub fn find_all(&self, head: &str) -> Vec<&Sexp> {
        match self.list() {
            Some(v) => v.iter().filter(|x| x.head() == Some(head)).collect(),
            None => Vec::new(),
        }
    }
    /// Does this list contain the bare atom `word` at top level?
    pub fn has_atom(&self, word: &str) -> bool {
        match self.list() {
            Some(v) => v.iter().any(|x| matches!(x, Sexp::Atom(a) if a == word)),
            None => false,
        }
    }
    pub fn dump(&self) -> String {
        match self {
            Sexp::Atom(a) => a.clone(),
            Sexp::Str(v) => format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\"")),
            Sexp::List(items) => {
                let mut out = String::new();
                out.push('(');
                for (k, it) in items.iter().enumerate() {
                    if k > 0 {
                        out.push(' ');
                    }
                    out.push_str(&it.dump());
                }
                out.push(')');
                out
            }
        }
    }
}

pub fn parse_all(src: &str) -> Result<Vec<Sexp>, String> {
    let b: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        let c = b[i];
        if c == '(' {
            let (s, ni) = parse_list(&b, i)?;
            out.push(s);
            i = ni;
        } else if c.is_whitespace() {
            i += 1;
        } else {
            return Err(format!("unexpected char '{}' at {}", c, i));
        }
    }
    Ok(out)
}

fn parse_list(b: &[char], start: usize) -> Result<(Sexp, usize), String> {
    let mut i = start + 1;
    let mut items = Vec::new();
    loop {
        if i >= b.len() {
            return Err("unexpected EOF in list".to_string());
        }
        let c = b[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == ')' {
            return Ok((Sexp::List(items), i + 1));
        }
        if c == '(' {
            let (s, ni) = parse_list(b, i)?;
            items.push(s);
            i = ni;
            continue;
        }
        if c == '"' {
            let mut s = String::new();
            i += 1;
            while i < b.len() {
                let c = b[i];
                if c == '\\' && i + 1 < b.len() {
                    s.push(b[i + 1]);
                    i += 2;
                    continue;
                }
                if c == '"' {
                    i += 1;
                    break;
                }
                s.push(c);
                i += 1;
            }
            items.push(Sexp::Str(s));
            continue;
        }
        let mut s = String::new();
        while i < b.len() && !b[i].is_whitespace() && b[i] != '(' && b[i] != ')' {
            s.push(b[i]);
            i += 1;
        }
        items.push(Sexp::Atom(s));
    }
}

#[derive(Clone, Debug)]
pub struct Pin {
    pub num: String,
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub angle: f64,
    pub length: f64,
    pub ptype: String,
}

#[derive(Clone, Debug)]
pub enum Shape {
    Rect { x1: f64, y1: f64, x2: f64, y2: f64 },
    Poly(Vec<(f64, f64)>),
    Circle { x: f64, y: f64, r: f64 },
}

#[derive(Debug)]
pub struct Symbol {
    pub lib_id: String,
    pub name: String,
    /// Top-level (symbol "<name>" ...) block, ready to embed into lib_symbols after renaming.
    pub block: Sexp,
    pub pins: Vec<Pin>,
    pub shapes: Vec<Shape>,
    pub show_pin_names: bool,
    pub pin_name_offset: f64,
    /// `Footprint` property from the library symbol ("Lib:Name"), if any.
    pub footprint: Option<String>,
    pub description: String,
}

pub struct SymLib {
    dir: String,
    cache: RefCell<HashMap<String, Rc<Symbol>>>,
}

fn num(s: Option<&str>, what: &str) -> Result<f64, String> {
    s.ok_or_else(|| format!("missing number for {}", what))?
        .parse::<f64>()
        .map_err(|e| format!("bad number for {}: {}", what, e))
}

fn xy_list(pts: &Sexp) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    for p in pts.find_all("xy") {
        if let (Some(x), Some(y)) = (p.str_at(1), p.str_at(2)) {
            if let (Ok(x), Ok(y)) = (x.parse(), y.parse()) {
                out.push((x, y));
            }
        }
    }
    out
}

/// Unit/style from a sub-symbol name like "NE555D_1_1" or "R_0_1".
fn unit_style(sub_name: &str) -> (u32, u32) {
    let parts: Vec<&str> = sub_name.rsplit('_').take(2).collect();
    if parts.len() == 2 {
        let style = parts[0].parse().unwrap_or(0);
        let unit = parts[1].parse().unwrap_or(0);
        (unit, style)
    } else {
        (0, 0)
    }
}

impl Symbol {
    fn from_block(lib_id: &str, block: Sexp) -> Result<Symbol, String> {
        let name = block.str_at(1).unwrap_or("").to_string();
        let mut show_pin_names = true;
        let mut pin_name_offset = 0.0;
        if let Some(pn) = block.find("pin_names") {
            if pn.has_atom("hide") {
                show_pin_names = false;
            }
            if let Some(off) = pn.find("offset") {
                pin_name_offset = off.str_at(1).and_then(|s| s.parse().ok()).unwrap_or(0.0);
            }
        }

        let mut footprint = None;
        let mut description = String::new();
        for prop in block.find_all("property") {
            match prop.str_at(1) {
                Some("Footprint") => {
                    if let Some(v) = prop.str_at(2) {
                        if !v.is_empty() {
                            footprint = Some(v.to_string());
                        }
                    }
                }
                Some("Description" | "ki_description") => {
                    if let Some(v) = prop.str_at(2) {
                        description = v.to_string();
                    }
                }
                _ => {}
            }
        }

        let mut pins: Vec<Pin> = Vec::new();
        let mut shapes: Vec<Shape> = Vec::new();
        for sub in block.find_all("symbol") {
            let sub_name = sub.str_at(1).unwrap_or("");
            let (unit, style) = unit_style(sub_name);
            if unit > 1 || style > 1 {
                continue;
            }
            for p in sub.find_all("pin") {
                // (pin TYPE STYLE (at x y a) (length L) (name "..." ...) (number "..." ...))
                let ptype = p.str_at(1).unwrap_or("passive").to_string();
                let at = p.find("at");
                let len = p.find("length").and_then(|l| l.str_at(1)).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                let pname = p.find("name").and_then(|n| n.str_at(1)).unwrap_or("~").to_string();
                let pnum = p.find("number").and_then(|n| n.str_at(1)).unwrap_or("").to_string();
                if let (Some(at), false) = (at, pnum.is_empty()) {
                    let x = num(at.str_at(1), "pin x")?;
                    let y = num(at.str_at(2), "pin y")?;
                    let angle = num(at.str_at(3), "pin angle")?;
                    if !pins.iter().any(|q| q.num == pnum) {
                        pins.push(Pin { num: pnum, name: pname, x, y, angle, length: len, ptype });
                    }
                }
            }
            for r in sub.find_all("rectangle") {
                if let (Some(st), Some(en)) = (r.find("start"), r.find("end")) {
                    shapes.push(Shape::Rect {
                        x1: num(st.str_at(1), "rect x1")?,
                        y1: num(st.str_at(2), "rect y1")?,
                        x2: num(en.str_at(1), "rect x2")?,
                        y2: num(en.str_at(2), "rect y2")?,
                    });
                }
            }
            for pl in sub.find_all("polyline") {
                if let Some(pts) = pl.find("pts") {
                    let v = xy_list(pts);
                    if v.len() >= 2 {
                        shapes.push(Shape::Poly(v));
                    }
                }
            }
            for a in sub.find_all("arc") {
                if let (Some(st), Some(mid), Some(en)) = (a.find("start"), a.find("mid"), a.find("end")) {
                    let nums = |n: &Sexp| -> Option<(f64, f64)> {
                        Some((num(n.str_at(1), "arc x").ok()?, num(n.str_at(2), "arc y").ok()?))
                    };
                    if let (Some(p0), Some(p1), Some(p2)) = (nums(st), nums(mid), nums(en)) {
                        let pts = crate::geom::arc_points(p0, p1, p2);
                        if pts.len() >= 2 {
                            shapes.push(Shape::Poly(pts));
                        }
                    }
                }
            }
            for c in sub.find_all("circle") {
                if let (Some(ct), Some(rad)) = (c.find("center"), c.find("radius")) {
                    shapes.push(Shape::Circle {
                        x: num(ct.str_at(1), "circle x")?,
                        y: num(ct.str_at(2), "circle y")?,
                        r: num(rad.str_at(1), "circle r")?,
                    });
                }
            }
        }
        Ok(Symbol {
            lib_id: lib_id.to_string(),
            name,
            block,
            pins,
            shapes,
            show_pin_names,
            pin_name_offset,
            footprint,
            description,
        })
    }
}

impl SymLib {
    pub fn new(dir: &str) -> Self {
        SymLib { dir: dir.to_string(), cache: RefCell::new(HashMap::new()) }
    }

    pub fn dir(&self) -> &str {
        &self.dir
    }

    /// Load `lib:name` from `<dir>/<lib>.kicad_sym`.
    pub fn get(&self, lib_id: &str) -> Result<Rc<Symbol>, String> {
        if let Some(s) = self.cache.borrow().get(lib_id) {
            return Ok(s.clone());
        }
        let (lib, name) = lib_id
            .split_once(':')
            .ok_or_else(|| format!("lib_id '{}' must be '<lib>:<name>'", lib_id))?;
        let path = format!("{}/{}.kicad_sym", self.dir, lib);
        let src = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {}", path, e))?;
        let tree = parse_all(&src).map_err(|e| format!("parse {}: {}", path, e))?;
        let lib_node = tree.into_iter().next().ok_or_else(|| format!("{}: empty", path))?;
        let block = lib_node
            .find_all("symbol")
            .into_iter()
            .find(|s| s.head() == Some("symbol") && s.str_at(1) == Some(name))
            .ok_or_else(|| format!("symbol '{}' not found in {}", name, path))?
            .clone();
        let sym = Rc::new(Symbol::from_block(lib_id, block)?);
        self.cache.borrow_mut().insert(lib_id.to_string(), sym.clone());
        Ok(sym)
    }
}

/// Map a part's reference + value to a KiCad lib_id (spike: tiny heuristic table).
pub fn infer_lib_id(reference: &str, value: &str) -> Option<&'static str> {
    let v = value.to_ascii_lowercase();
    let r = reference.to_ascii_uppercase();
    if v.contains("555") {
        return Some("Timer:NE555D");
    }
    if v.contains("led") || r.starts_with("LED") {
        return Some("Device:LED");
    }
    if r.starts_with('D') || v.contains("1n4148") || v.contains("1n400") || v.contains("1n58") {
        return Some("Device:D");
    }
    if r.starts_with('L') {
        return Some("Device:L");
    }
    if r.starts_with('Y') || v.contains("crystal") || v.contains("mhz") {
        return Some("Device:Crystal");
    }
    if v.ends_with('f') || r.starts_with('C') {
        return Some("Device:C");
    }
    if v.ends_with('k') || v.ends_with('r') || v.contains("ohm") || r.starts_with('R') {
        return Some("Device:R");
    }
    None
}

/// Default footprint (lib, name) per KiCad symbol lib_id (spike table, 0805 passives).
pub fn default_footprint(lib_id: &str) -> Option<(&'static str, &'static str)> {
    match lib_id {
        "Device:R" => Some(("Resistor_SMD", "R_0805_2012Metric")),
        "Device:C" => Some(("Capacitor_SMD", "C_0805_2012Metric")),
        "Device:LED" => Some(("LED_SMD", "LED_0805_2012Metric")),
        "Device:D" => Some(("Diode_SMD", "D_SOD-123")),
        "Device:L" => Some(("Inductor_SMD", "L_0805_2012Metric")),
        "Device:Crystal" => Some(("Crystal", "Crystal_HC49-4H_Vertical")),
        "Timer:NE555D" => Some(("Package_SO", "SOIC-8_3.9x4.9mm_P1.27mm")),
        _ => None,
    }
}

fn quoted_after<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(prefix)?;
    let rest = rest.strip_prefix('"')?;
    rest.find('"').map(|i| &rest[..i])
}

/// Text-scan all `.kicad_sym` libraries for top-level symbols whose name or
/// description matches `query` (case-insensitive, all words must match).
/// Returns (lib_id, description, footprint) triples.
pub fn search_symbols(dir: &str, query: &str, limit: usize) -> Vec<(String, String, String)> {
    let terms: Vec<String> = query.to_lowercase().split_whitespace().map(|s| s.to_string()).collect();
    let mut out: Vec<(String, String, String)> = Vec::new();
    let mut files: Vec<_> = match std::fs::read_dir(dir) {
        Ok(rd) => rd.flatten().map(|e| e.path()).filter(|p| p.extension().map(|x| x == "kicad_sym").unwrap_or(false)).collect(),
        Err(_) => return out,
    };
    files.sort();
    'outer: for f in files {
        let lib = f.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let Ok(src) = std::fs::read_to_string(&f) else { continue };
        let mut cur: Option<(String, String, String)> = None;
        let flush = |cur: &mut Option<(String, String, String)>, out: &mut Vec<(String, String, String)>| {
            if let Some((name, desc, fp)) = cur.take() {
                let hay = format!("{} {}", name, desc).to_lowercase();
                if terms.iter().all(|t| hay.contains(t)) {
                    out.push((format!("{}:{}", lib, name), desc, fp));
                }
            }
        };
        for line in src.lines() {
            if let Some(name) = quoted_after(line, "\t(symbol ") {
                flush(&mut cur, &mut out);
                if out.len() >= limit {
                    break 'outer;
                }
                cur = Some((name.to_string(), String::new(), String::new()));
            } else if let Some((_, desc, fp)) = cur.as_mut() {
                if let Some(v) = quoted_after(line.trim_start(), "(property \"Description\" ") {
                    *desc = v.to_string();
                } else if let Some(v) = quoted_after(line.trim_start(), "(property \"Footprint\" ") {
                    *fp = v.to_string();
                }
            }
        }
        flush(&mut cur, &mut out);
    }
    out.truncate(limit);
    out
}

/// Search footprint names (`<Lib>:<Name>`) under the KiCad footprint root.
/// `lib` filters the library (prefix match, case-insensitive); empty = all.
pub fn search_footprints(root: &str, lib: &str, query: &str, limit: usize) -> Vec<String> {
    let q = query.to_lowercase();
    let lq = lib.to_lowercase();
    let mut out = Vec::new();
    let mut libs: Vec<_> = match std::fs::read_dir(root) {
        Ok(rd) => rd.flatten().map(|e| e.path()).filter(|p| p.extension().map(|x| x == "pretty").unwrap_or(false)).collect(),
        Err(_) => return out,
    };
    libs.sort();
    for lp in libs {
        let lname = lp.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        if !lq.is_empty() && !lname.to_lowercase().contains(&lq) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&lp) else { continue };
        let mut names: Vec<String> = rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".kicad_mod"))
            .map(|n| n[..n.len() - ".kicad_mod".len()].to_string())
            .filter(|n| n.to_lowercase().contains(&q))
            .collect();
        names.sort();
        for n in names {
            out.push(format!("{}:{}", lname, n));
            if out.len() >= limit {
                return out;
            }
        }
    }
    out
}
