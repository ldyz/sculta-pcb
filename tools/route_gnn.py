#!/usr/bin/env python3
"""Net-level GNN for autoroute net ordering (prototype).

Input: route attempt logs produced by autoroute.rs (SCULTA_PCB_ROUTE_LOG) plus
the placement dataset rows and candidate .spipe files. Each layout is a graph
over nets; node features come from net geometry/congestion and edges connect
nets sharing a part or overlapping spatial bboxes. The GNN scores each net's
difficulty (failure risk); sorting descending gives a net priority order that
can be passed to the router via SCULTA_PCB_ROUTE_PRIORITY.

Subcommands:
  stats   inspect log/layout feature coverage
  train   pairwise training (failed nets > routed nets within attempts)
  rank    print the model priority order for one layout
  eval    offline pairwise accuracy on a split
"""
import argparse, json, math, os, random, sys
import numpy as np

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WORK_ROOTS = [
    "/tmp/sculta_kicad_ds_v1", "/tmp/sculta_kicad_ds_v2",
    "/tmp/sculta_kicad_r2", "/tmp/sculta_kicad_r3", "/tmp/sculta_kicad_ds",
]

NET_FEATS = [
    "n_parts", "n_pins", "pins_mean", "pins_max",
    "n_ic", "frac_ic", "n_fixed", "frac_fixed",
    "hpwl_center", "bbox_w", "bbox_h", "bbox_diag",
    "bbox_area_rel", "bbox_perim_over_parts",
    "span_x_rel", "span_y_rel", "center_dx_rel", "center_dy_rel", "center_dist_rel",
    "npads_sum", "npads_mean", "npads_max",
    "node_w_mean", "node_h_mean", "node_wh_sum_rel", "cu_area_sum_rel",
    "min_cu_gap_min", "min_cu_gap_mean", "nearest_ic_gap_mean", "nearest_ic_gap_min",
    "foreign_pads_max", "foreign_pads_mean",
    "ray_short_mean", "ray_short_max", "ray_long_mean", "ray_long_max",
    "part_degree_mean", "part_degree_max",
    "overlap_cnt", "overlap_sum", "overlap_max", "overlap_cnt_norm",
    "iou_sum", "iou_max", "center_nearest_other_rel",
    "hpwl_rank_frac", "hpwl_over_mst", "pin_density_rel",
]

BOARD_FEATS = [
    "log_board_area", "log_n_parts", "log_n_nets",
    "cu_util", "bbox_util",
    "cong_mean", "cong_max", "cong_p95",
    "cong_overflow2_rel", "cong_overflow3_rel", "cong_overflow4_rel",
    "mst_len_rel", "net_box_overlap", "net_box_area_rel",
    "pad_cell_p90", "ic_pin_foreign_rel",
    "ray_blocked_short_frac", "ray_blocked_long_frac",
    "log_pad_close_1mm", "log_pad_close_06mm",
]
ALL_FEATS = NET_FEATS + BOARD_FEATS


def find_spipe(bid, tag):
    for r in WORK_ROOTS:
        p = f"{r}/{bid}/{tag}/cand.spipe"
        if os.path.exists(p):
            return p
    return None


def parse_spipe(path):
    parts, nets = [], []
    for line in open(path):
        if line.startswith("part "):
            parts.append(line.split()[1])
        elif line.startswith("net "):
            rest = line[4:].strip()
            if ":" not in rest:
                continue
            name, pinstr = rest.split(":", 1)
            name = name.strip()
            pins = [p.strip() for p in pinstr.split(",") if p.strip()]
            nets.append((name, pins))
    return parts, nets


