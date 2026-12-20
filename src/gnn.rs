//! Native Rust inference for the placement GNN (trained by tools/place_gnn.py).
//!
//! The network is a small graph neural network over the part graph of a
//! placement candidate:
//!   L GCN layers (L >= 2, optional residual skips) -> masked mean+max pool
//!   -> concat 28 graph scalars -> MLP head -> 4 outputs
//!   [unrouted, bad_logit, log_copper_cost, quality]
//!
//! Weights are loaded from the uncompressed `.npz` saved by place_gnn.py
//! (`np.savez`).  There are no external dependencies: a minimal ZIP reader,
//! a raw-DEFLATE inflater and a `.npy` parser are included below.  The
//! feature extraction mirrors `tools/place_gnn.py` exactly
//! (`build_node_features`, `build_adjacency`, `build_scalar_features`).

use serde_json::Value;

pub const V1_NODE_NAMES: [&str; 28] = [
    "x_n", "y_n", "dxc", "dyc", "sin", "cos",
    "w_n", "h_n", "cuw_n", "cuh_n",
    "bcx_n", "bcy_n", "bw_n", "bh_n",
    "ic", "npads_n", "small", "deg_n",
    "min_cu_gap_n", "near_ic_gap_n", "foreign_pads_n",
    "ray_short", "ray_long",
    "net_span_sum_n", "net_span_max_n", "deg_w_n",
    "prox_1mm_n", "prox_2mm_n",
];

pub const V1_SCALAR_NAMES: [&str; 28] = [
    "hpwl_n", "cross_n", "attract_n", "edge_n", "log_overlap",
    "bbox_util", "cu_util", "ic_cu_close_n", "log_ic_cu_gap",
    "log_ic_ring", "pad_close_1mm_n", "pad_close_06mm_n",
    "pad_cell_max", "pad_cell_occ_n", "pad_cell_p90",
    "ic_pin_foreign_n", "ray_short_frac", "ray_long_frac",
    "log_net_box_ov", "net_box_area_ratio",
    "mst_len_n", "cong_max_n", "cong_p95_n", "cong_mean_n",
    "log_cong_ov2", "log_cong_ov3", "log_cong_ov4", "log_cong_sq",
];

pub const NODE_NAMES: [&str; 46] = [
    "x_n", "y_n", "dxc", "dyc", "sin", "cos",
    "w_n", "h_n", "cuw_n", "cuh_n",
    "bcx_n", "bcy_n", "bw_n", "bh_n",
    "ic", "npads_n", "small", "deg_n",
    "min_cu_gap_n", "near_ic_gap_n", "foreign_pads_n",
    "ray_short", "ray_long",
    "net_span_sum_n", "net_span_max_n", "deg_w_n",
    "prox_1mm_n", "prox_2mm_n",
    "fixed", "conn_ref", "disc_ref", "area_frac",
    "w_sq_n", "h_sq_n", "log_aspect", "edge_dist_n", "pin_density_n",
    "prox_05_n", "multi_net_deg_n", "net_bbox_area_n", "net_contention_n",
    "min_pad_gap_n", "foreign_pads_2mm_n",
    "cong_at_part_n", "cong_escape_n", "net_path_cong_n",
];

pub const SCALAR_NAMES: [&str; 41] = [
    "hpwl_n", "cross_n", "attract_n", "edge_n", "log_overlap",
    "bbox_util", "cu_util", "ic_cu_close_n", "log_ic_cu_gap",
    "log_ic_ring", "pad_close_1mm_n", "pad_close_06mm_n",
    "pad_cell_max", "pad_cell_occ_n", "pad_cell_p90",
    "ic_pin_foreign_n", "ray_short_frac", "ray_long_frac",
    "log_net_box_ov", "net_box_area_ratio",
    "mst_len_n", "cong_max_n", "cong_p95_n", "cong_mean_n",
    "log_cong_ov2", "log_cong_ov3", "log_cong_ov4", "log_cong_sq",
    "log_board_aspect", "parts_density", "pads_density", "nets_density",
    "mean_fanout_n", "max_fanout_n", "multi_net_frac", "log_bbox_overlap",
    "cong_over1_frac", "cong_over2_frac", "cong_p99_n", "min_part_gap_n",
    "fixed_net_frac",
];

// ---------------------------------------------------------------------------
// ZIP (stored / deflate) + NPY reader
// ---------------------------------------------------------------------------

fn rd_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn rd_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn rd_u64(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}

fn zip_entries(buf: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    // Locate End Of Central Directory.
    if buf.len() < 22 {
        return Err("npz: file too small".into());
    }
    let min = buf.len().saturating_sub(65557);
    let mut eocd = None;
    let mut i = buf.len() - 22;
    loop {
        if rd_u32(buf, i) == 0x0605_4b50 {
            eocd = Some(i);
            break;
        }
        if i == min {
            break;
        }
        i -= 1;
    }
    let eocd = eocd.ok_or("npz: EOCD not found")?;
    let entries = rd_u16(buf, eocd + 10) as usize;
    let mut off = rd_u32(buf, eocd + 16) as usize;
    let mut out = Vec::with_capacity(entries);
    for _ in 0..entries {
        if off + 46 > buf.len() || rd_u32(buf, off) != 0x0201_4b50 {
            return Err("npz: bad central directory entry".into());
        }
        let method = rd_u16(buf, off + 10);
        let csize = rd_u32(buf, off + 20) as usize;
        let usize_ = rd_u32(buf, off + 24) as usize;
        let nlen = rd_u16(buf, off + 28) as usize;
        let elen = rd_u16(buf, off + 30) as usize;
        let clen = rd_u16(buf, off + 32) as usize;
        let lho = rd_u32(buf, off + 42) as usize;
        let name = String::from_utf8_lossy(&buf[off + 46..off + 46 + nlen]).to_string();
        off += 46 + nlen + elen + clen;
        if lho + 30 > buf.len() || rd_u32(buf, lho) != 0x0403_4b50 {
            return Err(format!("npz: bad local header for {}", name));
        }
        let lnlen = rd_u16(buf, lho + 26) as usize;
        let lelen = rd_u16(buf, lho + 28) as usize;
        let start = lho + 30 + lnlen + lelen;
        if start + csize > buf.len() {
            return Err(format!("npz: truncated entry {}", name));
        }
        let raw = &buf[start..start + csize];
        let data = match method {
            0 => raw.to_vec(),
            8 => inflate_raw(raw, usize_)?,
            m => return Err(format!("npz: unsupported compression method {} for {}", m, name)),
        };
        out.push((name, data));
    }
    Ok(out)
}

