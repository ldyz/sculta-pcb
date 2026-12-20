//! Zero-dependency rasterizer + PNG encoder + minimal SVG renderer for the
//! SVG subset emitted by sculta-pcb (rect/line/circle/polyline/polygon/text).

use std::fs;
use std::path::Path;

pub fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for i in 0..256u32 {
        let mut c = i;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB88320 ^ (c >> 1) } else { c >> 1 };
        }
        table[i as usize] = c;
    }
    let mut crc = 0xFFFFFFFFu32;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFFFFFF
}

fn adler32(data: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

struct BitW { buf: Vec<u8>, bit: u32, acc: u64 }
impl BitW {
    fn new() -> Self { BitW { buf: Vec::new(), bit: 0, acc: 0 } }
    fn put(&mut self, v: u32, n: u32) {
        self.acc |= (v as u64) << self.bit;
        self.bit += n;
        while self.bit >= 8 {
            self.buf.push((self.acc & 0xff) as u8);
            self.acc >>= 8;
            self.bit -= 8;
        }
    }
    fn put_rev(&mut self, code: u32, n: u32) {
        let mut r = 0u32;
        for i in 0..n { r |= ((code >> (n - 1 - i)) & 1) << i; }
        self.put(r, n);
    }
    fn finish(mut self) -> Vec<u8> {
        if self.bit > 0 { self.buf.push((self.acc & 0xff) as u8); }
        self.buf
    }
}

fn fixed_lit(w: &mut BitW, sym: u32) {
    if sym < 144 { w.put_rev(0x30 + sym, 8); }
    else if sym < 256 { w.put_rev(0x190 + sym - 144, 9); }
    else if sym < 280 { w.put_rev(sym - 256, 7); }
    else { w.put_rev(0xc0 + sym - 280, 8); }
}

fn deflate_zlib(raw: &[u8]) -> Vec<u8> {
    let mut w = BitW::new();
    w.put(1, 1); // BFINAL
    w.put(1, 2); // BTYPE = 01 fixed Huffman
    let n = raw.len();
    let mut head = vec![usize::MAX; 1 << 15];
    let h3 = |i: usize| -> usize {
        (((raw[i] as usize) << 10) ^ ((raw[i + 1] as usize) << 5) ^ (raw[i + 2] as usize)) & 0x7fff
    };
    let mut i = 0usize;
    let mut prev = vec![usize::MAX; n.max(1)];
    while i < n {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        if i + 3 <= n {
            let h = h3(i);
            let mut cur = head[h];
            let mut tries = 0;
            while cur != usize::MAX && tries < 32 {
                let dist = i - cur;
                if dist > 32768 || dist == 0 { break; }
                let mut l = 0usize;
                let maxl = (n - i).min(258);
                while l < maxl && raw[cur + l] == raw[i + l] { l += 1; }
                if l > best_len { best_len = l; best_dist = dist; if l >= 64 { break; } }
                cur = prev[cur];
                tries += 1;
            }
            prev[i] = head[h];
            head[h] = i;
        }
        if best_len >= 3 {
            // length code
            let l = best_len as u32;
            let (lsym, lextra, lextrabits) = if l <= 10 { (257 + l - 3, 0u32, 0u32) }
                else if l <= 18 { (265 + (l - 11) / 2, (l - 11) % 2, 1) }
                else if l <= 34 { (269 + (l - 19) / 4, (l - 19) % 4, 2) }
                else if l <= 66 { (273 + (l - 35) / 8, (l - 35) % 8, 3) }
                else if l <= 130 { (277 + (l - 67) / 16, (l - 67) % 16, 4) }
                else { (281 + (l - 131) / 32, (l - 131) % 32, 5) };
            fixed_lit(&mut w, lsym);
            if lextrabits > 0 { w.put(lextra, lextrabits); }
            let d = best_dist as u32;
            const DBASE: [u32; 30] = [1,2,3,4,5,7,9,13,17,25,33,49,65,97,129,193,257,385,513,769,1025,1537,2049,3073,4097,6145,8193,12289,16385,24577];
            const DEXT: [u32; 30] = [0,0,0,0,1,1,2,2,3,3,4,4,5,5,6,6,7,7,8,8,9,9,10,10,11,11,12,12,13,13];
            let mut dsym = 0u32;
            while dsym + 1 < 30 && DBASE[dsym as usize + 1] <= d { dsym += 1; }
            let dbits = DEXT[dsym as usize];
            let dextra = d - DBASE[dsym as usize];
            w.put_rev(dsym, 5);
            if dbits > 0 { w.put(dextra, dbits); }
            // register skipped positions in hash table (bounded work)
            let end = i + best_len;
            let mut k = i + 1;
            while k + 3 <= end && k + 3 <= n {
                let h = h3(k);
                prev[k] = head[h];
                head[h] = k;
                k += 1;
            }
            i = end;
        } else {
            fixed_lit(&mut w, raw[i] as u32);
            i += 1;
        }
    }
    fixed_lit(&mut w, 256);
    let body = w.finish();
    let mut z = Vec::with_capacity(body.len() + 6);
    z.push(0x78);
    z.push(0x01);
    z.extend_from_slice(&body);
    z.extend_from_slice(&adler32(raw).to_be_bytes());
    z
}

/// Encode bytes as a gzip stream (fixed-Huffman DEFLATE, mtime 0).
pub fn gzip(raw: &[u8]) -> Vec<u8> {
    let z = deflate_zlib(raw);
    // zlib header is 2 bytes, Adler-32 trailer is 4 bytes; gzip wraps raw DEFLATE.
    let body = &z[2..z.len() - 4];
    let mut out = Vec::with_capacity(body.len() + 18);
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0u8, 0, 0, 0, 0, 0, 0xff]);
    out.extend_from_slice(body);
    out.extend_from_slice(&crc32(raw).to_le_bytes());
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out
}

