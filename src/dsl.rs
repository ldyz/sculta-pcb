use crate::project::Event;

/// Parse a netlist-first schematic/board DSL into events.
///
///   part <ref> <value> [fp=Lib:Name]
///   net <name>: <ref>.<pin>, <ref>.<pin>, ...
///   board <w>x<h>            (mm)
///   place <ref> <x> <y> [rot] (mm, degrees)
///   pad_edit <ref> <pad|*> [from <w> <h>] [size <w> <h>] [from_drill <d>] [drill <d>]
///   pour  <net> [B.Cu|F.Cu|In1.Cu..InN.Cu|both]
///   page  <name>: ref, ref, ...
pub fn parse(src: &str) -> Result<Vec<Event>, Vec<String>> {
    let mut events = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    for (idx, raw) in src.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let t: Vec<&str> = line.split_whitespace().collect();
        match t[0] {
            "part" => {
                if t.len() < 3 {
                    errors.push(format!("line {}: expected `part <ref> <value> [fp=Lib:Name]`", line_no));
                    continue;
                }
                let mut footprint = None;
                let mut symbol = None;
                for extra in &t[3..] {
                    if let Some(v) = extra.strip_prefix("fp=") {
                        footprint = Some(v.to_string());
                    } else if let Some(v) = extra.strip_prefix("sym=") {
                        symbol = Some(v.to_string());
                    }
                }
                events.push(Event::PartAdd {
                    reference: t[1].to_string(),
                    value: t[2].to_string(),
                    footprint,
                    symbol,
                });
            }
            "net" => {
                let rest = line[3..].trim();
                match rest.find(':') {
                    None => errors.push(format!("line {}: expected `net <name>: ref.pin, ...`", line_no)),
                    Some(colon) => {
                        let name = rest[..colon].trim().to_string();
                        let mut pins = Vec::new();
                        for item in rest[colon + 1..].split(',') {
                            let item = item.trim();
                            if item.is_empty() {
                                continue;
                            }
                            match item.rsplit_once('.') {
                                Some((r, p)) if !r.is_empty() && !p.is_empty() => pins.push(item.to_string()),
                                _ => errors.push(format!(
                                    "line {}: bad pin reference `{}` (expected ref.pin)",
                                    line_no, item
                                )),
                            }
                        }
                        if pins.is_empty() {
                            errors.push(format!("line {}: net {} has no pins", line_no, name));
                        } else {
                            events.push(Event::NetSet { name, pins });
                        }
                    }
                }
            }
            "board" => {
                let parsed = t.get(1).and_then(|s| s.split_once('x')).and_then(|(w, h)| {
                    Some((w.parse::<f64>().ok()?, h.parse::<f64>().ok()?))
                });
                let layers = t.get(2).and_then(|s| s.parse::<u32>().ok());
                match parsed {
                    Some((w, h)) if w > 0.0 && h > 0.0 => events.push(Event::Board { width: Some(w), height: Some(h), layers }),
                    _ => errors.push(format!("line {}: expected `board <w>x<h> [layers]` (mm)", line_no)),
                }
            }
            "place" => {
                if t.len() < 4 {
                    errors.push(format!("line {}: expected `place <ref> <x> <y> [rot]`", line_no));
                    continue;
                }
                let x = t[2].parse::<f64>();
                let y = t[3].parse::<f64>();
                let rot = t.get(4).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                let side = t.get(5).map(|s| s.to_string());
                match (x, y) {
                    (Ok(x), Ok(y)) => events.push(Event::Place {
                        reference: t[1].to_string(),
                        x,
                        y,
                        rot,
                        side,
                    }),
                    _ => errors.push(format!("line {}: place coordinates must be numbers", line_no)),
                }
            }
            "pad_edit" => {
                if t.len() < 3 {
                    errors.push(format!(
                        "line {}: expected `pad_edit <ref> <pad|*> [from <w> <h>] [size <w> <h>] [from_drill <d>] [drill <d>]`",
                        line_no
                    ));
                    continue;
                }
                let reference = t[1].to_string();
                let pad = if t[2] == "*" { None } else { Some(t[2].to_string()) };
                let mut from_size = None;
                let mut size = None;
                let mut from_drill = None;
                let mut drill = None;
                let mut i = 3;
                let mut bad = false;
                while i < t.len() {
                    match t[i] {
                        "from" | "size" => {
                            if i + 2 >= t.len() {
                                bad = true;
                                break;
                            }
                            let wh = match (t[i + 1].parse::<f64>(), t[i + 2].parse::<f64>()) {
                                (Ok(w), Ok(h)) => [w, h],
                                _ => {
                                    bad = true;
                                    break;
                                }
                            };
                            if t[i] == "from" { from_size = Some(wh); } else { size = Some(wh); }
                            i += 3;
                        }
                        "from_drill" | "drill" => {
                            if i + 1 >= t.len() {
                                bad = true;
                                break;
                            }
                            let d = match t[i + 1].parse::<f64>() {
                                Ok(d) => d,
                                Err(_) => {
                                    bad = true;
                                    break;
                                }
                            };
                            if t[i] == "from_drill" { from_drill = Some(d); } else { drill = Some(d); }
                            i += 2;
                        }
                        other => {
                            errors.push(format!("line {}: unknown pad_edit option `{}`", line_no, other));
                            bad = true;
                            break;
                        }
                    }
                }
                if bad {
                    if errors.last().map(|e| !e.contains("pad_edit option")).unwrap_or(true) {
                        errors.push(format!("line {}: bad pad_edit arguments", line_no));
                    }
                    continue;
                }
                if size.is_none() && drill.is_none() {
                    errors.push(format!("line {}: pad_edit needs size and/or drill", line_no));
                    continue;
                }
                events.push(Event::PadEdit { reference, pad, from_size, size, from_drill, drill });
            }
            "page" => {
                let rest = line[4..].trim();
                match rest.find(':') {
                    None => errors.push(format!("line {}: expected `page <name>: ref, ref, ...`", line_no)),
                    Some(colon) => {
                        let name = rest[..colon].trim().to_string();
                        let parts: Vec<String> = rest[colon + 1..]
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        if name.is_empty() || parts.is_empty() {
                            errors.push(format!("line {}: page needs a name and at least one part", line_no));
                        } else {
                            events.push(Event::PageSet { name, parts });
                        }
                    }
                }
            }
            "pour" => {
                if t.len() < 2 {
                    errors.push(format!("line {}: expected `pour <net> [layer]`", line_no));
                    continue;
                }
                let layer = t.get(2).map(|s| s.to_string());
                match &layer {
                    Some(l) if !matches!(l.as_str(), "B.Cu" | "F.Cu" | "both") && !l.ends_with(".Cu") => {
                        errors.push(format!("line {}: pour layer must be F.Cu, B.Cu, InN.Cu or both", line_no))
                    }
                    _ => events.push(Event::Pour { net: t[1].to_string(), layer }),
                }
            }
            other => errors.push(format!("line {}: unknown keyword `{}`", line_no, other)),
        }
    }

    if errors.is_empty() {
        Ok(events)
    } else {
        Err(errors)
    }
}