struct BitReader<'a> {
    d: &'a [u8],
    pos: usize,
    bitbuf: u32,
    bitcnt: u32,
}

impl<'a> BitReader<'a> {
    fn new(d: &'a [u8]) -> Self {
        BitReader { d, pos: 0, bitbuf: 0, bitcnt: 0 }
    }
    fn bits(&mut self, n: u32) -> Result<u32, String> {
        while self.bitcnt < n {
            if self.pos >= self.d.len() {
                return Err("inflate: unexpected end of stream".into());
            }
            self.bitbuf |= (self.d[self.pos] as u32) << self.bitcnt;
            self.pos += 1;
            self.bitcnt += 8;
        }
        let v = self.bitbuf & ((1u32 << n) - 1);
        self.bitbuf >>= n;
        self.bitcnt -= n;
        Ok(v)
    }
    fn align(&mut self) {
        self.bitbuf = 0;
        self.bitcnt = 0;
    }
    fn byte(&mut self) -> Result<u8, String> {
        if self.bitcnt >= 8 {
            let v = (self.bitbuf & 0xff) as u8;
            self.bitbuf >>= 8;
            self.bitcnt -= 8;
            return Ok(v);
        }
        if self.pos >= self.d.len() {
            return Err("inflate: unexpected end of stored block".into());
        }
        let v = self.d[self.pos];
        self.pos += 1;
        Ok(v)
    }
}

struct Huff {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

fn build_huff(lengths: &[u8]) -> Result<Huff, String> {
    let mut counts = [0u16; 16];
    for &l in lengths {
        if l as usize > 15 {
            return Err("inflate: bad code length".into());
        }
        if l > 0 {
            counts[l as usize] += 1;
        }
    }
    let mut offs = [0u16; 16];
    let mut total = 0u16;
    for len in 1..16 {
        offs[len] = total;
        total += counts[len];
    }
    let mut symbols = vec![0u16; total as usize];
    for (sym, &l) in lengths.iter().enumerate() {
        if l > 0 {
            let o = &mut offs[l as usize];
            symbols[*o as usize] = sym as u16;
            *o += 1;
        }
    }
    Ok(Huff { counts, symbols })
}

fn decode_huff(br: &mut BitReader, h: &Huff) -> Result<u16, String> {
    let mut code: i32 = 0;
    let mut first: i32 = 0;
    let mut index: i32 = 0;
    for len in 1..16 {
        code |= br.bits(1)? as i32;
        let count = h.counts[len] as i32;
        if code - count < first {
            return Ok(h.symbols[(index + (code - first)) as usize]);
        }
        index += count;
        first += count;
        first <<= 1;
        code <<= 1;
    }
    Err("inflate: bad huffman code".into())
}

fn inflate_raw(src: &[u8], expected: usize) -> Result<Vec<u8>, String> {
    const LBASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59,
        67, 83, 99, 115, 131, 163, 195, 227, 258,
    ];
    const LEXT: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DBASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769,
        1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DEXT: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13,
    ];
    let mut br = BitReader::new(src);
    let mut out: Vec<u8> = Vec::with_capacity(expected.max(16));
    loop {
        let last = br.bits(1)?;
        let btype = br.bits(2)?;
        if btype == 0 {
            br.align();
            let len = br.byte()? as usize | ((br.byte()? as usize) << 8);
            let nlen = br.byte()? as usize | ((br.byte()? as usize) << 8);
            if (len ^ 0xffff) != nlen {
                return Err("inflate: stored block length mismatch".into());
            }
            for _ in 0..len {
                out.push(br.byte()?);
            }
        } else if btype == 1 || btype == 2 {
            let (litlen, dist);
            if btype == 1 {
                let mut l = [0u8; 288];
                for i in 0..144 { l[i] = 8; }
                for i in 144..256 { l[i] = 9; }
                for i in 256..280 { l[i] = 7; }
                for i in 280..288 { l[i] = 8; }
                litlen = build_huff(&l)?;
                let dl = [5u8; 32];
                dist = build_huff(&dl)?;
            } else {
                let hlit = br.bits(5)? as usize + 257;
                let hdist = br.bits(5)? as usize + 1;
                let hclen = br.bits(4)? as usize + 4;
                const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
                let mut cl = [0u8; 19];
                for k in 0..hclen {
                    cl[ORDER[k]] = br.bits(3)? as u8;
                }
                let ch = build_huff(&cl)?;
                let mut lengths = vec![0u8; hlit + hdist];
                let mut i = 0;
                while i < lengths.len() {
                    let s = decode_huff(&mut br, &ch)?;
                    if s < 16 {
                        lengths[i] = s as u8;
                        i += 1;
                    } else {
                        let (val, rep) = match s {
                            16 => {
                                if i == 0 { return Err("inflate: repeat with no previous length".into()); }
                                (lengths[i - 1], 3 + br.bits(2)? as usize)
                            }
                            17 => (0u8, 3 + br.bits(3)? as usize),
                            _ => (0u8, 11 + br.bits(7)? as usize),
                        };
                        if i + rep > lengths.len() {
                            return Err("inflate: code length repeat overflow".into());
                        }
                        for _ in 0..rep {
                            lengths[i] = val;
                            i += 1;
                        }
                    }
                }
                litlen = build_huff(&lengths[..hlit])?;
                dist = build_huff(&lengths[hlit..])?;
            }
            loop {
                let sym = decode_huff(&mut br, &litlen)?;
                if sym < 256 {
                    out.push(sym as u8);
                } else if sym == 256 {
                    break;
                } else {
                    let li = (sym - 257) as usize;
                    if li >= 29 {
                        return Err("inflate: bad length symbol".into());
                    }
                    let len = LBASE[li] as usize + br.bits(LEXT[li] as u32)? as usize;
                    let ds = decode_huff(&mut br, &dist)? as usize;
                    if ds >= 30 {
                        return Err("inflate: bad distance symbol".into());
                    }
                    let d = DBASE[ds] as usize + br.bits(DEXT[ds] as u32)? as usize;
                    if d == 0 || d > out.len() {
                        return Err("inflate: distance too far back".into());
                    }
                    for _ in 0..len {
                        let b = out[out.len() - d];
                        out.push(b);
                    }
                }
            }
        } else {
            return Err("inflate: invalid block type".into());
        }
        if last == 1 {
            break;
        }
    }
    Ok(out)
}

