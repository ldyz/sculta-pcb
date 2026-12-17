mod dsl;
mod kicad_sch;
mod layout;
mod mcp;
mod model;
mod project;
mod render_svg;
mod schroute;
mod symlib;
mod util;
mod viewer;

use std::path::{Path, PathBuf};

use project::{Event, State};

fn usage() {
    eprintln!(
        "usage:
  sculta-pcb eval <file.spipe> [--out DIR] [--erc]   validate + write schematic svg/kicad_sch
  sculta-pcb board <file.spipe> [--out DIR] [--no-route] [--no-fab]
                                                     full flow: schematic -> board -> route -> DRC -> fab
  sculta-pcb mcp [--dir WS]                          stdio MCP server (workspace dir, default ./ws)
  sculta-pcb serve [--dir WS] [--port 7141]          read-only web viewer of the workspace
  sculta-pcb sym <query> [--limit N]                 search KiCad symbol libraries
  sculta-pcb version"
    );
}

fn make_lib() -> symlib::SymLib {
    let symdir = std::env::var("KICAD_SYMBOL_DIR").unwrap_or_else(|_| "/usr/share/kicad/symbols".to_string());
    symlib::SymLib::new(&symdir)
}

fn fatal(msg: impl AsRef<str>) -> ! {
    eprintln!("ERR: {}", msg.as_ref());
    std::process::exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
        std::process::exit(2);
    }
    match args[0].as_str() {
        "eval" => cmd_eval(&args[1..]),
        "board" => cmd_board(&args[1..]),
        "mcp" => cmd_mcp(&args[1..]),
        "serve" => cmd_serve(&args[1..]),
        "sym" => cmd_sym(&args[1..]),
        "version" | "--version" | "-V" => println!("sculta-pcb 0.1.0"),
        "help" | "--help" | "-h" => usage(),
        other => {
            eprintln!("unknown command: {}", other);
            usage();
            std::process::exit(2);
        }
    }
}

fn parse_flag(args: &[String], flag: &str) -> Option<String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned()
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn default_out(file: &str) -> PathBuf {
    let p = Path::new(file);
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "design".into());
    p.parent().unwrap_or(Path::new(".")).join(format!("{}.spcb", stem))
}

fn read_events(file: &str) -> Vec<Event> {
    let src = std::fs::read_to_string(file).unwrap_or_else(|e| fatal(format!("reading {}: {}", file, e)));
    match dsl::parse(&src) {
        Ok(evs) => evs,
        Err(errs) => {
            for e in errs {
                eprintln!("ERR: {}", e);
            }
            std::process::exit(1);
        }
    }
}

fn cmd_eval(args: &[String]) {
    let Some(file) = args.iter().find(|a| !a.starts_with('-')).cloned() else {
        usage();
        std::process::exit(2);
    };
    let ws = parse_flag(args, "--out").map(PathBuf::from).unwrap_or_else(|| default_out(&file));
    let out = project::outdir_of(&ws);
    let lib = make_lib();
    let st = State::from_events(&read_events(&file));
    match project::write_schematic(&st, &lib, &out) {
        Ok(s) => {
            print!("{}", s);
            println!("wrote {}/schematic.svg, {}/schematic.kicad_sch", out.display(), out.display());
        }
        Err(errs) => {
            for e in errs {
                eprintln!("ERR: {}", e);
            }
            std::process::exit(1);
        }
    }
    if has_flag(args, "--erc") {
        match project::run_erc(&out.join("schematic.kicad_sch")) {
            Ok(r) => {
                println!("ERC: errors={} warnings={}", r.errors, r.warnings);
                for d in &r.details {
                    println!("  {}", d);
                }
                if r.errors > 0 {
                    std::process::exit(1);
                }
            }
            Err(e) => fatal(e),
        }
    }
}

