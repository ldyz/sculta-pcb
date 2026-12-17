use crate::layout;
use crate::model::Design;
use crate::schroute::Routes;
use crate::symlib::Shape;
use crate::util::f;

struct BBox {
    minx: f64,
    miny: f64,
    maxx: f64,
    maxy: f64,
}

impl BBox {
    fn new() -> Self {
        BBox { minx: f64::INFINITY, miny: f64::INFINITY, maxx: f64::NEG_INFINITY, maxy: f64::NEG_INFINITY }
    }
    fn grow(&mut self, x: f64, y: f64) {
        self.minx = self.minx.min(x);
        self.miny = self.miny.min(y);
        self.maxx = self.maxx.max(x);
        self.maxy = self.maxy.max(y);
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// KiCad pin names use ~{NAME} for overline; render as plain text.
fn clean_pin_name(name: &str) -> String {
    name.replace("~{", "").replace('}', "").replace('~', "")
}

/// Render the schematic to an SVG string (mm user units, zero deps).
pub fn render(d: &Design, pos: &[(f64, f64)], routes: &Routes) -> String {
    let mut bb = BBox::new();
    for (part, &(px, py)) in d.parts.iter().zip(pos) {
        for pin in &part.sym.pins {
            let conn = layout::pin_pos((px, py), pin);
            let out = layout::pin_outward(pin);
            let end = layout::stub_end(conn, out);
            bb.grow(conn.0, conn.1);
            bb.grow(end.0 + out.0 * 12.0, end.1 + out.1 * 12.0);
        }
        for sh in &part.sym.shapes {
            match sh {
                Shape::Rect { x1, y1, x2, y2 } => {
                    bb.grow(px + x1, py - y1);
                    bb.grow(px + x2, py - y2);
                }
                Shape::Poly(pts) => {
                    for (x, y) in pts {
                        bb.grow(px + x, py - y);
                    }
                }
                Shape::Circle { x, y, r } => {
                    bb.grow(px + x - r, py - y - r);
                    bb.grow(px + x + r, py - y + r);
                }
            }
        }
    }
    for (a, b) in &routes.wires {
        bb.grow(a.0, a.1);
        bb.grow(b.0, b.1);
    }
    bb.minx -= 5.0;
    bb.miny -= 5.0;
    bb.maxx += 5.0;
    bb.maxy += 5.0;
    let w = bb.maxx - bb.minx;
    let h = bb.maxy - bb.miny;

    let mut s = String::new();
    s.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{} {} {} {}\" width=\"{}\" height=\"{}\">\n",
        f(bb.minx), f(bb.miny), f(w), f(h), f(w * 4.0), f(h * 4.0)
    ));
    s.push_str(&format!(
        "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"#fdfdf8\"/>\n",
        f(bb.minx), f(bb.miny), f(w), f(h)
    ));

    // routed wires (drawn under the symbols)
    for (a, b) in &routes.wires {
        s.push_str(&format!(
            "<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"#007a00\" stroke-width=\"0.22\"/>\n",
            f(a.0), f(a.1), f(b.0), f(b.1)
        ));
    }
    for (x, y) in &routes.junctions {
        s.push_str(&format!(
            "<circle cx=\"{}\" cy=\"{}\" r=\"0.55\" fill=\"#007a00\" stroke=\"none\"/>\n",
            f(*x), f(*y)
        ));
    }