def extract_layout(row, spipe_path):
    nodes = row.get("nodes") or []
    feat = row.get("feat") or {}
    bw = float(row.get("board_w") or 1.0)
    bh = float(row.get("board_h") or 1.0)
    area = max(bw * bh, 1e-6)
    parts, sp_nets = parse_spipe(spipe_path)
    ref_idx = {n.get("ref"): i for i, n in enumerate(nodes)}
    n_nodes = len(nodes)
    centers = np.zeros((n_nodes, 2))
    bbs = np.zeros((n_nodes, 4))
    for i, nd in enumerate(nodes):
        bb = nd.get("bbox") or [nd.get("x", 0), nd.get("x", 0), nd.get("y", 0), nd.get("y", 0)]
        bbs[i] = bb
        centers[i] = [(bb[0] + bb[1]) * 0.5, (bb[2] + bb[3]) * 0.5]

    # node -> nets membership (for degree and share-part edges)
    net_names, net_node_sets, net_pin_total, net_pin_per_node = [], [], [], []
    node_nets = [set() for _ in range(n_nodes)]
    for name, pins in sp_nets:
        cnt = {}
        for p in pins:
            ref = p.split(".", 1)[0]
            j = ref_idx.get(ref)
            if j is None:
                continue
            cnt[j] = cnt.get(j, 0) + 1
        idxs = sorted(cnt.keys())
        if not idxs:
            continue
        net_names.append(name)
        net_node_sets.append(idxs)
        net_pin_total.append(len(pins))
        net_pin_per_node.append(cnt)
        for j in idxs:
            node_nets[j].add(len(net_names) - 1)
    n_nets = len(net_names)
    node_deg = np.array([max(1, len(s)) for s in node_nets], dtype=np.float64)

    # per-net bbox / centers
    nb = np.zeros((n_nets, 4))  # minx, maxx, miny, maxy
    nc = np.zeros((n_nets, 2))
    hpwl_c = np.zeros(n_nets)
    hpwl_e = np.zeros(n_nets)
    for k, idxs in enumerate(net_node_sets):
        c = centers[idxs]
        xmin, xmax = c[:, 0].min(), c[:, 0].max()
        ymin, ymax = c[:, 1].min(), c[:, 1].max()
        hpwl_c[k] = (xmax - xmin) + (ymax - ymin)
        nc[k] = [(xmin + xmax) * 0.5, (ymin + ymax) * 0.5]
        bb = bbs[idxs]
        bxmin, bxmax = bb[:, 0].min(), bb[:, 1].max()
        bymin, bymax = bb[:, 2].min(), bb[:, 3].max()
        nb[k] = [bxmin, bxmax, bymin, bymax]
        hpwl_e[k] = (bxmax - bxmin) + (bymax - bymin)

    # spatial overlap with other nets (uses net bbox extents)
    nba = np.maximum(0.0, nb[:, 1] - nb[:, 0]) * np.maximum(0.0, nb[:, 3] - nb[:, 2])
    ov_mat = np.zeros((n_nets, n_nets))
    for i in range(n_nets):
        x0 = np.maximum(nb[i, 0], nb[:, 0]); x1 = np.minimum(nb[i, 1], nb[:, 1])
        y0 = np.maximum(nb[i, 2], nb[:, 2]); y1 = np.minimum(nb[i, 3], nb[:, 3])
        ov_arr = np.maximum(0.0, x1 - x0) * np.maximum(0.0, y1 - y0)
        ov_mat[i] = ov_arr
    np.fill_diagonal(ov_mat, 0.0)
    denom_ov = np.maximum(1e-9, nba[:, None] + nba[None, :] - ov_mat)
    iou_mat = ov_mat / denom_ov
    np.fill_diagonal(iou_mat, 0.0)
    cdist = np.sqrt(((nc[:, None, :] - nc[None, :, :]) ** 2).sum(axis=2))
    np.fill_diagonal(cdist, np.inf)
    nearest_other = cdist.min(axis=1) if n_nets > 1 else np.zeros(n_nets)

    hpwl_max = max(1e-9, hpwl_c.max()) if n_nets else 1.0
    hpwl_rank = hpwl_c / hpwl_max
    mst = max(1e-9, float(feat.get("mst_len") or 0.0))

    X = np.zeros((n_nets, len(ALL_FEATS)), dtype=np.float64)
    for k, idxs in enumerate(net_node_sets):
        nd = [nodes[j] for j in idxs]
        cnt = net_pin_per_node[k]
        pins_vals = np.array([cnt[j] for j in idxs], dtype=np.float64)
        ic_vals = np.array([1.0 if nodes[j].get("ic") else 0.0 for j in idxs])
        fx_vals = np.array([1.0 if nodes[j].get("fixed") else 0.0 for j in idxs])
        w_vals = np.array([float(nodes[j].get("w") or 0.0) for j in idxs])
        h_vals = np.array([float(nodes[j].get("h") or 0.0) for j in idxs])
        cu_wh = np.array([float(nodes[j].get("cu_w") or 0.0) * float(nodes[j].get("cu_h") or 0.0) for j in idxs])
        mcg = np.array([float(nodes[j].get("min_cu_gap") or 0.0) for j in idxs])
        nig = np.array([float(nodes[j].get("nearest_ic_gap") or 0.0) for j in idxs])
        fpad = np.array([float(nodes[j].get("foreign_pads_1mm") or 0.0) for j in idxs])
        rs = np.array([float(nodes[j].get("ray_blocked_short_frac") or 0.0) for j in idxs])
        rl = np.array([float(nodes[j].get("ray_blocked_long_frac") or 0.0) for j in idxs])
        deg = np.array([node_deg[j] for j in idxs])
        bb_w = max(0.0, nb[k, 1] - nb[k, 0]); bb_h = max(0.0, nb[k, 3] - nb[k, 2])
        bb_a = bb_w * bb_h
        cx = (nc[k, 0] - bw * 0.5) / max(bw, 1e-6)
        cy = (nc[k, 1] - bh * 0.5) / max(bh, 1e-6)
        cdist_rel = math.hypot(nc[k, 0] - bw * 0.5, nc[k, 1] - bh * 0.5) / math.sqrt(area)
        ov_row = ov_mat[k]
        cnt_ov = float((ov_row > 1e-9).sum())
        f = [
            len(idxs), net_pin_total[k], float(pins_vals.mean()), float(pins_vals.max()),
            float(ic_vals.sum()), float(ic_vals.mean()), float(fx_vals.sum()), float(fx_vals.mean()),
            hpwl_c[k], bb_w, bb_h, math.hypot(bb_w, bb_h),
            bb_a / area, (bb_w + bb_h) / max(1, len(idxs)),
            bb_w / max(bw, 1e-6), bb_h / max(bh, 1e-6), cx, cy, cdist_rel,
            float(np.array([float(nodes[j].get("npads") or 0.0) for j in idxs]).sum()),
            float(np.array([float(nodes[j].get("npads") or 0.0) for j in idxs]).mean()),
            float(np.array([float(nodes[j].get("npads") or 0.0) for j in idxs]).max()),
            float(w_vals.mean()), float(h_vals.mean()),
            float((w_vals * h_vals).sum()) / area, float(cu_wh.sum()) / area,
            float(mcg.min()), float(mcg.mean()), float(nig.mean()), float(nig.min()),
            float(fpad.max()), float(fpad.mean()),
            float(rs.mean()), float(rs.max()), float(rl.mean()), float(rl.max()),
            float(deg.mean()), float(deg.max()),
            cnt_ov, float(ov_row.sum()) / area, float(ov_row.max()) / max(1e-9, bb_a),
            cnt_ov / max(1, n_nets - 1),
            float(iou_mat[k].sum()), float(iou_mat[k].max()),
            float(nearest_other[k]) / math.sqrt(area),
            float(hpwl_rank[k]), float(hpwl_c[k]) / mst,
            net_pin_total[k] / max(1e-9, bb_a),
        ]
        X[k, :len(f)] = f

    area_sqrt = math.sqrt(area)
    npart = max(1, len(parts)); nn = max(1, n_nets)
    g = [
        math.log(max(area, 1e-6)), math.log1p(npart), math.log1p(nn),
        float(feat.get("cu_util") or 0.0), float(feat.get("bbox_util") or 0.0),
        float(feat.get("cong_mean") or 0.0), float(feat.get("cong_max") or 0.0), float(feat.get("cong_p95") or 0.0),
        float(feat.get("cong_overflow2") or 0.0) / nn, float(feat.get("cong_overflow3") or 0.0) / nn,
        float(feat.get("cong_overflow4") or 0.0) / nn,
        mst / max(1e-9, area_sqrt), float(feat.get("net_box_overlap") or 0.0),
        float(feat.get("net_box_area") or 0.0) / area,
        float(feat.get("pad_cell_p90") or 0.0), float(feat.get("ic_pin_foreign") or 0.0) / nn,
        float(feat.get("ray_blocked_short_frac") or 0.0), float(feat.get("ray_blocked_long_frac") or 0.0),
        math.log1p(max(0.0, float(feat.get("pad_close_1mm") or 0.0))),
        math.log1p(max(0.0, float(feat.get("pad_close_06mm") or 0.0))),
    ]
    X[:, len(NET_FEATS):] = np.array(g, dtype=np.float64)[None, :]

    # adjacency: shared parts + spatial bbox overlap
    raw = np.zeros((n_nets, n_nets), dtype=np.float64)
    for ns in range(n_nodes):
        lst = sorted(node_nets[ns])
        if len(lst) < 2:
            continue
        w = 1.0 / max(1, len(lst) - 1)
        for a in range(len(lst)):
            ia = lst[a]
            for b in range(a + 1, len(lst)):
                ib = lst[b]
                raw[ia, ib] += w
                raw[ib, ia] += w
    ov_pos = np.where(ov_mat > 1e-9, 0.5 * np.clip(iou_mat, 0.0, 1.0), 0.0)
    raw += ov_pos
    A = raw + np.eye(n_nets)
    deg = A.sum(axis=1)
    inv = 1.0 / np.sqrt(np.maximum(deg, 1e-9))
    Ahat = inv[:, None] * A * inv[None, :]
    return {
        "net_names": net_names,
        "net_pins": net_pin_total,
        "X": X.astype(np.float32),
        "Ahat": Ahat.astype(np.float32),
        "raw_A": raw.astype(np.float32),
    }


