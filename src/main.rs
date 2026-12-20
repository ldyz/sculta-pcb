#![recursion_limit = "512"]
mod autoroute;
mod autoplace;
mod drc;
mod drcfix;
mod easyeda;
mod dsl;
mod export3d;
mod fab;
mod geom;
mod gnn;
mod kicad_pcb;
mod kicad_import;
mod kicad_sch;
mod layout;
mod libverify;
mod live;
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
  sculta-pcb serve [--dir WS] [--bind ADDR] [--port 7141] read-only/live web viewer of the workspace
  sculta-pcb sym <query> [--limit N]                 search KiCad symbol libraries
  sculta-pcb fingerprint <board.kicad_pcb>           geometry fingerprint (uuid-free) + counts
  sculta-pcb replay [--dir WS]                       rebuild board from events, compare with out/board.kicad_pcb
  sculta-pcb sch [--dir WS] [--out DIR] [--erc]      generate human-readable schematic (svg/png/kicad_sch)
  sculta-pcb snapshot [--dir WS] [--apply]           emit (or append) patch events matching the current board
  sculta-pcb dsn <board.kicad_pcb> <out.dsn>         export Specctra DSN natively
  sculta-pcb import-ses <board.kicad_pcb> <in.ses>   import Freerouting SES tracks/vias natively
  sculta-pcb drc <board.kicad_pcb>                   native DRC on a board file
  sculta-pcb drc-fix <board.kicad_pcb> [--dry-run]   clear KiCad silk/text/edge/isolated-copper warnings
  sculta-pcb drc-fix --dir WS [--dry-run]            same on the workspace board (records drc_fix event)
  sculta-pcb lib-verify <path>... [--source DIR|SVG] [--name NAME] [--fp-dir DIR]... [--strict] [--json]
                                                     verify converted KiCad symbol/footprint libraries
  sculta-pcb lib-verify <path>... --json             machine-readable verification report
  sculta-pcb route <board.kicad_pcb>                 native autoroute in place
  sculta-pcb render <board.kicad_pcb> [--out DIR]    native SVG/PNG render
  sculta-pcb fab <board.kicad_pcb> [--out DIR]       native Gerber/drill/pos/zip export
  sculta-pcb easyeda [--dir WS] [<board.kicad_pcb>] [--out FILE.eprj] [--name NAME] [--lcsc CSV]
                                                     export native EasyEDA Pro .eprj + importable .epro project
  sculta-pcb 3d <board.kicad_pcb> [--out DIR]        native 3D export (OBJ/STL/PNG preview)
  sculta-pcb model-search <query> [--lib L] [--limit N]  search KiCad 3D model libraries
  sculta-pcb place-gnn <model.npz|default> <candidates.jsonl> [--out FILE] [--top N]
                                                     native Rust placement-GNN ranking (quality ascending)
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
        "drc-fix" | "drc_fix" => cmd_drc_fix(&args[1..]),
        "lib-verify" | "lib_verify" => cmd_lib_verify(&args[1..]),
        "route" => cmd_route(&args[1..]),
        "render" => cmd_render(&args[1..]),
        "fab" => cmd_fab(&args[1..]),
        "easyeda" => cmd_easyeda(&args[1..]),
        "3d" | "export3d" => cmd_3d(&args[1..]),
        "model-search" | "model_search" => cmd_model_search(&args[1..]),
        "model-stats" => cmd_model_stats(&args[1..]),
        "place-gnn" | "place_gnn" | "gnn-rank" => cmd_place_gnn(&args[1..]),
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
    crate::live::init(&out);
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
            let ev = Event::Place { reference: bp.reference().to_string(), x: bp.x, y: bp.y, rot: bp.rot, side: None };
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
    let bind = parse_flag(args, "--bind").unwrap_or_else(|| "127.0.0.1".to_string());
    let port: u16 = parse_flag(args, "--port").and_then(|s| s.parse().ok()).unwrap_or(7141);
    let lib = make_lib();
    if let Err(e) = viewer::serve(dir, &bind, port, lib) {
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

fn fmt_fix_report(rep: &crate::drcfix::FixReport) -> String {
    let mut s = format!(
        "drc-fix: resized={} silk_clipped={} silk_removed={} text_moved={} text_hidden={} isolated_removed={}",
        rep.text_resized, rep.silk_clipped, rep.silk_removed, rep.texts_moved, rep.texts_hidden, rep.isolated_removed
    );
    for d in rep.details.iter().take(60) {
        s.push_str(&format!("\n  {}", d));
    }
    if rep.details.len() > 60 {
        s.push_str(&format!("\n  ... ({} more)", rep.details.len() - 60));
    }
    s
}

fn cmd_drc_fix(args: &[String]) {
    let dry = has_flag(args, "--dry-run");
    if let Some(d) = parse_flag(args, "--dir") {
        let dir = PathBuf::from(d);
        let lib = make_lib();
        let out = project::outdir_of(&dir);
        let board = out.join("board.kicad_pcb");
        let mut st = project::load_state(&dir);
        if !dry && !st.drc_fix {
            if let Err(e) = project::append_event(&dir, &Event::DrcFix) {
                fatal(e);
            }
            st.drc_fix = true;
        }
        let mut brd = match kicad_pcb::Board::load(&board) {
            Ok(b) => b,
            Err(_) => match project::build_board_unfixed(&st, &lib) {
                Ok(b) => b,
                Err(e) => fatal(e),
            },
        };
        let rep = crate::drcfix::fix_board(&mut brd);
        if !dry {
            if let Some(parent) = board.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = brd.save(&board) {
                fatal(e);
            }
            println!("wrote {}", board.display());
            match project::render_board(&board, &out) {
                Ok(outs) => println!("rendered: {}", outs.join(" ")),
                Err(e) => eprintln!("WARN: render failed: {}", e),
            }
            if st.routed {
                match project::export_fab(&st, &board, &out) {
                    Ok(outs) => println!("fab: {}", outs.join(" ")),
                    Err(e) => eprintln!("WARN: fab failed: {}", e),
                }
            }
        }
        println!("{}", fmt_fix_report(&rep));
        return;
    }
    let Some(board) = args.iter().find(|a| !a.starts_with('-')) else {
        usage();
        std::process::exit(2);
    };
    let path = Path::new(board);
    match crate::drcfix::fix_file(path, !dry) {
        Ok(rep) => {
            if !dry {
                println!("wrote {}", path.display());
            }
            println!("{}", fmt_fix_report(&rep));
        }
        Err(e) => fatal(e),
    }
}


fn cmd_lib_verify(args: &[String]) {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut opts = crate::libverify::Options::default();
    let mut as_json = false;
    let mut verbose = false;
    let mut strict = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--source" => {
                let Some(v) = args.get(i + 1) else { fatal("--source needs a path"); };
                opts.source = Some(PathBuf::from(v));
                i += 2;
            }
            "--name" => {
                let Some(v) = args.get(i + 1) else { fatal("--name needs a value"); };
                opts.name = Some(v.clone());
                i += 2;
            }
            "--fp-dir" => {
                let Some(v) = args.get(i + 1) else { fatal("--fp-dir needs a path"); };
                opts.fp_dirs.push(PathBuf::from(v));
                i += 2;
            }
            "--json" => {
                as_json = true;
                i += 1;
            }
            "--verbose" | "-v" => {
                verbose = true;
                i += 1;
            }
            "--strict" => {
                strict = true;
                i += 1;
            }
            a if a.starts_with('-') => fatal(format!("unknown lib-verify option {}", a)),
            a => {
                paths.push(PathBuf::from(a));
                i += 1;
            }
        }
    }
    opts.strict = strict;
    if paths.is_empty() {
        fatal("lib-verify needs at least one .kicad_sym / .kicad_mod / .pretty / directory path");
    }
    let rep = crate::libverify::verify_paths(&paths, &opts);
    if as_json {
        match serde_json::to_string_pretty(&rep) {
            Ok(s) => println!("{}", s),
            Err(e) => fatal(format!("json: {}", e)),
        }
    } else {
        print!("{}", crate::libverify::format_report(&rep, verbose || !rep.ok));
    }
    if rep.failed() {
        std::process::exit(1);
    }
}