/// Encode RGB8 pixels into a valid PNG (fixed-Huffman DEFLATE).
pub fn encode_png_rgb(w: usize, h: usize, rgb: &[u8]) -> Vec<u8> {
    let stride = w * 3;
    let mut raw = Vec::with_capacity((stride + 1) * h);
    for y in 0..h {
        raw.push(0u8); // filter none
        raw.extend_from_slice(&rgb[y * stride..(y + 1) * stride]);
    }
    // zlib stream: fixed-Huffman DEFLATE with greedy LZ77 matching
    let z = deflate_zlib(&raw);

    fn chunk(out: &mut Vec<u8>, ty: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(ty);
        out.extend_from_slice(data);
        let mut crc_in = Vec::with_capacity(4 + data.len());
        crc_in.extend_from_slice(ty);
        crc_in.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_in).to_be_bytes());
    }
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&(w as u32).to_be_bytes());
    ihdr.extend_from_slice(&(h as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

pub struct Canvas {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>, // RGB
}

impl Canvas {
    pub fn new(w: usize, h: usize, bg: [u8; 3]) -> Self {
        let mut px = vec![0u8; w * h * 3];
        for i in 0..w * h {
            px[i * 3] = bg[0];
            px[i * 3 + 1] = bg[1];
            px[i * 3 + 2] = bg[2];
        }
        Canvas { w, h, px }
    }

    #[inline]
    pub fn blend(&mut self, x: i64, y: i64, c: [u8; 3], a: f32) {
        if x < 0 || y < 0 || x >= self.w as i64 || y >= self.h as i64 {
            return;
        }
        let a = a.clamp(0.0, 1.0);
        let i = (y as usize * self.w + x as usize) * 3;
        self.px[i] = (self.px[i] as f32 * (1.0 - a) + c[0] as f32 * a).round().clamp(0.0, 255.0) as u8;
        self.px[i + 1] = (self.px[i + 1] as f32 * (1.0 - a) + c[1] as f32 * a).round().clamp(0.0, 255.0) as u8;
        self.px[i + 2] = (self.px[i + 2] as f32 * (1.0 - a) + c[2] as f32 * a).round().clamp(0.0, 255.0) as u8;
    }

    pub fn fill_rect(&mut self, x0: f64, y0: f64, x1: f64, y1: f64, c: [u8; 3]) {
        let (xa, xb) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
        let (ya, yb) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
        let ix0 = xa.floor() as i64;
        let ix1 = xb.ceil() as i64;
        let iy0 = ya.floor() as i64;
        let iy1 = yb.ceil() as i64;
        for y in iy0..iy1 {
            for x in ix0..ix1 {
                self.blend(x, y, c, 1.0);
            }
        }
    }

    pub fn stroke_seg(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, width: f64, c: [u8; 3], alpha: f32) {
        let r = (width / 2.0).max(0.35);
        let bx0 = (x1.min(x2) - r).floor() as i64;
        let bx1 = (x1.max(x2) + r).ceil() as i64;
        let by0 = (y1.min(y2) - r).floor() as i64;
        let by1 = (y1.max(y2) + r).ceil() as i64;
        let dx = x2 - x1;
        let dy = y2 - y1;
        let l2 = dx * dx + dy * dy;
        for y in by0..=by1 {
            for x in bx0..=bx1 {
                let (px, py) = (x as f64 + 0.5, y as f64 + 0.5);
                let t = if l2 > 1e-12 { (((px - x1) * dx + (py - y1) * dy) / l2).clamp(0.0, 1.0) } else { 0.0 };
                let cx = x1 + t * dx;
                let cy = y1 + t * dy;
                let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
                let cov = (r + 0.5 - d).clamp(0.0, 1.0) as f32;
                if cov > 0.0 {
                    self.blend(x, y, c, cov * alpha);
                }
            }
        }
    }

    pub fn stroke_poly(&mut self, pts: &[(f64, f64)], closed: bool, width: f64, c: [u8; 3], alpha: f32) {
        for i in 0..pts.len().saturating_sub(1) {
            self.stroke_seg(pts[i].0, pts[i].1, pts[i + 1].0, pts[i + 1].1, width, c, alpha);
        }
        if closed && pts.len() > 2 {
            let a = pts[pts.len() - 1];
            let b = pts[0];
            self.stroke_seg(a.0, a.1, b.0, b.1, width, c, alpha);
        }
    }

    pub fn fill_poly(&mut self, pts: &[(f64, f64)], c: [u8; 3], alpha: f32) {
        if pts.len() < 3 {
            return;
        }
        let mut miny = f64::INFINITY;
        let mut maxy = f64::NEG_INFINITY;
        let mut minx = f64::INFINITY;
        let mut maxx = f64::NEG_INFINITY;
        for &(x, y) in pts {
            minx = minx.min(x);
            maxx = maxx.max(x);
            miny = miny.min(y);
            maxy = maxy.max(y);
        }
        let iy0 = (miny.floor() as i64).max(0);
        let iy1 = (maxy.ceil() as i64).min(self.h as i64);
        let ix0 = (minx.floor() as i64).max(0);
        let ix1 = (maxx.ceil() as i64).min(self.w as i64);
        for y in iy0..iy1 {
            let py = y as f64 + 0.5;
            let mut xs: Vec<f64> = Vec::new();
            for i in 0..pts.len() {
                let (x1, y1) = pts[i];
                let (x2, y2) = pts[(i + 1) % pts.len()];
                if (y1 > py) != (y2 > py) {
                    let x = x1 + (py - y1) * (x2 - x1) / (y2 - y1);
                    xs.push(x);
                }
            }
            xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let mut k = 0;
            while k + 1 < xs.len() {
                let (a, b) = (xs[k], xs[k + 1]);
                let sx0 = (a.floor() as i64).max(ix0);
                let sx1 = (b.ceil() as i64).min(ix1);
                for x in sx0..sx1 {
                    let cov = ((b.min(x as f64 + 1.0) - a.max(x as f64)).max(0.0)).clamp(0.0, 1.0) as f32;
                    if cov > 0.0 {
                        self.blend(x, y, c, cov * alpha);
                    }
                }
                k += 2;
            }
        }
    }

    pub fn fill_circle(&mut self, cx: f64, cy: f64, r: f64, c: [u8; 3], alpha: f32) {
        let x0 = (cx - r).floor() as i64;
        let x1 = (cx + r).ceil() as i64;
        let y0 = (cy - r).floor() as i64;
        let y1 = (cy + r).ceil() as i64;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let d = ((x as f64 + 0.5 - cx).powi(2) + (y as f64 + 0.5 - cy).powi(2)).sqrt();
                let cov = (r + 0.5 - d).clamp(0.0, 1.0) as f32;
                if cov > 0.0 {
                    self.blend(x, y, c, cov * alpha);
                }
            }
        }
    }

    pub fn stroke_circle(&mut self, cx: f64, cy: f64, r: f64, width: f64, c: [u8; 3], alpha: f32) {
        let n = (r.max(1.0) * 2.0 * std::f64::consts::PI / 3.0).ceil().max(12.0) as usize;
        let mut pts = Vec::with_capacity(n);
        for i in 0..n {
            let a = 2.0 * std::f64::consts::PI * i as f64 / n as f64;
            pts.push((cx + r * a.cos(), cy + r * a.sin()));
        }
        self.stroke_poly(&pts, true, width, c, alpha);
    }

    pub fn draw_text(&mut self, x: f64, y: f64, text: &str, size: f64, c: [u8; 3], anchor: &str, alpha: f32) {
        self.draw_text_rot(x, y, text, size, c, anchor, alpha, 0.0);
    }

    /// Draw text; `angle_deg` is SVG-style clockwise rotation in screen coords.
    pub fn draw_text_rot(&mut self, x: f64, y: f64, text: &str, size: f64, c: [u8; 3], anchor: &str, alpha: f32, angle_deg: f64) {
        let sc = (size / 7.0).max(0.35);
        let cw = 6.0 * sc;
        let tw = cw * text.chars().count() as f64;
        let shift = match anchor {
            "middle" => -tw / 2.0,
            "end" => -tw,
            _ => 0.0,
        };
        let a = angle_deg.to_radians();
        let (sn, cs) = a.sin_cos();
        let rotated = angle_deg.abs() > 1e-6;
        let mut x0 = 0.0f64;
        for ch in text.chars() {
            let rows = glyph(ch);
            for (ry, bits) in rows.iter().enumerate() {
                for rx in 0..5 {
                    if bits & (1 << (4 - rx)) != 0 {
                        let u0 = shift + x0 + rx as f64 * sc;
                        let v0 = -size + ry as f64 * sc;
                        if !rotated {
                            self.fill_rect(x + u0, y + v0, x + u0 + sc + 0.25, y + v0 + sc + 0.25, c);
                        } else {
                            // slight overlap to avoid seams between cells
                            let e = sc * 0.30;
                            let quad = [(u0 - e, v0 - e), (u0 + sc + e, v0 - e), (u0 + sc + e, v0 + sc + e), (u0 - e, v0 + sc + e)];
                            let tp: Vec<(f64, f64)> = quad.iter().map(|(u, v)| (x + u * cs - v * sn, y + u * sn + v * cs)).collect();
                            self.fill_poly(&tp, c, 1.0);
                        }
                    }
                }
            }
            x0 += cw;
        }
    }

    pub fn to_rgb(&self) -> &[u8] {
        &self.px
    }
}