# ---------------- model (torch) ----------------
def torch_mod():
    import torch
    return torch


class NetGCN:
    def __init__(self, in_dim, hidden=64, layers=2, dropout=0.1, out_dim=1):
        import torch.nn as nn
        self.in_dim, self.hidden, self.layers, self.dropout = in_dim, hidden, layers, dropout
        self.out_dim = out_dim

    def build(self):
        torch = torch_mod(); nn = torch.nn
        class M(nn.Module):
            def __init__(self, in_dim, hidden, layers, dropout, out_dim):
                super().__init__()
                self.layers = layers; self.dropout = dropout
                self.ws = nn.ModuleList()
                d = in_dim
                for _ in range(layers):
                    self.ws.append(nn.Linear(d, hidden))
                    d = hidden
                self.head = nn.Linear(hidden, out_dim)
                for p in self.parameters():
                    if p.dim() > 1:
                        nn.init.xavier_uniform_(p)
            def forward(self, x, a):
                h = x
                for i in range(self.layers):
                    h = a @ h
                    h = self.ws[i](h)
                    h = torch.relu(h)
                    if self.dropout > 0:
                        h = torch.nn.functional.dropout(h, p=self.dropout, training=self.training)
                return self.head(h).squeeze(-1)
        return M(self.in_dim, self.hidden, self.layers, self.dropout, self.out_dim)