fn cmd_route(args: &[String]) {
    let Some(board) = args.iter().find(|a| !a.starts_with('-')) else { usage(); std::process::exit(2); };
    let path = PathBuf::from(board);
    let out = parse_flag(args, "--out").map(PathBuf::from).unwrap_or_else(|| path.parent().unwrap_or(Path::new(".")).to_path_buf());
    crate::live::init(&out);
    match project::route_board(&path, &out, &[]) {
        Ok(rr) => {
            crate::live::publish_board_file(&path, "route", &format!("route complete: {} unrouted", rr.unrouted), true);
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


fn cmd_easyeda(args: &[String]) {
    let flags = ["--dir", "--out", "--name", "--lcsc"];
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if flags.contains(&args[i].as_str()) {
            i += 2;
            continue;
        }
        if !args[i].starts_with('-') {
            positional.push(args[i].clone());
        }
        i += 1;
    }
    let dir = parse_flag(args, "--dir").map(PathBuf::from);
    let board = if let Some(p) = positional.first() {
        PathBuf::from(p)
    } else if let Some(d) = &dir {
        d.join("out/board.kicad_pcb")
    } else {
        usage();
        std::process::exit(2);
    };
    let out = parse_flag(args, "--out").map(PathBuf::from).unwrap_or_else(|| crate::easyeda::default_out_for(&board));
    let name = parse_flag(args, "--name").unwrap_or_else(|| {
        board.parent().and_then(|p| p.parent()).and_then(|p| p.file_name()).map(|s| s.to_string_lossy().to_string())
            .or_else(|| board.file_stem().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_else(|| "board".to_string())
    });
    let lcsc = parse_flag(args, "--lcsc").map(PathBuf::from).or_else(|| {
        let cands = [
            dir.as_ref().map(|d| d.join("fab/bom_lcsc.csv")),
            board.parent().map(|p| p.join("fab/bom_lcsc.csv")),
            board.parent().and_then(|p| p.parent()).map(|p| p.join("fab/bom_lcsc.csv")),
        ];
        cands.into_iter().flatten().find(|p| p.is_file())
    });
    let design = dir.and_then(|d| {
        let st = crate::project::load_state(&d);
        let lib = make_lib();
        st.design(&lib).ok()
    });
    match crate::easyeda::export(&board, &out, &name, design.as_ref(), lcsc.as_deref()) {
        Ok(msg) => println!("{}", msg),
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
    match crate::gnn::PlaceGnn::load_default() {
        Some(m) => println!("{}", m.describe()),
        None => println!("place GNN: disabled/unavailable"),
    }
}

fn cmd_place_gnn(args: &[String]) {
    let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let model_arg = positional.first().map(|s| s.as_str()).unwrap_or("default");
    let data = match positional.get(1) {
        Some(p) => p.as_str(),
        None => {
            usage();
            std::process::exit(2);
        }
    };
    let model = if model_arg == "default" || model_arg == "auto" || model_arg == "-" {
        match crate::gnn::PlaceGnn::load_default() {
            Some(m) => m,
            None => fatal("no place GNN model available"),
        }
    } else {
        match crate::gnn::PlaceGnn::from_file(model_arg) {
            Ok(m) => m,
            Err(e) => fatal(e),
        }
    };
    let raw = match std::fs::read_to_string(data) {
        Ok(s) => s,
        Err(e) => fatal(format!("cannot read {}: {}", data, e)),
    };
    let mut rows: Vec<serde_json::Value> = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(r) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if r.get("nodes").and_then(|v| v.as_array()).map(|a| a.is_empty()).unwrap_or(true) {
            continue;
        }
        if r.get("nets").and_then(|v| v.as_array()).is_none() || r.get("feat").is_none() {
            continue;
        }
        rows.push(r);
    }
    if rows.is_empty() {
        fatal("no usable candidate rows with graph/features");
    }
    let preds = match crate::gnn::rank_rows(&model, &rows) {
        Ok(p) => p,
        Err(e) => fatal(e),
    };
    let mut recs: Vec<(f64, serde_json::Value)> = Vec::with_capacity(rows.len());
    for (i, (r, p)) in rows.iter().zip(preds.iter()).enumerate() {
        let hpwl = r.get("hpwl").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let overlap = r.get("overlap").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let edge = r.get("edge").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let attract = r.get("attract").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let cross = r.get("cross").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let heur = hpwl + overlap + edge + attract + 5.0 * cross;
        recs.push((
            p[3],
            serde_json::json!({
                "idx": i,
                "board_id": r.get("board_id").and_then(|v| v.as_str()).unwrap_or("?"),
                "tag": r.get("tag").and_then(|v| v.as_str()).unwrap_or("?"),
                "perturbed": r.get("perturbed").and_then(|v| v.as_bool()).unwrap_or(false),
                "pred_unrouted": p[0].max(0.0),
                "pred_p_bad": crate::gnn::sigmoid(p[1]),
                "pred_cost_log": p[2],
                "pred_quality": p[3],
                "heur": heur,
            }),
        ));
    }
    recs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    println!("{}", model.describe());
    println!("rows={}", recs.len());
    println!("rank  tag             quality    p_bad   unr_pred  cost_log    heur");
    let top: usize = parse_flag(args, "--top").and_then(|s| s.parse().ok()).unwrap_or(0);
    let show = if top > 0 { top.min(recs.len()) } else { recs.len() };
    for (k, (_, rec)) in recs.iter().take(show).enumerate() {
        println!(
            "{:4}  {:14} {:9.3} {:7.3} {:8.3} {:8.3} {:8.2}",
            k + 1,
            rec["tag"].as_str().unwrap_or("?"),
            rec["pred_quality"].as_f64().unwrap_or(0.0),
            rec["pred_p_bad"].as_f64().unwrap_or(0.0),
            rec["pred_unrouted"].as_f64().unwrap_or(0.0),
            rec["pred_cost_log"].as_f64().unwrap_or(0.0),
            rec["heur"].as_f64().unwrap_or(0.0)
        );
    }
    if let Some(out) = parse_flag(args, "--out") {
        use std::io::Write;
        match std::fs::File::create(&out) {
            Ok(mut f) => {
                for (_, rec) in &recs {
                    let _ = writeln!(f, "{}", rec);
                }
                println!("ranked -> {}", out);
            }
            Err(e) => fatal(format!("cannot write {}: {}", out, e)),
        }
    }
}
