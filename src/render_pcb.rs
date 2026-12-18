//! Native board renderer: board -> SVG (top view, copper/silk/outline) and PNG
//! via the built-in rasterizer. No kicad-cli / rsvg-convert.

use crate::geom::{self, BoardData, GKind};

fn n(v: f64) -> String {
    let r = (v * 1e4).round() / 1e4;
    if r == r.trunc() {
        format!("{}", r as i64)
    } else {
        let s = format!("{:.4}", r);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn pts_str(pts: &[(f64, f64)]) -> String {
    pts.iter().map(|(x, y)| format!("{},{}", n(*x), n(*y))).collect::<Vec<_>>().join(" ")
}

/// Render the board to an SVG string (mm user units), KiCad dark-theme style.
pub fn board_svg(data: &BoardData) -> String {
    let o = data.outline.clone().unwrap_or(geom::Outline {
        minx: 0.0,
        miny: 0.0,
        maxx: 40.0,
        maxy: 30.0,
        pts: [(0.0, 0.0), (40.0, 0.0), (40.0, 30.0), (0.0, 30.0)],
    });
    let pad = 1.5;
    let minx = o.minx - pad;
    let miny = o.miny - pad;
    let w = (o.maxx - o.minx) + 2.0 * pad;
    let h = (o.maxy - o.miny) + 2.0 * pad;
    const BG: &str = "#0a0b0d";
    const SUBSTRATE: &str = "#0c2118";
    const EDGE: &str = "#e9d84a";
    const ZONE_B: &str = "#193b66";
    const B_CU: &str = "#4e8bdf";
    const F_CU: &str = "#d24b38";
    const PAD_TOP: &str = "#d4533f";
    const PAD_TOP_EDGE: &str = "#f08a6d";
    const PAD_BOT: &str = "#4f8ce2";
    const PAD_BOT_EDGE: &str = "#8ab8f4";
    const PAD_THT: &str = "#cdb052";
    const PAD_THT_EDGE: &str = "#f1df90";
    const VIA_OUT: &str = "#b9b06f";
    const VIA_EDGE: &str = "#e8de9d";
    const HOLE: &str = "#07080a";
    const SILK_F: &str = "#ebe6b8";
    const SILK_B: &str = "#cf7bd6";

    let mut s = String::new();
    s.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{} {} {} {}\" width=\"{}\" height=\"{}\">\n",
        n(minx), n(miny), n(w), n(h), n(w * 40.0), n(h * 40.0)
    ));
    s.push_str(&format!(
        "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"{}\"/>\n",
        n(minx), n(miny), n(w), n(h), BG
    ));

    // board substrate (solder-mask body)
    let outline_pts: Vec<(f64, f64)> = o.pts.to_vec();
    s.push_str(&format!(
        "<polygon points=\"{}\" fill=\"{}\" stroke=\"none\"/>\n",
        pts_str(&outline_pts), SUBSTRATE
    ));

    // copper pours first (bottom / inner / top), so tracks and pads sit on top
    for lay in ["B.Cu", "In1.Cu", "In2.Cu", "F.Cu"] {
        let col = match lay {
            "F.Cu" => "#521a16",
            "B.Cu" => ZONE_B,
            _ => "#4a4519",
        };
        for f in data.fills.iter().filter(|f| f.layer == lay) {
            s.push_str(&format!(
                "<polygon points=\"{}\" fill=\"{}\" stroke=\"none\"/>\n",
                pts_str(&f.pts), col
            ));
        }
    }

    // tracks: bottom then top, round caps
    for lay in ["B.Cu", "In1.Cu", "In2.Cu", "F.Cu"] {
        let col = match lay {
            "F.Cu" => F_CU,
            "B.Cu" => B_CU,
            _ => "#b8a24a",
        };
        for t in data.tracks.iter().filter(|t| t.layer == lay) {
            s.push_str(&format!(
                "<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"{}\" stroke-width=\"{}\" stroke-linecap=\"round\"/>\n",
                n(t.x1), n(t.y1), n(t.x2), n(t.y2), col, n(t.width.max(0.10))
            ));
        }
    }

    // pads: bottom SMD, top SMD, then through-hole on top
    let mut draw_pad = |p: &geom::Pad| {
        let poly = p.shape.polygon();
        if p.copper.is_empty() {
            // non-plated hole / cutout
            if p.drill > 0.0 {
                s.push_str(&format!(
                    "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"{}\" stroke=\"#33363c\" stroke-width=\"0.08\"/>\n",
                    n(p.shape.x), n(p.shape.y), n(p.drill / 2.0), HOLE
                ));
            }
            return;
        }
        let has_f = p.copper.iter().any(|l| l == "F.Cu");
        let has_b = p.copper.iter().any(|l| l == "B.Cu");
        let tht = p.drill > 0.0;
        let (fill, edge, ew) = if tht && has_f && has_b {
            (PAD_THT, PAD_THT_EDGE, 0.05)
        } else if tht {
            (PAD_THT, PAD_THT_EDGE, 0.05)
        } else if has_f {
            (PAD_TOP, PAD_TOP_EDGE, 0.04)
        } else {
            (PAD_BOT, PAD_BOT_EDGE, 0.04)
        };
        s.push_str(&format!(
            "<polygon points=\"{}\" fill=\"{}\" stroke=\"{}\" stroke-width=\"{}\" stroke-linejoin=\"round\"/>\n",
            pts_str(&poly), fill, edge, n(ew)
        ));
        if p.drill > 0.0 {
            // plated barrel ring then dark hole
            s.push_str(&format!(
                "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"#8f7838\" stroke=\"none\"/>\n",
                n(p.shape.x), n(p.shape.y), n(p.drill / 2.0 + 0.06)
            ));
            s.push_str(&format!(
                "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"{}\" stroke=\"none\"/>\n",
                n(p.shape.x), n(p.shape.y), n(p.drill / 2.0), HOLE
            ));
        }
    };
    for p in data.pads.iter().filter(|p| !p.copper.iter().any(|l| l == "F.Cu") && !(p.drill > 0.0)) {
        draw_pad(p);
    }
    for p in data.pads.iter().filter(|p| p.copper.iter().any(|l| l == "F.Cu") && !(p.drill > 0.0)) {
        draw_pad(p);
    }
    for p in data.pads.iter().filter(|p| p.drill > 0.0 || p.copper.is_empty()) {
        draw_pad(p);
    }

    // vias: plated annulus + hole
    for v in &data.vias {
        s.push_str(&format!(
            "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"{}\" stroke=\"{}\" stroke-width=\"0.05\"/>\n",
            n(v.x), n(v.y), n(v.size / 2.0), VIA_OUT, VIA_EDGE
        ));
        s.push_str(&format!(
            "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"{}\" stroke=\"none\"/>\n",
            n(v.x), n(v.y), n(v.drill / 2.0), HOLE
        ));
    }

    // silkscreen graphics, back then front
    for pass_front in [false, true] {
        for g in &data.graphics {
            let is_edge = g.layer == "Edge.Cuts";
            let is_bf = !pass_front && (g.layer == "B.SilkS" || g.layer == "B.Silkscreen");
            let is_ff = pass_front && (g.layer == "F.SilkS" || g.layer == "F.Silkscreen");
            if !(is_edge && pass_front) && !is_bf && !is_ff {
                continue;
            }
            let col = if is_edge { EDGE } else if pass_front { SILK_F } else { SILK_B };
            let sw = if is_edge { g.width.max(0.15) } else { g.width.max(0.12) };
            match g.kind {
                GKind::Line | GKind::Poly => {
                    if g.fill && g.pts.len() >= 3 {
                        s.push_str(&format!(
                            "<polygon points=\"{}\" fill=\"{}\" stroke=\"{}\" stroke-width=\"{}\" stroke-linejoin=\"round\"/>\n",
                            pts_str(&g.pts), col, col, n(sw)
                        ));
                    } else {
                        s.push_str(&format!(
                            "<polyline points=\"{}\" fill=\"none\" stroke=\"{}\" stroke-width=\"{}\" stroke-linejoin=\"round\" stroke-linecap=\"round\"/>\n",
                            pts_str(&g.pts), col, n(sw)
                        ));
                    }
                }
                GKind::Rect => {
                    let mut p = g.pts.clone();
                    if p.len() >= 2 {
                        p.push(p[0]);
                    }
                    if g.fill && g.pts.len() >= 3 {
                        s.push_str(&format!(
                            "<polygon points=\"{}\" fill=\"{}\" stroke=\"{}\" stroke-width=\"{}\" stroke-linejoin=\"round\"/>\n",
                            pts_str(&g.pts), col, col, n(sw)
                        ));
                    }
                    s.push_str(&format!(
                        "<polyline points=\"{}\" fill=\"none\" stroke=\"{}\" stroke-width=\"{}\" stroke-linejoin=\"round\"/>\n",
                        pts_str(&p), col, n(sw)
                    ));
                }
                GKind::Circle => {
                    if !g.pts.is_empty() {
                        s.push_str(&format!(
                            "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"none\" stroke=\"{}\" stroke-width=\"{}\"/>\n",
                            n(g.pts[0].0), n(g.pts[0].1), n(g.pts.get(1).map(|x| x.0).unwrap_or(0.0)), col, n(sw)
                        ));
                    }
                }
                GKind::Arc => {
                    s.push_str(&format!(
                        "<polyline points=\"{}\" fill=\"none\" stroke=\"{}\" stroke-width=\"{}\" stroke-linejoin=\"round\" stroke-linecap=\"round\"/>\n",
                        pts_str(&g.pts), col, n(sw)
                    ));
                }
            }
        }
    }

    // silkscreen reference texts (stroke font, honoring rotation)
    for t in &data.texts {
        let col = if t.layer == "B.SilkS" || t.layer == "B.Silkscreen" {
            SILK_B
        } else if t.layer == "F.SilkS" || t.layer == "F.Silkscreen" {
            SILK_F
        } else {
            continue;
        };
        let size = t.size.max(0.5);
        let ang_screen = -t.angle.to_radians();
        let (sn, cs) = ang_screen.sin_cos();
        // shift baseline so glyphs are vertically centered on (t.x, t.y)
        let bx = t.x - (size * 0.5) * sn;
        let by = t.y + (size * 0.5) * cs;
        let tr = if t.angle.abs() > 0.05 {
            format!(" transform=\"rotate({} {} {})\"", n(-t.angle), n(bx), n(by))
        } else {
            String::new()
        };
        s.push_str(&format!(
            "<text x=\"{}\" y=\"{}\" font-family=\"sculta-stroke, monospace\" font-size=\"{}\" fill=\"{}\" text-anchor=\"middle\"{}>{}</text>\n",
            n(bx), n(by), n(size), col, tr, esc(&t.text)
        ));
    }
    s.push_str("</svg>\n");
    s
}

pub fn write_board_render(data: &BoardData, outdir: &std::path::Path, svg_name: &str, png_name: &str, width: usize) -> Result<Vec<String>, String> {
    let svg = board_svg(data);
    let svg_path = outdir.join(svg_name);
    std::fs::write(&svg_path, svg).map_err(|e| e.to_string())?;
    let mut outs = vec![svg_path.to_string_lossy().to_string()];
    let png_path = outdir.join(png_name);
    crate::raster::svg_file_to_png(&svg_path, &png_path, width, [13, 16, 20])?;
    outs.push(png_path.to_string_lossy().to_string());
    Ok(outs)
}