def load_layouts(logs_path, dataset_path, verbose=True):
    rows = [json.loads(l) for l in open(dataset_path) if l.strip()]
    row_by_tag = {f"{r['board_id']}_{r['tag']}": r for r in rows}
    logs_by_tag = {}
    for line in open(logs_path):
        if not line.strip():
            continue
        x = json.loads(line)
        if x.get("result"):
            continue
        logs_by_tag.setdefault(x["tag"], []).append(x)
    layouts = []
    missing = []
    for tag, attempts in sorted(logs_by_tag.items()):
        row = row_by_tag.get(tag)
        if row is None:
            missing.append((tag, "no row")); continue
        sp = find_spipe(row["board_id"], row["tag"])
        if not sp:
            missing.append((tag, "no spipe")); continue
        lay = extract_layout(row, sp)
        name_to_idx = {n: i for i, n in enumerate(lay["net_names"])}
        # verify log coverage
        unknown = set()
        prepared = []
        for a in attempts:
            order = a.get("order") or []
            failed = set(a.get("failed") or [])
            if not failed or len(order) == 0:
                continue
            idxs = [name_to_idx.get(n) for n in order]
            if any(i is None for i in idxs):
                unknown.update(n for n, i in zip(order, idxs) if i is None)
                continue
            f_idx = np.array([i for n, i in zip(order, idxs) if n in failed], dtype=np.int64)
            # routed = order nets not failed
            r_idx = np.array([i for n, i in zip(order, idxs) if n not in failed], dtype=np.int64)
            if len(f_idx) == 0 or len(r_idx) == 0:
                continue
            prepared.append({"failed": f_idx, "routed": r_idx,
                             "attempt": a.get("attempt"), "kind": a.get("kind")})
        lay["tag"] = tag
        lay["row"] = row
        lay["repo"] = row.get("repo") or row.get("board_id")
        lay["board_id"] = row.get("board_id")
        lay["attempts"] = prepared
        lay["unknown_log_nets"] = sorted(unknown)
        layouts.append(lay)
        if verbose and unknown:
            print(f"WARN {tag}: {len(unknown)} log nets not in spipe (e.g. {sorted(unknown)[:3]})", file=sys.stderr)
    if missing:
        print(f"WARN: {len(missing)} log tags skipped: {missing[:5]}", file=sys.stderr)
    return layouts


