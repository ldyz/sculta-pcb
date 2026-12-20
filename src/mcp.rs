// Minimal stdio MCP server (newline-delimited JSON-RPC 2.0) exposing the
// event-sourced schematic/PCB toolchain to AI agents.

use std::collections::{HashMap, HashSet};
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

fn arg_bool(args: &Value, k: &str) -> Option<bool> {
    args.get(k).and_then(|v| v.as_bool())
}

fn arg_f64_pair(args: &Value, k: &str) -> Option<[f64; 2]> {
    let a = args.get(k)?.as_array()?;
    if a.len() < 2 { return None; }
    Some([a[0].as_f64()?, a[1].as_f64()?])
}

fn arg_f64_vec3(args: &Value, k: &str) -> Option<[f64; 3]> {
    let a = args.get(k)?.as_array()?;
    if a.len() < 3 { return None; }
    Some([a[0].as_f64()?, a[1].as_f64()?, a[2].as_f64()?])
}

fn arg_strings(args: &Value, k: &str) -> Option<Vec<String>> {
    let a = args.get(k)?.as_array()?;
    let mut out = Vec::with_capacity(a.len());
    for v in a {
        out.push(v.as_str()?.to_string());
    }
    Some(out)
}

impl Server {
    pub fn new(dir: PathBuf, lib: SymLib) -> Self {
        crate::live::init(&project::outdir_of(&dir));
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
                "description": "Write native out/schematic.svg, out/schematic.png and out/schematic.kicad_sch (one file per page for multi-page designs), then run native ERC (cached by content hash). Use the Read tool on out/schematic.png (and out/schematic_<page>.png) to view.",
                "inputSchema": {"type": "object", "properties": {"erc": {"type": "boolean", "description": "run native ERC (default true)"}}}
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
                    "width": {"type": "number"}, "height": {"type": "number"},
                    "layers": {"type": "integer", "minimum": 2, "maximum": 32, "description": "copper layer count, even (2, 4, 6, 8, ...; default 2)"}
                }}
            },
            {
                "name": "pcb_pour",
                "description": "Add (or replace) a copper pour/zone for a net, e.g. GND on the bottom layer. The zone is created and filled after routing; it does not replace traces.",
                "inputSchema": {"type": "object", "properties": {
                    "net": {"type": "string", "description": "net name, default GND"},
                    "layer": {"type": "string", "pattern": "^(F|B|In[0-9]+)\\.Cu$|^both$", "description": "default B.Cu; any copper layer (In1.Cu, In2.Cu, ...) or both"}
                }}
            },
            {
                "name": "pcb_pour_remove",
                "description": "Remove a copper pour.",
                "inputSchema": {"type": "object", "properties": {"net": {"type": "string"}}, "required": ["net"]}
            },
            {
                "name": "pcb_place",
                "description": "Move a part on the board to absolute (x, y) mm with optional rotation (deg). Only records the placement; call pcb_route to rebuild+route. Use pcb_place_auto to optimize all movable parts automatically.",
                "inputSchema": {"type": "object", "properties": {
                    "reference": part,
                    "x": {"type": "number"}, "y": {"type": "number"},
                    "rot": {"type": "number"},
                    "side": {"type": "string", "enum": ["top", "bottom"], "description": "placement side (default top)"}
                }, "required": ["reference", "x", "y"]}
            },
            {
                "name": "pcb_check",
                "description": "Run native Rust DRC on out/board.kicad_pcb (builds the board first if missing). Reports clearance, width, via, edge, hole-to-hole, silkscreen and connectivity violations.",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "pcb_drc_fix",
                "description": "Native KiCad DRC-warning cleanup on out/board.kicad_pcb: resize undersized silk text, clip/remove silk graphics crossing the board edge, move or hide reference texts overlapping pads/silk/edge, drop isolated copper islands (and new pours are filled island-free). Records a drc_fix event so rebuilds stay clean. Pass dry_run=true to preview without writing.",
                "inputSchema": {"type": "object", "properties": {"dry_run": {"type": "boolean", "description": "preview only, do not write"}}}
            },
            {
                "name": "lib_verify",
                "description": "Verify converted KiCad symbol/footprint libraries natively: parse .kicad_sym/.kicad_mod/.pretty, validate pins/pads/geometry/text sizes/courtyard/local symbol->footprint references and pin/pad cross-checks, and optionally compare converted pins/pads against the raw EasyEDA SVG source (source=dir with schSvg.svg/pcbSvg.svg, or a single .svg). Returns a pass/fail report with error/warning counts.",
                "inputSchema": {"type": "object", "properties": {
                    "path": {"type": "string", "description": "library file (.kicad_sym/.kicad_mod), .pretty dir, or directory to scan"},
                    "paths": {"type": "array", "items": {"type": "string"}, "description": "additional paths to verify"},
                    "source": {"type": "string", "description": "raw EasyEDA source directory (schSvg.svg/pcbSvg.svg) or SVG file for comparison"},
                    "name": {"type": "string", "description": "optional symbol/footprint name filter"},
                    "fp_dirs": {"type": "array", "items": {"type": "string"}, "description": "extra .pretty directories for symbol Footprint cross-checks"},
                    "strict": {"type": "boolean", "description": "treat warnings as failures"},
                    "json": {"type": "boolean", "description": "return raw JSON report"}
                }, "required": ["path"]}
            },
            {
                "name": "pcb_route",
                "description": "Rebuild out/board.kicad_pcb from the design and route it natively (Rust grid A* autorouter with rip-up; no external router). Runs native DRC afterwards; only when DRC is clean (0 errors, 0 unconnected) is the design marked routed. Prefer pcb_place_route for combined placement + routing + micro-adjustment.",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "pcb_place_route",
                "description": "Unified layout + routing tool. Optionally auto-places parts, applies micro placement adjustments (`moves`), routes natively, and when routing is incomplete automatically nudges movable parts around failed nets and re-routes (`auto_tune`). After seeing the routed board, call again with `moves` (relative dx/dy, or absolute x/y, rot/drot) to fine-tune the layout based on the real board and re-route. Final placement + tracks/vias are persisted into events.jsonl.",
                "inputSchema": {"type": "object", "properties": {
                    "place_all": {"type": "boolean", "description": "run auto-placement for all parts before routing (default false; unplaced parts are auto-placed as before)"},
                    "moves": {"type": "array", "description": "micro layout adjustments applied before routing; each item moves one part", "items": {"type": "object", "properties": {
                        "reference": {"type": "string"},
                        "x": {"type": "number"}, "y": {"type": "number"},
                        "dx": {"type": "number"}, "dy": {"type": "number"},
                        "rot": {"type": "number"}, "drot": {"type": "number"}
                    }, "required": ["reference"]}},
                    "auto_tune": {"type": "boolean", "description": "when routing leaves unrouted nets/errors, try micro-nudging movable parts near failed nets and re-route (default true)"},
                    "rounds": {"type": "integer", "minimum": 1, "description": "max accepted auto-tune rounds (default 3)"},
                    "max_trials": {"type": "integer", "minimum": 1, "description": "max trial routes during auto-tune (default 4)"},
                    "step": {"type": "number", "description": "auto-tune micro-adjust step in mm (default 0.5)"},
                    "locked": {"type": "array", "items": {"type": "string"}, "description": "references auto-tune must not move"},
                    "keep_routing": {"type": "boolean", "description": "keep existing track/via events instead of clearing previous routing (default false)"}
                }}
            },
            {
                "name": "pcb_render",
                "description": "Write out/board.svg and out/board.png (top copper + silkscreen + outline). Use the Read tool on out/board.png to view.",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "export_fab",
                "description": "Export manufacturing files natively to out/fab/ (Gerbers, Excellon drill, pos.csv, bom.csv) and out/board_fab.zip. Refused unless the board is routed and DRC is clean.",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "pcb_place_auto",
                "description": "Run native auto-placement (HPWL wirelength + footprint-overlap simulated annealing) for parts without explicit placement, record the resulting place events and rebuild out/board.kicad_pcb. Pass all=true to re-place every part (ignores existing placement).",
                "inputSchema": {"type": "object", "properties": {
                    "all": {"type": "boolean", "description": "also re-place parts that already have placement events (default false)"}
                }}
            },
            {
                "name": "pcb_track_add",
                "description": "Add a copper track segment between (x1,y1) and (x2,y2) mm on a net (layer default F.Cu, width default 0.2 mm). Recorded as a board patch event; call board_build/route to apply.",
                "inputSchema": {"type": "object", "properties": {
                    "net": {"type": "string"}, "x1": {"type": "number"}, "y1": {"type": "number"},
                    "x2": {"type": "number"}, "y2": {"type": "number"},
                    "width": {"type": "number"}, "layer": {"type": "string", "pattern": "^(F|B|In[0-9]+)\\.Cu$"}
                }, "required": ["net", "x1", "y1", "x2", "y2"]}
            },
            {
                "name": "pcb_track_remove",
                "description": "Remove track segments matching endpoints (either direction) within tolerance (default 0.02 mm), optionally restricted to a net.",
                "inputSchema": {"type": "object", "properties": {
                    "x1": {"type": "number"}, "y1": {"type": "number"}, "x2": {"type": "number"}, "y2": {"type": "number"},
                    "net": {"type": "string"}, "tol": {"type": "number"}
                }, "required": ["x1", "y1", "x2", "y2"]}
            },
            {
                "name": "pcb_via_add",
                "description": "Add a through via at (x,y) mm on a net (size default 0.6 mm, drill default 0.3 mm). Recorded as a board patch event.",
                "inputSchema": {"type": "object", "properties": {
                    "net": {"type": "string"}, "x": {"type": "number"}, "y": {"type": "number"},
                    "size": {"type": "number"}, "drill": {"type": "number"}
                }, "required": ["net", "x", "y"]}
            },
            {
                "name": "pcb_via_remove",
                "description": "Remove vias at (x,y) within tolerance (default 0.02 mm).",
                "inputSchema": {"type": "object", "properties": {
                    "x": {"type": "number"}, "y": {"type": "number"}, "tol": {"type": "number"}
                }, "required": ["x", "y"]}
            },
            {
                "name": "pcb_keepout_add",
                "description": "Add a rectangular keepout region (x1,y1)-(x2,y2) mm. layers defaults to F.Cu+B.Cu; no_pour default true, no_tracks/no_vias default false.",
                "inputSchema": {"type": "object", "properties": {
                    "x1": {"type": "number"}, "y1": {"type": "number"}, "x2": {"type": "number"}, "y2": {"type": "number"},
                    "layers": {"type": "array", "items": {"type": "string"}},
                    "no_pour": {"type": "boolean"}, "no_tracks": {"type": "boolean"}, "no_vias": {"type": "boolean"}
                }, "required": ["x1", "y1", "x2", "y2"]}
            },
            {
                "name": "pcb_keepout_remove",
                "description": "Remove keepout rectangles matching (x1,y1)-(x2,y2) within tolerance (default 0.02).",
                "inputSchema": {"type": "object", "properties": {
                    "x1": {"type": "number"}, "y1": {"type": "number"}, "x2": {"type": "number"}, "y2": {"type": "number"},
                    "tol": {"type": "number"}
                }, "required": ["x1", "y1", "x2", "y2"]}
            },
            {
                "name": "pcb_pad_edit",
                "description": "Edit pad geometry of a footprint (optionally select pad number / match old size or drill). size is [w,h] mm, drill is a diameter in mm.",
                "inputSchema": {"type": "object", "properties": {
                    "reference": part, "pad": {"type": "string", "description": "pad number, optional"},
                    "size": {"type": "array", "items": {"type": "number"}, "minItems": 2, "maxItems": 2},
                    "drill": {"type": "number"},
                    "from_size": {"type": "array", "items": {"type": "number"}, "minItems": 2, "maxItems": 2},
                    "from_drill": {"type": "number"}
                }, "required": ["reference"]}
            },
            {
                "name": "pcb_model_set",
                "description": "Attach/replace a 3D model on a footprint (path e.g. 'Package_SO.3dshapes/SOIC-8_3.9x4.9mm_P1.27mm.step' or a '${KICAD9_3DMODEL_DIR}/...' path; optional offset/rotate/scale [x,y,z]). Omit path to remove all models from the footprint.",
                "inputSchema": {"type": "object", "properties": {
                    "reference": part,
                    "path": {"type": "string"},
                    "offset": {"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3},
                    "rotate": {"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3},
                    "scale": {"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3}
                }, "required": ["reference"]}
            },
            {
                "name": "pcb_export_3d",
                "description": "Export a 3D scene natively: out/<prefix>_3d.obj, out/<prefix>_3d.stl and shaded preview out/<prefix>_3d.png (uses KiCad STEP/WRL/STL/OBJ models, box fallback). Use the Read tool on the PNG to inspect.",
                "inputSchema": {"type": "object", "properties": {
                    "prefix": {"type": "string", "description": "output filename prefix, default board"}
                }}
            },
            {
                "name": "model_search",
                "description": "Search installed KiCad 3D model libraries (.step/.wrl/.stl/.obj) under KICAD9_3DMODEL_DIR and ~/.local/share/kicad/3dmodels. Returns Library.3dshapes/Name relative to a model root, suitable for pcb_model_set path.",
                "inputSchema": {"type": "object", "properties": {
                    "query": {"type": "string", "description": "model name substring, e.g. SOIC-8, 0402"},
                    "lib": {"type": "string", "description": "optional library folder substring"},
                    "limit": {"type": "integer", "minimum": 1}
                }, "required": ["query"]}
            },
            {
                "name": "model_info",
                "description": "Load a 3D model file (via path or model_search name) and report tessellated triangle count and bounding box; validates STEP/WRL/STL/OBJ parsing.",
                "inputSchema": {"type": "object", "properties": {
                    "path": {"type": "string", "description": "model path or Library.3dshapes/Name.ext"}
                }, "required": ["path"]}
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
                let root = crate::util::footprint_dir().to_string_lossy().to_string();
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
                    if crate::raster::svg_file_to_png(&svg, &png, 3742, [251, 250, 244]).is_ok() {
                        s.push_str(&format!("  png: {}", png.display()));
                    }
                    s.push('\n');
                }
                if a.get("erc").and_then(|v| v.as_bool()).unwrap_or(true) {
                    let erc = project::run_erc(&st, &self.lib, &self.out())?;
                    s.push_str(&format!("ERC: errors={} warnings={}\n", erc.errors, erc.warnings));
                    for d in &erc.details {
                        s.push_str(&format!("  {}\n", d));
                    }
                }
                Ok(s)
            }
            "board_build" => {
                let mut st = project::load_state(dir);
                let w_arg = arg_f64(a, "width");
                let h_arg = arg_f64(a, "height");
                let layers_arg = a.get("layers").and_then(|v| v.as_u64()).map(|x| x as u32);
                if w_arg.is_some() || h_arg.is_some() || layers_arg.is_some() {
                    let ev = Event::Board { width: w_arg, height: h_arg, layers: layers_arg };
                    self.append(ev.clone())?;
                    st.apply(&ev);
                }
                let rep = project::build_board(&st, &self.lib, &self.out())?;
                let mut recorded = Vec::new();
                for bp in &rep.parts {
                    if st.place_of(bp.reference()).is_none() {
                        self.append(Event::Place { reference: bp.reference().to_string(), x: bp.x, y: bp.y, rot: bp.rot, side: None })?;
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
                if !(matches!(layer.as_str(), "B.Cu" | "F.Cu" | "both") || layer.ends_with(".Cu")) {
                    return Err("layer must be F.Cu, B.Cu, InN.Cu or both".to_string());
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
                let side = arg_str(a, "side");
                let st = project::load_state(dir);
                if !st.parts.iter().any(|p| p.reference == reference) {
                    return Err(format!("no such part {}", reference));
                }
                self.append(Event::Place { reference: reference.clone(), x, y, rot, side: side.clone() })?;
                Ok(format!("placed {} at ({}, {}) rot {} side {} — call pcb_route to rebuild and route", reference, x, y, rot, side.unwrap_or_else(|| "top".to_string())))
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
            "pcb_drc_fix" => {
                let dry = a.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false);
                let board = self.out().join("board.kicad_pcb");
                if !dry {
                    let st = project::load_state(dir);
                    if !st.drc_fix {
                        self.append(Event::DrcFix)?;
                    }
                }
                if !board.exists() {
                    let st = project::load_state(dir);
                    project::build_board(&st, &self.lib, &self.out())?;
                }
                let mut brd = crate::kicad_pcb::Board::load(&board)?;
                let rep = crate::drcfix::fix_board(&mut brd);
                if !dry {
                    brd.save(&board)?;
                }
                let mut s = format!(
                    "drc-fix {}: resized={} silk_clipped={} silk_removed={} text_moved={} text_hidden={} isolated_removed={}\n",
                    board.display(),
                    rep.text_resized, rep.silk_clipped, rep.silk_removed, rep.texts_moved, rep.texts_hidden, rep.isolated_removed
                );
                for d in rep.details.iter().take(80) {
                    s.push_str(&format!("  {}\n", d));
                }
                Ok(s)
            }
            "lib_verify" => {
                let mut paths: Vec<std::path::PathBuf> = Vec::new();
                if let Some(p) = a.get("path").and_then(|v| v.as_str()) {
                    paths.push(std::path::PathBuf::from(p));
                }
                if let Some(arr) = a.get("paths").and_then(|v| v.as_array()) {
                    for p in arr {
                        if let Some(s) = p.as_str() {
                            paths.push(std::path::PathBuf::from(s));
                        }
                    }
                }
                if paths.is_empty() {
                    return Err("lib_verify needs path".to_string());
                }
                let mut opts = crate::libverify::Options::default();
                opts.source = a.get("source").and_then(|v| v.as_str()).map(std::path::PathBuf::from);
                opts.name = a.get("name").and_then(|v| v.as_str()).map(|s| s.to_string());
                opts.strict = a.get("strict").and_then(|v| v.as_bool()).unwrap_or(false);
                if let Some(arr) = a.get("fp_dirs").and_then(|v| v.as_array()) {
                    for p in arr {
                        if let Some(s) = p.as_str() {
                            opts.fp_dirs.push(std::path::PathBuf::from(s));
                        }
                    }
                }
                let rep = crate::libverify::verify_paths(&paths, &opts);
                let want_json = a.get("json").and_then(|v| v.as_bool()).unwrap_or(false);
                let text = if want_json {
                    serde_json::to_string_pretty(&rep).map_err(|e| e.to_string())?
                } else {
                    crate::libverify::format_report(&rep, true)
                };
                Ok(text)
            }
            "pcb_route" => {
                let st = project::load_state(dir);
                let out = self.out();
                let rep = project::build_board(&st, &self.lib, &out)?;
                let board = out.join("board.kicad_pcb");
                let rr = project::route_board_opts(&board, &out, &st.pours, false)?;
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
                if !rr.failed_nets.is_empty() {
                    s.push_str(&format!("failed nets: {}\n", rr.failed_nets.join(", ")));
                }
                Ok(s)
            }
            "pcb_place_route" => self.handle_place_route(a),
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
            "pcb_place_auto" => {
                let all = arg_bool(a, "all").unwrap_or(false);
                let st = project::load_state(dir);
                let places = project::autoplace_state(&st, &self.lib, all)?;
                let mut recorded = 0usize;
                for (r, x, y, rot) in &places {
                    if all || st.place_of(r).is_none() {
                        let side = if st.is_back(r) { Some("bottom".to_string()) } else { None };
                        self.append(Event::Place { reference: r.clone(), x: *x, y: *y, rot: *rot, side })?;
                        recorded += 1;
                    }
                }
                let st2 = project::load_state(dir);
                let rep = project::build_board(&st2, &self.lib, &self.out())?;
                crate::live::publish_board_file(&self.out().join("board.kicad_pcb"), "place", "auto-place complete", true);
                let mut s = format!("auto-placed {} part(s); recorded {} place event(s)\n", places.len(), recorded);
                s.push_str(&format!("board: {} ({} x {} mm)\n", self.out().join("board.kicad_pcb").display(), rep.width, rep.height));
                for bp in &rep.parts {
                    s.push_str(&format!("  {} at ({:.2}, {:.2}) rot {}\n", bp.reference(), bp.x, bp.y, bp.rot));
                }
                Ok(s)
            }
            "pcb_track_add" => {
                let net = arg_str(a, "net").ok_or("missing net")?;
                let x1 = arg_f64(a, "x1").ok_or("missing x1")?;
                let y1 = arg_f64(a, "y1").ok_or("missing y1")?;
                let x2 = arg_f64(a, "x2").ok_or("missing x2")?;
                let y2 = arg_f64(a, "y2").ok_or("missing y2")?;
                let width = arg_f64(a, "width");
                let layer = arg_str(a, "layer");
                let st = project::load_state(dir);
                if !st.nets.iter().any(|(n, _)| n == &net) {
                    return Err(format!("no such net {}", net));
                }
                if let Some(l) = &layer {
                    let valid = l == "F.Cu" || l == "B.Cu" || (l.starts_with("In") && l.ends_with(".Cu"));
                    if !valid {
                        return Err("layer must be F.Cu, B.Cu or In<N>.Cu".to_string());
                    }
                    if l != "F.Cu" && l != "B.Cu" && st.copper_layers() <= 2 {
                        return Err(format!("layer {} needs a multi-layer board (board_build layers=4)", l));
                    }
                }
                self.append(Event::TrackAdd { net: net.clone(), x1, y1, x2, y2, width, layer: layer.clone() })?;
                Ok(format!("track on {} ({},{})->({},{}) {}mm layer {} recorded", net, x1, y1, x2, y2, width.unwrap_or(0.2), layer.unwrap_or_else(|| "F.Cu".into())))
            }
            "pcb_track_remove" => {
                let x1 = arg_f64(a, "x1").ok_or("missing x1")?;
                let y1 = arg_f64(a, "y1").ok_or("missing y1")?;
                let x2 = arg_f64(a, "x2").ok_or("missing x2")?;
                let y2 = arg_f64(a, "y2").ok_or("missing y2")?;
                let net = arg_str(a, "net");
                let tol = arg_f64(a, "tol");
                self.append(Event::TrackRemove { x1, y1, x2, y2, net: net.clone(), tol })?;
                Ok(format!("track remove ({},{})->({},{}) recorded", x1, y1, x2, y2))
            }
            "pcb_via_add" => {
                let net = arg_str(a, "net").ok_or("missing net")?;
                let x = arg_f64(a, "x").ok_or("missing x")?;
                let y = arg_f64(a, "y").ok_or("missing y")?;
                let size = arg_f64(a, "size");
                let drill = arg_f64(a, "drill");
                let st = project::load_state(dir);
                if !st.nets.iter().any(|(n, _)| n == &net) {
                    return Err(format!("no such net {}", net));
                }
                self.append(Event::ViaAdd { net: net.clone(), x, y, size, drill })?;
                Ok(format!("via on {} at ({},{}) recorded", net, x, y))
            }
            "pcb_via_remove" => {
                let x = arg_f64(a, "x").ok_or("missing x")?;
                let y = arg_f64(a, "y").ok_or("missing y")?;
                let tol = arg_f64(a, "tol");
                self.append(Event::ViaRemove { x, y, tol })?;
                Ok(format!("via remove at ({},{}) recorded", x, y))
            }
            "pcb_keepout_add" => {
                let x1 = arg_f64(a, "x1").ok_or("missing x1")?;
                let y1 = arg_f64(a, "y1").ok_or("missing y1")?;
                let x2 = arg_f64(a, "x2").ok_or("missing x2")?;
                let y2 = arg_f64(a, "y2").ok_or("missing y2")?;
                let (x1, x2) = if x1 <= x2 { (x1, x2) } else { (x2, x1) };
                let (y1, y2) = if y1 <= y2 { (y1, y2) } else { (y2, y1) };
                let layers = arg_strings(a, "layers").unwrap_or_default();
                let no_pour = arg_bool(a, "no_pour");
                let no_tracks = arg_bool(a, "no_tracks");
                let no_vias = arg_bool(a, "no_vias");
                self.append(Event::KeepoutAdd { x1, y1, x2, y2, layers, no_pour, no_tracks, no_vias })?;
                Ok(format!("keepout ({},{})-({},{}) recorded", x1, y1, x2, y2))
            }
            "pcb_keepout_remove" => {
                let x1 = arg_f64(a, "x1").ok_or("missing x1")?;
                let y1 = arg_f64(a, "y1").ok_or("missing y1")?;
                let x2 = arg_f64(a, "x2").ok_or("missing x2")?;
                let y2 = arg_f64(a, "y2").ok_or("missing y2")?;
                let tol = arg_f64(a, "tol");
                self.append(Event::KeepoutRemove { x1, y1, x2, y2, tol })?;
                Ok(format!("keepout remove ({},{})-({},{}) recorded", x1, y1, x2, y2))
            }
            "pcb_pad_edit" => {
                let reference = arg_str(a, "reference").ok_or("missing reference")?;
                let pad = arg_str(a, "pad");
                let size = arg_f64_pair(a, "size");
                let drill = arg_f64(a, "drill");
                let from_size = arg_f64_pair(a, "from_size");
                let from_drill = arg_f64(a, "from_drill");
                if size.is_none() && drill.is_none() {
                    return Err("nothing to edit: provide size and/or drill".to_string());
                }
                let st = project::load_state(dir);
                if !st.parts.iter().any(|p| p.reference == reference) {
                    return Err(format!("no such part {}", reference));
                }
                self.append(Event::PadEdit { reference: reference.clone(), pad: pad.clone(), from_size, size, from_drill, drill })?;
                Ok(format!("pad edit on {} recorded", reference))
            }
            "pcb_model_set" => {
                let reference = arg_str(a, "reference").ok_or("missing reference")?;
                let path = arg_str(a, "path");
                let offset = arg_f64_vec3(a, "offset");
                let rotate = arg_f64_vec3(a, "rotate");
                let scale = arg_f64_vec3(a, "scale");
                let st = project::load_state(dir);
                if !st.parts.iter().any(|p| p.reference == reference) {
                    return Err(format!("no such part {}", reference));
                }
                self.append(Event::ModelSet { reference: reference.clone(), path: path.clone(), offset, rotate, scale })?;
                Ok(match path {
                    Some(p) => format!("model on {} set to {}", reference, p),
                    None => format!("models removed from {}", reference),
                })
            }
            "pcb_export_3d" => {
                let prefix = arg_str(a, "prefix").unwrap_or_else(|| "board".to_string());
                let board_path = self.out().join("board.kicad_pcb");
                if !board_path.exists() {
                    let st = project::load_state(dir);
                    project::build_board(&st, &self.lib, &self.out())?;
                }
                let brd = crate::kicad_pcb::Board::load(&board_path)?;
                let outs = crate::export3d::export_3d(&brd, &self.out(), &prefix)?;
                Ok(format!("3D export complete:\n{}", outs.join("\n")))
            }
            "model_search" => {
                let query = arg_str(a, "query").unwrap_or_default();
                let lib = arg_str(a, "lib").unwrap_or_default();
                let limit = a.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
                let res = crate::export3d::search_models(&query, &lib, limit);
                if res.is_empty() {
                    return Ok(format!("no 3D models match '{}' (lib '{}')", query, lib));
                }
                Ok(res.join("\n"))
            }
            "model_info" => {
                let raw = arg_str(a, "path").ok_or("missing path")?;
                let resolved = crate::export3d::resolve_model_path(&raw)
                    .unwrap_or_else(|| std::path::PathBuf::from(&raw));
                let (n, mn, mx) = crate::export3d::model_stats(&resolved)?;
                Ok(format!(
                    "file: {}\ntriangles: {}\nbbox: ({:.3},{:.3},{:.3}) .. ({:.3},{:.3},{:.3}) mm",
                    resolved.display(), n, mn[0], mn[1], mn[2], mx[0], mx[1], mx[2]
                ))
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
                "instructions": "AI-native schematic+PCB tool (all native Rust: ERC, DRC, pours, placement, autorouting, rendering, fab, 3D). Workflow: design_reset -> part_add/net_set -> (page_set optional) -> sch_check -> sch_render (view schematic.png) -> board_build -> pcb_pour (optional) -> pcb_place_route (unified placement + micro-adjust moves + routing + auto-tune; use pcb_place_auto/pcb_place/pcb_route only for low-level steps) -> pcb_render (view board.png) / pcb_export_3d (view board_3d.png) -> export_fab. AI can also patch the board with pcb_track_add/remove, pcb_via_add/remove, pcb_keepout_add/remove, pcb_pad_edit, pcb_model_set, and discover KiCad symbols/footprints/3D models with sym_search/fp_search/model_search. The event log in events.jsonl is the source of truth; `undo` reverts steps. After routing or board edits run pcb_drc_fix to clear KiCad warning classes (silk/text/edge/isolated copper) natively. Use lib_verify to validate converted .kicad_sym/.kicad_mod libraries (optionally against raw EasyEDA SVG sources)."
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


    fn handle_place_route(&self, a: &Value) -> Result<String, String> {
        let dir = &self.dir;
        let out = self.out();
        let board_path = out.join("board.kicad_pcb");
        let place_all = arg_bool(a, "place_all").unwrap_or(false);
        let auto_tune = arg_bool(a, "auto_tune").unwrap_or(true);
        let keep_routing = arg_bool(a, "keep_routing").unwrap_or(false);
        let rounds = a.get("rounds").and_then(|v| v.as_u64()).unwrap_or(3).max(1) as usize;
        let max_trials = a.get("max_trials").and_then(|v| v.as_u64()).unwrap_or(4).max(1) as usize;
        let step = a.get("step").and_then(|v| v.as_f64()).unwrap_or(0.5).abs().max(0.05);
        let locked: HashSet<String> = arg_strings(a, "locked").unwrap_or_default().into_iter().collect();

        let mut events = project::load_events(dir);
        let mut layout_changed = false;
        let mut notes: Vec<String> = Vec::new();
        let mut explicit_moves: Vec<Value> = Vec::new();

        if place_all {
            let st0 = project::State::from_events(&events);
            let places = project::autoplace_state(&st0, &self.lib, true)?;
            if places.is_empty() {
                return Err("no parts to place".to_string());
            }
            for (r, x, y, rot) in &places {
                let side = if st0.is_back(r) { Some("bottom".to_string()) } else { None };
                events.push(Event::Place { reference: r.clone(), x: *x, y: *y, rot: *rot, side });
            }
            layout_changed = true;
            notes.push(format!("auto-placed all {} part(s)", places.len()));
        }

        if !keep_routing || layout_changed {
            events.retain(|ev| !is_routing_event(ev));
        }

        let st0 = project::State::from_events(&events);
        let rep0 = project::build_board(&st0, &self.lib, &out)?;
        let mut cur_pos: HashMap<String, (f64, f64, f64)> = rep0
            .parts
            .iter()
            .map(|p| (p.reference().to_string(), (p.x, p.y, p.rot)))
            .collect();
        if let Some(arr) = a.get("moves").and_then(|v| v.as_array()) {
            for mv in arr {
                let reference = mv
                    .get("reference")
                    .and_then(|v| v.as_str())
                    .ok_or("moves item missing reference")?
                    .to_string();
                if !st0.parts.iter().any(|p| p.reference == reference) {
                    return Err(format!("moves: no such part {}", reference));
                }
                let &(cx, cy, cr) = cur_pos
                    .get(&reference)
                    .ok_or_else(|| format!("moves: no position for {}", reference))?;
                let nx = if let Some(x) = mv.get("x").and_then(|v| v.as_f64()) {
                    x
                } else if let Some(dx) = mv.get("dx").and_then(|v| v.as_f64()) {
                    cx + dx
                } else {
                    cx
                };
                let ny = if let Some(y) = mv.get("y").and_then(|v| v.as_f64()) {
                    y
                } else if let Some(dy) = mv.get("dy").and_then(|v| v.as_f64()) {
                    cy + dy
                } else {
                    cy
                };
                let nr = if let Some(r) = mv.get("rot").and_then(|v| v.as_f64()) {
                    r
                } else if let Some(dr) = mv.get("drot").and_then(|v| v.as_f64()) {
                    cr + dr
                } else {
                    cr
                };
                if (nx - cx).abs() > 1e-9 || (ny - cy).abs() > 1e-9 || (nr - cr).abs() > 1e-9 {
                    let side = if st0.is_back(&reference) { Some("bottom".to_string()) } else { None };
                    events.push(Event::Place { reference: reference.clone(), x: nx, y: ny, rot: nr, side });
                    cur_pos.insert(reference.clone(), (nx, ny, nr));
                    layout_changed = true;
                    explicit_moves.push(json!({"reference": reference, "from": [cx, cy, cr], "to": [nx, ny, nr]}));
                }
            }
        }

        let mut best_events = events.clone();
        let mut best_state = project::State::from_events(&best_events);
        let rep = project::build_board(&best_state, &self.lib, &out)?;
        let bw = rep.width;
        let bh = rep.height;
        let mut best_positions: HashMap<String, (f64, f64, f64)> = rep
            .parts
            .iter()
            .map(|p| (p.reference().to_string(), (p.x, p.y, p.rot)))
            .collect();
        let mut best_report = project::route_board_opts(&board_path, &out, &best_state.pours, false)?;
        let mut best_board_text = std::fs::read_to_string(&board_path).unwrap_or_default();
        let mut best_score = route_score(&best_report);
        let mut accepted_moves: Vec<Value> = Vec::new();
        let mut trials_used = 0usize;

        if auto_tune && best_score != (0, 0, 0) {
            let mut tried: HashSet<(String, i64, i64)> = HashSet::new();
            for round in 1..=rounds {
                if best_score == (0, 0, 0) {
                    break;
                }
                if trials_used >= max_trials {
                    break;
                }
                let board_best = crate::kicad_pcb::Board::parse(&best_board_text)?;
                let data = crate::geom::extract(&board_best);
                let failed_nets: Vec<String> = if !best_report.failed_nets.is_empty() {
                    best_report.failed_nets.clone()
                } else {
                    let mut v: Vec<String> = Vec::new();
                    for (n, pins) in &best_state.nets {
                        if pins.len() >= 2 {
                            v.push(n.clone());
                        }
                    }
                    v.truncate(4);
                    v
                };
                let mut net_refs: HashMap<String, Vec<String>> = HashMap::new();
                for (name, pins) in &best_state.nets {
                    let mut refs: Vec<String> = Vec::new();
                    for pin in pins {
                        if let Some((r, _)) = pin.rsplit_once('.') {
                            if !refs.iter().any(|x| x == r) {
                                refs.push(r.to_string());
                            }
                        }
                    }
                    net_refs.insert(name.clone(), refs);
                }
                let mut cands: Vec<(String, f64, f64, String)> = Vec::new();
                for fnet in failed_nets.iter().take(4) {
                    let Some(refs) = net_refs.get(fnet) else { continue };
                    let pad_pts: Vec<&crate::geom::Pad> = data.pads.iter().filter(|p| &p.net == fnet).collect();
                    if pad_pts.is_empty() {
                        continue;
                    }
                    let movable_refs: Vec<&String> = refs
                        .iter()
                        .filter(|r| auto_movable(r, &locked))
                        .collect();
                    for r in movable_refs.into_iter().take(2) {
                        let self_pads: Vec<&&crate::geom::Pad> = pad_pts.iter().filter(|p| &p.reference == r).collect();
                        if self_pads.is_empty() {
                            continue;
                        }
                        let (mut sx, mut sy, mut sc) = (0.0f64, 0.0f64, 0usize);
                        for p in &self_pads {
                            sx += p.shape.x;
                            sy += p.shape.y;
                            sc += 1;
                        }
                        let (mut ox, mut oy, mut oc) = (0.0f64, 0.0f64, 0usize);
                        for p in pad_pts.iter().filter(|p| &p.reference != r) {
                            ox += p.shape.x;
                            oy += p.shape.y;
                            oc += 1;
                        }
                        if oc == 0 {
                            for p in &pad_pts {
                                ox += p.shape.x;
                                oy += p.shape.y;
                                oc += 1;
                            }
                        }
                        let vx = ox / oc.max(1) as f64 - sx / sc.max(1) as f64;
                        let vy = oy / oc.max(1) as f64 - sy / sc.max(1) as f64;
                        let mut dirs: Vec<(f64, f64)> = Vec::new();
                        push_dir(&mut dirs, if vx > 1e-6 { step } else if vx < -1e-6 { -step } else { 0.0 }, 0.0);
                        push_dir(&mut dirs, 0.0, if vy > 1e-6 { step } else if vy < -1e-6 { -step } else { 0.0 });
                        push_dir(
                            &mut dirs,
                            if vx > 1e-6 { step } else if vx < -1e-6 { -step } else { 0.0 },
                            if vy > 1e-6 { step } else if vy < -1e-6 { -step } else { 0.0 },
                        );
                        for (dx, dy) in dirs.into_iter().take(2) {
                            if cands.len() >= 8 {
                                break;
                            }
                            cands.push(((*r).clone(), dx, dy, fnet.clone()));
                        }
                    }
                }
                let mut accepted = false;
                for (reference, dx, dy, reason) in cands {
                    if trials_used >= max_trials {
                        break;
                    }
                    let key = (reference.clone(), (dx * 1000.0).round() as i64, (dy * 1000.0).round() as i64);
                    if !tried.insert(key) {
                        continue;
                    }
                    let Some(&(cx, cy, cr)) = best_positions.get(&reference) else { continue };
                    let nx = cx + dx;
                    let ny = cy + dy;
                    if !nudge_legal(&data, &reference, cx, cy, nx, ny) {
                        continue;
                    }
                    let mut cand_events: Vec<Event> = best_events
                        .iter()
                        .filter(|e| !is_routing_event(e))
                        .cloned()
                        .collect();
                    let side = if best_state.is_back(&reference) { Some("bottom".to_string()) } else { None };
                    cand_events.push(Event::Place { reference: reference.clone(), x: nx, y: ny, rot: cr, side });
                    let cand_state = project::State::from_events(&cand_events);
                    if project::build_board(&cand_state, &self.lib, &out).is_err() {
                        continue;
                    }
                    let cand_report = match project::route_board_opts(&board_path, &out, &cand_state.pours, false) {
                        Ok(r) => r,
                        Err(_) => continue,
                    };
                    trials_used += 1;
                    let sc = route_score(&cand_report);
                    if sc < best_score {
                        best_score = sc;
                        best_events = cand_events;
                        best_state = cand_state;
                        best_report = cand_report;
                        best_board_text = std::fs::read_to_string(&board_path).unwrap_or_default();
                        best_positions.insert(reference.clone(), (nx, ny, cr));
                        accepted_moves.push(json!({
                            "round": round,
                            "reference": reference,
                            "from": [cx, cy, cr],
                            "to": [nx, ny, cr],
                            "dx": dx,
                            "dy": dy,
                            "reason": format!("failed net {}", reason),
                        }));
                        accepted = true;
                        break;
                    }
                }
                if !accepted {
                    break;
                }
            }
        }

        if !best_board_text.is_empty() {
            std::fs::write(&board_path, &best_board_text).map_err(|e| e.to_string())?;
        }
        crate::live::publish_board_file(&board_path, "route", "placement + routing complete", true);
        let snap = project::snapshot_events(&best_state, &self.lib, &out)?;
        let snap_len = snap.len();
        let mut final_events = best_events.clone();
        final_events.extend(snap);
        if best_report.routed {
            final_events.push(Event::Routed);
        }
        write_events_file(dir, &final_events)?;
        let final_state = project::State::from_events(&final_events);
        let _ = final_state;

        let mut s = String::new();
        for n in &notes {
            s.push_str(n);
            s.push('\n');
        }
        if !explicit_moves.is_empty() {
            s.push_str(&format!("applied {} explicit micro move(s):\n", explicit_moves.len()));
            for m in &explicit_moves {
                if let (Some(r), Some(f), Some(t)) = (
                    m.get("reference").and_then(|v| v.as_str()),
                    m.get("from").and_then(|v| v.as_array()),
                    m.get("to").and_then(|v| v.as_array()),
                ) {
                    s.push_str(&format!(
                        "  {}: ({:.2},{:.2}) rot {} -> ({:.2},{:.2}) rot {}\n",
                        r,
                        f[0].as_f64().unwrap_or(0.0), f[1].as_f64().unwrap_or(0.0), f[2].as_f64().unwrap_or(0.0),
                        t[0].as_f64().unwrap_or(0.0), t[1].as_f64().unwrap_or(0.0), t[2].as_f64().unwrap_or(0.0)
                    ));
                }
            }
        }
        if auto_tune {
            s.push_str(&format!(
                "auto-tune: {} trial route(s), {} accepted micro move(s)\n",
                trials_used,
                accepted_moves.len()
            ));
            for m in &accepted_moves {
                s.push_str(&format!(
                    "  round {} {}: ({:.2},{:.2}) -> ({:.2},{:.2}) ({}; {} {})\n",
                    m.get("round").and_then(|v| v.as_u64()).unwrap_or(0),
                    m.get("reference").and_then(|v| v.as_str()).unwrap_or("?"),
                    m.get("from").and_then(|v| v.as_array()).and_then(|v| v.get(0)).and_then(|v| v.as_f64()).unwrap_or(0.0),
                    m.get("from").and_then(|v| v.as_array()).and_then(|v| v.get(1)).and_then(|v| v.as_f64()).unwrap_or(0.0),
                    m.get("to").and_then(|v| v.as_array()).and_then(|v| v.get(0)).and_then(|v| v.as_f64()).unwrap_or(0.0),
                    m.get("to").and_then(|v| v.as_array()).and_then(|v| v.get(1)).and_then(|v| v.as_f64()).unwrap_or(0.0),
                    m.get("reason").and_then(|v| v.as_str()).unwrap_or(""),
                    m.get("dx").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    m.get("dy").and_then(|v| v.as_f64()).unwrap_or(0.0),
                ));
            }
        }
        s.push_str(&fmt_drc(&best_report.drc, &board_path));
        s.push_str(&format!(
            "routing: {} (unrouted={}, {:.2}s) board size {} x {} mm\n",
            if best_report.routed { "CLEAN" } else { "INCOMPLETE" },
            best_report.unrouted,
            best_report.seconds,
            bw,
            bh
        ));
        if !best_report.failed_nets.is_empty() {
            s.push_str(&format!("failed nets: {}\n", best_report.failed_nets.join(", ")));
        }
        s.push_str(&format!(
            "persisted placement + {} track/via event(s) to {} (backup: events.bak.jsonl)\n",
            snap_len,
            project::events_path(dir).display()
        ));
        Ok(s)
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

fn is_routing_event(ev: &Event) -> bool {
    matches!(
        ev,
        Event::TrackAdd { .. }
            | Event::TrackRemove { .. }
            | Event::ViaAdd { .. }
            | Event::ViaRemove { .. }
            | Event::Routed
    )
}

fn route_score(rr: &project::RouteReport) -> (usize, usize, usize) {
    (rr.unrouted, rr.drc.errors, rr.drc.unconnected)
}

fn auto_movable(reference: &str, locked: &HashSet<String>) -> bool {
    if locked.contains(reference) {
        return false;
    }
    const FIXED_PREFIXES: &[&str] = &["J", "TP", "ANT", "H", "MH", "SW", "FID", "JP"];
    !FIXED_PREFIXES.iter().any(|p| reference.starts_with(p))
}

fn push_dir(dirs: &mut Vec<(f64, f64)>, dx: f64, dy: f64) {
    if dx.abs() < 1e-9 && dy.abs() < 1e-9 {
        return;
    }
    if !dirs.iter().any(|(a, b)| (a - dx).abs() < 1e-9 && (b - dy).abs() < 1e-9) {
        dirs.push((dx, dy));
    }
}

fn nudge_legal(
    data: &crate::geom::BoardData,
    reference: &str,
    cx: f64,
    cy: f64,
    nx: f64,
    ny: f64,
) -> bool {
    let dx = nx - cx;
    let dy = ny - cy;
    let Some(o) = &data.outline else { return false };
    if nx < o.minx + 0.2 || nx > o.maxx - 0.2 || ny < o.miny + 0.2 || ny > o.maxy - 0.2 {
        return false;
    }
    let margin = 0.05;
    for p in data.pads.iter().filter(|p| p.reference == reference) {
        let b = p.shape.bbox();
        let mb = (b.0 + dx, b.1 + dy, b.2 + dx, b.3 + dy);
        if mb.0 < o.minx || mb.1 < o.miny || mb.2 > o.maxx || mb.3 > o.maxy {
            return false;
        }
        for q in data.pads.iter().filter(|q| q.reference != reference && !q.reference.is_empty()) {
            let qb = q.shape.bbox();
            if mb.0 < qb.2 + margin && mb.2 + margin > qb.0 && mb.1 < qb.3 + margin && mb.3 + margin > qb.1 {
                return false;
            }
        }
    }
    true
}

fn write_events_file(dir: &Path, events: &[Event]) -> Result<(), String> {
    let path = project::events_path(dir);
    if path.exists() {
        let _ = std::fs::copy(&path, dir.join("events.bak.jsonl"));
    }
    let tmp = dir.join("events.jsonl.tmp");
    let mut content = String::new();
    for ev in events {
        content.push_str(&serde_json::to_string(ev).unwrap());
        content.push('\n');
    }
    std::fs::write(&tmp, &content).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}