// ---------------------------------------------------------------------------
// KiCad-style vector stroke font (normalized 4x6 glyph box, y negative = up)
// ---------------------------------------------------------------------------
type Strokes = &'static [&'static [(f32, f32)]];
const _: () = ();
fn stroke_glyph(ch: char) -> Option<Strokes> {
    Some(match ch {
        'A' => &[&[(0.0,0.0),(0.0,-4.2),(2.0,-6.0),(4.0,-4.2),(4.0,0.0)], &[(0.0,-2.0),(4.0,-2.0)]],
        'B' => &[&[(0.0,0.0),(0.0,-6.0),(2.9,-6.0),(3.9,-5.1),(3.9,-3.9),(2.9,-3.0),(0.0,-3.0)], &[(2.9,-3.0),(4.0,-2.1),(4.0,-0.9),(2.9,0.0),(0.0,0.0)]],
        'C' => &[&[(3.9,-0.9),(3.0,0.0),(1.0,0.0),(0.0,-1.0),(0.0,-5.0),(1.0,-6.0),(3.0,-6.0),(3.9,-5.1)]],
        'D' => &[&[(0.0,0.0),(0.0,-6.0),(2.5,-6.0),(3.9,-4.6),(3.9,-1.4),(2.5,0.0),(0.0,0.0)]],
        'E' => &[&[(4.0,0.0),(0.0,0.0),(0.0,-6.0),(4.0,-6.0)], &[(0.0,-3.0),(3.0,-3.0)]],
        'F' => &[&[(4.0,-6.0),(0.0,-6.0),(0.0,0.0)], &[(0.0,-3.0),(3.0,-3.0)]],
        'G' => &[&[(3.9,-0.9),(3.0,0.0),(1.0,0.0),(0.0,-1.0),(0.0,-5.0),(1.0,-6.0),(3.0,-6.0),(3.9,-5.1),(3.9,-3.2),(2.2,-3.2)]],
        'H' => &[&[(0.0,-6.0),(0.0,0.0)], &[(4.0,-6.0),(4.0,0.0)], &[(0.0,-3.0),(4.0,-3.0)]],
        'I' => &[&[(2.0,-6.0),(2.0,0.0)]],
        'J' => &[&[(1.0,-6.0),(4.0,-6.0)], &[(4.0,-6.0),(4.0,-1.2),(3.2,-0.1),(2.0,0.0),(0.8,-0.1),(0.0,-1.0)]],
        'K' => &[&[(0.0,-6.0),(0.0,0.0)], &[(4.0,-6.0),(0.0,-2.6)], &[(1.3,-3.5),(4.0,0.0)]],
        'L' => &[&[(0.0,-6.0),(0.0,0.0),(4.0,0.0)]],
        'M' => &[&[(0.0,0.0),(0.0,-6.0),(2.0,-2.8),(4.0,-6.0),(4.0,0.0)]],
        'N' => &[&[(0.0,0.0),(0.0,-6.0),(4.0,0.0),(4.0,-6.0)]],
        'O' => &[&[(0.9,0.0),(0.2,-0.9),(0.0,-2.2),(0.0,-3.8),(0.2,-5.1),(0.9,-6.0),(2.0,-6.0),(3.1,-6.0),(3.8,-5.1),(4.0,-3.8),(4.0,-2.2),(3.8,-0.9),(3.1,0.0),(0.9,0.0)]],
        'P' => &[&[(0.0,0.0),(0.0,-6.0),(2.8,-6.0),(4.0,-5.0),(4.0,-3.6),(2.8,-2.6),(0.0,-2.6)]],
        'Q' => &[&[(0.9,0.0),(0.2,-0.9),(0.0,-2.2),(0.0,-3.8),(0.2,-5.1),(0.9,-6.0),(3.1,-6.0),(3.8,-5.1),(4.0,-3.8),(4.0,-2.2),(3.8,-0.9),(3.1,0.0),(0.9,0.0)], &[(2.6,-1.6),(4.2,0.2)]],
        'R' => &[&[(0.0,0.0),(0.0,-6.0),(2.8,-6.0),(4.0,-5.0),(4.0,-3.6),(2.8,-2.6),(0.0,-2.6)], &[(2.3,-2.6),(4.0,0.0)]],
        'S' => &[&[(3.9,-5.0),(3.0,-6.0),(1.0,-6.0),(0.1,-5.2),(0.1,-4.2),(1.0,-3.2),(3.0,-2.8),(3.9,-1.8),(3.9,-0.8),(3.0,0.0),(1.0,0.0),(0.1,-1.0)]],
        'T' => &[&[(0.0,-6.0),(4.0,-6.0)], &[(2.0,-6.0),(2.0,0.0)]],
        'U' => &[&[(0.0,-6.0),(0.0,-1.2),(0.8,-0.1),(1.6,0.0),(2.4,0.0),(3.2,-0.1),(4.0,-1.2),(4.0,-6.0)]],
        'V' => &[&[(0.0,-6.0),(2.0,0.0),(4.0,-6.0)]],
        'W' => &[&[(0.0,-6.0),(0.8,0.0),(2.0,-4.0),(3.2,0.0),(4.0,-6.0)]],
        'X' => &[&[(0.0,-6.0),(4.0,0.0)], &[(4.0,-6.0),(0.0,0.0)]],
        'Y' => &[&[(0.0,-6.0),(2.0,-3.0),(4.0,-6.0)], &[(2.0,-3.0),(2.0,0.0)]],
        'Z' => &[&[(0.0,-6.0),(4.0,-6.0),(0.0,0.0),(4.0,0.0)]],
        '0' => &[&[(0.9,0.0),(0.2,-0.9),(0.0,-2.2),(0.0,-3.8),(0.2,-5.1),(0.9,-6.0),(3.1,-6.0),(3.8,-5.1),(4.0,-3.8),(4.0,-2.2),(3.8,-0.9),(3.1,0.0),(0.9,0.0)], &[(0.7,-4.7),(3.3,-1.3)]],
        '1' => &[&[(0.9,-5.0),(2.1,-6.0),(2.1,0.0)], &[(0.9,0.0),(3.3,0.0)]],
        '2' => &[&[(0.1,-4.8),(0.6,-5.7),(1.5,-6.0),(2.6,-6.0),(3.6,-5.3),(4.0,-4.3),(3.7,-3.3),(0.0,0.0),(4.0,0.0)]],
        '3' => &[&[(0.1,-5.1),(1.0,-6.0),(2.8,-6.0),(3.8,-5.2),(3.8,-4.2),(2.8,-3.3),(1.5,-3.3)], &[(2.8,-3.3),(3.9,-2.4),(3.9,-1.0),(3.0,0.0),(1.2,0.0),(0.1,-0.9)]],
        '4' => &[&[(3.0,0.0),(3.0,-6.0),(0.0,-1.8),(4.0,-1.8)]],
        '5' => &[&[(3.8,-6.0),(0.5,-6.0),(0.2,-3.5),(1.0,-3.9),(2.6,-3.9),(3.7,-3.1),(4.0,-2.0),(3.9,-1.0),(3.0,0.0),(1.1,0.0),(0.1,-0.9)]],
        '6' => &[&[(3.6,-5.3),(2.7,-6.0),(1.4,-6.0),(0.5,-5.0),(0.0,-3.5),(0.0,-1.8),(0.5,-0.5),(1.4,0.0),(2.6,0.0),(3.5,-0.6),(4.0,-1.8),(3.9,-2.8),(3.1,-3.6),(1.1,-3.6),(0.1,-2.8)]],
        '7' => &[&[(0.0,-6.0),(4.0,-6.0),(1.5,0.0)]],
        '8' => &[&[(1.0,-3.2),(0.2,-2.5),(0.2,-1.0),(1.0,0.0),(3.0,0.0),(3.8,-1.0),(3.8,-2.5),(3.0,-3.2),(1.0,-3.2),(0.3,-4.0),(0.3,-5.2),(1.0,-6.0),(3.0,-6.0),(3.7,-5.2),(3.7,-4.0),(3.0,-3.2)]],
        '9' => &[&[(3.9,-2.4),(2.9,-3.2),(0.9,-3.2),(0.1,-2.4),(0.0,-1.2),(0.5,-0.4),(1.4,0.0),(2.6,0.0),(3.5,-0.6),(4.0,-1.8),(4.0,-3.8),(3.5,-5.2),(2.6,-6.0),(1.2,-6.0),(0.3,-5.4)]],
        '+' => &[&[(0.4,-3.0),(3.6,-3.0)], &[(2.0,-4.6),(2.0,-1.4)]],
        '-' => &[&[(0.4,-3.0),(3.6,-3.0)]],
        '_' => &[&[(0.0,0.5),(4.0,0.5)]],
        '.' => &[&[(1.8,-0.4),(2.2,-0.4),(2.2,0.0),(1.8,0.0),(1.8,-0.4)]],
        ',' => &[&[(2.2,-0.4),(2.2,0.1),(1.6,0.8)]],
        ':' => &[&[(2.0,-1.2),(2.0,-1.6)], &[(2.0,-4.2),(2.0,-4.6)]],
        ';' => &[&[(2.0,-1.2),(2.0,-1.6)], &[(2.2,-4.2),(2.2,-4.6),(1.7,-3.4)]],
        '/' => &[&[(0.4,0.4),(3.6,-6.4)]],
        '\\' => &[&[(0.4,-6.4),(3.6,0.4)]],
        '=' => &[&[(0.4,-2.2),(3.6,-2.2)], &[(0.4,-3.8),(3.6,-3.8)]],
        '(' => &[&[(2.7,0.6),(1.8,-0.4),(1.2,-1.8),(1.2,-4.2),(1.8,-5.6),(2.7,-6.6)]],
        ')' => &[&[(1.3,0.6),(2.2,-0.4),(2.8,-1.8),(2.8,-4.2),(2.2,-5.6),(1.3,-6.6)]],
        '[' => &[&[(2.8,0.6),(1.4,0.6),(1.4,-6.6),(2.8,-6.6)]],
        ']' => &[&[(1.2,0.6),(2.6,0.6),(2.6,-6.6),(1.2,-6.6)]],
        '>' => &[&[(0.4,-5.2),(3.6,-3.0),(0.4,-0.8)]],
        '<' => &[&[(3.6,-5.2),(0.4,-3.0),(3.6,-0.8)]],
        '#' => &[&[(1.3,-6.0),(0.7,0.0)], &[(3.1,-6.0),(2.5,0.0)], &[(0.2,-4.0),(4.0,-4.0)], &[(0.0,-2.0),(3.8,-2.0)]],
        '*' => &[&[(2.0,-5.2),(2.0,-2.4)], &[(0.8,-4.4),(3.2,-3.2)], &[(3.2,-4.4),(0.8,-3.2)]],
        '\'' => &[&[(2.0,-6.0),(2.0,-4.8)]],
        '"' => &[&[(1.4,-6.0),(1.4,-4.8)], &[(2.6,-6.0),(2.6,-4.8)]],
        '%' => &[&[(0.3,-6.0),(3.7,0.0)], &[(0.2,-5.3),(0.2,-5.8),(0.9,-5.8),(0.9,-5.3),(0.2,-5.3)], &[(3.1,0.0),(3.1,-0.5),(3.8,-0.5),(3.8,0.0),(3.1,0.0)]],
        '?' => &[&[(0.2,-5.0),(0.9,-6.0),(2.8,-6.0),(3.7,-5.2),(3.7,-4.2),(2.0,-2.8),(2.0,-2.0)], &[(2.0,-0.5),(2.0,-0.8)]],
        '&' => &[&[(4.0,0.0),(1.0,-4.1),(0.8,-5.2),(1.5,-6.0),(2.4,-6.0),(3.0,-5.2),(2.6,-4.1),(0.0,-1.6),(0.0,-0.8),(0.8,0.0),(1.8,0.0),(2.8,-0.9),(3.6,-2.2)]],
        '|' => &[&[(2.0,-6.5),(2.0,0.5)]],
        _ => return None,
    })
}