def make_splits(layouts, seed=17, val_frac=0.16, test_frac=0.14):
    repos = sorted({l["repo"] for l in layouts})
    rng = random.Random(seed)
    rng.shuffle(repos)
    nt = max(1, int(round(len(repos) * test_frac)))
    nv = max(1, int(round(len(repos) * val_frac)))
    test = set(repos[:nt]); val = set(repos[nt:nt + nv]); train = set(repos[nt + nv:])
    return train, val, test


def tensorize(layouts, mean, std, clip=5.0, device="cpu"):
    torch = torch_mod()
    out = []
    for lay in layouts:
        X = (lay["X"] - mean) / std
        X = np.clip(X, -clip, clip)
        xt = torch.tensor(X, dtype=torch.float32, device=device)
        at = torch.tensor(lay["Ahat"], dtype=torch.float32, device=device)
        out.append((lay, xt, at))
    return out


def compute_norm(layouts):
    Xs = np.concatenate([l["X"] for l in layouts], axis=0)
    mean = Xs.mean(axis=0).astype(np.float32)
    std = Xs.std(axis=0).astype(np.float32)
    std[std < 1e-6] = 1.0
    return mean, std


def pairwise_loss_scores(scores, lay, device="cpu"):
    """scores: (n,) tensor. Returns mean pairwise softplus loss over attempts."""
    torch = torch_mod(); F = torch.nn.functional
    losses = []
    for a in lay["attempts"]:
        f = torch.tensor(a["failed"], dtype=torch.long, device=device)
        r = torch.tensor(a["routed"], dtype=torch.long, device=device)
        sf = scores[f]; sr = scores[r]
        diff = sr[None, :] - sf[:, None]  # positive = wrong (routed scored above failed)
        losses.append(F.softplus(diff).mean())
    if not losses:
        return None
    return torch.stack(losses).mean()


def pairwise_acc(scores, lay):
    s = np.asarray(scores)
    vals = []
    for a in lay["attempts"]:
        sf = s[a["failed"]]; sr = s[a["routed"]]
        vals.append(float((sf[:, None] > sr[None, :]).mean()))
    return float(np.mean(vals)) if vals else float("nan")


def split_scores(model, tensor_layouts, device="cpu"):
    torch = torch_mod()
    model.eval()
    res = {}
    with torch.no_grad():
        for lay, xt, at in tensor_layouts:
            s = model(xt, at).detach().cpu().numpy()
            res[lay["tag"]] = s
    return res