enum Npy {
    F64(Vec<usize>, Vec<f64>),
    F32(Vec<usize>, Vec<f32>),
    I64(Vec<usize>, Vec<i64>),
    Bool(Vec<usize>, Vec<bool>),
    Str(Vec<usize>, Vec<String>),
}

impl Npy {
    fn shape(&self) -> &[usize] {
        match self {
            Npy::F64(s, _) | Npy::F32(s, _) | Npy::I64(s, _) | Npy::Bool(s, _) | Npy::Str(s, _) => s,
        }
    }
    fn as_f64(&self) -> Result<Vec<f64>, String> {
        match self {
            Npy::F64(_, v) => Ok(v.clone()),
            Npy::F32(_, v) => Ok(v.iter().map(|&x| x as f64).collect()),
            Npy::I64(_, v) => Ok(v.iter().map(|&x| x as f64).collect()),
            _ => Err("npy: not a numeric array".into()),
        }
    }
    fn as_int(&self) -> Result<i64, String> {
        match self {
            Npy::I64(_, v) if v.len() == 1 => Ok(v[0]),
            Npy::F64(_, v) if v.len() == 1 => Ok(v[0] as i64),
            Npy::F32(_, v) if v.len() == 1 => Ok(v[0] as i64),
            _ => Err("npy: expected a scalar integer".into()),
        }
    }
    fn as_bool(&self) -> Result<bool, String> {
        match self {
            Npy::Bool(_, v) if v.len() == 1 => Ok(v[0]),
            Npy::I64(_, v) if v.len() == 1 => Ok(v[0] != 0),
            _ => Err("npy: expected a scalar bool".into()),
        }
    }
    fn as_strings(&self) -> Result<Vec<String>, String> {
        match self {
            Npy::Str(_, v) => Ok(v.clone()),
            _ => Err("npy: expected a string array".into()),
        }
    }
}

fn parse_npy(b: &[u8]) -> Result<Npy, String> {
    if b.len() < 10 || &b[..6] != b"\x93NUMPY" {
        return Err("npy: bad magic".into());
    }
    let major = b[6];
    let (hlen, hstart) = if major >= 2 {
        (rd_u32(b, 8) as usize, 12)
    } else {
        (u16::from_le_bytes([b[8], b[9]]) as usize, 10)
    };
    let header = std::str::from_utf8(&b[hstart..hstart + hlen]).map_err(|_| "npy: bad header utf8")?;
    // Parse descr / fortran_order / shape with a small tolerant scanner.
    let descr = header
        .split("'descr':")
        .nth(1)
        .and_then(|s| s.split('\'').nth(1))
        .ok_or("npy: no descr")?
        .to_string();
    if header.contains("'fortran_order': True") {
        return Err("npy: fortran-order arrays are not supported".into());
    }
    let shape_str = header
        .split("'shape':")
        .nth(1)
        .and_then(|s| s.split('(').nth(1))
        .and_then(|s| s.split(')').next())
        .ok_or("npy: no shape")?;
    let mut shape: Vec<usize> = Vec::new();
    for part in shape_str.split(',') {
        let p = part.trim();
        if !p.is_empty() {
            shape.push(p.parse::<usize>().map_err(|_| "npy: bad shape")?);
        }
    }
    let data = &b[hstart + hlen..];
    let count: usize = shape.iter().product::<usize>().max(1);
    let (dtype, rest) = descr.split_at(1);
    if descr.starts_with('<') || descr.starts_with('|') || descr.starts_with('=') {
        // byte order little endian (host)
    } else if descr.starts_with('>') {
        return Err("npy: big-endian arrays are not supported".into());
    }
    let _ = dtype;
    if rest == "f8" {
        if data.len() < count * 8 {
            return Err("npy: truncated f8 data".into());
        }
        let v = (0..count).map(|i| f64::from_le_bytes(data[i * 8..i * 8 + 8].try_into().unwrap())).collect();
        Ok(Npy::F64(shape, v))
    } else if rest == "f4" {
        if data.len() < count * 4 {
            return Err("npy: truncated f4 data".into());
        }
        let v = (0..count).map(|i| f32::from_le_bytes(data[i * 4..i * 4 + 4].try_into().unwrap())).collect();
        Ok(Npy::F32(shape, v))
    } else if rest == "i8" {
        if data.len() < count * 8 {
            return Err("npy: truncated i8 data".into());
        }
        let v = (0..count).map(|i| i64::from_le_bytes(data[i * 8..i * 8 + 8].try_into().unwrap())).collect();
        Ok(Npy::I64(shape, v))
    } else if rest == "i4" {
        if data.len() < count * 4 {
            return Err("npy: truncated i4 data".into());
        }
        let v = (0..count).map(|i| i32::from_le_bytes(data[i * 4..i * 4 + 4].try_into().unwrap()) as i64).collect();
        Ok(Npy::I64(shape, v))
    } else if rest == "b1" || rest == "u1" || rest == "i1" {
        if data.len() < count {
            return Err("npy: truncated bool data".into());
        }
        let v = (0..count).map(|i| data[i] != 0).collect();
        Ok(Npy::Bool(shape, v))
    } else if let Some(n) = rest.strip_prefix('U') {
        let chars: usize = n.parse().map_err(|_| "npy: bad U dtype")?;
        let itemsz = chars * 4;
        if data.len() < count * itemsz {
            return Err("npy: truncated unicode data".into());
        }
        let mut v = Vec::with_capacity(count);
        for i in 0..count {
            let mut s = String::new();
            for c in 0..chars {
                let o = i * itemsz + c * 4;
                let cp = u32::from_le_bytes(data[o..o + 4].try_into().unwrap());
                if cp != 0 {
                    if let Some(ch) = char::from_u32(cp) {
                        s.push(ch);
                    }
                }
            }
            v.push(s);
        }
        Ok(Npy::Str(shape, v))
    } else {
        Err(format!("npy: unsupported dtype {}", descr))
    }
}

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

struct Net {
    ws: Vec<Vec<Vec<f64>>>, // L -> R matrices, each rows=din, cols=hidden
    bs: Vec<Vec<f64>>,
    wh: Vec<f64>, // (2*hidden+fg, head)
    bh: Vec<f64>,
    wo: Vec<f64>, // (head, 4)
    bo: Vec<f64>,
}

