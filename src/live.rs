//! Live work-in-progress snapshots for the web viewer.
//!
//! During auto-placement and autorouting the solver publishes lightweight
//! BoardData snapshots through a single "latest frame" mailbox. One daemon
//! worker renders the newest frame to `out/live.svg` (atomic rename) and
//! updates `out/live.json`; stale frames are dropped, and publishing never
//! blocks the solver. Every rendered frame is also archived gzip-compressed
//! under `out/live_history/frames/*.svgz` with an append-only
//! `out/live_history/history.jsonl` index for viewer replay (回看).
//! Disable with SCULTA_PCB_LIVE=0/off.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::geom::{
    BoardData, GKind, Graphic, Outline, Pad, PadKind, Place, Shape, Text,
};

const DEFAULT_INTERVAL_MS: u64 = 120;

struct Frame {
    outdir: PathBuf,
    gen: u64,
    seq: u64,
    phase: String,
    detail: String,
    step: usize,
    total: usize,
    done: bool,
    data: BoardData,
}

struct LiveState {
    outdir: PathBuf,
    gen: u64,
    seq: u64,
    pending: Option<Frame>,
    last_capture: Option<Instant>,
    last_render: Option<Instant>,
    initialized: bool,
}

struct Live {
    m: Mutex<LiveState>,
    cv: Condvar,
}

static LIVE: OnceLock<Live> = OnceLock::new();