def train(args):
    torch = torch_mod(); F = torch.nn.functional
    device = args.device
    if device == "auto":
        device = "cuda" if torch.cuda.is_available() else "cpu"
    if device == "cuda" and torch.cuda.is_available():
        free, total = torch.cuda.mem_get_info()
        print(f"cuda free {free/1e9:.2f}GB / {total/1e9:.2f}GB")
        if free < 0.5e9:
            print("WARN: low free VRAM; falling back to CPU")
            device = "cpu"
    layouts = load_layouts(args.logs, args.dataset)
    train_repos, val_repos, test_repos = make_splits(layouts, seed=args.split_seed)
    tr = [l for l in layouts if l["repo"] in train_repos and l["attempts"]]
    va = [l for l in layouts if l["repo"] in val_repos and l["attempts"]]
    te = [l for l in layouts if l["repo"] in test_repos and l["attempts"]]
    print(f"layouts train/val/test = {len(tr)}/{len(va)}/{len(te)} (repos {len(train_repos)}/{len(val_repos)}/{len(test_repos)}), feats={len(ALL_FEATS)}")
    mean, std = compute_norm(tr)
    tr_t = tensorize(tr, mean, std, device=device)
    va_t = tensorize(va, mean, std, device=device)
    te_t = tensorize(te, mean, std, device=device)
    torch.manual_seed(args.seed); np.random.seed(args.seed); random.seed(args.seed)
    mk = NetGCN(len(ALL_FEATS), hidden=args.hidden, layers=args.layers, dropout=args.dropout)
    model = mk.build().to(device)
    opt = torch.optim.AdamW(model.parameters(), lr=args.lr, weight_decay=args.wd)
    best_val = float("inf"); best_state = None; best_ep = 0
    rng = random.Random(args.seed + 1)
    for ep in range(1, args.epochs + 1):
        model.train(); opt.zero_grad()
        order = list(range(len(tr_t))); rng.shuffle(order)
        batch_losses = []; batch_count = 0
        for start in range(0, len(order), args.batch_layouts):
            batch = order[start:start + args.batch_layouts]
            losses = []
            for idx in batch:
                lay, xt, at = tr_t[idx]
                s = model(xt, at)
                l = pairwise_loss_scores(s, lay, device=device)
                if l is not None:
                    losses.append(l)
            if not losses:
                continue
            loss = torch.stack(losses).mean()
            loss.backward()
            batch_losses.append(float(loss.detach().cpu()))
            batch_count += 1
        torch.nn.utils.clip_grad_norm_(model.parameters(), 5.0)
        opt.step()
        if ep % args.eval_every == 0 or ep == args.epochs:
            va_scores = split_scores(model, va_t, device)
            va_loss = 0.0; va_accs = []; nva = 0
            for lay, xt, at in va_t:
                if not lay["attempts"]:
                    continue
                s = torch.tensor(va_scores[lay["tag"]], dtype=torch.float32, device=device)
                l = pairwise_loss_scores(s, lay, device=device)
                if l is not None:
                    va_loss += float(l.detach().cpu()); nva += 1
                    va_accs.append(pairwise_acc(va_scores[lay["tag"]], lay))
            va_loss = va_loss / max(1, nva)
            tr_loss = float(np.mean(batch_losses)) if batch_losses else 0.0
            print(f"ep {ep:4d} train_loss {tr_loss:.4f} val_loss {va_loss:.4f} val_pair_acc {np.mean(va_accs) if va_accs else 0:.4f}")
            if va_loss < best_val:
                best_val = va_loss; best_ep = ep
                best_state = {k: v.detach().cpu().clone() for k, v in model.state_dict().items()}
    if best_state is not None:
        model.load_state_dict(best_state)
    # metrics on test
    for name, subset, tl in [("val", va, va_t), ("test", te, te_t)]:
        sc = split_scores(model, tl, device)
        accs = [pairwise_acc(sc[l["tag"]], l) for l in subset if l["attempts"]]
        loss_vals = []
        for l in subset:
            if not l["attempts"]:
                continue
            s = torch.tensor(sc[l["tag"]], dtype=torch.float32, device=device)
            lss = pairwise_loss_scores(s, l, device=device)
            if lss is not None:
                loss_vals.append(float(lss.detach().cpu()))
        print(f"{name}: layouts={len(subset)} pair_acc={np.mean(accs) if accs else 0:.4f} loss={np.mean(loss_vals) if loss_vals else 0:.4f}")
        if name == "test":
            for l in sorted(subset, key=lambda x: x["tag"]):
                a = pairwise_acc(sc[l["tag"]], l)
                print(f"  test {l['tag']:14s} attempts={len(l['attempts']):2d} pair_acc={a:.3f} repo={l['repo']}")
    # save
    meta = {
        "features": ALL_FEATS, "net_feats": len(NET_FEATS),
        "hidden": args.hidden, "layers": args.layers, "dropout": args.dropout,
        "mean": mean.tolist(), "std": std.tolist(), "clip": 5.0,
        "split": {"train_repos": sorted(train_repos), "val_repos": sorted(val_repos), "test_repos": sorted(test_repos),
                  "train_tags": [l["tag"] for l in tr], "val_tags": [l["tag"] for l in va], "test_tags": [l["tag"] for l in te]},
        "best_epoch": best_ep, "best_val_loss": best_val,
        "args": vars(args),
    }
    torch.save({"state_dict": model.state_dict(), "meta": meta}, args.out)
    if args.splits_out:
        with open(args.splits_out, "w") as f:
            json.dump(meta["split"], f, indent=1)
    print(f"saved model {args.out} (best_ep={best_ep}, best_val={best_val:.4f}) device={device}")