pub struct PlaceGnn {
    n_layers: usize,
    n_rel: usize,
    residual: bool,
    broadcast_global: bool,
    hidden: usize,
    head: usize,
    mnode: usize,
    mscalar: usize,
    node_idx: Vec<usize>,
    scalar_idx: Vec<usize>,
    nmu: Vec<f64>,
    nsd: Vec<f64>,
    smu: Vec<f64>,
    ssd: Vec<f64>,
    nets: Vec<Net>,
    pub source: String,
}

fn matvec(w: &[f64], x: &[f64], din: usize, dout: usize, b: &[f64]) -> Vec<f64> {
    let mut y = b.to_vec();
    for i in 0..din {
        let xi = x[i];
        if xi == 0.0 {
            continue;
        }
        let row = &w[i * dout..(i + 1) * dout];
        for j in 0..dout {
            y[j] += xi * row[j];
        }
    }
    y
}

impl PlaceGnn {
    pub fn from_bytes(buf: &[u8], source: &str) -> Result<PlaceGnn, String> {
        let entries = zip_entries(buf)?;
        let mut map: std::collections::HashMap<String, Npy> = std::collections::HashMap::new();
        for (name, data) in entries {
            let key = name.strip_suffix(".npy").unwrap_or(&name).to_string();
            map.insert(key, parse_npy(&data)?);
        }
        let get = |k: &str| -> Result<&Npy, String> {
            map.get(k).ok_or_else(|| format!("npz: missing array '{}'", k))
        };
        let node_names = get("node_names")?.as_strings()?;
        let scalar_names = get("scalar_names")?.as_strings()?;
        let mut node_idx = Vec::with_capacity(node_names.len());
        for nm in &node_names {
            match NODE_NAMES.iter().position(|x| x == nm) {
                Some(ix) => node_idx.push(ix),
                None => return Err(format!("gnn model: unknown node feature '{}'", nm)),
            }
        }
        let mut scalar_idx = Vec::with_capacity(scalar_names.len());
        for nm in &scalar_names {
            match SCALAR_NAMES.iter().position(|x| x == nm) {
                Some(ix) => scalar_idx.push(ix),
                None => return Err(format!("gnn model: unknown scalar feature '{}'", nm)),
            }
        }
        let mnode = node_names.len();
        let mscalar = scalar_names.len();
        let hidden = get("hidden")?.as_int()? as usize;
        let head = get("head")?.as_int()? as usize;
        let n_models = get("n_models")?.as_int()? as usize;
        let fg = get("n_scalar")?.as_int()? as usize;
        let n_layers = if map.contains_key("n_layers") { get("n_layers")?.as_int()? as usize } else { 2 };
        let n_rel = if map.contains_key("n_rel") { get("n_rel")?.as_int()? as usize } else { 1 };
        let residual = if map.contains_key("residual") { get("residual")?.as_bool()? } else { false };
        let broadcast_global = if map.contains_key("broadcast_global") { get("broadcast_global")?.as_bool()? } else { false };
        if n_layers < 2 {
            return Err("gnn model: n_layers must be >= 2".into());
        }
        if n_rel != 1 && n_rel != 3 {
            return Err(format!("gnn model: unsupported n_rel {}", n_rel));
        }
        let nmu = get("nmu")?.as_f64()?;
        let nsd = get("nsd")?.as_f64()?;
        let smu = get("smu")?.as_f64()?;
        let ssd = get("ssd")?.as_f64()?;
        if nmu.len() != mnode || nsd.len() != mnode || smu.len() != mscalar || ssd.len() != mscalar || mscalar != fg {
            return Err("gnn model: normalization vector size mismatch".into());
        }
        let mut nets = Vec::with_capacity(n_models);
        for s in 0..n_models {
            let mut ws = Vec::with_capacity(n_layers);
            let mut bs = Vec::with_capacity(n_layers);
            if map.contains_key(&format!("m{}_g0_W", s)) || map.contains_key(&format!("m{}_g0_W0", s)) {
                for l in 0..n_layers {
                    let mut wr = Vec::with_capacity(n_rel);
                    for r in 0..n_rel {
                        let key = if n_rel > 1 {
                            format!("m{}_g{}_W{}", s, l, r)
                        } else {
                            format!("m{}_g{}_W", s, l)
                        };
                        wr.push(get(&key)?.as_f64()?);
                    }
                    ws.push(wr);
                    bs.push(get(&format!("m{}_g{}_b", s, l))?.as_f64()?);
                }
            } else {
                if n_layers != 2 || n_rel != 1 {
                    return Err("gnn model: legacy weights are only valid for 2 layers".into());
                }
                ws.push(vec![get(&format!("m{}_W1", s))?.as_f64()?]);
                bs.push(get(&format!("m{}_b1", s))?.as_f64()?);
                ws.push(vec![get(&format!("m{}_W2", s))?.as_f64()?]);
                bs.push(get(&format!("m{}_b2", s))?.as_f64()?);
            }
            let (wh, bh, wo, bo) = if map.contains_key(&format!("m{}_Wh", s)) {
                (
                    get(&format!("m{}_Wh", s))?.as_f64()?,
                    get(&format!("m{}_bh", s))?.as_f64()?,
                    get(&format!("m{}_Wo", s))?.as_f64()?,
                    get(&format!("m{}_bo", s))?.as_f64()?,
                )
            } else {
                (
                    get(&format!("m{}_W3", s))?.as_f64()?,
                    get(&format!("m{}_b3", s))?.as_f64()?,
                    get(&format!("m{}_W4", s))?.as_f64()?,
                    get(&format!("m{}_b4", s))?.as_f64()?,
                )
            };
            nets.push(Net { ws, bs, wh, bh, wo, bo });
        }
        Ok(PlaceGnn {
            n_layers, n_rel, residual, broadcast_global, hidden, head,
            mnode, mscalar, node_idx, scalar_idx,
            nmu, nsd, smu, ssd, nets, source: source.to_string(),
        })
    }

    pub fn from_file(path: &str) -> Result<PlaceGnn, String> {
        let buf = std::fs::read(path).map_err(|e| format!("cannot read model {}: {}", path, e))?;
        PlaceGnn::from_bytes(&buf, path)
    }

