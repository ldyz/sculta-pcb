mod autoroute;
mod autoplace;
mod drc;
mod dsl;
mod export3d;
mod fab;
mod geom;
mod kicad_pcb;
mod kicad_import;
mod kicad_sch;
mod layout;
mod mcp;
mod pour;
mod raster;
mod render_pcb;
mod model;
mod project;
mod readable;
mod render_svg;
mod schroute;
mod sexpr;
mod specctra;
mod symlib;
mod util;
mod viewer;

use std::path::{Path, PathBuf};

use project::{Event, State};

fn usage() {
    eprintln!(
        "usage:
  sculta-pcb eval <file.spipe> [--out DIR] [--erc]   validate + write schematic svg/kicad_sch
  sculta-pcb board <file.spipe> [--out DIR] [--no-route] [--no-fab] [--no-schematic]
                                                     full flow: schematic -> board -> route -> DRC -> fab
  sculta-pcb import-kicad <file.kicad_pcb> --spipe OUT.spipe --fp-dir DIR
                                                     import an opened KiCad PCB placement/netlist
  sculta-pcb mcp [--dir WS]                          stdio MCP server (workspace dir, default ./ws)
  sculta-pcb serve [--dir WS] [--port 7141]          read-only web viewer of the workspace
  sculta-pcb sym <query> [--limit N]                 search KiCad symbol libraries
  sculta-pcb fingerprint <board.kicad_pcb>           geometry fingerprint (uuid-free) + counts
  sculta-pcb replay [--dir WS]                       rebuild board from events, compare with out/board.kicad_pcb
  sculta-pcb sch [--dir WS] [--out DIR] [--erc]      generate human-readable schematic (svg/png/kicad_sch)
  sculta-pcb snapshot [--dir WS] [--apply]           emit (or append) patch events matching the current board
  sculta-pcb dsn <board.kicad_pcb> <out.dsn>         export Specctra DSN natively
  sculta-pcb import-ses <board.kicad_pcb> <in.ses>   import Freerouting SES tracks/vias natively
  sculta-pcb drc <board.kicad_pcb>                   native DRC on a board file
  sculta-pcb route <board.kicad_pcb>                 native autoroute in place
  sculta-pcb render <board.kicad_pcb> [--out DIR]    native SVG/PNG render
  sculta-pcb fab <board.kicad_pcb> [--out DIR]       native Gerber/drill/pos/zip export
  sculta-pcb 3d <board.kicad_pcb> [--out DIR]        native 3D export (OBJ/STL/PNG preview)
  sculta-pcb model-search <query> [--lib L] [--limit N]  search KiCad 3D model libraries
  sculta-pcb info                                    show resolved library/model paths
  sculta-pcb version"
    );
}