fn cmd_board(args: &[String]) {
    let Some(file) = args.iter().find(|a| !a.starts_with('-')).cloned() else {
        usage();
        std::process::exit(2);
    };
    let ws = parse_flag(args, "--out").map(PathBuf::from).unwrap_or_else(|| default_out(&file));
    let out = project::outdir_of(&ws);
    let no_route = has_flag(args, "--no-route");
    let no_fab = has_flag(args, "--no-fab");
    let lib = make_lib();
    let mut events = read_events(&file);
    let mut st = State::from_events(&events);

    // 1. schematic
    let summ = match project::write_schematic(&st, &lib, &out) {
        Ok(s) => s,
        Err(errs) => {
            for e in errs {
                eprintln!("ERR: {}", e);
            }
            std::process::exit(1);
        }
    };
    println!("{}", summ.trim_end());
    match project::run_erc(&out.join("schematic.kicad_sch")) {
        Ok(r) => println!("ERC: errors={} warnings={}", r.errors, r.warnings),
        Err(e) => println!("ERC skipped: {}", e),
    }

    // 2. board build
    let rep = match project::build_board(&st, &lib, &out) {
        Ok(r) => r,
        Err(e) => fatal(e),
    };
    println!("BOARD: {} x {} mm", rep.width, rep.height);
    for bp in &rep.parts {
        println!("  {} at ({:.2}, {:.2}) rot {}", bp.reference(), bp.x, bp.y, bp.rot);
        if st.place_of(bp.reference()).is_none() {
            let ev = Event::Place { reference: bp.reference().to_string(), x: bp.x, y: bp.y, rot: bp.rot };
            st.apply(&ev);
            events.push(ev);
        }
    }

    // 3. route
    let board = out.join("board.kicad_pcb");
    let mut routed = false;
    if no_route {
        match project::run_drc(&board, &out) {
            Ok(d) => println!("DRC: errors={} warnings={} unconnected={}", d.errors, d.warnings, d.unconnected),
            Err(e) => println!("DRC failed: {}", e),
        }
    } else {
        match project::route_board(&board, &out, &st.pours) {
            Ok(rr) => {
                println!(
                    "ROUTE: {} unrouted={} in {:.2}s",
                    if rr.routed { "CLEAN" } else { "INCOMPLETE" },
                    rr.unrouted,
                    rr.seconds
                );
                println!(
                    "DRC: errors={} warnings={} unconnected={} {}",
                    rr.drc.errors,
                    rr.drc.warnings,
                    rr.drc.unconnected,
                    rr.drc.categories.iter().map(|(k, v)| format!("{}x{}", k, v)).collect::<Vec<_>>().join(" ")
                );
                for sm in &rr.drc.samples {
                    println!("  {}", sm);
                }
                routed = rr.routed;
            }
            Err(e) => println!("ROUTE failed: {}", e),
        }
    }
    if routed {
        events.push(Event::Routed);
    }
    // persist workspace event log
    let _ = std::fs::write(
        project::events_path(&ws),
        events.iter().map(|e| format!("{}\n", serde_json::to_string(e).unwrap())).collect::<String>(),
    );

    // 4. render + fab
    match project::render_board(&board, &out) {
        Ok(outs) => println!("RENDER: {}", outs.join(" ")),
        Err(e) => println!("RENDER failed: {}", e),
    }
    if routed && !no_fab {
        match project::export_fab(&st, &board, &out) {
            Ok(outs) => println!("FAB: {}", outs.join(" ")),
            Err(e) => println!("FAB failed: {}", e),
        }
    }
    println!("workspace: {} (outputs in {})", ws.display(), out.display());
}

fn cmd_mcp(args: &[String]) {
    let dir = parse_flag(args, "--dir").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("ws"));
    let _ = std::fs::create_dir_all(&dir);
    let srv = mcp::Server::new(dir, make_lib());
    if let Err(e) = srv.serve_stdio() {
        fatal(format!("mcp stdio: {}", e));
    }
}

fn cmd_serve(args: &[String]) {
    let dir = parse_flag(args, "--dir").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("ws"));
    let port: u16 = parse_flag(args, "--port").and_then(|s| s.parse().ok()).unwrap_or(7141);
    let lib = make_lib();
    if let Err(e) = viewer::serve(dir, port, lib) {
        fatal(e);
    }
}

fn cmd_sym(args: &[String]) {
    let limit_idx = args.iter().position(|a| a == "--limit").map(|i| i + 1);
    let limit: usize = limit_idx.and_then(|i| args.get(i)).and_then(|s| s.parse().ok()).unwrap_or(15);
    let q = args
        .iter()
        .enumerate()
        .find(|(i, a)| Some(i) != limit_idx.as_ref() && !a.starts_with('-'))
        .map(|(_, a)| a.clone());
    let Some(q) = q else {
        usage();
        std::process::exit(2);
    };
    let lib = make_lib();
    let res = symlib::search_symbols(lib.dir(), &q, limit);
    if res.is_empty() {
        println!("no symbols match '{}'", q);
    }
    for (lib_id, desc, fp) in res {
        println!("{} | {} | fp: {}", lib_id, desc, if fp.is_empty() { "-" } else { &fp });
    }
}