impl Canvas {
    pub fn draw_text_stroke_rot(&mut self, x: f64, y: f64, text: &str, size: f64, c: [u8; 3], alpha: f32, anchor: &str, angle_deg: f64, bold: bool) {
        let u = size / 6.0;
        let adv_upper = 4.75 * u;
        let adv_lower = 3.9 * u;
        let scale_lower = 0.74;
        let width_of = |ch: char| -> f64 {
            match ch {
                ' ' => 3.4 * u,
                'i' | 'l' | 'I' | '1' | '!' | '.' | ',' | ':' | ';' | '|' | '\'' => 2.6 * u,
                'm' | 'w' | 'M' | 'W' => 5.4 * u,
                c if c.is_ascii_lowercase() => adv_lower,
                _ => adv_upper,
            }
        };
        let tw: f64 = text.chars().map(width_of).sum();
        let mut cur = match anchor {
            "middle" => -tw / 2.0,
            "end" => -tw,
            _ => 0.0,
        };
        let a = angle_deg.to_radians();
        let (sn, cs) = a.sin_cos();
        let lw = (size * if bold { 0.17 } else { 0.125 }).max(0.8);
        let tp = |du: f64, dv: f64| -> (f64, f64) {
            (x + du * cs - dv * sn, y + du * sn + dv * cs)
        };
        for ch in text.chars() {
            if ch == ' ' { cur += width_of(' '); continue; }
            let (gch, sc) = if ch.is_ascii_lowercase() {
                (ch.to_ascii_uppercase(), scale_lower)
            } else {
                (match ch {
                    '→' => '-',
                    _ => ch,
                }, 1.0)
            };
            if ch == '→' {
                // simple arrow: dash plus head
                let p0 = tp(cur, -3.0 * u);
                let p1 = tp(cur + 4.0 * u, -3.0 * u);
                self.stroke_seg(p0.0, p0.1, p1.0, p1.1, lw, c, alpha);
                let h1 = tp(cur + 2.7 * u, -4.2 * u);
                let h2 = tp(cur + 2.7 * u, -1.8 * u);
                let pe = tp(cur + 4.0 * u, -3.0 * u);
                self.stroke_seg(h1.0, h1.1, pe.0, pe.1, lw, c, alpha);
                self.stroke_seg(h2.0, h2.1, pe.0, pe.1, lw, c, alpha);
                cur += adv_upper;
                continue;
            }
            if let Some(strokes) = stroke_glyph(gch) {
                // narrow glyph centering
                let gw = match gch { 'I' | '1' => 2.0, '.' | ',' | ':' | ';' | '|' | '\'' => 1.0, _ => 0.0 };
                let xo = match gch { 'I' | '1' => 0.8, '.' | ',' | ':' | ';' | '|' | '\'' => 1.2, _ => 0.0 };
                let _ = gw;
                for stroke in strokes {
                    for i in 0..stroke.len().saturating_sub(1) {
                        let (ax, ay) = stroke[i];
                        let (bx, by) = stroke[i + 1];
                        let p0 = tp(cur + (ax as f64 * sc + xo) * u, ay as f64 * sc * u);
                        let p1 = tp(cur + (bx as f64 * sc + xo) * u, by as f64 * sc * u);
                        self.stroke_seg(p0.0, p0.1, p1.0, p1.1, lw, c, alpha);
                    }
                    if stroke.len() == 1 {
                        let (ax, ay) = stroke[0];
                        let p0 = tp(cur + (ax as f64 * sc + xo) * u, ay as f64 * sc * u);
                        self.fill_circle(p0.0, p0.1, lw * 0.5, c, alpha);
                    }
                }
            }
            cur += width_of(ch) - if ch.is_ascii_lowercase() { 0.0 } else { 0.0 };
        }
    }
}

