// Minimal stdio MCP server (newline-delimited JSON-RPC 2.0) exposing the
// event-sourced schematic/PCB toolchain to AI agents.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::project::{self, Event};
use crate::symlib::SymLib;

pub struct Server {
    pub dir: PathBuf,
    pub lib: SymLib,
}

fn text_result(s: String, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": s }], "isError": is_error })
}

fn ok(s: impl Into<String>) -> Value {
    text_result(s.into(), false)
}

fn err(s: impl Into<String>) -> Value {
    text_result(s.into(), true)
}

fn arg_str(args: &Value, k: &str) -> Option<String> {
    args.get(k).and_then(|v| v.as_str()).map(|s| s.to_string())
}

fn arg_f64(args: &Value, k: &str) -> Option<f64> {
    args.get(k).and_then(|v| v.as_f64())
}

impl Server {
    pub fn new(dir: PathBuf, lib: SymLib) -> Self {
        Server { dir, lib }
    }

    fn out(&self) -> PathBuf {
        project::outdir_of(&self.dir)
    }

    fn append(&self, ev: Event) -> Result<(), String> {
        project::append_event(&self.dir, &ev)
    }

    fn tools() -> Value {
        let part = json!({"type": "string", "description": "part reference, e.g. R1, U1"});
        json!([
            {
                "name": "sym_search",
                "description": "Search the KiCad symbol libraries by keyword (name/description). Returns lib:name, description and the symbol's default footprint. Use the result with part_add's `symbol` (and `footprint`) args.",
                "inputSchema": {"type": "object", "properties": {
                    "query": {"type": "string", "description": "keywords, e.g. '7805 regulator', 'opamp', 'atmega'"},
                    "limit": {"type": "integer", "minimum": 1}
                }, "required": ["query"]}
            },
            {
                "name": "fp_search",
                "description": "Search KiCad footprint names (Lib:Name) by substring. Optionally filter by library name substring.",
                "inputSchema": {"type": "object", "properties": {
                    "query": {"type": "string", "description": "footprint name substring, e.g. SOIC-8, 0805, TO-220"},
                    "lib": {"type": "string", "description": "optional library substring, e.g. Package_SO"},
                    "limit": {"type": "integer", "minimum": 1}
                }, "required": ["query"]}
            },
            {
                "name": "design_reset",
                "description": "Clear the whole design (events.jsonl is backed up to events.bak.jsonl).",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "part_add",
                "description": "Add or update a part. Symbol is inferred from reference+value (R*, C*, LED*, D*, L*, Y*, *555*) when `symbol` is omitted. Optional footprint 'Lib:Name'; defaults are 0805 passives, SOD-123 diode, SOIC-8 for NE555.",
                "inputSchema": {"type": "object", "properties": {
                    "reference": part,
                    "value": {"type": "string", "description": "e.g. 10k, 10uF, NE555, LED"},
                    "footprint": {"type": "string", "description": "optional KiCad footprint 'Lib:Name'"},
                    "symbol": {"type": "string", "description": "optional KiCad symbol 'Lib:Name' (overrides inference from reference+value); pair with footprint"}
                }, "required": ["reference", "value"]}
            },
            {
                "name": "part_remove",
                "description": "Remove a part (also strips it from nets and placements).",
                "inputSchema": {"type": "object", "properties": {"reference": part}, "required": ["reference"]}
            },
            {
                "name": "net_set",
                "description": "Create or replace a net with its list of pins. Pin format: 'REF.PIN' e.g. 'U1.8'. A pin can only be in one net.",
                "inputSchema": {"type": "object", "properties": {
                    "name": {"type": "string"},
                    "pins": {"type": "array", "items": {"type": "string", "description": "REF.PIN"}}
                }, "required": ["name", "pins"]}
            },
            {
                "name": "net_remove",
                "description": "Remove a net.",
                "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}
            },
            {
                "name": "sch_check",
                "description": "Validate the netlist (unknown parts/pins, pins in two nets, unconnected pins, <2-pin nets). Returns pins per part with net assignment.",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "sch_render",
                "description": "Write out/schematic.svg and out/schematic.kicad_sch (one file per page for multi-page designs), then run KiCad ERC (cached by content hash). Use the Read tool on out/schematic.png (and out/schematic_<page>.png) to view.",
                "inputSchema": {"type": "object", "properties": {"erc": {"type": "boolean", "description": "run kicad-cli ERC (default true)"}}}
            },
            {
                "name": "page_set",
                "description": "Assign parts to a named hierarchical schematic page (child sheet). Parts not on any page stay on the root sheet. Nets spanning pages or with power pins become global labels automatically.",
                "inputSchema": {"type": "object", "properties": {
                    "name": {"type": "string", "description": "page/sheet name, e.g. input, power, mcu"},
                    "parts": {"type": "array", "items": {"type": "string", "description": "part reference, e.g. U1"}}
                }, "required": ["name", "parts"]}
            },
            {
                "name": "page_remove",
                "description": "Remove a schematic page; its parts move back to the root sheet.",
                "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}
            },
            {
                "name": "board_build",
                "description": "Build out/board.kicad_pcb from the design. Parts with a `place` event keep their position; the rest are auto-placed on a grid and their positions are recorded as place events. Optional board width/height in mm.",
                "inputSchema": {"type": "object", "properties": {
                    "width": {"type": "number"}, "height": {"type": "number"}
                }}
            },
            {
                "name": "pcb_pour",
                "description": "Add (or replace) a copper pour/zone for a net, e.g. GND on the bottom layer. The zone is created and filled after routing; it does not replace traces.",
                "inputSchema": {"type": "object", "properties": {
                    "net": {"type": "string", "description": "net name, default GND"},
                    "layer": {"type": "string", "enum": ["B.Cu", "F.Cu", "both"], "description": "default B.Cu"}
                }}
            },
            {
                "name": "pcb_pour_remove",
                "description": "Remove a copper pour.",
                "inputSchema": {"type": "object", "properties": {"net": {"type": "string"}}, "required": ["net"]}
            },
            {
                "name": "pcb_place",
                "description": "Move a part on the board to absolute (x, y) mm with optional rotation (deg). Only records the placement; call pcb_route to rebuild+route.",
                "inputSchema": {"type": "object", "properties": {
                    "reference": part,
                    "x": {"type": "number"}, "y": {"type": "number"},
                    "rot": {"type": "number"}
                }, "required": ["reference", "x", "y"]}
            },
            {
                "name": "pcb_check",
                "description": "Run KiCad DRC on out/board.kicad_pcb (builds the board first if missing). Reports errors, warnings, unconnected items and violation categories.",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "pcb_route",
                "description": "Rebuild out/board.kicad_pcb from the design, export DSN, run Freerouting, import SES, run DRC. Only when DRC is clean (0 errors, 0 unconnected) is the design marked routed.",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "pcb_render",
                "description": "Write out/board.svg and out/board.png (top copper + silkscreen + outline). Use the Read tool on out/board.png to view.",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "export_fab",
                "description": "Export manufacturing files to out/fab/ (Gerbers, drill, pos.csv, bom.csv) and out/board_fab.zip. Refused unless the board is routed and DRC is clean.",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "undo",
                "description": "Remove the last N events (default 1) from the event log.",
                "inputSchema": {"type": "object", "properties": {"n": {"type": "integer", "minimum": 1}}}
            },
            {
                "name": "status",
                "description": "Summary of current design state: parts, nets, board size, placements, routed flag, event count, output files.",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "events",
                "description": "List recorded events as JSON lines. Optional `since` index (0-based) returns only later events.",
                "inputSchema": {"type": "object", "properties": {"since": {"type": "integer", "minimum": 0}}}
            }
        ])
    }