    /// Load the default model: env `SCULTA_PCB_PLACE_GNN` (path, or 0/off to
    /// disable), then well-known file locations, then the embedded model.
    pub fn load_default() -> Option<PlaceGnn> {
        if let Ok(v) = std::env::var("SCULTA_PCB_PLACE_GNN") {
            let t = v.trim();
            if t.eq_ignore_ascii_case("0") || t.eq_ignore_ascii_case("off") || t.eq_ignore_ascii_case("none") {
                return None;
            }
            if !t.is_empty() {
                return match PlaceGnn::from_file(t) {
                    Ok(m) => Some(m),
                    Err(e) => {
                        eprintln!("place GNN: {}", e);
                        None
                    }
                };
            }
        }
        for p in candidate_model_paths() {
            if p.is_file() {
                if let Ok(m) = PlaceGnn::from_file(&p.to_string_lossy()) {
                    return Some(m);
                }
            }
        }
        if !DEFAULT_MODEL_BYTES.is_empty() {
            if let Ok(m) = PlaceGnn::from_bytes(DEFAULT_MODEL_BYTES, "embedded") {
                return Some(m);
            }
        }
        None
    }

    pub fn describe(&self) -> String {
        format!(
            "place GNN: {} ({} layers, {} relations, {}->{} feats, hidden {}, head {}, ensemble {}x, residual={}, broadcast_global={})",
            self.source, self.n_layers, self.n_rel, self.mnode, self.mscalar,
            self.hidden, self.head, self.nets.len(), self.residual, self.broadcast_global
        )
    }

    /// Score one candidate row (same JSON shape as place_dataset / dump rows).
    /// Returns the ensemble-averaged 4 outputs
    /// [unrouted, bad_logit, log_copper_cost, quality].
    pub fn score_row(&self, row: &Value) -> Result<[f64; 4], String> {
        let (x, adjs, s) = featurize(row, self.n_rel)?;
        let vnf = NODE_NAMES.len();
        let vsf = SCALAR_NAMES.len();
        let n = x.len() / vnf;
        let mnode = self.mnode;
        let mscalar = self.mscalar;
        // Select the model's feature columns by name (supports v1 checkpoints).
        let mut xm = vec![0.0f64; n * mnode];
        for i in 0..n {
            for f in 0..mnode {
                xm[i * mnode + f] = x[i * vnf + self.node_idx[f]];
            }
        }
        let mut sm = vec![0.0f64; mscalar];
        for f in 0..mscalar {
            sm[f] = s[self.scalar_idx[f]];
        }
        // Standardize + clip to [-5, 5] (matches place_gnn.py / place_rank.py).
        let mut xn: Vec<f64> = xm
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                let f = i % mnode;
                let z = (v - self.nmu[f]) / self.nsd[f];
                if z.is_nan() { 0.0 } else { z.clamp(-5.0, 5.0) }
            })
            .collect();
        let sn: Vec<f64> = sm
            .iter()
            .enumerate()
            .map(|(j, &v)| {
                let z = (v - self.smu[j]) / self.ssd[j];
                if z.is_nan() { 0.0 } else { z.clamp(-5.0, 5.0) }
            })
            .collect();
        let _ = vsf;
        if self.broadcast_global {
            let nf = mnode + mscalar;
            let mut xb = vec![0.0; n * nf];
            for i in 0..n {
                xb[i * nf..i * nf + mnode].copy_from_slice(&xn[i * mnode..(i + 1) * mnode]);
                xb[i * nf + mnode..(i + 1) * nf].copy_from_slice(&sn);
            }
            xn = xb;
        }
        let fin = mnode + if self.broadcast_global { mscalar } else { 0 };
        // Forward for each ensemble member.
        let mut acc = [0.0f64; 4];
        for net in &self.nets {
            let mut h = xn.clone();
            let mut din = fin;
            for l in 0..self.n_layers {
                let mut hn = vec![0.0f64; n * self.hidden];
                let zero = vec![0.0f64; self.hidden];
                for i in 0..n {
                    let mut z = net.bs[l].clone();
                    for rel in 0..self.n_rel {
                        let a = &adjs[rel];
                        let mut ahrow = vec![0.0f64; din];
                        for k in 0..n {
                            let aik = a[i * n + k];
                            if aik == 0.0 {
                                continue;
                            }
                            for j in 0..din {
                                ahrow[j] += aik * h[k * din + j];
                            }
                        }
                        let t = matvec(&net.ws[l][rel], &ahrow, din, self.hidden, &zero);
                        for j in 0..self.hidden {
                            z[j] += t[j];
                        }
                    }
                    for j in 0..self.hidden {
                        let mut v = z[j];
                        if self.residual && l > 0 {
                            v += h[i * din + j];
                        }
                        hn[i * self.hidden + j] = if v > 0.0 { v } else { 0.0 };
                    }
                }
                h = hn;
                din = self.hidden;
            }
            // Masked mean + max pooling (mask is all ones for real nodes).
            let mut meanp = vec![0.0f64; self.hidden];
            let mut maxp = vec![f64::NEG_INFINITY; self.hidden];
            for i in 0..n {
                for j in 0..self.hidden {
                    let v = h[i * self.hidden + j];
                    meanp[j] += v;
                    if v > maxp[j] {
                        maxp[j] = v;
                    }
                }
            }
            for j in 0..self.hidden {
                meanp[j] /= n as f64;
                if !maxp[j].is_finite() {
                    maxp[j] = -1e9;
                }
            }
            let mut m = Vec::with_capacity(2 * self.hidden + mscalar);
            m.extend_from_slice(&meanp);
            m.extend_from_slice(&maxp);
            m.extend_from_slice(&sn);
            let hh_pre = matvec(&net.wh, &m, m.len(), self.head, &net.bh);
            let hh: Vec<f64> = hh_pre.iter().map(|&v| if v > 0.0 { v } else { 0.0 }).collect();
            let out = matvec(&net.wo, &hh, self.head, 4, &net.bo);
            for j in 0..4 {
                acc[j] += out[j];
            }
        }
        for v in acc.iter_mut() {
            *v /= self.nets.len().max(1) as f64;
        }
        Ok(acc)
    }
}