    for (part, &(px, py)) in d.parts.iter().zip(pos) {
        for sh in &part.sym.shapes {
            match sh {
                Shape::Rect { x1, y1, x2, y2 } => {
                    let rx = px + x1.min(*x2);
                    let ry = py - y1.max(*y2);
                    s.push_str(&format!(
                        "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"none\" stroke=\"#8b1a1a\" stroke-width=\"0.254\"/>\n",
                        f(rx), f(ry), f((x2 - x1).abs()), f((y2 - y1).abs())
                    ));
                }
                Shape::Poly(pts) => {
                    let pts_s: Vec<String> = pts.iter().map(|(x, y)| format!("{},{}", f(px + x), f(py - y))).collect();
                    s.push_str(&format!(
                        "<polyline points=\"{}\" fill=\"none\" stroke=\"#8b1a1a\" stroke-width=\"0.254\"/>\n",
                        pts_s.join(" ")
                    ));
                }
                Shape::Circle { x, y, r } => {
                    s.push_str(&format!(
                        "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"none\" stroke=\"#8b1a1a\" stroke-width=\"0.254\"/>\n",
                        f(px + x), f(py - y), f(*r)
                    ));
                }
            }
        }
        for pin in &part.sym.pins {
            let conn = layout::pin_pos((px, py), pin);
            let out = layout::pin_outward(pin);
            let body = (conn.0 - out.0 * pin.length, conn.1 - out.1 * pin.length);
            s.push_str(&format!(
                "<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"#555\" stroke-width=\"0.15\"/>\n",
                f(conn.0), f(conn.1), f(body.0), f(body.1)
            ));
            s.push_str(&format!(
                "<circle cx=\"{}\" cy=\"{}\" r=\"0.3\" fill=\"none\" stroke=\"#555\" stroke-width=\"0.12\"/>\n",
                f(conn.0), f(conn.1)
            ));
            if let Some(net) = d.net_of_pin(&part.reference, &pin.num) {
                let end = layout::stub_end(conn, out);
                s.push_str(&format!(
                    "<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"#007a00\" stroke-width=\"0.15\"/>\n",
                    f(conn.0), f(conn.1), f(end.0), f(end.1)
                ));
                let (tx, ty, anchor) = if out.1 < -0.5 {
                    (end.0 + 0.4, end.1 - 0.5, "start")
                } else if out.1 > 0.5 {
                    (end.0 + 0.4, end.1 + 1.7, "start")
                } else if out.0 < -0.5 {
                    (end.0 - 0.4, end.1 + 0.6, "end")
                } else {
                    (end.0 + 0.4, end.1 + 0.6, "start")
                };
                s.push_str(&format!(
                    "<text x=\"{}\" y=\"{}\" font-family=\"monospace\" font-size=\"1.6\" fill=\"#0b3d91\" text-anchor=\"{}\">{}</text>\n",
                    f(tx), f(ty), anchor, esc(&net.name)
                ));
            }
        }
        let (minx, _maxx, miny, maxy) = layout::symbol_extent(&part.sym);
        let top = py - maxy;
        let bottom = py - miny;
        s.push_str(&format!(
            "<text x=\"{}\" y=\"{}\" font-family=\"monospace\" font-size=\"1.9\" font-weight=\"bold\" fill=\"#111\">{}</text>\n",
            f(px + minx), f(top - 1.2), esc(&part.reference)
        ));
        s.push_str(&format!(
            "<text x=\"{}\" y=\"{}\" font-family=\"monospace\" font-size=\"1.7\" fill=\"#333\">{}</text>\n",
            f(px + minx), f(bottom + 3.2), esc(&part.value)
        ));
        if part.sym.show_pin_names {
            for pin in &part.sym.pins {
                let conn = layout::pin_pos((px, py), pin);
                let out = layout::pin_outward(pin);
                let inside = (conn.0 - out.0 * (pin.length + 0.5), conn.1 - out.1 * (pin.length + 0.5));
                let anchor = if out.0 < -0.5 {
                    "start"
                } else if out.0 > 0.5 {
                    "end"
                } else {
                    "middle"
                };
                let dy = if out.1 < -0.5 { 1.4 } else { -0.3 };
                s.push_str(&format!(
                    "<text x=\"{}\" y=\"{}\" font-family=\"monospace\" font-size=\"1.3\" fill=\"#444\" text-anchor=\"{}\">{}</text>\n",
                    f(inside.0),
                    f(inside.1 + dy),
                    anchor,
                    esc(&clean_pin_name(&pin.name))
                ));
            }
        }
    }

    s.push_str("</svg>\n");
    s
}