fn interval() -> Duration {
    let ms = std::env::var("SCULTA_PCB_LIVE_INTERVAL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_INTERVAL_MS)
        .clamp(30, 2000);
    Duration::from_millis(ms)
}

pub fn enabled() -> bool {
    !matches!(
        std::env::var("SCULTA_PCB_LIVE").ok().as_deref(),
        Some("0") | Some("off") | Some("false") | Some("none") | Some("OFF") | Some("FALSE")
    )
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Start (or reset) a live session writing to `outdir` (normally WS/out).
pub fn init(outdir: &Path) {
    if !enabled() {
        return;
    }
    let first = LIVE
        .set(Live {
            m: Mutex::new(LiveState {
                outdir: PathBuf::new(),
                gen: 0,
                seq: 0,
                pending: None,
                last_capture: None,
                last_render: None,
                initialized: false,
            }),
            cv: Condvar::new(),
        })
        .is_ok();
    if first {
        let _ = std::thread::Builder::new()
            .name("sculta-live-render".to_string())
            .spawn(worker);
    }
    let live = LIVE.get().unwrap();
    let mut g = live.m.lock().unwrap();
    g.outdir = outdir.to_path_buf();
    g.gen = g.gen.wrapping_add(1);
    g.seq = g.seq.wrapping_add(1);
    g.pending = None;
    g.last_capture = None;
    g.last_render = None;
    g.initialized = true;
    let gen = g.gen;
    let seq = g.seq;
    let out = outdir.to_path_buf();
    drop(g);
    let _ = std::fs::create_dir_all(&out);
    // Start a fresh replay history for this run. The worker only commits
    // frames while holding the lock and after checking gen, so clearing the
    // directory here cannot race an older session's frame write.
    let hist = out.join("live_history");
    let _ = std::fs::remove_dir_all(&hist);
    let _ = std::fs::create_dir_all(hist.join("frames"));
    write_atomic(
        &out.join("live.json"),
        json!({
            "seq": seq,
            "gen": gen,
            "phase": "idle",
            "detail": "waiting for placement / routing",
            "step": 0,
            "total": 0,
            "done": true,
            "active": false,
            "ts_ms": now_ms(),
        })
        .to_string()
        .as_bytes(),
    );
}

/// Rate-limit helper: returns true when a new frame may be captured now.
pub fn can_capture() -> bool {
    if !enabled() {
        return false;
    }
    let Some(live) = LIVE.get() else { return false };
    let mut g = match live.m.lock() {
        Ok(g) => g,
        Err(_) => return false,
    };
    if !g.initialized || g.outdir.as_os_str().is_empty() {
        return false;
    }
    let now = Instant::now();
    if let Some(t) = g.last_capture {
        if now.duration_since(t) < interval() {
            return false;
        }
    }
    g.last_capture = Some(now);
    true
}

/// Publish a board snapshot. Non-blocking: replacing the pending frame drops
/// the unrendered older one.
pub fn publish(data: BoardData, phase: &str, detail: &str, step: usize, total: usize, done: bool) {
    if !enabled() {
        return;
    }
    let Some(live) = LIVE.get() else { return };
    let mut g = match live.m.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if !g.initialized || g.outdir.as_os_str().is_empty() {
        return;
    }
    g.seq = g.seq.wrapping_add(1);
    let frame = Frame {
        outdir: g.outdir.clone(),
        gen: g.gen,
        seq: g.seq,
        phase: phase.to_string(),
        detail: detail.to_string(),
        step,
        total,
        done,
        data,
    };
    g.pending = Some(frame);
    live.cv.notify_one();
}

fn write_atomic_ok(path: &Path, bytes: &[u8]) -> bool {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "live".to_string());
    let tmp = path.with_file_name(format!(".{}.tmp.{}", name, std::process::id()));
    if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, path).is_ok() {
        true
    } else {
        let _ = std::fs::remove_file(&tmp);
        false
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) {
    let _ = write_atomic_ok(path, bytes);
}

fn worker() {
    let Some(live) = LIVE.get() else { return };
    loop {
        let mut frame = {
            let mut g = match live.m.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            loop {
                if let Some(f) = g.pending.take() {
                    break f;
                }
                g = match live.cv.wait(g) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
        };
        // Keep the output cadence bounded; newer pending frames replace this one.
        let wait = {
            let g = match live.m.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            match g.last_render {
                Some(t) => interval().checked_sub(Instant::now().duration_since(t)).unwrap_or(Duration::ZERO),
                None => Duration::ZERO,
            }
        };
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        {
            let mut g = match live.m.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            if let Some(newer) = g.pending.take() {
                frame = newer;
            }
            if g.gen != frame.gen || g.outdir != frame.outdir {
                continue;
            }
        }
        let svg = crate::render_pcb::board_svg(&frame.data);
        let svgz = crate::raster::gzip(svg.as_bytes());
        let _ = std::fs::create_dir_all(&frame.outdir);
        let ts = now_ms();
        let dyn_fields = (
            ts,
            frame.data.tracks.len(),
            frame.data.vias.len(),
            frame.data.places.len(),
        );
        let meta = json!({
            "seq": frame.seq,
            "gen": frame.gen,
            "phase": frame.phase,
            "detail": frame.detail,
            "step": frame.step,
            "total": frame.total,
            "done": frame.done,
            "active": !frame.done,
            "ts_ms": dyn_fields.0,
            "tracks": dyn_fields.1,
            "vias": dyn_fields.2,
            "parts": dyn_fields.3,
        })
        .to_string();
        // Re-check generation before committing the pair of files; holding the
        // lock keeps init() from racing idle metadata with this frame.
        let g = match live.m.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if g.gen == frame.gen && g.outdir == frame.outdir {
            write_atomic(&frame.outdir.join("live.svg"), svg.as_bytes());
            write_atomic(&frame.outdir.join("live.json"), meta.as_bytes());
            // Persist a compressed copy for replay (history.jsonl + frames/*.svgz).
            let hist = frame.outdir.join("live_history");
            let frames = hist.join("frames");
            let _ = std::fs::create_dir_all(&frames);
            let fname = format!("{:06}.svgz", frame.seq);
            if write_atomic_ok(&frames.join(&fname), &svgz) {
                let hmeta = json!({
                    "seq": frame.seq,
                    "gen": frame.gen,
                    "file": fname,
                    "phase": frame.phase,
                    "detail": frame.detail,
                    "step": frame.step,
                    "total": frame.total,
                    "done": frame.done,
                    "active": !frame.done,
                    "ts_ms": dyn_fields.0,
                    "tracks": dyn_fields.1,
                    "vias": dyn_fields.2,
                    "parts": dyn_fields.3,
                })
                .to_string();
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(hist.join("history.jsonl"))
                {
                    let _ = writeln!(f, "{}", hmeta);
                }
            }
            drop(g);
            let mut g = match live.m.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            g.last_render = Some(Instant::now());
        }
    }
}

fn rot_part(x: f64, y: f64, rot: f64) -> (f64, f64) {
    if rot == 0.0 {
        return (x, y);
    }
    let r = (-rot).to_radians();
    let (s, c) = r.sin_cos();
    (x * c - y * s, x * s + y * c)
}

fn layout_data(
    parts: &[crate::autoplace::PlacePart],
    poses: &[(f64, f64, f64)],
    region: (f64, f64),
) -> BoardData {
    let mut data = BoardData::default();
    data.copper_layers = vec!["F.Cu".to_string(), "B.Cu".to_string()];

    let mut minx = 0.0f64;
    let mut miny = 0.0f64;
    let mut maxx = region.0;
    let mut maxy = region.1;

    for (i, p) in parts.iter().enumerate() {
        let Some(&(px, py, rot)) = poses.get(i) else { continue };
        data.places.push(Place {
            reference: p.reference.clone(),
            value: String::new(),
            package: p.package.clone(),
            x: px,
            y: py,
            rot,
            side: "top".to_string(),
        });
        // Body outline from the footprint bbox (courtyard) rotated in place.
        let (x0, x1, y0, y1) = if p.copper.1 > p.copper.0 && p.copper.3 > p.copper.2 {
            p.copper
        } else {
            p.bbox
        };
        let mut pts: Vec<(f64, f64)> = Vec::with_capacity(5);
        for (lx, ly) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1), (x0, y0)] {
            let (rx, ry) = rot_part(lx, ly, rot);
            let (wx, wy) = (px + rx, py + ry);
            pts.push((wx, wy));
            minx = minx.min(wx);
            miny = miny.min(wy);
            maxx = maxx.max(wx);
            maxy = maxy.max(wy);
        }
        data.graphics.push(Graphic {
            owner: p.reference.clone(),
            layer: "F.SilkS".to_string(),
            kind: GKind::Poly,
            pts,
            width: 0.18,
            fill: false,
        });
        // Pin pads as small rectangles at their world positions.
        for (num, lx, ly) in &p.pads {
            let (rx, ry) = rot_part(*lx, *ly, rot);
            let wx = px + rx;
            let wy = py + ry;
            data.pads.push(Pad {
                reference: p.reference.clone(),
                value: String::new(),
                num: num.clone(),
                net: String::new(),
                shape: Shape {
                    kind: PadKind::Rect,
                    x: wx,
                    y: wy,
                    w: 0.75,
                    h: 0.75,
                    angle: -rot,
                    rratio: 0.0,
                },
                copper: vec!["F.Cu".to_string()],
                mask: Vec::new(),
                paste: Vec::new(),
                drill: 0.0,
                hole: None,
                smd: true,
            });
        }
        data.texts.push(Text {
            owner: p.reference.clone(),
            layer: "F.SilkS".to_string(),
            text: p.reference.clone(),
            x: px,
            y: py,
            angle: rot.rem_euclid(360.0),
            size: 1.0,
            thickness: 0.15,
        });
    }
    let (minx, miny, maxx, maxy) = (minx - 1.0, miny - 1.0, maxx + 1.0, maxy + 1.0);
    data.outline = Some(Outline {
        minx,
        miny,
        maxx,
        maxy,
        pts: [(minx, miny), (maxx, miny), (maxx, maxy), (minx, maxy)],
    });
    data
}

/// Publish a placement snapshot. `done=true` bypasses throttling.
pub fn layout_frame(
    parts: &[crate::autoplace::PlacePart],
    poses: &[(f64, f64, f64)],
    region: (f64, f64),
    detail: &str,
    step: usize,
    total: usize,
    done: bool,
) {
    if !done && !can_capture() {
        return;
    }
    let data = layout_data(parts, poses, region);
    publish(data, "place", detail, step, total, done);
}

/// Publish a board file's current geometry (e.g. final result).
pub fn publish_board_file(board: &Path, phase: &str, detail: &str, done: bool) {
    if !enabled() {
        return;
    }
    let Some(live) = LIVE.get() else { return };
    if !live.m.lock().map(|g| g.initialized).unwrap_or(false) {
        return;
    }
    if let Ok(brd) = crate::kicad_pcb::Board::load(board) {
        let data = crate::geom::extract(&brd);
        publish(data, phase, detail, 1, 1, done);
    }
}