fn candidate_model_paths() -> Vec<std::path::PathBuf> {
    let mut v = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let exe = exe.canonicalize().unwrap_or(exe);
        if let Some(dir) = exe.parent() {
            v.push(dir.join("libs").join("place_gnn.npz"));
            v.push(dir.join("place_gnn.npz"));
            if let Some(parent) = dir.parent() {
                v.push(parent.join("share").join("sculta-pcb").join("place_gnn.npz"));
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        v.push(std::path::PathBuf::from(&home).join(".local/share/sculta-pcb/place_gnn.npz"));
    }
    v.push(std::path::PathBuf::from("data/place_gnn.npz"));
    v.push(std::path::PathBuf::from("place_gnn.npz"));
    v
}

const DEFAULT_MODEL_BYTES: &[u8] = include_bytes!("../data/place_gnn.npz");

// ---------------------------------------------------------------------------
// Featurization (mirrors tools/place_gnn.py)
// ---------------------------------------------------------------------------

fn jf(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(|x| x.as_f64()).unwrap_or(0.0)
}
fn jf_opt(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(|x| x.as_f64())
}
fn log1p_pos(x: f64) -> f64 {
    (1.0 + x.max(0.0)).ln()
}

fn ref_semantics(nd: &Value) -> (f64, f64) {
    let r = nd
        .get("ref")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let conn = ["J", "P", "H", "USB", "CONN", "HD", "RJ", "SW", "TP", "MH", "HOLE", "CN", "FID"]
        .iter()
        .any(|p| r.starts_with(p));
    let disc = ["D", "Q", "L", "LED", "Y", "FB"].iter().any(|p| r.starts_with(p));
    (if conn { 1.0 } else { 0.0 }, if disc { 1.0 } else { 0.0 })
}

/// Returns (node features row-major N*46, adjacency relations R x (N*N), scalars 41).
pub fn featurize(row: &Value, n_rel: usize) -> Result<(Vec<f64>, Vec<Vec<f64>>, Vec<f64>), String> {
    let nodes = row.get("nodes").and_then(|x| x.as_array()).ok_or("row has no nodes")?;
    let nets = row.get("nets").and_then(|x| x.as_array()).ok_or("row has no nets")?;
    let feat = row.get("feat").ok_or("row has no feat")?;
    let n = nodes.len();
    if n == 0 {
        return Err("empty nodes".into());
    }
    let region = row.get("region").and_then(|x| x.as_array());
    let rw = region
        .and_then(|r| r.first().and_then(|v| v.as_f64()))
        .or_else(|| jf_opt(row, "board_w"))
        .unwrap_or(20.0)
        .max(1e-6);
    let rh = region
        .and_then(|r| r.get(1).and_then(|v| v.as_f64()))
        .or_else(|| jf_opt(row, "board_h"))
        .unwrap_or(15.0)
        .max(1e-6);
    let area = (rw * rh).max(1e-6);
    let sq = area.sqrt();

    // node geometry
    let mut boxes: Vec<[f64; 4]> = Vec::with_capacity(n);
    let mut centers: Vec<(f64, f64)> = Vec::with_capacity(n);
    for nd in nodes {
        let bb = nd.get("bbox").and_then(|x| x.as_array());
        let b = if let Some(bb) = bb {
            [
                bb.first().and_then(|v| v.as_f64()).unwrap_or(0.0),
                bb.get(1).and_then(|v| v.as_f64()).unwrap_or(0.0),
                bb.get(2).and_then(|v| v.as_f64()).unwrap_or(0.0),
                bb.get(3).and_then(|v| v.as_f64()).unwrap_or(0.0),
            ]
        } else {
            [0.0, 0.0, 0.0, 0.0]
        };
        boxes.push(b);
        centers.push((0.5 * (b[0] + b[1]), 0.5 * (b[2] + b[3])));
    }

    // unique part lists per net (only nets with >=2 parts participate)
    let mut multi_nets: Vec<(Vec<usize>, [f64; 4])> = Vec::new();
    for net in nets {
        let arr = match net.as_array() {
            Some(a) => a,
            None => continue,
        };
        let mut uniq: Vec<usize> = arr
            .iter()
            .filter_map(|v| v.as_i64())
            .filter(|&i| i >= 0 && (i as usize) < n)
            .map(|i| i as usize)
            .collect();
        uniq.sort_unstable();
        uniq.dedup();
        if uniq.len() < 2 {
            continue;
        }
        let mut xmin = f64::INFINITY;
        let mut xmax = f64::NEG_INFINITY;
        let mut ymin = f64::INFINITY;
        let mut ymax = f64::NEG_INFINITY;
        for &i in &uniq {
            let (cx, cy) = centers[i];
            xmin = xmin.min(cx);
            xmax = xmax.max(cx);
            ymin = ymin.min(cy);
            ymax = ymax.max(cy);
        }
        multi_nets.push((uniq, [xmin, xmax, ymin, ymax]));
    }

    let mut deg = vec![0.0f64; n];
    let mut deg_w = vec![0.0f64; n];
    let mut net_span_sum = vec![0.0f64; n];
    let mut net_span_max = vec![0.0f64; n];
    let mut multi_net_cnt = vec![0.0f64; n];
    let mut net_bbox_sum = vec![0.0f64; n];
    let mut net_contend_sum = vec![0.0f64; n];
    for (uniq, nb) in &multi_nets {
        let k = uniq.len();
        let span = ((nb[1] - nb[0]) + (nb[3] - nb[2])) / sq;
        let w = 1.0 / (k as f64 - 1.0);
        let nb_area = (nb[1] - nb[0]).max(0.0) * (nb[3] - nb[2]).max(0.0) / area;
        for &i in uniq {
            deg[i] += 1.0;
            deg_w[i] += w;
            net_span_sum[i] += span;
            if span > net_span_max[i] {
                net_span_max[i] = span;
            }
            net_bbox_sum[i] += nb_area;
            if k >= 3 {
                multi_net_cnt[i] += 1.0;
            }
        }
    }
    for a in 0..multi_nets.len() {
        let ba = multi_nets[a].1;
        for b in (a + 1)..multi_nets.len() {
            let bb = multi_nets[b].1;
            let ox = (ba[1].min(bb[1]) - ba[0].max(bb[0])).max(0.0);
            let oy = (ba[3].min(bb[3]) - ba[2].max(bb[2])).max(0.0);
            let ov = ox * oy / area;
            if ov > 0.0 {
                for &i in &multi_nets[a].0 {
                    net_contend_sum[i] += ov;
                }
                for &i in &multi_nets[b].0 {
                    net_contend_sum[i] += ov;
                }
            }
        }
    }
    let mut prox_05 = vec![0.0f64; n];
    let mut prox_1 = vec![0.0f64; n];
    let mut prox_2 = vec![0.0f64; n];
    for i in 0..n {
        for j in (i + 1)..n {
            let a = boxes[i];
            let b = boxes[j];
            let gx = (a[0] - b[1]).max(b[0] - a[1]).max(0.0);
            let gy = (a[2] - b[3]).max(b[2] - a[3]).max(0.0);
            let gap = gx.max(gy);
            if gap < 0.5 {
                prox_05[i] += 1.0;
                prox_05[j] += 1.0;
            }
            if gap < 1.0 {
                prox_1[i] += 1.0;
                prox_1[j] += 1.0;
            }
            if gap < 2.0 {
                prox_2[i] += 1.0;
                prox_2[j] += 1.0;
            }
        }
    }

    let nf = NODE_NAMES.len();
    let mut x = vec![0.0f64; n * nf];
    let dmin = ((n as f64) - 1.0).max(1.0);
    for (i, nd) in nodes.iter().enumerate() {
        let px = jf(nd, "x");
        let py = jf(nd, "y");
        let rot = jf(nd, "rot");
        let w = jf(nd, "w");
        let h = jf(nd, "h");
        let cuw = jf(nd, "cu_w");
        let cuh = jf(nd, "cu_h");
        let bb = boxes[i];
        let bcx = 0.5 * (bb[0] + bb[1]);
        let bcy = 0.5 * (bb[2] + bb[3]);
        let bw = (bb[1] - bb[0]).max(0.0);
        let bh = (bb[3] - bb[2]).max(0.0);
        let rad = rot.to_radians();
        let npads = jf(nd, "npads");
        let is_ic = nd.get("ic").and_then(|v| v.as_bool()).unwrap_or(false);
        let is_fixed = nd.get("fixed").and_then(|v| v.as_bool()).unwrap_or(false);
        let (is_conn, is_disc) = ref_semantics(nd);
        let bbox_area = bw * bh;
        let min_pad_gap = jf_opt(nd, "min_pad_gap").unwrap_or(3.0);
        let vals = [
            px / rw,
            py / rh,
            (px / rw - 0.5).abs(),
            (py / rh - 0.5).abs(),
            rad.sin(),
            rad.cos(),
            w / rw,
            h / rh,
            cuw / rw,
            cuh / rh,
            bcx / rw,
            bcy / rh,
            bw / rw,
            bh / rh,
            if is_ic { 1.0 } else { 0.0 },
            (npads / 16.0).min(1.0),
            if npads <= 2.0 { 1.0 } else { 0.0 },
            (deg[i] / (n as f64 - 1.0).max(1.0)).min(1.0),
            (jf(nd, "min_cu_gap") / 3.0).min(1.0),
            (jf(nd, "nearest_ic_gap") / 3.0).min(1.0),
            (jf(nd, "foreign_pads_1mm") / 8.0).min(1.0),
            jf(nd, "ray_blocked_short_frac"),
            jf(nd, "ray_blocked_long_frac"),
            (net_span_sum[i] / 4.0).min(1.0),
            net_span_max[i].min(1.0),
            (deg_w[i] / 6.0).min(1.0),
            prox_1[i] / dmin,
            prox_2[i] / dmin,
            if is_fixed { 1.0 } else { 0.0 },
            is_conn,
            is_disc,
            (bbox_area / area).min(1.0),
            (w / sq).min(2.0) / 2.0,
            (h / sq).min(2.0) / 2.0,
            (0.5 * ((bw + 0.1) / (bh + 0.1)).ln()).tanh(),
            (bcx.min(rw - bcx).min(bcy).min(rh - bcy).max(0.0) / rw.min(rh)).min(1.0),
            (npads / bbox_area.max(0.5) / 4.0).min(1.0),
            prox_05[i] / dmin,
            (multi_net_cnt[i] / deg[i].max(1.0)).min(1.0),
            (net_bbox_sum[i] / 4.0).min(1.0),
            (net_contend_sum[i] / 4.0).min(1.0),
            (min_pad_gap / 3.0).min(1.0),
            (jf(nd, "foreign_pads_2mm") / 16.0).min(1.0),
            (jf(nd, "cong_at_part") / 4.0).min(1.0),
            (jf(nd, "cong_escape") / 4.0).min(1.0),
            (jf(nd, "net_path_cong") / 4.0).min(1.0),
        ];
        x[i * nf..(i + 1) * nf].copy_from_slice(&vals);
    }

    // Adjacency relations.
    if n_rel <= 1 {
        let mut a = vec![0.0f64; n * n];
        for (uniq, _) in &multi_nets {
            let k = uniq.len();
            let w = 1.0 / (k as f64 - 1.0);
            for &u in uniq {
                for &v in uniq {
                    if u != v {
                        a[u * n + v] += w;
                    }
                }
            }
        }
        for i in 0..n {
            for j in (i + 1)..n {
                let ba = boxes[i];
                let bb = boxes[j];
                let gx = (ba[0] - bb[1]).max(bb[0] - ba[1]).max(0.0);
                let gy = (ba[2] - bb[3]).max(bb[2] - ba[3]).max(0.0);
                let gap = gx.max(gy);
                if gap < 2.0 {
                    let w = 0.35 * (1.0 - gap / 2.0);
                    a[i * n + j] += w;
                    a[j * n + i] += w;
                }
            }
        }
        for v in a.iter_mut() {
            *v = v.clamp(0.0, 10.0);
        }
        for i in 0..n {
            a[i * n + i] += 1.0;
        }
        let mut inv_deg = vec![0.0f64; n];
        for i in 0..n {
            let mut d = 0.0;
            for j in 0..n {
                d += a[i * n + j];
            }
            inv_deg[i] = 1.0 / d.max(1e-9).sqrt();
        }
        for i in 0..n {
            for j in 0..n {
                a[i * n + j] *= inv_deg[i] * inv_deg[j];
            }
        }
        return Ok((x, vec![a], scalar_features(row, feat, nodes, &multi_nets, &boxes, &fanouts_of(&multi_nets), rw, rh, area, sq, n)));
    }
    let mut mats = vec![vec![0.0f64; n * n]; 3];
    for (uniq, _) in &multi_nets {
        let k = uniq.len();
        let w = 1.0 / (k as f64 - 1.0);
        for &u in uniq {
            for &v in uniq {
                if u != v {
                    mats[0][u * n + v] += w;
                }
            }
        }
    }
    for i in 0..n {
        for j in (i + 1)..n {
            let ba = boxes[i];
            let bb = boxes[j];
            let gx = (ba[0] - bb[1]).max(bb[0] - ba[1]).max(0.0);
            let gy = (ba[2] - bb[3]).max(bb[2] - ba[3]).max(0.0);
            let gap = gx.max(gy);
            if gap < 1.0 {
                let w = 1.0 - gap;
                mats[1][i * n + j] += w;
                mats[1][j * n + i] += w;
            } else if gap < 2.0 {
                let w = 0.5 * (2.0 - gap);
                mats[2][i * n + j] += w;
                mats[2][j * n + i] += w;
            }
        }
    }
    for a in mats.iter_mut() {
        for v in a.iter_mut() {
            *v = v.clamp(0.0, 10.0);
        }
        for i in 0..n {
            a[i * n + i] += 1.0;
        }
        let mut inv_deg = vec![0.0f64; n];
        for i in 0..n {
            let mut d = 0.0;
            for j in 0..n {
                d += a[i * n + j];
            }
            inv_deg[i] = 1.0 / d.max(1e-9).sqrt();
        }
        for i in 0..n {
            for j in 0..n {
                a[i * n + j] *= inv_deg[i] * inv_deg[j];
            }
        }
    }
    let fanouts = fanouts_of(&multi_nets);
    let sc = scalar_features(row, feat, nodes, &multi_nets, &boxes, &fanouts, rw, rh, area, sq, n);
    Ok((x, mats, sc))
}

fn fanouts_of(multi_nets: &[(Vec<usize>, [f64; 4])]) -> Vec<f64> {
    let f: Vec<f64> = multi_nets.iter().map(|(u, _)| u.len() as f64).collect();
    if f.is_empty() { vec![2.0] } else { f }
}

#[allow(clippy::too_many_arguments)]
fn scalar_features(
    row: &Value, feat: &Value, nodes: &[Value], multi_nets: &[(Vec<usize>, [f64; 4])],
    boxes: &[[f64; 4]], fanouts: &[f64], rw: f64, rh: f64, area: f64, sq: f64, n: usize,
) -> Vec<f64> {
    let nets = row.get("nets").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0);
    let nn = (nets as f64).max(1.0);
    let nf64 = n as f64;
    let hpwl = jf(row, "hpwl");
    let cross = jf(row, "cross");
    let attract = jf(row, "attract");
    let edge = jf(row, "edge");
    let overlap = jf(row, "overlap");
    let pads_total: f64 = nodes.iter().map(|nd| jf(nd, "npads")).sum();
    let multi_cnt = multi_nets.iter().filter(|(u, _)| u.len() >= 3).count() as f64;
    let mut fixed_nets = 0usize;
    for (uniq, _) in multi_nets {
        if uniq.iter().any(|&i| nodes[i].get("fixed").and_then(|v| v.as_bool()).unwrap_or(false)) {
            fixed_nets += 1;
        }
    }
    let mut bbox_ov = 0.0f64;
    for i in 0..n {
        let a = boxes[i];
        for j in (i + 1)..n {
            let b = boxes[j];
            let ox = (a[1].min(b[1]) - a[0].max(b[0])).max(0.0);
            let oy = (a[3].min(b[3]) - a[2].max(b[2])).max(0.0);
            bbox_ov += ox * oy;
        }
    }
    let mean_fan = fanouts.iter().sum::<f64>() / fanouts.len().max(1) as f64;
    let max_fan = fanouts.iter().cloned().fold(0.0f64, f64::max);
    let min_part_gap = jf_opt(feat, "min_part_gap").unwrap_or(3.0);
    vec![
        hpwl / sq,
        cross / nn,
        attract / sq,
        edge / sq,
        log1p_pos(overlap / area),
        jf(feat, "bbox_util"),
        jf(feat, "cu_util"),
        jf(feat, "ic_cu_close") / nf64,
        log1p_pos(jf(feat, "ic_cu_gap_pen")),
        log1p_pos(jf(feat, "ic_ring_pen")),
        jf(feat, "pad_close_1mm") / nf64,
        jf(feat, "pad_close_06mm") / nf64,
        jf(feat, "pad_cell_max") / 8.0,
        jf(feat, "pad_cell_occupied") / nf64,
        jf(feat, "pad_cell_p90") / 8.0,
        jf(feat, "ic_pin_foreign") / nf64,
        jf(feat, "ray_blocked_short_frac"),
        jf(feat, "ray_blocked_long_frac"),
        log1p_pos(jf(feat, "net_box_overlap") / area),
        jf(feat, "net_box_area") / area,
        jf(feat, "mst_len") / sq,
        jf(feat, "cong_max") / 8.0,
        jf(feat, "cong_p95") / 8.0,
        jf(feat, "cong_mean") / 2.0,
        log1p_pos(jf(feat, "cong_overflow2")),
        log1p_pos(jf(feat, "cong_overflow3")),
        log1p_pos(jf(feat, "cong_overflow4")),
        log1p_pos(jf(feat, "cong_sq")) / 10.0,
        (0.5 * (rw / rh).ln()).tanh(),
        log1p_pos(nf64 * 100.0 / area),
        log1p_pos(pads_total * 10.0 / area),
        log1p_pos(nets as f64 * 10.0 / area),
        mean_fan / nf64,
        max_fan / nf64,
        multi_cnt / fanouts.len().max(1) as f64,
        log1p_pos(bbox_ov / area),
        jf(feat, "cong_over1_frac"),
        jf(feat, "cong_over2_frac"),
        jf(feat, "cong_p99") / 8.0,
        (min_part_gap / 3.0).min(1.0),
        fixed_nets as f64 / fanouts.len().max(1) as f64,
    ]
}

/// Rank rows by GNN quality (ascending = better). Returns per-row
/// [unrouted, bad_logit, log_copper_cost, quality].
pub fn rank_rows(model: &PlaceGnn, rows: &[Value]) -> Result<Vec<[f64; 4]>, String> {
    rows.iter().map(|r| model.score_row(r)).collect()
}

pub fn sigmoid(z: f64) -> f64 {
    1.0 / (1.0 + (-z.clamp(-30.0, 30.0)).exp())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inflate_stored_and_fixed() {
        // zlib.compress(b"hello hello hello") raw deflate excluding 2-byte header/4-byte adler? Build raw deflate manually.
        // Fixed-Huffman block for "abcabcabc" encoded by hand is cumbersome; test stored block here
        // and rely on integration parity test for dynamic Huffman.
        let raw = [0x01u8, 0x05, 0x00, 0xfa, 0xff, b'h', b'e', b'l', b'l', b'o'];
        assert_eq!(inflate_raw(&raw, 5).unwrap(), b"hello");
    }
}
