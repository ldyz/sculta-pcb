//! Minimal KiCad-compatible S-expression parser / serializer.
//!
//! Atoms and string bodies are kept verbatim, so numbers keep their original
//! precision and strings keep their escapes across a load/save round-trip.
//! The serializer only changes whitespace (KiCad's parser is whitespace
//! insensitive).

#[derive(Clone, Debug, PartialEq)]
pub enum Sexp {
    Atom(String),
    /// Quoted string: inner text kept raw (without the surrounding quotes).
    Str(String),
    List(Vec<Sexp>),
}

pub fn atom(s: impl Into<String>) -> Sexp {
    Sexp::Atom(s.into())
}

pub fn string(s: impl Into<String>) -> Sexp {
    Sexp::Str(s.into())
}

pub fn list(v: Vec<Sexp>) -> Sexp {
    Sexp::List(v)
}

impl Sexp {
    pub fn as_atom(&self) -> Option<&str> {
        match self {
            Sexp::Atom(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Sexp::Str(s) | Sexp::Atom(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        self.as_str()?.parse().ok()
    }

    pub fn as_list(&self) -> Option<&[Sexp]> {
        match self {
            Sexp::List(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_list_mut(&mut self) -> Option<&mut Vec<Sexp>> {
        match self {
            Sexp::List(v) => Some(v),
            _ => None,
        }
    }

    /// Head keyword of a list: `(head ...)`.
    pub fn head(&self) -> Option<&str> {
        self.as_list()?.first()?.as_atom()
    }

    /// First child list whose head is `key`.
    pub fn get(&self, key: &str) -> Option<&Sexp> {
        self.as_list()?.iter().find(|x| x.head() == Some(key))
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut Sexp> {
        self.as_list_mut()?.iter_mut().find(|x| x.head() == Some(key))
    }

    /// All child lists whose head is `key`.
    pub fn get_all(&self, key: &str) -> Vec<&Sexp> {
        match self.as_list() {
            Some(v) => v.iter().filter(|x| x.head() == Some(key)).collect(),
            None => Vec::new(),
        }
    }

    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// Numeric arguments after the head keyword: `(at 1 2 3)` -> [1, 2, 3].
    pub fn args_f64(&self) -> Vec<f64> {
        match self.as_list() {
            Some(v) => v.iter().skip(1).filter_map(|x| x.as_f64()).collect(),
            None => Vec::new(),
        }
    }

    /// Build `(head a b ...)` from existing sexps.
    pub fn call(head: &str, args: Vec<Sexp>) -> Sexp {
        let mut v = Vec::with_capacity(args.len() + 1);
        v.push(Sexp::Atom(head.to_string()));
        v.extend(args);
        Sexp::List(v)
    }
}

pub fn parse(input: &str) -> Result<Sexp, String> {
    let b = input.as_bytes();
    let mut i = 0usize;
    let node = parse_one(b, &mut i)?;
    skip_ws(b, &mut i);
    if i != b.len() {
        return Err(format!("sexpr: trailing data at byte {}", i));
    }
    Ok(node)
}

fn skip_ws(b: &[u8], i: &mut usize) {
    while *i < b.len() && b[*i].is_ascii_whitespace() {
        *i += 1;
    }
}

fn parse_one(b: &[u8], i: &mut usize) -> Result<Sexp, String> {
    skip_ws(b, i);
    if *i >= b.len() {
        return Err("sexpr: unexpected end of input".to_string());
    }
    match b[*i] {
        b'(' => {
            *i += 1;
            let mut items = Vec::new();
            loop {
                skip_ws(b, i);
                if *i >= b.len() {
                    return Err("sexpr: unclosed '('".to_string());
                }
                if b[*i] == b')' {
                    *i += 1;
                    return Ok(Sexp::List(items));
                }
                items.push(parse_one(b, i)?);
            }
        }
        b')' => Err(format!("sexpr: unexpected ')' at byte {}", *i)),
        b'"' => {
            *i += 1;
            let start = *i;
            while *i < b.len() {
                match b[*i] {
                    b'\\' => {
                        *i += 2;
                    }
                    b'"' => {
                        let s = String::from_utf8_lossy(&b[start..*i]).to_string();
                        *i += 1;
                        return Ok(Sexp::Str(s));
                    }
                    _ => *i += 1,
                }
            }
            Err("sexpr: unterminated string".to_string())
        }
        _ => {
            let start = *i;
            while *i < b.len() && !b[*i].is_ascii_whitespace() && b[*i] != b'(' && b[*i] != b')' {
                *i += 1;
            }
            Ok(Sexp::Atom(String::from_utf8_lossy(&b[start..*i]).to_string()))
        }
    }
}

fn is_scalar(n: &Sexp) -> bool {
    !matches!(n, Sexp::List(_))
}

fn write_one(n: &Sexp, depth: usize, out: &mut String) {
    match n {
        Sexp::Atom(s) => out.push_str(s),
        Sexp::Str(s) => {
            out.push('"');
            out.push_str(s);
            out.push('"');
        }
        Sexp::List(items) => {
            out.push('(');
            if items.is_empty() {
                out.push(')');
                return;
            }
            // head keyword plus any immediately following scalars (footprint
            // name, property strings, ...) always stay on the opening-paren line
            write_one(&items[0], depth + 1, out);
            let mut k = 1usize;
            while k < items.len() && is_scalar(&items[k]) {
                out.push(' ');
                write_one(&items[k], depth + 1, out);
                k += 1;
            }
            if k < items.len() {
                for it in items.iter().skip(k) {
                    out.push('\n');
                    for _ in 0..=depth {
                        out.push('\t');
                    }
                    write_one(it, depth + 1, out);
                }
                out.push('\n');
                for _ in 0..depth {
                    out.push('\t');
                }
            }
            out.push(')');
        }
    }
}

/// Serialize a node with KiCad-style indentation (one item per line, short
/// scalar-only lists inline).
pub fn write(n: &Sexp) -> String {
    let mut out = String::new();
    write_one(n, 0, &mut out);
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let src = "(kicad_pcb (version 20241229) (net 0 \"\") (segment (start 1.25 2.5) (end 3 4)))\n";
        let a = parse(src).unwrap();
        let out = write(&a);
        let b = parse(&out).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn escapes() {
        let a = parse("(s \"a \\\"b\\\\\" x)").unwrap();
        assert_eq!(write(&a), "(s \"a \\\"b\\\\\" x)\n");
        assert_eq!(parse(&write(&a)).unwrap(), a);
    }

    #[test]
    fn head_stays_on_paren_line() {
        let a = parse("(kicad_pcb (general (thickness 1.6) (legacy_teardrops no)))").unwrap();
        let o = write(&a);
        assert!(o.starts_with("(kicad_pcb\n\t(general\n\t\t(thickness 1.6)\n\t\t(legacy_teardrops no)\n\t)\n)"), "got: {}", o);
        assert_eq!(parse(&o).unwrap(), a);
    }

    #[test]
    fn helpers() {
        let a = parse("(pad \"1\" smd rect (at -0.51 0 90) (size 0.54 0.64))").unwrap();
        assert_eq!(a.head(), Some("pad"));
        assert_eq!(a.get("at").unwrap().args_f64(), vec![-0.51, 0.0, 90.0]);
    }
}