pub fn glyph(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b10101, 0b01010],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        'a' => [0, 0, 0b01110, 0b00001, 0b01111, 0b10001, 0b01111],
        'b' => [0b10000, 0b10000, 0b10110, 0b11001, 0b10001, 0b10001, 0b11110],
        'c' => [0, 0, 0b01110, 0b10001, 0b10000, 0b10001, 0b01110],
        'd' => [0b00001, 0b00001, 0b01101, 0b10011, 0b10001, 0b10001, 0b01111],
        'e' => [0, 0, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110],
        'f' => [0b00110, 0b01001, 0b01000, 0b11100, 0b01000, 0b01000, 0b01000],
        'g' => [0, 0, 0b01111, 0b10001, 0b01111, 0b00001, 0b01110],
        'h' => [0b10000, 0b10000, 0b10110, 0b11001, 0b10001, 0b10001, 0b10001],
        'i' => [0b00100, 0, 0b01100, 0b00100, 0b00100, 0b00100, 0b01110],
        'j' => [0b00010, 0, 0b00110, 0b00010, 0b00010, 0b10010, 0b01100],
        'k' => [0b10000, 0b10000, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010],
        'l' => [0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'm' => [0, 0b11010, 0b10101, 0b10101, 0b10101, 0b10101, 0b10101],
        'n' => [0, 0, 0b10110, 0b11001, 0b10001, 0b10001, 0b10001],
        'o' => [0, 0, 0b01110, 0b10001, 0b10001, 0b10001, 0b01110],
        'p' => [0, 0, 0b11110, 0b10001, 0b11110, 0b10000, 0b10000],
        'q' => [0, 0, 0b01101, 0b10011, 0b01111, 0b00001, 0b00001],
        'r' => [0, 0, 0b10110, 0b11001, 0b10000, 0b10000, 0b10000],
        's' => [0, 0, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110],
        't' => [0b01000, 0b01000, 0b11100, 0b01000, 0b01000, 0b01001, 0b00110],
        'u' => [0, 0, 0b10001, 0b10001, 0b10001, 0b10011, 0b01101],
        'v' => [0, 0, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'w' => [0, 0, 0b10101, 0b10101, 0b10101, 0b10101, 0b01010],
        'x' => [0, 0, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001],
        'y' => [0, 0, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110],
        'z' => [0, 0, 0b11111, 0b00010, 0b00100, 0b01000, 0b11111],
        ' ' => [0, 0, 0, 0, 0, 0, 0],
        '=' => [0, 0b11111, 0, 0b11111, 0, 0, 0],
        '>' => [0b10000, 0b01000, 0b00100, 0b00010, 0b00100, 0b01000, 0b10000],
        '<' => [0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010],
        ',' => [0, 0, 0, 0, 0, 0b00110, 0b00100],
        ';' => [0, 0b00110, 0b00110, 0, 0b00110, 0b00100, 0b01000],
        '[' => [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
        ']' => [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
        '\'' => [0b00100, 0b00100, 0b01000, 0, 0, 0, 0],
        '.' => [0, 0, 0, 0, 0, 0b00110, 0b00110],
        '-' => [0, 0, 0, 0b11111, 0, 0, 0],
        '_' => [0, 0, 0, 0, 0, 0, 0b11111],
        '+' => [0, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        ':' => [0, 0b00110, 0b00110, 0, 0b00110, 0b00110, 0],
        '(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        ')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        '?' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0, 0b00100],
        '~' => [0, 0, 0b01000, 0b10101, 0b00010, 0, 0],
        _ => [0, 0, 0, 0, 0, 0, 0],
    }
}

// ------------------------------------------------------------------ minimal SVG renderer

fn parse_color(s: &str) -> Option<[u8; 3]> {
    let s = s.trim();
    if s.is_empty() || s == "none" || s == "transparent" {
        return None;
    }
    if let Some(h) = s.strip_prefix('#') {
        if h.len() == 3 {
            let r = u8::from_str_radix(&h[0..1].repeat(2), 16).ok()?;
            let g = u8::from_str_radix(&h[1..2].repeat(2), 16).ok()?;
            let b = u8::from_str_radix(&h[2..3].repeat(2), 16).ok()?;
            return Some([r, g, b]);
        }
        if h.len() == 6 {
            let r = u8::from_str_radix(&h[0..2], 16).ok()?;
            let g = u8::from_str_radix(&h[2..4], 16).ok()?;
            let b = u8::from_str_radix(&h[4..6], 16).ok()?;
            return Some([r, g, b]);
        }
    }
    match s {
        "white" => Some([255, 255, 255]),
        "black" => Some([0, 0, 0]),
        "red" => Some([255, 0, 0]),
        "green" => Some([0, 160, 0]),
        "blue" => Some([0, 0, 255]),
        _ => None,
    }
}

fn unescape(s: &str) -> String {
    s.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'")
}

fn attrs(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let b: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_whitespace() || b[i] == '/') {
            i += 1;
        }
        let start = i;
        while i < b.len() && b[i] != '=' && !b[i].is_whitespace() && b[i] != '/' {
            i += 1;
        }
        let key: String = b[start..i].iter().collect();
        if key.is_empty() {
            break;
        }
        while i < b.len() && b[i].is_whitespace() {
            i += 1;
        }
        if i < b.len() && b[i] == '=' {
            i += 1;
            while i < b.len() && b[i].is_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == '"' || b[i] == '\'') {
                let q = b[i];
                i += 1;
                let vs = i;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                let val: String = b[vs..i].iter().collect();
                i += 1;
                out.push((key, unescape(&val)));
            }
        }
    }
    out
}

