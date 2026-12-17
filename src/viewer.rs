// Read-only web viewer: shows the workspace state, event log and rendered
// schematic/board images, auto-refreshing every 2 seconds.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;

use crate::project;
use crate::symlib::SymLib;

const PAGE: &str = r#"<!doctype html>
<html><head><meta charset="utf-8"><title>sculta-pcb viewer</title>
<meta name="viewport" content="width=device-width, initial-scale=1">
<style>
 body{font-family:system-ui,sans-serif;margin:0;background:#12141a;color:#dde3ee}
 header{padding:10px 16px;background:#1b1f2a;display:flex;gap:16px;align-items:baseline;border-bottom:1px solid #2a3040}
 header h1{font-size:16px;margin:0}
 #dot{width:10px;height:10px;border-radius:50%;background:#666;display:inline-block}
 main{display:grid;grid-template-columns:1fr 1fr;gap:12px;padding:12px}
 @media(max-width:900px){main{grid-template-columns:1fr}}
 .card{background:#1b1f2a;border-radius:8px;padding:10px;min-width:0}
 .card h2{font-size:13px;margin:0 0 8px;color:#8fa3c0;text-transform:uppercase;letter-spacing:.05em}
 .card img{max-width:100%;background:#fff;border-radius:4px;display:block}
 pre{background:#0e1015;padding:8px;border-radius:4px;overflow:auto;font-size:12px;margin:0;max-height:280px}
 .pill{font-size:12px;padding:2px 8px;border-radius:10px;background:#2a3040}
 .ok{background:#14432a;color:#7ee2a8}.bad{background:#4a1d1d;color:#f2a0a0}
</style></head><body>
<header><h1>sculta-pcb</h1><span id="dot"></span><span class="pill" id="status">loading…</span><span class="pill" id="route"></span></header>
<main>
 <div class="card"><h2>Schematic</h2><img id="sch" alt="schematic"></div>
 <div class="card"><h2>Board</h2><img id="brd" alt="board"></div>
 <div class="card"><h2>State</h2><pre id="state"></pre></div>
 <div class="card"><h2>Events</h2><pre id="events"></pre></div>
</main>
<script>
const $=id=>document.getElementById(id);
let prev='';
async function tick(){
  try{
    const s=await (await fetch('/state.json',{cache:'no-store'})).json();
    $('dot').style.background = s.ok ? '#3ddc84' : '#f0b429';
    $('status').textContent = `${s.parts.length} parts · ${s.nets.length} nets · ${s.event_count} events`;
    $('route').textContent = s.routed ? 'routed ✓' : 'not routed';
    $('route').className = 'pill ' + (s.routed ? 'ok' : 'bad');
    $('state').textContent = JSON.stringify({board:s.board_size,places:s.places,files:s.files},null,1);
    const ev=await (await fetch('/events.json',{cache:'no-store'})).text();
    if(ev!==prev){prev=ev;$('events').textContent=ev.split('\n').map((l,i)=>i+': '+l).join('\n');$('events').scrollTop=1e9;}
    const sig=JSON.stringify(s.mtimes||{});
    if(sig!==tick.sig){tick.sig=sig;
      $('sch').src='/file/schematic.png?t='+Date.now();
      $('brd').src='/file/board.png?t='+Date.now();
    }
  }catch(e){$('status').textContent='viewer error: '+e;}
  setTimeout(tick,2000);
}
tick();
</script></body></html>"#;

fn content_type(p: &str) -> &'static str {
    match p.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "zip" => "application/zip",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn respond(stream: &mut TcpStream, code: &str, ct: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        code,
        ct,
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn state_json(dir: &Path) -> String {
    let evs = project::load_events(dir);
    let st = project::State::from_events(&evs);
    let out = project::outdir_of(dir);
    let mut files = Vec::new();
    let mut mtimes = serde_json::Map::new();
    for f in ["schematic.svg", "schematic.png", "schematic.kicad_sch", "board.kicad_pcb", "board.svg", "board.png", "board_fab.zip"] {
        let p = out.join(f);
        if let Ok(m) = std::fs::metadata(&p) {
            files.push(f.to_string());
            if let Ok(t) = m.modified() {
                let secs = t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
                mtimes.insert(f.to_string(), json!(secs));
            }
        }
    }
    json!({
        "ok": true,
        "parts": st.parts.iter().map(|p| json!({"ref": p.reference, "value": p.value, "footprint": p.footprint})).collect::<Vec<_>>(),
        "nets": st.nets.iter().map(|(n, pins)| json!({"name": n, "pins": pins})).collect::<Vec<_>>(),
        "board_size": st.board_size.map(|(w, h)| json!([w, h])),
        "places": st.places.iter().map(|(r, x, y, rot)| json!({"ref": r, "x": x, "y": y, "rot": rot})).collect::<Vec<_>>(),
        "routed": st.routed,
        "event_count": evs.len(),
        "files": files,
        "mtimes": mtimes,
    })
    .to_string()
}

fn events_json(dir: &Path) -> String {
    let evs = project::load_events(dir);
    evs.iter().map(|e| serde_json::to_string(e).unwrap()).collect::<Vec<_>>().join("\n")
}

fn handle(mut stream: TcpStream, dir: &Path, lib: &SymLib) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 4096];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
    let path = path.split('?').next().unwrap_or("/");
    let out = project::outdir_of(dir);
    match path {
        "/" => respond(&mut stream, "200 OK", "text/html; charset=utf-8", PAGE.as_bytes()),
        "/state.json" => respond(&mut stream, "200 OK", "application/json", state_json(dir).as_bytes()),
        "/events.json" => respond(&mut stream, "200 OK", "text/plain; charset=utf-8", events_json(dir).as_bytes()),
        p if p.starts_with("/file/") => {
            let name = p.trim_start_matches("/file/");
            // only plain names inside out/ are servable
            if name.contains('/') || name.contains("..") {
                respond(&mut stream, "400 Bad Request", "text/plain", b"bad name");
                return;
            }
            let fp = out.join(name);
            if fp.is_file() {
                match std::fs::read(&fp) {
                    Ok(data) => respond(&mut stream, "200 OK", content_type(name), &data),
                    Err(_) => respond(&mut stream, "500 Internal Server Error", "text/plain", b"read error"),
                }
            } else if name == "schematic.png" && out.join("schematic.svg").is_file() {
                // render on demand
                let png = out.join("schematic.png");
                let ok = std::process::Command::new("rsvg-convert")
                    .args(["-w", "1600", out.join("schematic.svg").to_str().unwrap(), "-o", png.to_str().unwrap()])
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false);
                if ok {
                    let _ = lib;
                    match std::fs::read(&png) {
                        Ok(data) => respond(&mut stream, "200 OK", "image/png", &data),
                        Err(_) => respond(&mut stream, "500 Internal Server Error", "text/plain", b"read error"),
                    }
                } else {
                    respond(&mut stream, "404 Not Found", "text/plain", b"no schematic png");
                }
            } else {
                respond(&mut stream, "404 Not Found", "text/plain", b"not found");
            }
        }
        _ => respond(&mut stream, "404 Not Found", "text/plain", b"not found"),
    }
}

pub fn serve(dir: PathBuf, port: u16, _lib: SymLib) -> Result<(), String> {
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {}", dir.display(), e))?;
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| format!("bind 127.0.0.1:{}: {}", port, e))?;
    eprintln!("sculta-pcb viewer: http://127.0.0.1:{}/  (workspace {})", port, dir.display());
    for stream in listener.incoming().flatten() {
        handle(stream, &dir, &_lib);
    }
    Ok(())
}