fn make_lib() -> symlib::SymLib {
    let symdir = crate::util::symbol_dir();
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
        "import-kicad" => cmd_import_kicad(&args[1..]),
        "mcp" => cmd_mcp(&args[1..]),
        "serve" => cmd_serve(&args[1..]),
        "sym" => cmd_sym(&args[1..]),
        "fingerprint" => cmd_fingerprint(&args[1..]),
        "replay" => cmd_replay(&args[1..]),
        "sch" => cmd_sch(&args[1..]),
        "snapshot" => cmd_snapshot(&args[1..]),
        "dsn" => cmd_dsn(&args[1..]),
        "import-ses" => cmd_import_ses(&args[1..]),
        "drc" => cmd_drc(&args[1..]),
        "route" => cmd_route(&args[1..]),
        "render" => cmd_render(&args[1..]),
        "fab" => cmd_fab(&args[1..]),
        "3d" | "export3d" => cmd_3d(&args[1..]),
        "model-search" | "model_search" => cmd_model_search(&args[1..]),
        "model-stats" => cmd_model_stats(&args[1..]),
        "version" | "--version" | "-V" => println!("sculta-pcb 0.1.0"),
        "info" => cmd_info(),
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
        match project::run_erc(&st, &lib, &out) {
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
    let no_schematic = has_flag(args, "--no-schematic");
    let lib = make_lib();
    let mut events = read_events(&file);
    let mut st = State::from_events(&events);

    // 1. schematic
    if !no_schematic {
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
        match project::run_erc(&st, &lib, &out) {
            Ok(r) => println!("ERC: errors={} warnings={}", r.errors, r.warnings),
            Err(e) => println!("ERC skipped: {}", e),
        }
    } else {
        println!("SCHEMATIC skipped (--no-schematic)");
    }

    // 2. board build
    let rep = match if no_schematic {
        project::build_board_raw(&st, &out)
    } else {
        project::build_board(&st, &lib, &out)
    } {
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

fn cmd_import_kicad(args: &[String]) {
    let Some(file) = args.iter().find(|a| !a.starts_with('-')).cloned() else {
        usage();
        std::process::exit(2);
    };
    let spipe = parse_flag(args, "--spipe").map(PathBuf::from);
    let fp_dir = parse_flag(args, "--fp-dir").map(PathBuf::from);
    let (Some(spipe), Some(fp_dir)) = (spipe, fp_dir) else {
        eprintln!("ERR: import-kicad requires --spipe and --fp-dir");
        std::process::exit(2);
    };
    match kicad_import::import_board(Path::new(&file), &spipe, &fp_dir) {
        Ok(stats) => println!("{}", serde_json::to_string(&stats).unwrap()),
        Err(e) => {
            eprintln!("ERR: {}", e);
            std::process::exit(1);
        }
    }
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

fn cmd_fingerprint(args: &[String]) {
    let Some(path) = args.iter().find(|a| !a.starts_with('-')).cloned() else {
        usage();
        std::process::exit(2);
    };
    let board = match kicad_pcb::Board::load(Path::new(&path)) {
        Ok(b) => b,
        Err(e) => fatal(e),
    };
    println!("file: {}", path);
    println!("fingerprint: {}", kicad_pcb::fingerprint(&board));
    println!(
        "counts: footprints={} segments={} vias={} zones={} nets={}",
        board.count("footprint"),
        board.count("segment"),
        board.count("via"),
        board.count("zone"),
        board.nets().len().saturating_sub(1)
    );
    println!("keepouts: {}", board.keepouts().len());
}

fn cmd_replay(args: &[String]) {
    let dir = parse_flag(args, "--dir").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("ws"));
    let lib = make_lib();
    let st = project::load_state(&dir);
    let out = parse_flag(args, "--out").map(PathBuf::from).unwrap_or_else(|| project::outdir_of(&dir));
    match project::replay_board(&st, &lib, &out) {
        Ok(s) => print!("{}", s),
        Err(e) => fatal(e),
    }
}

fn cmd_sch(args: &[String]) {
    let dir = parse_flag(args, "--dir").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("ws"));
    let out = parse_flag(args, "--out").map(PathBuf::from).unwrap_or_else(|| project::outdir_of(&dir));
    let lib = make_lib();
    let st = project::load_state(&dir);
    match project::write_schematic(&st, &lib, &out) {
        Ok(s) => {
            print!("{}", s);
            println!("wrote {}/schematic.svg, {}/schematic.png, {}/schematic.kicad_sch", out.display(), out.display(), out.display());
        }
        Err(errs) => {
            for e in errs {
                eprintln!("ERR: {}", e);
            }
            std::process::exit(1);
        }
    }
    if has_flag(args, "--erc") {
        match project::run_erc(&st, &lib, &out) {
            Ok(r) => {
                println!("ERC: errors={} warnings={}", r.errors, r.warnings);
                if r.errors > 0 {
                    std::process::exit(1);
                }
            }
            Err(e) => fatal(e),
        }
    }
}

fn cmd_snapshot(args: &[String]) {
    let dir = parse_flag(args, "--dir").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("ws"));
    let apply = has_flag(args, "--apply");
    let lib = make_lib();
    let st = project::load_state(&dir);
    let out = project::outdir_of(&dir);
    let evs = match project::snapshot_events(&st, &lib, &out) {
        Ok(v) => v,
        Err(e) => fatal(e),
    };
    if !apply {
        for e in &evs {
            println!("{}", serde_json::to_string(e).unwrap());
        }
        eprintln!("{} patch events (not applied; pass --apply to append)", evs.len());
        return;
    }
    let ev_path = project::events_path(&dir);
    if ev_path.exists() {
        let _ = std::fs::copy(&ev_path, dir.join("events.bak.jsonl"));
    }
    let had_routed = st.routed;
    let mut f = match std::fs::OpenOptions::new().create(true).append(true).open(&ev_path) {
        Ok(f) => f,
        Err(e) => fatal(e.to_string()),
    };
    use std::io::Write;
    let mut n = 0;
    for e in &evs {
        if writeln!(f, "{}", serde_json::to_string(e).unwrap()).is_err() {
            fatal("writing events.jsonl");
        }
        n += 1;
    }
    if had_routed {
        let _ = writeln!(f, "{}", serde_json::to_string(&Event::Routed).unwrap());
    }
    println!("appended {} patch events to {} (backup: {})", n, ev_path.display(), dir.join("events.bak.jsonl").display());
}

fn cmd_dsn(args: &[String]) {
    let Some(board) = args.get(0) else { usage(); std::process::exit(2); };
    let Some(out) = args.get(1) else { usage(); std::process::exit(2); };
    let b = match kicad_pcb::Board::load(Path::new(board)) {
        Ok(b) => b,
        Err(e) => fatal(e),
    };
    if let Err(e) = specctra::export_dsn(&b, Path::new(out)) {
        fatal(e);
    }
    println!("wrote {}", out);
}

fn cmd_import_ses(args: &[String]) {
    let Some(board) = args.get(0) else { usage(); std::process::exit(2); };
    let Some(ses) = args.get(1) else { usage(); std::process::exit(2); };
    let mut b = match kicad_pcb::Board::load(Path::new(board)) {
        Ok(b) => b,
        Err(e) => fatal(e),
    };
    match specctra::import_ses(&mut b, Path::new(ses)) {
        Ok(n) => {
            if let Err(e) = b.save(Path::new(board)) {
                fatal(e);
            }
            println!("imported {} segments/vias into {}", n, board);
        }
        Err(e) => fatal(e),
    }
}

fn cmd_drc(args: &[String]) {
    let Some(board) = args.iter().find(|a| !a.starts_with('-')) else { usage(); std::process::exit(2); };
    let path = Path::new(board);
    let out = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    match project::run_drc(path, &out) {
        Ok(d) => {
            println!(
                "DRC: errors={} warnings={} unconnected={} {}",
                d.errors,
                d.warnings,
                d.unconnected,
                d.categories.iter().map(|(k, v)| format!("{}x{}", k, v)).collect::<Vec<_>>().join(" ")
            );
            for s in &d.samples {
                println!("  {}", s);
            }
            if !d.clean() {
                std::process::exit(1);
            }
        }
        Err(e) => fatal(e),
    }
}

fn cmd_route(args: &[String]) {
    let Some(board) = args.iter().find(|a| !a.starts_with('-')) else { usage(); std::process::exit(2); };
    let path = PathBuf::from(board);
    let out = parse_flag(args, "--out").map(PathBuf::from).unwrap_or_else(|| path.parent().unwrap_or(Path::new(".")).to_path_buf());
    match project::route_board(&path, &out, &[]) {
        Ok(rr) => {
            println!("ROUTE: {} unrouted={} in {:.2}s", if rr.routed { "CLEAN" } else { "INCOMPLETE" }, rr.unrouted, rr.seconds);
            println!("DRC: errors={} warnings={} unconnected={}", rr.drc.errors, rr.drc.warnings, rr.drc.unconnected);
            if !rr.failed_nets.is_empty() {
                println!("failed nets: {}", rr.failed_nets.join(", "));
            }
            for s in &rr.drc.samples {
                println!("  {}", s);
            }
        }
        Err(e) => fatal(e),
    }
}

fn cmd_render(args: &[String]) {
    let Some(board) = args.iter().find(|a| !a.starts_with('-')).map(PathBuf::from) else { usage(); std::process::exit(2); };
    let out = parse_flag(args, "--out").map(PathBuf::from).unwrap_or_else(|| board.parent().unwrap_or(Path::new(".")).to_path_buf());
    match project::render_board(&board, &out) {
        Ok(v) => println!("rendered: {}", v.join(" ")),
        Err(e) => fatal(e),
    }
}

fn cmd_3d(args: &[String]) {
    let Some(board) = args.iter().find(|a| !a.starts_with('-')).map(PathBuf::from) else { usage(); std::process::exit(2); };
    let out = parse_flag(args, "--out").map(PathBuf::from).unwrap_or_else(|| board.parent().unwrap_or(Path::new(".")).to_path_buf());
    let brd = match kicad_pcb::Board::load(&board) { Ok(b) => b, Err(e) => fatal(e) };
    match crate::export3d::export_3d(&brd, &out, "board") {
        Ok(v) => println!("3d: {}", v.join(" ")),
        Err(e) => fatal(e),
    }
}

fn cmd_model_search(args: &[String]) {
    let limit_idx = args.iter().position(|a| a == "--limit").map(|i| i + 1);
    let lib_idx = args.iter().position(|a| a == "--lib").map(|i| i + 1);
    let limit: usize = limit_idx.and_then(|i| args.get(i)).and_then(|s| s.parse().ok()).unwrap_or(20);
    let lib = lib_idx.and_then(|i| args.get(i)).cloned().unwrap_or_default();
    let q = args
        .iter()
        .enumerate()
        .find(|(i, a)| Some(i) != limit_idx.as_ref() && Some(i) != lib_idx.as_ref() && !a.starts_with('-'))
        .map(|(_, a)| a.clone())
        .unwrap_or_default();
    let res = crate::export3d::search_models(&q, &lib, limit);
    if res.is_empty() {
        println!("no 3D models match '{}'", q);
    }
    for r in res {
        println!("{}", r);
    }
}

fn cmd_model_stats(args: &[String]) {
    let Some(file) = args.get(0) else { usage(); std::process::exit(2); };
    let path = PathBuf::from(file);
    match crate::export3d::model_stats(&path) {
        Ok((n, mn, mx)) => println!("tris={} min=({:.3},{:.3},{:.3}) max=({:.3},{:.3},{:.3})", n, mn[0], mn[1], mn[2], mx[0], mx[1], mx[2]),
        Err(e) => fatal(e),
    }
}

fn cmd_fab(args: &[String]) {
    let Some(board) = args.iter().find(|a| !a.starts_with('-')).map(PathBuf::from) else { usage(); std::process::exit(2); };
    let out = parse_flag(args, "--out").map(PathBuf::from).unwrap_or_else(|| board.parent().unwrap_or(Path::new(".")).to_path_buf());
    let brd = match kicad_pcb::Board::load(&board) { Ok(b) => b, Err(e) => fatal(e) };
    match crate::fab::export_fab_files(&brd, &out, None) {
        Ok(v) => println!("fab: {}", v.join(" ")),
        Err(e) => fatal(e),
    }
}


fn cmd_info() {
    use std::path::Path;
    let count_ext = |dir: &Path, ext: &str| -> usize {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| {
                        let p = e.path();
                        if p.is_dir() {
                            if e.file_name().to_string_lossy().ends_with(&format!(".{}", ext)) {
                                true
                            } else {
                                std::fs::read_dir(&p)
                                    .map(|r2| r2.flatten().any(|x| x.path().extension().and_then(|s| s.to_str()) == Some(ext)))
                                    .unwrap_or(false)
                            }
                        } else {
                            p.extension().and_then(|s| s.to_str()) == Some(ext)
                        }
                    })
                    .count()
            })
            .unwrap_or(0)
    };
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
    println!("sculta-pcb 0.1.0");
    println!("executable: {}", exe);
    let sym = crate::util::symbol_dir();
    println!("symbol dir: {} (exists={}, libs={})", sym, Path::new(&sym).is_dir(), count_ext(Path::new(&sym), "kicad_sym"));
    let fp = crate::util::footprint_dir();
    println!("footprint dir: {} (exists={}, libs={})", fp.display(), fp.is_dir(), count_ext(&fp, "pretty"));
    let roots = crate::util::model_root_dirs();
    for (i, r) in roots.iter().enumerate() {
        if r.is_dir() {
            println!("3d model root [{}]: {} (libs={}, active={})", i, r.display(), count_ext(r, "step"), i == roots.iter().position(|x| x.is_dir()).unwrap_or(usize::MAX));
        }
    }
    println!("active 3d model root: {}", crate::export3d::model_roots().into_iter().find(|r| r.is_dir()).map(|p| p.to_string_lossy().to_string()).unwrap_or_default());
}