def load_model(path, device="cpu"):
    torch = torch_mod()
    ck = torch.load(path, map_location=device, weights_only=False)
    meta = ck["meta"]
    mk = NetGCN(len(meta["features"]), hidden=meta["hidden"], layers=meta["layers"], dropout=0.0)
    model = mk.build().to(device)
    model.load_state_dict(ck["state_dict"])
    model.eval()
    mean = np.array(meta["mean"], dtype=np.float32)
    std = np.array(meta["std"], dtype=np.float32)
    return model, meta, mean, std


def prepare_infer(row, spipe_path, meta, mean, std, device="cpu"):
    torch = torch_mod()
    lay = extract_layout(row, spipe_path)
    X = np.clip((lay["X"] - mean) / std, -meta.get("clip", 5.0), meta.get("clip", 5.0))
    xt = torch.tensor(X, dtype=torch.float32, device=device)
    at = torch.tensor(lay["Ahat"], dtype=torch.float32, device=device)
    return lay, xt, at


def rank_layout(model, meta, mean, std, row, spipe_path, device="cpu"):
    lay, xt, at = prepare_infer(row, spipe_path, meta, mean, std, device)
    with torch_mod().no_grad():
        s = model(xt, at).detach().cpu().numpy()
    order_idx = sorted(range(len(lay["net_names"])), key=lambda i: (-float(s[i]), lay["net_names"][i]))
    return [lay["net_names"][i] for i in order_idx], s, lay


def cmd_stats(args):
    layouts = load_layouts(args.logs, args.dataset)
    n_att = sum(len(l["attempts"]) for l in layouts)
    print(f"layouts {len(layouts)} attempts {n_att} mean_attempts {n_att/max(1,len(layouts)):.2f}")
    unk = sum(1 for l in layouts if l["unknown_log_nets"])
    print(f"layouts with unknown log nets: {unk}")
    feats = np.concatenate([l["X"] for l in layouts], axis=0)
    print("feature count", feats.shape[1], "finite", np.isfinite(feats).all())
    tr, va, te = make_splits(layouts, seed=args.split_seed)
    for nm, s in [("train", tr), ("val", va), ("test", te)]:
        ls = [l for l in layouts if l["repo"] in s]
        print(nm, "repos", len(s), "layouts", len(ls), "tags", [l["tag"] for l in ls][:20])