fn attr<'a>(av: &'a [(String, String)], key: &str) -> Option<&'a str> {
    av.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn af(av: &[(String, String)], key: &str, def: f64) -> f64 {
    attr(av, key).and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(def)
}

fn parse_points(s: &str) -> Vec<(f64, f64)> {
    let nums: Vec<f64> = s
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .filter_map(|t| t.parse::<f64>().ok())
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < nums.len() {
        out.push((nums[i], nums[i + 1]));
        i += 2;
    }
    out
}

/// Rasterize an SVG string to a Canvas. `out_width` sets the PNG width.
pub fn rasterize_svg(svg: &str, out_width: usize, bg: [u8; 3]) -> Canvas {
    // viewBox
    let mut vb = (0.0f64, 0.0f64, 100.0f64, 100.0f64);
    if let Some(pos) = svg.find("viewBox") {
        let rest = &svg[pos..];
        if let Some(eq) = rest.find('=') {
            let r2 = rest[eq + 1..].trim_start();
            if let Some(q) = r2.chars().next() {
                if q == '"' || q == '\'' {
                    if let Some(end) = r2[1..].find(q) {
                        let nums: Vec<f64> = r2[1..1 + end].split_whitespace().filter_map(|x| x.parse().ok()).collect();
                        if nums.len() == 4 {
                            vb = (nums[0], nums[1], nums[2], nums[3]);
                        }
                    }
                }
            }
        }
    }
    let scale = out_width as f64 / vb.2.max(1e-6);
    let out_h = ((vb.3 * scale).round() as usize).max(1);
    let mut c = Canvas::new(out_width, out_h, bg);
    let tx = |x: f64| (x - vb.0) * scale;
    let ty = |y: f64| (y - vb.1) * scale;

    // scan tags
    let bytes = svg.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = svg[i..].find('<') else { break };
        i += rel + 1;
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'/' || bytes[i] == b'!' || bytes[i] == b'?' {
            while i < bytes.len() && bytes[i] != b'>' {
                i += 1;
            }
            i += 1;
            continue;
        }
        let tag_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/' {
            i += 1;
        }
        let tag = &svg[tag_start..i];
        let attr_start = i;
        while i < bytes.len() && bytes[i] != b'>' {
            i += 1;
        }
        let attr_str = &svg[attr_start..i.min(bytes.len())];
        i = (i + 1).min(bytes.len());
        let av = attrs(attr_str);
        let stroke = attr(&av, "stroke").and_then(parse_color);
        let fill = attr(&av, "fill").and_then(parse_color);
        let sw = af(&av, "stroke-width", 0.2) * scale;
        match tag {
            "rect" => {
                let x0 = tx(af(&av, "x", 0.0));
                let y0 = ty(af(&av, "y", 0.0));
                let x1 = x0 + af(&av, "width", 0.0) * scale;
                let y1 = y0 + af(&av, "height", 0.0) * scale;
                if let Some(fc) = fill {
                    c.fill_rect(x0, y0, x1, y1, fc);
                }
                if let Some(sc) = stroke {
                    let pts = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
                    c.stroke_poly(&pts, true, sw, sc, 1.0);
                }
            }
            "line" => {
                if let Some(sc) = stroke {
                    c.stroke_seg(
                        tx(af(&av, "x1", 0.0)),
                        ty(af(&av, "y1", 0.0)),
                        tx(af(&av, "x2", 0.0)),
                        ty(af(&av, "y2", 0.0)),
                        sw,
                        sc,
                        1.0,
                    );
                }
            }
            "circle" => {
                let cx = tx(af(&av, "cx", 0.0));
                let cy = ty(af(&av, "cy", 0.0));
                let r = af(&av, "r", 0.0) * scale;
                if let Some(fc) = fill {
                    c.fill_circle(cx, cy, r, fc, 1.0);
                }
                if let Some(sc) = stroke {
                    c.stroke_circle(cx, cy, r, sw, sc, 1.0);
                }
            }
            "polyline" | "polygon" => {
                let pts_raw = parse_points(attr(&av, "points").unwrap_or(""));
                let pts: Vec<(f64, f64)> = pts_raw.into_iter().map(|(x, y)| (tx(x), ty(y))).collect();
                if tag == "polygon" {
                    if let Some(fc) = fill {
                        c.fill_poly(&pts, fc, 1.0);
                    }
                }
                if let Some(sc) = stroke {
                    c.stroke_poly(&pts, tag == "polygon", sw, sc, 1.0);
                }
            }
            "text" => {
                // capture until </text>
                let rest = &svg[i..];
                if let Some(end) = rest.find("</text>") {
                    let content = unescape(&rest[..end]);
                    i += end + "</text>".len();
                    let x = tx(af(&av, "x", 0.0));
                    let y = ty(af(&av, "y", 0.0));
                    let fs = af(&av, "font-size", 1.0) * scale * 0.95;
                    let anchor = attr(&av, "text-anchor").or_else(|| attr(&av, "anchor")).unwrap_or("start");
                    let fc = fill.or(stroke).unwrap_or([0, 0, 0]);
                    let stroke_font = attr(&av, "font-family").map(|f| f.contains("sculta-stroke")).unwrap_or(false);
                    let bold = attr(&av, "font-weight").map(|w| w == "bold" || w == "700").unwrap_or(false);
                    let mut angle = 0.0f64;
                    if let Some(tr) = attr(&av, "transform") {
                        if let Some(pos) = tr.find("rotate(") {
                            let tail = &tr[pos + 7..];
                            let vals: Vec<f64> = tail
                                .split(|c: char| c == ',' || c == ' ' || c == ')' || c == '(')
                                .filter(|t| !t.trim().is_empty())
                                .filter_map(|t| t.trim().parse::<f64>().ok())
                                .collect();
                            if let Some(a) = vals.first() {
                                angle = *a;
                            }
                        }
                    }
                    if stroke_font {
                        c.draw_text_stroke_rot(x, y, &content, fs.max(4.0), fc, 1.0, anchor, angle, bold);
                    } else {
                        c.draw_text_rot(x, y, &content, fs.max(5.0), fc, anchor, 1.0, angle);
                    }
                }
            }
            _ => {}
        }
    }
    c
}

pub fn svg_file_to_png(svg_path: &Path, png_path: &Path, width: usize, bg: [u8; 3]) -> Result<(), String> {
    let svg = fs::read_to_string(svg_path).map_err(|e| format!("{}: {}", svg_path.display(), e))?;
    let c = rasterize_svg(&svg, width, bg);
    let png = encode_png_rgb(c.w, c.h, c.to_rgb());
    fs::write(png_path, png).map_err(|e| format!("{}: {}", png_path.display(), e))
}

pub fn save_png(path: &Path, c: &Canvas) -> Result<(), String> {
    fs::write(path, encode_png_rgb(c.w, c.h, c.to_rgb())).map_err(|e| format!("{}: {}", path.display(), e))
}