    pub fn call_tool(&self, name: &str, a: &Value) -> Value {
        match self.dispatch(name, a) {
            Ok(s) => ok(s),
            Err(e) => err(e),
        }
    }

    fn dispatch(&self, name: &str, a: &Value) -> Result<String, String> {
        let dir = &self.dir;
        match name {
            "sym_search" => {
                let query = arg_str(a, "query").ok_or("missing query")?;
                let limit = a.get("limit").and_then(|v| v.as_u64()).unwrap_or(15) as usize;
                let res = crate::symlib::search_symbols(self.lib.dir(), &query, limit);
                if res.is_empty() {
                    return Ok(format!("no symbols match '{}'", query));
                }
                let mut s = String::new();
                for (lib_id, desc, fp) in res {
                    s.push_str(&format!("{} | {} | fp: {}\n", lib_id, desc, if fp.is_empty() { "-" } else { &fp }));
                }
                Ok(s)
            }
            "fp_search" => {
                let query = arg_str(a, "query").unwrap_or_default();
                let lib = arg_str(a, "lib").unwrap_or_default();
                let limit = a.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
                let root = std::env::var("KICAD_FOOTPRINT_DIR").unwrap_or_else(|_| "/usr/share/kicad/footprints".to_string());
                let res = crate::symlib::search_footprints(&root, &lib, &query, limit);
                if res.is_empty() {
                    return Ok(format!("no footprints match '{}' (lib '{}')", query, lib));
                }
                Ok(res.join("\n"))
            }
            "design_reset" => {
                let ev = project::events_path(dir);
                if ev.exists() {
                    let _ = std::fs::copy(&ev, dir.join("events.bak.jsonl"));
                    std::fs::write(&ev, "").map_err(|e| e.to_string())?;
                }
                Ok("design reset".to_string())
            }
            "part_add" => {
                let reference = arg_str(a, "reference").ok_or("missing reference")?;
                let value = arg_str(a, "value").ok_or("missing value")?;
                let footprint = arg_str(a, "footprint");
                let symbol = arg_str(a, "symbol");
                let st = project::load_state(dir);
                let mut probe = st.clone();
                let ev = Event::PartAdd { reference: reference.clone(), value: value.clone(), footprint: footprint.clone(), symbol: symbol.clone() };
                probe.apply(&ev);
                let d = probe.design(&self.lib).map_err(|e| e.join("\n"))?;
                let p = d.part(&reference).unwrap();
                let pins: Vec<String> = p.sym.pins.iter().map(|pd| format!("{}({})", pd.num, pd.name)).collect();
                self.append(ev)?;
                Ok(format!(
                    "added {} = {} symbol={} footprint={}\npins: {}",
                    reference,
                    value,
                    p.sym.lib_id,
                    p.footprint
                        .clone()
                        .or_else(|| p.sym.footprint.clone())
                        .or_else(|| crate::symlib::default_footprint(&p.sym.lib_id).map(|(l, n)| format!("{}:{}", l, n)))
                        .unwrap_or("(none)".into()),
                    pins.join(" ")
                ))
            }
            "part_remove" => {
                let reference = arg_str(a, "reference").ok_or("missing reference")?;
                let st = project::load_state(dir);
                if !st.parts.iter().any(|p| p.reference == reference) {
                    return Err(format!("no such part {}", reference));
                }
                self.append(Event::PartRemove { reference: reference.clone() })?;
                Ok(format!("removed {}", reference))
            }
            "net_set" => {
                let name = arg_str(a, "name").ok_or("missing name")?;
                let pins: Vec<String> = a
                    .get("pins")
                    .and_then(|v| v.as_array())
                    .ok_or("pins must be an array")?
                    .iter()
                    .map(|v| v.as_str().map(|s| s.to_string()).ok_or_else(|| "pins must be strings".to_string()))
                    .collect::<Result<_, _>>()?;
                self.append(Event::NetSet { name: name.clone(), pins: pins.clone() })?;
                Ok(format!("net {} = {}", name, pins.join(", ")))
            }
            "net_remove" => {
                let name = arg_str(a, "name").ok_or("missing name")?;
                self.append(Event::NetRemove { name: name.clone() })?;
                Ok(format!("removed net {}", name))
            }
            "sch_check" => {
                let st = project::load_state(dir);
                let d = st.design(&self.lib).map_err(|e| e.join("\n"))?;
                let rep = d.check();
                let mut s = project::design_summary(&d, &rep.warnings);
                if !rep.errors.is_empty() {
                    s = format!("ERRORS:\n{}\n{}", rep.errors.join("\n"), s);
                }
                Ok(s)
            }
            "page_set" => {
                let name = arg_str(a, "name").ok_or("missing name")?;
                let parts: Vec<String> = a
                    .get("parts")
                    .and_then(|v| v.as_array())
                    .ok_or("parts must be an array")?
                    .iter()
                    .map(|v| v.as_str().map(|s| s.to_string()).ok_or_else(|| "parts must be strings".to_string()))
                    .collect::<Result<_, _>>()?;
                let st = project::load_state(dir);
                for r in &parts {
                    if !st.parts.iter().any(|p| &p.reference == r) {
                        return Err(format!("no such part {}", r));
                    }
                }
                self.append(Event::PageSet { name: name.clone(), parts: parts.clone() })?;
                Ok(format!("page {} = [{}] — call sch_render to write the pages", name, parts.join(", ")))
            }
            "page_remove" => {
                let name = arg_str(a, "name").ok_or("missing name")?;
                self.append(Event::PageRemove { name: name.clone() })?;
                Ok(format!("removed page {} (its parts are back on the root sheet)", name))
            }
            "sch_render" => {
                let st = project::load_state(dir);
                let summ = project::write_schematic(&st, &self.lib, &self.out()).map_err(|e| e.join("\n"))?;
                let mut s = summ;
                // rasterize every schematic*.svg page to PNG
                let mut svgs: Vec<PathBuf> = Vec::new();
                if let Ok(rd) = std::fs::read_dir(self.out()) {
                    for e in rd.flatten() {
                        let n = e.file_name().to_string_lossy().to_string();
                        if n.starts_with("schematic") && n.ends_with(".svg") {
                            svgs.push(e.path());
                        }
                    }
                }
                svgs.sort();
                for svg in svgs {
                    let png = svg.with_extension("png");
                    s.push_str(&format!("svg: {}", svg.display()));
                    let ok = std::process::Command::new("rsvg-convert")
                        .args(["-w", "1600", svg.to_str().unwrap(), "-o", png.to_str().unwrap()])
                        .output()
                        .map(|o| o.status.success())
                        .unwrap_or(false);
                    if ok {
                        s.push_str(&format!("  png: {}", png.display()));
                    }
                    s.push('\n');
                }
                if a.get("erc").and_then(|v| v.as_bool()).unwrap_or(true) {
                    let erc = project::run_erc(&self.out().join("schematic.kicad_sch"))?;
                    s.push_str(&format!("ERC: errors={} warnings={}\n", erc.errors, erc.warnings));
                    for d in &erc.details {
                        s.push_str(&format!("  {}\n", d));
                    }
                }
                Ok(s)
            }
            "board_build" => {
                let mut st = project::load_state(dir);
                if let Some(w) = arg_f64(a, "width") {
                    if let Some(h) = arg_f64(a, "height") {
                        self.append(Event::Board { width: Some(w), height: Some(h) })?;
                        st.apply(&Event::Board { width: Some(w), height: Some(h) });
                    }
                }
                let rep = project::build_board(&st, &self.lib, &self.out())?;
                let mut recorded = Vec::new();
                for bp in &rep.parts {
                    if st.place_of(bp.reference()).is_none() {
                        self.append(Event::Place { reference: bp.reference().to_string(), x: bp.x, y: bp.y, rot: bp.rot })?;
                        recorded.push(bp.reference().to_string());
                    }
                }
                let mut s = format!(
                    "board: {}\nsize: {} x {} mm\n",
                    self.out().join("board.kicad_pcb").display(),
                    rep.width,
                    rep.height
                );
                for bp in &rep.parts {
                    s.push_str(&format!("  {} at ({:.2}, {:.2}) rot {}\n", bp.reference(), bp.x, bp.y, bp.rot));
                }
                if !recorded.is_empty() {
                    s.push_str(&format!("auto-placed (recorded as place events): {}\n", recorded.join(", ")));
                }
                Ok(s)
            }
            "pcb_pour" => {
                let net = arg_str(a, "net").unwrap_or_else(|| "GND".to_string());
                let layer = arg_str(a, "layer").unwrap_or_else(|| "B.Cu".to_string());
                if !matches!(layer.as_str(), "B.Cu" | "F.Cu" | "both") {
                    return Err("layer must be B.Cu, F.Cu or both".to_string());
                }
                let st = project::load_state(dir);
                if !st.nets.iter().any(|(n, _)| n == &net) {
                    return Err(format!("no such net {} (nets: {})", net, st.nets.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")));
                }
                self.append(Event::Pour { net: net.clone(), layer: Some(layer.clone()) })?;
                Ok(format!("pour {} on {} recorded — call pcb_route to rebuild, fill and route", net, layer))
            }
            "pcb_pour_remove" => {
                let net = arg_str(a, "net").ok_or("missing net")?;
                self.append(Event::PourRemove { net: net.clone() })?;
                Ok(format!("removed pour on {}", net))
            }
            "pcb_place" => {
                let reference = arg_str(a, "reference").ok_or("missing reference")?;
                let x = arg_f64(a, "x").ok_or("missing x")?;
                let y = arg_f64(a, "y").ok_or("missing y")?;
                let rot = arg_f64(a, "rot").unwrap_or(0.0);
                let st = project::load_state(dir);
                if !st.parts.iter().any(|p| p.reference == reference) {
                    return Err(format!("no such part {}", reference));
                }
                self.append(Event::Place { reference: reference.clone(), x, y, rot })?;
                Ok(format!("placed {} at ({}, {}) rot {} — call pcb_route to rebuild and route", reference, x, y, rot))
            }
            "pcb_check" => {
                let board = self.out().join("board.kicad_pcb");
                if !board.exists() {
                    let st = project::load_state(dir);
                    project::build_board(&st, &self.lib, &self.out())?;
                }
                let drc = project::run_drc(&board, &self.out())?;
                Ok(fmt_drc(&drc, &board))
            }
            "pcb_route" => {
                let st = project::load_state(dir);
                let out = self.out();
                let rep = project::build_board(&st, &self.lib, &out)?;
                let board = out.join("board.kicad_pcb");
                let rr = project::route_board(&board, &out, &st.pours)?;
                if rr.routed {
                    self.append(Event::Routed)?;
                }
                let mut s = fmt_drc(&rr.drc, &board);
                s.push_str(&format!(
                    "routing: {} (unrouted={}, {:.2}s) board size {} x {} mm\n",
                    if rr.routed { "CLEAN" } else { "INCOMPLETE" },
                    rr.unrouted,
                    rr.seconds,
                    rep.width,
                    rep.height
                ));
                Ok(s)
            }
            "pcb_render" => {
                let board = self.out().join("board.kicad_pcb");
                if !board.exists() {
                    let st = project::load_state(dir);
                    project::build_board(&st, &self.lib, &self.out())?;
                }
                let outs = project::render_board(&board, &self.out())?;
                Ok(format!("rendered:\n{}", outs.join("\n")))
            }
            "export_fab" => {
                let st = project::load_state(dir);
                let board = self.out().join("board.kicad_pcb");
                if !board.exists() {
                    return Err("no board yet — run board_build and pcb_route first".to_string());
                }
                let drc = project::run_drc(&board, &self.out())?;
                if !drc.clean() {
                    return Err(format!(
                        "refusing export: DRC not clean\n{}",
                        fmt_drc(&drc, &board)
                    ));
                }
                if !st.routed {
                    return Err("refusing export: design not marked routed (run pcb_route after board is final)".to_string());
                }
                let outs = project::export_fab(&st, &board, &self.out())?;
                Ok(format!("export complete:\n{}", outs.join("\n")))
            }
            "undo" => {
                let n = a.get("n").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
                let left = project::undo(dir, n)?;
                Ok(format!("undid {} event(s); {} events remain", n, left))
            }
            "status" => {
                let evs = project::load_events(dir);
                let st = project::load_state(dir);
                let mut s = format!(
                    "workspace: {}\nevents: {}\nparts: {}\nnets: {}\nrouted: {}\nboard size: {}\n",
                    dir.display(),
                    evs.len(),
                    st.parts.len(),
                    st.nets.len(),
                    st.routed,
                    st.board_size.map(|(w, h)| format!("{} x {} mm", w, h)).unwrap_or_else(|| "auto".into())
                );
                for p in &st.parts {
                    s.push_str(&format!(
                        "  {} {} {}{}\n",
                        p.reference,
                        p.value,
                        p.footprint.clone().unwrap_or_else(|| "(default fp)".into()),
                        st.place_of(&p.reference)
                            .map(|(x, y, r)| format!(" @({:.2},{:.2},{})", x, y, r))
                            .unwrap_or_default()
                    ));
                }
                for (n, pins) in &st.nets {
                    s.push_str(&format!("  net {}: {}\n", n, pins.join(", ")));
                }
                for (n, l) in &st.pours {
                    s.push_str(&format!("  pour {} on {}\n", n, l));
                }
                for (name, refs) in &st.pages {
                    s.push_str(&format!("  page {}: {}\n", name, refs.join(", ")));
                }
                let out = self.out();
                for f in ["schematic.svg", "schematic.png", "schematic.kicad_sch", "board.kicad_pcb", "board.svg", "board.png", "board_fab.zip"] {
                    if out.join(f).exists() {
                        s.push_str(&format!("has out/{}\n", f));
                    }
                }
                Ok(s)
            }
            "events" => {
                let evs = project::load_events(dir);
                let since = a.get("since").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let mut s = String::new();
                for (i, e) in evs.iter().enumerate().skip(since) {
                    s.push_str(&format!("{}: {}\n", i, serde_json::to_string(e).unwrap()));
                }
                if s.is_empty() {
                    s = "(no events)".to_string();
                }
                Ok(s)
            }
            other => Err(format!("unknown tool {}", other)),
        }
    }

    pub fn handle(&self, msg: &Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        if method.starts_with("notifications/") || (id.is_none() && method != "initialize") {
            return None;
        }
        let result: Result<Value, (i64, String)> = match method {
            "initialize" => Ok(json!({
                "protocolVersion": msg.get("params").and_then(|p| p.get("protocolVersion")).and_then(|v| v.as_str()).unwrap_or("2025-06-18"),
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "sculta-pcb", "version": "0.1.0" },
                "instructions": "AI-native schematic+PCB tool. Workflow: design_reset -> part_add/net_set -> (page_set optional) -> sch_check -> sch_render (view schematic.png) -> board_build -> pcb_place (optional) -> pcb_pour (optional) -> pcb_route -> pcb_render (view board.png) -> export_fab. The event log in events.jsonl is the source of truth; `undo` reverts steps."
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": Server::tools() })),
            "tools/call" => {
                let params = msg.get("params").cloned().unwrap_or(json!({}));
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                Ok(self.call_tool(name, &args))
            }
            _ => Err((-32601, format!("method not found: {}", method))),
        };
        let id = id?;
        Some(match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err((code, m)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": m } }),
        })
    }

    pub fn serve_stdio(&self) -> std::io::Result<()> {
        let stdin = std::io::stdin();
        let mut out = std::io::stdout();
        for line in stdin.lock().lines() {
            let line = line?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let msg: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(e) => {
                    let _ = writeln!(out, "{}", json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":format!("parse error: {}", e)}}));
                    continue;
                }
            };
            // Support JSON-RPC batches.
            if let Some(arr) = msg.as_array() {
                let mut responses = Vec::new();
                for m in arr {
                    if let Some(r) = self.handle(m) {
                        responses.push(r);
                    }
                }
                if !responses.is_empty() {
                    let _ = writeln!(out, "{}", Value::Array(responses));
                    let _ = out.flush();
                }
                continue;
            }
            if let Some(resp) = self.handle(&msg) {
                let _ = writeln!(out, "{}", resp);
                let _ = out.flush();
            }
        }
        Ok(())
    }
}

fn fmt_drc(drc: &project::DrcReport, board: &Path) -> String {
    let mut s = format!(
        "DRC {}: errors={} warnings={} unconnected={}\n",
        board.display(),
        drc.errors,
        drc.warnings,
        drc.unconnected
    );
    if !drc.categories.is_empty() {
        let cats: Vec<String> = drc.categories.iter().map(|(k, v)| format!("{}x{}", k, v)).collect();
        s.push_str(&format!("categories: {}\n", cats.join(", ")));
    }
    for sm in &drc.samples {
        s.push_str(&format!("  {}\n", sm));
    }
    s
}