def cmd_rank(args):
    model, meta, mean, std = load_model(args.model, device=args.device)
    rows = [json.loads(l) for l in open(args.dataset) if l.strip()]
    row = None
    for r in rows:
        if f"{r['board_id']}_{r['tag']}" == args.tag or (r["board_id"] == args.board and r["tag"] == args.cand):
            row = r; break
    if row is None:
        raise SystemExit(f"row not found: {args.tag or args.board}")
    sp = args.cand_spipe or find_spipe(row["board_id"], row["tag"])
    order, scores, lay = rank_layout(model, meta, mean, std, row, sp, device=args.device)
    if args.json:
        print(json.dumps({"tag": f"{row['board_id']}_{row['tag']}", "order": order,
                          "scores": {n: float(scores[i]) for i, n in enumerate(lay["net_names"])}}))
    else:
        print(",".join(order))
        if args.verbose:
            for i, n in enumerate(lay["net_names"]):
                print(f"{scores[i]:+.4f} {n}", file=sys.stderr)


def cmd_eval(args):
    model, meta, mean, std = load_model(args.model, device=args.device)
    layouts = load_layouts(args.logs, args.dataset)
    split = meta["split"]
    which = split[args.split + "_tags"]
    subset = [l for l in layouts if l["tag"] in set(which)]
    accs = []
    for l in subset:
        lay, xt, at = prepare_infer(l["row"], find_spipe(l["board_id"], l["row"]["tag"]), meta, mean, std, args.device)
        with torch_mod().no_grad():
            s = model(xt, at).detach().cpu().numpy()
        # restrict to log order? scores for all spipe nets; attempts indices refer to spipe net idx
        a = pairwise_acc(s, l)
        accs.append(a)
        if args.verbose:
            print(f"{l['tag']:14s} pair_acc={a:.3f} attempts={len(l['attempts'])}")
    print(f"{args.split}: layouts={len(subset)} mean_pair_acc={np.mean(accs) if accs else 0:.4f}")


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("stats")
    s.add_argument("--logs", default="data/route_logs_real.jsonl")
    s.add_argument("--dataset", default="data/place_dataset_real_kicad_all.jsonl")
    s.add_argument("--split-seed", type=int, default=17)
    s = sub.add_parser("train")
    s.add_argument("--logs", default="data/route_logs_real.jsonl")
    s.add_argument("--dataset", default="data/place_dataset_real_kicad_all.jsonl")
    s.add_argument("--out", default="data/route_gnn.pt")
    s.add_argument("--splits-out", default="data/route_splits.json")
    s.add_argument("--device", default="auto")
    s.add_argument("--hidden", type=int, default=64)
    s.add_argument("--layers", type=int, default=2)
    s.add_argument("--dropout", type=float, default=0.1)
    s.add_argument("--lr", type=float, default=2e-3)
    s.add_argument("--wd", type=float, default=1e-4)
    s.add_argument("--epochs", type=int, default=300)
    s.add_argument("--batch-layouts", type=int, default=16)
    s.add_argument("--eval-every", type=int, default=10)
    s.add_argument("--split-seed", type=int, default=17)
    s.add_argument("--seed", type=int, default=123)
    s = sub.add_parser("rank")
    s.add_argument("--model", required=True)
    s.add_argument("--dataset", default="data/place_dataset_real_kicad_all.jsonl")
    s.add_argument("--tag", default="")
    s.add_argument("--board", default="")
    s.add_argument("--cand", default="")
    s.add_argument("--cand-spipe", default="")
    s.add_argument("--device", default="cpu")
    s.add_argument("--json", action="store_true")
    s.add_argument("--verbose", action="store_true")
    s = sub.add_parser("eval")
    s.add_argument("--model", required=True)
    s.add_argument("--logs", default="data/route_logs_real.jsonl")
    s.add_argument("--dataset", default="data/place_dataset_real_kicad_all.jsonl")
    s.add_argument("--split", default="test")
    s.add_argument("--device", default="cpu")
    s.add_argument("--verbose", action="store_true")
    args = ap.parse_args()
    if args.cmd == "stats":
        cmd_stats(args)
    elif args.cmd == "train":
        train(args)
    elif args.cmd == "rank":
        cmd_rank(args)
    elif args.cmd == "eval":
        cmd_eval(args)


if __name__ == "__main__":
    main()
