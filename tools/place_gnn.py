#!/usr/bin/env python3
"""Tiny GNN placement-quality scorer baseline (pure numpy, no torch).

Reads the JSONL produced by place_dataset.py `gen`, builds a part graph
(nodes = parts, edges = shared-net + local proximity), and trains a 2-layer
GCN with mean+max pooling + graph scalars to predict:
  - unrouted net count (Huber regression)
  - clean/bad classification (weighted BCE)
  - log copper cost on clean layouts (Huber regression, auxiliary)

Evaluation uses GroupKFold by board_id: every board is held out completely, so
the metrics measure generalization to unseen boards.  Per-board ranking of the
candidate pool is compared with the current heuristic and an oracle.

Usage:
  place_gnn.py data.jsonl [--folds 5] [--epochs 180] [--hidden 32]
              [--seeds 2] [--save-preds preds.jsonl]
"""
import argparse, json, math, os, random, sys
import numpy as np
try:
    import torch
    import torch.nn as tnn
    import torch.nn.functional as tnf
except Exception:
    torch = None

NODE_NAMES = [
    "x_n", "y_n", "dxc", "dyc", "sin", "cos",
    "w_n", "h_n", "cuw_n", "cuh_n",
    "bcx_n", "bcy_n", "bw_n", "bh_n",
    "ic", "npads_n", "small", "deg_n",
    "min_cu_gap_n", "near_ic_gap_n", "foreign_pads_n",
    "ray_short", "ray_long",
    "net_span_sum_n", "net_span_max_n", "deg_w_n",
    "prox_1mm_n", "prox_2mm_n",
    # v2 additions
    "fixed", "conn_ref", "disc_ref", "area_frac",
    "w_sq_n", "h_sq_n", "log_aspect", "edge_dist_n", "pin_density_n",
    "prox_05_n", "multi_net_deg_n", "net_bbox_area_n", "net_contention_n",
    "min_pad_gap_n", "foreign_pads_2mm_n",
    "cong_at_part_n", "cong_escape_n", "net_path_cong_n",
]

SCALAR_NAMES = [
    "hpwl_n", "cross_n", "attract_n", "edge_n", "log_overlap",
    "bbox_util", "cu_util", "ic_cu_close_n", "log_ic_cu_gap",
    "log_ic_ring", "pad_close_1mm_n", "pad_close_06mm_n",
    "pad_cell_max", "pad_cell_occ_n", "pad_cell_p90",
    "ic_pin_foreign_n", "ray_short_frac", "ray_long_frac",
    "log_net_box_ov", "net_box_area_ratio",
    "mst_len_n", "cong_max_n", "cong_p95_n", "cong_mean_n",
    "log_cong_ov2", "log_cong_ov3", "log_cong_ov4", "log_cong_sq",
    # v2 additions
    "log_board_aspect", "parts_density", "pads_density", "nets_density",
    "mean_fanout_n", "max_fanout_n", "multi_net_frac", "log_bbox_overlap",
    "cong_over1_frac", "cong_over2_frac", "cong_p99_n", "min_part_gap_n",
    "fixed_net_frac",
]

CONN_PREFIXES = ("J", "P", "H", "USB", "CONN", "HD", "RJ", "SW", "TP",
                 "MH", "HOLE", "CN", "FID")
DISC_PREFIXES = ("D", "Q", "L", "LED", "Y", "FB")


def _ref_semantics(ref):
    r = str(ref or "").strip().upper()
    conn = any(r.startswith(p) for p in CONN_PREFIXES)
    disc = any(r.startswith(p) for p in DISC_PREFIXES)
    return 1.0 if conn else 0.0, 1.0 if disc else 0.0


def log1p_pos(x):
    return math.log1p(max(0.0, float(x)))


def build_node_features(row):
    nodes = row["nodes"]
    rw, rh = row.get("region") or [row.get("board_w") or 20.0, row.get("board_h") or 15.0]
    rw = max(1e-6, float(rw))
    rh = max(1e-6, float(rh))
    area = max(1e-6, rw * rh)
    sq = math.sqrt(area)
    n = len(nodes)
    deg = np.zeros(n, dtype=np.float32)
    deg_w = np.zeros(n, dtype=np.float32)
    net_span_sum = np.zeros(n, dtype=np.float32)
    net_span_max = np.zeros(n, dtype=np.float32)
    multi_net_cnt = np.zeros(n, dtype=np.float32)
    net_bbox_sum = np.zeros(n, dtype=np.float32)
    net_contend_sum = np.zeros(n, dtype=np.float32)
    boxes = [nd.get("bbox") or [0.0, 0.0, 0.0, 0.0] for nd in nodes]
    centers = [(0.5 * (b[0] + b[1]), 0.5 * (b[2] + b[3])) for b in boxes]
    net_parts = []
    net_boxes = []
    for net in row.get("nets") or []:
        uniq = sorted(set(int(i) for i in net if 0 <= int(i) < n))
        k = len(uniq)
        if k < 2:
            continue
        xs = [centers[i][0] for i in uniq]
        ys = [centers[i][1] for i in uniq]
        nb = [min(xs), max(xs), min(ys), max(ys)]
        span = ((nb[1] - nb[0]) + (nb[3] - nb[2])) / sq
        w = 1.0 / (k - 1)
        nb_area = max(0.0, nb[1] - nb[0]) * max(0.0, nb[3] - nb[2]) / area
        for i in uniq:
            deg[i] += 1.0
            deg_w[i] += w
            net_span_sum[i] += span
            net_span_max[i] = max(net_span_max[i], span)
            net_bbox_sum[i] += nb_area
            if k >= 3:
                multi_net_cnt[i] += 1.0
        net_parts.append(uniq)
        net_boxes.append((nb, nb_area))
    # bbox contention between distinct nets
    for a in range(len(net_boxes)):
        ba, _ = net_boxes[a]
        for b in range(a + 1, len(net_boxes)):
            bb, _ = net_boxes[b]
            ox = max(0.0, min(ba[1], bb[1]) - max(ba[0], bb[0]))
            oy = max(0.0, min(ba[3], bb[3]) - max(ba[2], bb[2]))
            ov = ox * oy / area
            if ov > 0.0:
                for i in net_parts[a]:
                    net_contend_sum[i] += ov
                for i in net_parts[b]:
                    net_contend_sum[i] += ov
    prox_05 = np.zeros(n, dtype=np.float32)
    prox_1 = np.zeros(n, dtype=np.float32)
    prox_2 = np.zeros(n, dtype=np.float32)
    for i in range(n):
        for j in range(i + 1, n):
            a, b = boxes[i], boxes[j]
            gx = max(a[0] - b[1], b[0] - a[1], 0.0)
            gy = max(a[2] - b[3], b[2] - a[3], 0.0)
            gap = max(gx, gy)
            if gap < 0.5:
                prox_05[i] += 1; prox_05[j] += 1
            if gap < 1.0:
                prox_1[i] += 1; prox_1[j] += 1
            if gap < 2.0:
                prox_2[i] += 1; prox_2[j] += 1
    dmin = max(1, n - 1)
    X = np.zeros((n, len(NODE_NAMES)), dtype=np.float32)
    for i, nd in enumerate(nodes):
        x, y, rot = float(nd["x"]), float(nd["y"]), float(nd["rot"])
        w, h = float(nd["w"]), float(nd["h"])
        cuw, cuh = float(nd["cu_w"]), float(nd["cu_h"])
        bb = boxes[i]
        bcx = 0.5 * (bb[0] + bb[1])
        bcy = 0.5 * (bb[2] + bb[3])
        bw = max(0.0, bb[1] - bb[0])
        bh = max(0.0, bb[3] - bb[2])
        rad = math.radians(rot)
        npads = float(nd.get("npads") or 0)
        is_fixed = 1.0 if nd.get("fixed") else 0.0
        is_conn, is_disc = _ref_semantics(nd.get("ref"))
        bbox_area = max(0.0, bw * bh)
        # fixed/refule: semantics are attached to node dict in schema v2.
        # (Python def uses fixed/ref keys emitted by the Rust candidate_row.)
        # NOTE: some old rows may lack them; they then default to 0.
        vals = [
            x / rw, y / rh, abs(x / rw - 0.5), abs(y / rh - 0.5),
            math.sin(rad), math.cos(rad),
            w / rw, h / rh, cuw / rw, cuh / rh,
            bcx / rw, bcy / rh, bw / rw, bh / rh,
            1.0 if nd.get("ic") else 0.0,
            min(1.0, npads / 16.0),
            1.0 if npads <= 2 else 0.0,
            min(1.0, deg[i] / max(1.0, n - 1)),
            min(1.0, float(nd.get("min_cu_gap") or 0.0) / 3.0),
            min(1.0, float(nd.get("nearest_ic_gap") or 0.0) / 3.0),
            min(1.0, float(nd.get("foreign_pads_1mm") or 0) / 8.0),
            float(nd.get("ray_blocked_short_frac") or 0.0),
            float(nd.get("ray_blocked_long_frac") or 0.0),
            min(1.0, net_span_sum[i] / 4.0),
            min(1.0, net_span_max[i]),
            min(1.0, deg_w[i] / 6.0),
            prox_1[i] / dmin,
            prox_2[i] / dmin,
            is_fixed,
            is_conn,
            is_disc,
            min(1.0, bbox_area / area),
            min(2.0, w / sq) / 2.0,
            min(2.0, h / sq) / 2.0,
            math.tanh(0.5 * math.log((bw + 0.1) / (bh + 0.1))),
            min(1.0, max(0.0, min(bcx, rw - bcx, bcy, rh - bcy)) / min(rw, rh)),
            min(1.0, npads / max(0.5, bbox_area) / 4.0),
            prox_05[i] / dmin,
            min(1.0, multi_net_cnt[i] / max(1.0, deg[i])),
            min(1.0, net_bbox_sum[i] / 4.0),
            min(1.0, net_contend_sum[i] / 4.0),
            min(1.0, float(nd.get("min_pad_gap") if nd.get("min_pad_gap") is not None else 3.0) / 3.0),
            min(1.0, float(nd.get("foreign_pads_2mm") or 0) / 16.0),
            min(1.0, float(nd.get("cong_at_part") or 0.0) / 4.0),
            min(1.0, float(nd.get("cong_escape") or 0.0) / 4.0),
            min(1.0, float(nd.get("net_path_cong") or 0.0) / 4.0),
        ]
        X[i] = vals
    return X


def _norm_adj(A, n):
    A = np.clip(A, 0.0, 10.0)
    A[np.arange(n), np.arange(n)] += 1.0
    deg = A.sum(axis=1)
    dinv = 1.0 / np.sqrt(np.maximum(deg, 1e-9))
    return (A * dinv[:, None] * dinv[None, :]).astype(np.float32)


def build_adjacency(row, max_n, relations=1):
    nodes = row["nodes"]
    n = len(nodes)
    nets = row.get("nets") or []
    if relations <= 1:
        A = np.zeros((max_n, max_n), dtype=np.float32)
        for net in nets:
            uniq = sorted(set(int(i) for i in net if 0 <= int(i) < n))
            k = len(uniq)
            if k < 2:
                continue
            w = 1.0 / (k - 1)
            for a in uniq:
                for b in uniq:
                    if a != b:
                        A[a, b] += w
        boxes = [nd.get("bbox") or [0.0, 0.0, 0.0, 0.0] for nd in nodes]
        for i in range(n):
            for j in range(i + 1, n):
                a, b = boxes[i], boxes[j]
                gx = max(a[0] - b[1], b[0] - a[1], 0.0)
                gy = max(a[2] - b[3], b[2] - a[3], 0.0)
                gap = max(gx, gy)
                if gap < 2.0:
                    w = 0.35 * (1.0 - gap / 2.0)
                    A[i, j] += w
                    A[j, i] += w
        return _norm_adj(A, n)
    R = 3
    Ad = np.zeros((R, max_n, max_n), dtype=np.float32)
    A = Ad[0]
    for net in nets:
        uniq = sorted(set(int(i) for i in net if 0 <= int(i) < n))
        k = len(uniq)
        if k < 2:
            continue
        w = 1.0 / (k - 1)
        for a in uniq:
            for b in uniq:
                if a != b:
                    A[a, b] += w
    boxes = [nd.get("bbox") or [0.0, 0.0, 0.0, 0.0] for nd in nodes]
    A1 = Ad[1]
    A2 = Ad[2]
    for i in range(n):
        for j in range(i + 1, n):
            a, b = boxes[i], boxes[j]
            gx = max(a[0] - b[1], b[0] - a[1], 0.0)
            gy = max(a[2] - b[3], b[2] - a[3], 0.0)
            gap = max(gx, gy)
            if gap < 1.0:
                w = 1.0 - gap
                A1[i, j] += w
                A1[j, i] += w
            elif gap < 2.0:
                w = 0.5 * (2.0 - gap)
                A2[i, j] += w
                A2[j, i] += w
    for r in range(R):
        Ad[r] = _norm_adj(Ad[r], n)
    return Ad


def build_scalar_features(row):
    rw, rh = row.get("region") or [row.get("board_w") or 20.0, row.get("board_h") or 15.0]
    rw = max(1e-6, float(rw))
    rh = max(1e-6, float(rh))
    area = max(1e-6, rw * rh)
    f = row.get("feat") or {}
    nodes = row.get("nodes") or []
    n = max(1, len(nodes))
    nn = max(1, len(row.get("nets") or []))
    hpwl = float(row.get("hpwl") or 0.0)
    cross = float(row.get("cross") or 0.0)
    attract = float(row.get("attract") or 0.0)
    edge = float(row.get("edge") or 0.0)
    overlap = float(row.get("overlap") or 0.0)
    pads_total = sum(float(nd.get("npads") or 0) for nd in nodes)
    nets = row.get("nets") or []
    fanouts = []
    multi_cnt = 0
    fixed_nets = 0
    for net in nets:
        uniq = sorted(set(int(i) for i in net if 0 <= int(i) < len(nodes)))
        k = len(uniq)
        if k >= 2:
            fanouts.append(k)
            if k >= 3:
                multi_cnt += 1
            if any(nodes[i].get("fixed") for i in uniq):
                fixed_nets += 1
    if not fanouts:
        fanouts = [2]
    boxes = [nd.get("bbox") or [0.0, 0.0, 0.0, 0.0] for nd in nodes]
    bbox_ov = 0.0
    for i in range(len(nodes)):
        a = boxes[i]
        for j in range(i + 1, len(nodes)):
            b = boxes[j]
            ox = max(0.0, min(a[1], b[1]) - max(a[0], b[0]))
            oy = max(0.0, min(a[3], b[3]) - max(a[2], b[2]))
            bbox_ov += ox * oy
    vals = [
        hpwl / math.sqrt(area), cross / nn, attract / math.sqrt(area), edge / math.sqrt(area),
        log1p_pos(overlap / area), float(f.get("bbox_util") or 0.0), float(f.get("cu_util") or 0.0),
        float(f.get("ic_cu_close") or 0.0) / n, log1p_pos(f.get("ic_cu_gap_pen") or 0.0),
        log1p_pos(f.get("ic_ring_pen") or 0.0),
        float(f.get("pad_close_1mm") or 0.0) / n, float(f.get("pad_close_06mm") or 0.0) / n,
        float(f.get("pad_cell_max") or 0.0) / 8.0,
        float(f.get("pad_cell_occupied") or 0.0) / n,
        float(f.get("pad_cell_p90") or 0.0) / 8.0,
        float(f.get("ic_pin_foreign") or 0.0) / n,
        float(f.get("ray_blocked_short_frac") or 0.0),
        float(f.get("ray_blocked_long_frac") or 0.0),
        log1p_pos(float(f.get("net_box_overlap") or 0.0) / area),
        float(f.get("net_box_area") or 0.0) / area,
        float(f.get("mst_len") or 0.0) / math.sqrt(area),
        float(f.get("cong_max") or 0.0) / 8.0,
        float(f.get("cong_p95") or 0.0) / 8.0,
        float(f.get("cong_mean") or 0.0) / 2.0,
        log1p_pos(f.get("cong_overflow2") or 0.0),
        log1p_pos(f.get("cong_overflow3") or 0.0),
        log1p_pos(f.get("cong_overflow4") or 0.0),
        log1p_pos(f.get("cong_sq") or 0.0) / 10.0,
        math.tanh(0.5 * math.log(rw / rh)),
        log1p_pos(n * 100.0 / area),
        log1p_pos(pads_total * 10.0 / area),
        log1p_pos(len(nets) * 10.0 / area),
        float(np.mean(fanouts)) / n,
        float(np.max(fanouts)) / n,
        multi_cnt / max(1, len(fanouts)),
        log1p_pos(bbox_ov / area),
        float(f.get("cong_over1_frac") or 0.0),
        float(f.get("cong_over2_frac") or 0.0),
        float(f.get("cong_p99") or 0.0) / 8.0,
        min(1.0, float(f.get("min_part_gap") if f.get("min_part_gap") is not None else 3.0) / 3.0),
        fixed_nets / max(1, len(fanouts)),
    ]
    return np.asarray(vals, dtype=np.float32)


def load_dataset(path, relations=1):
    rows = []
    dropped = 0
    for line in open(path):
        line = line.strip()
        if not line:
            continue
        r = json.loads(line)
        if r.get("unrouted") is None or not r.get("nodes") or not r.get("nets") or "feat" not in r:
            dropped += 1
            continue
        rows.append(r)
    if not rows:
        raise SystemExit("no usable rows with graph/features")
    max_n = max(len(r["nodes"]) for r in rows)
    Xlist = [build_node_features(r) for r in rows]
    nf = len(NODE_NAMES)
    Xpad = np.zeros((len(rows), max_n, nf), dtype=np.float32)
    mask = np.zeros((len(rows), max_n), dtype=np.float32)
    for i, xi in enumerate(Xlist):
        n = xi.shape[0]
        Xpad[i, :n] = xi
        mask[i, :n] = 1.0
    A = np.stack([build_adjacency(r, max_n, relations=relations) for r in rows])
    if A.ndim == 3:
        A = A[:, None, :, :]
    S = np.stack([build_scalar_features(r) for r in rows])
    y_unr = np.asarray([float(r["unrouted"]) for r in rows], dtype=np.float32)
    y_drc = np.asarray([float(r.get("drc_errors") or 0) for r in rows], dtype=np.float32)
    y_bad = ((y_unr > 0) | (y_drc > 0)).astype(np.float32)
    cost = np.asarray([float(r.get("copper_cost") or 0.0) for r in rows], dtype=np.float32)
    y_cost = np.log1p(np.maximum(0.0, cost)).astype(np.float32)
    clean = (y_bad == 0).astype(np.float32)
    boards = [r["board_id"] for r in rows]
    meta = {
        "dropped": dropped, "max_n": max_n,
        "n_node_feat": Xpad.shape[2], "n_scalar": S.shape[1],
    }
    return rows, Xpad, A, mask, S, y_unr, y_drc, y_bad, y_cost, clean, boards, meta


def heur_score(r):
    return (float(r.get("hpwl") or 0.0) + float(r.get("overlap") or 0.0) +
            float(r.get("edge") or 0.0) + float(r.get("attract") or 0.0) +
            5.0 * float(r.get("cross") or 0.0))


def true_key(r):
    unr = int(r.get("unrouted") or 0)
    drc = int(r.get("drc_errors") or 0)
    bad = bool(unr > 0 or drc > 0)
    cost = float(r.get("copper_cost") or 0.0)
    return (1 if bad else 0, unr + drc, unr, drc, cost)


def sigmoid(z):
    z = np.clip(z, -30.0, 30.0)
    return 1.0 / (1.0 + np.exp(-z))


class TinyGCN:
    """L-layer GCN (L = n_layers >= 2) + masked mean/max pool + scalar MLP.

    Optional residual connections skip around each layer after the first when
    all layers share the same hidden width.  Weights are stored under a
    generic schema (g{l}_W / g{l}_b, head Wh/bh, output Wo/bo) that the
    native Rust inference in src/gnn.rs reads directly.
    """
    def __init__(self, fn, fg, hidden=32, head=24, seed=0, broadcast_global=False,
                 n_layers=2, residual=False, n_rel=1):
        rng = np.random.RandomState(seed)
        self.fn, self.fg, self.d, self.h = fn, fg, hidden, head
        self.broadcast_global = bool(broadcast_global)
        self.n_layers = int(n_layers)
        self.residual = bool(residual)
        self.n_rel = int(n_rel)
        def init(shape, scale):
            return (rng.randn(*shape) * scale).astype(np.float64)
        in1 = fn + (fg if self.broadcast_global else 0)
        self.Ws, self.bs = [], []
        din = in1
        for _ in range(self.n_layers):
            self.Ws.append([init((din, hidden), math.sqrt(2.0 / (din * max(1, self.n_rel))))
                            for _ in range(self.n_rel)])
            self.bs.append(np.zeros(hidden))
            din = hidden
        self.Wh = init((2 * hidden + fg, head), math.sqrt(2.0 / (2 * hidden + fg)))
        self.bh = np.zeros(head)
        self.Wo = init((head, 4), 0.05)
        self.bo = np.zeros(4)
        self.params = []
        for l in range(self.n_layers):
            for r in range(self.n_rel):
                self.params.append(f"g{l}_W{r}" if self.n_rel > 1 else f"g{l}_W")
            self.params.append(f"g{l}_b")
        self.params += ["Wh", "bh", "Wo", "bo"]
        self.m = {p: np.zeros_like(self._get(p)) for p in self.params}
        self.v = {p: np.zeros_like(self._get(p)) for p in self.params}
        self.t = 0

    def _get(self, p):
        if p.startswith("g"):
            l = int(p[1:p.index("_")])
            if p.endswith("_W") or p.endswith("_W0") or "_W" in p:
                key = p[p.index("_") + 1:]
                r = int(key[1:]) if len(key) > 1 else 0
                return self.Ws[l][r]
            return self.bs[l]
        return getattr(self, p)

    def _set(self, p, val):
        if p.startswith("g"):
            l = int(p[1:p.index("_")])
            if p.endswith("_W") or p.endswith("_W0") or "_W" in p:
                key = p[p.index("_") + 1:]
                r = int(key[1:]) if len(key) > 1 else 0
                self.Ws[l][r] = val
            else:
                self.bs[l] = val
        else:
            setattr(self, p, val)

    def export(self):
        d = {}
        for l in range(self.n_layers):
            for r in range(self.n_rel):
                d[f"g{l}_W{r}" if self.n_rel > 1 else f"g{l}_W"] = self.Ws[l][r]
            d[f"g{l}_b"] = self.bs[l]
        d.update({"Wh": self.Wh, "bh": self.bh, "Wo": self.Wo, "bo": self.bo})
        return d

    def forward(self, X, A, mask, S):
        # A is [B,R,N,N] (or legacy [B,N,N]), X [B,N,F], S [B,Fg]
        if A.ndim == 3:
            A = A[:, None, :, :]
        if self.broadcast_global:
            B, N, _ = X.shape
            Sb = np.broadcast_to(S[:, None, :], (B, N, S.shape[1])).astype(X.dtype)
            X = np.concatenate([X, Sb], axis=2)
        H = X
        layer_cache = []
        for l in range(self.n_layers):
            AHs = [A[:, r] @ H for r in range(self.n_rel)]
            Z = self.bs[l].copy()
            for r in range(self.n_rel):
                Z = Z + AHs[r] @ self.Ws[l][r]
            if self.residual and l > 0:
                Z = Z + H
            layer_cache.append((AHs, Z))
            H = np.maximum(Z, 0.0)
        Hlast = H
        mf = mask[:, :, None]
        cnt = mask.sum(axis=1, keepdims=True)  # B,1
        meanp = (Hlast * mf).sum(axis=1) / np.maximum(cnt, 1.0)
        Hm = np.where(mf > 0, Hlast, -1e9)
        idx = Hm.argmax(axis=1)  # B,D
        maxp = np.take_along_axis(Hm, idx[:, None, :], axis=1)[:, 0, :]
        M = np.concatenate([meanp, maxp, S], axis=1)
        Zh = M @ self.Wh + self.bh
        Hh = np.maximum(Zh, 0.0)
        out = Hh @ self.Wo + self.bo
        cache = (X, A, mask, layer_cache, Hlast, meanp, maxp, idx, M, Zh, Hh, cnt)
        return out, cache

    def backward(self, dout, cache):
        X, A, mask, layer_cache, Hlast, meanp, maxp, idx, M, Zh, Hh, cnt = cache
        B, N, D = Hlast.shape
        mf = mask[:, :, None]
        grads = {}
        grads["Wo"] = Hh.T @ dout
        grads["bo"] = dout.sum(axis=0)
        dHh = dout @ self.Wo.T
        dZh = dHh * (Zh > 0)
        grads["Wh"] = M.T @ dZh
        grads["bh"] = dZh.sum(axis=0)
        dM = dZh @ self.Wh.T
        dmean = dM[:, :self.d]
        dmax = dM[:, self.d:2 * self.d]
        dH = dmean[:, None, :] / np.maximum(cnt, 1.0)[:, :, None] * mf
        onehot = np.zeros((B, N, self.d), dtype=np.float64)
        bi = np.arange(B)[:, None]
        di = np.arange(self.d)[None, :]
        onehot[bi, idx, di] = 1.0
        dH = dH + dmax[:, None, :] * onehot
        for l in range(self.n_layers - 1, -1, -1):
            AHs, Z = layer_cache[l]
            dZ = dH * (Z > 0)
            if self.n_rel > 1:
                for r in range(self.n_rel):
                    grads[f"g{l}_W{r}"] = np.einsum("bni,bnd->id", AHs[r], dZ)
            else:
                grads[f"g{l}_W"] = np.einsum("bni,bnd->id", AHs[0], dZ)
            grads[f"g{l}_b"] = dZ.sum(axis=(0, 1))
            if l > 0:
                dnext = dZ if self.residual else 0.0
                for r in range(self.n_rel):
                    dAH = dZ @ self.Ws[l][r].T
                    dnext = dnext + A[:, r].transpose(0, 2, 1) @ dAH
                dH = dnext
        return grads

    def step(self, grads, lr, wd=1e-4, b1=0.9, b2=0.999, eps=1e-8):
        self.t += 1
        # global grad norm clip
        norm = math.sqrt(sum(float((g * g).sum()) for g in grads.values()))
        clip = 5.0 / max(1.0, norm / 5.0)
        for p in self.params:
            cur = self._get(p)
            g = grads[p] * clip
            if "_W" in p or p in ("Wh", "Wo"):
                g = g + wd * cur
            self.m[p] = b1 * self.m[p] + (1 - b1) * g
            self.v[p] = b2 * self.v[p] + (1 - b2) * (g * g)
            mh = self.m[p] / (1 - b1 ** self.t)
            vh = self.v[p] / (1 - b2 ** self.t)
            self._set(p, cur - lr * mh / (np.sqrt(vh) + eps))


def huber_grad(r, delta=1.0):
    return np.where(np.abs(r) <= delta, r, delta * np.sign(r))


def train_model(X, A, mask, S, y_unr, y_bad, y_cost, clean, idxs,
                epochs=180, hidden=32, head=24, seed=0, batch=128, lr=0.004,
                verbose=False, loss_mode="pointwise", pairs=None, q_weight=0.5,
                broadcast_global=False, n_layers=2, residual=False, n_rel=1,
                sample_w=None):
    sw_all = np.ones(X.shape[0], dtype=np.float64) if sample_w is None else np.asarray(sample_w, dtype=np.float64)
    model = TinyGCN(X.shape[2], S.shape[1], hidden, head, seed, broadcast_global,
                    n_layers=n_layers, residual=residual, n_rel=n_rel)
    pos = float(y_bad[idxs].sum())
    neg = float(len(idxs) - pos)
    pos_w = float(np.clip(neg / max(1.0, pos), 1.0, 4.0))
    rng = np.random.RandomState(seed + 77)
    idxs = np.asarray(idxs)
    pair_i_local = pair_j_local = None
    if loss_mode == "pairwise" and pairs is not None and len(pairs[0]) > 0:
        pos_map = {int(g): k for k, g in enumerate(idxs)}
        pi = [pos_map[int(g)] for g in pairs[0] if int(g) in pos_map]
        pj = [pos_map[int(g)] for g in pairs[1] if int(g) in pos_map]
        pair_i_local = np.asarray(pi, dtype=int)
        pair_j_local = np.asarray(pj, dtype=int)
    for ep in range(epochs):
        if loss_mode == "pairwise":
            batches = [idxs]  # full batch so all candidates of a board are present
        else:
            perm = rng.permutation(idxs)
            batches = [perm[s:s + batch] for s in range(0, len(perm), batch)]
        tot = 0.0
        nb = 0
        for bi in batches:
            out, cache = model.forward(X[bi], A[bi], mask[bi], S[bi])
            B = len(bi)
            sw = sw_all[bi]
            wsum = max(1e-8, float(sw.sum()))
            r_u = out[:, 0] - y_unr[bi]
            huber_u = np.where(np.abs(r_u) <= 1.0, 0.5 * r_u * r_u, np.abs(r_u) - 0.5)
            loss_u = (huber_u * sw).sum() / wsum
            p_bad = sigmoid(out[:, 1])
            yb = y_bad[bi]
            eps = 1e-7
            bce = -(pos_w * yb * np.log(p_bad + eps) + (1 - yb) * np.log(1 - p_bad + eps))
            loss_bad = (bce * sw).sum() / wsum
            cl = clean[bi]
            r_c = out[:, 2] - y_cost[bi]
            csw = cl * sw
            cwsum = float(csw.sum())
            if cwsum > 0:
                huber_c = np.where(np.abs(r_c) <= 1.0, 0.5 * r_c * r_c, np.abs(r_c) - 0.5)
                loss_c = (huber_c * csw).sum() / cwsum
            else:
                loss_c = np.float64(0.0)
            loss_q = np.float64(0.0)
            dq = np.zeros(B, dtype=np.float64)
            if pair_i_local is not None and loss_mode == "pairwise":
                q = out[:, 3]
                margin = q[pair_j_local] - q[pair_i_local]
                # softplus with stable formulation
                sp = np.where(margin > 20.0, margin, np.log1p(np.exp(np.clip(margin, -30.0, 20.0))))
                pw = 0.5 * (sw[pair_i_local] + sw[pair_j_local])
                pwsum = max(1e-8, float(pw.sum()))
                loss_q = q_weight * (pw * sp).sum() / pwsum
                gq = q_weight * sigmoid(margin) * pw / pwsum
                np.add.at(dq, pair_i_local, -gq)
                np.add.at(dq, pair_j_local, gq)
            loss = loss_u + 1.0 * loss_bad + 0.3 * loss_c + loss_q
            tot += float(loss) * B
            nb += B
            dout = np.zeros_like(out)
            dout[:, 0] = huber_grad(r_u) * sw / wsum
            dout[:, 1] = (p_bad * (1.0 + (pos_w - 1.0) * yb) - pos_w * yb) * sw / wsum
            if cwsum > 0:
                dout[:, 2] = 0.3 * huber_grad(r_c) * csw / cwsum
            dout[:, 3] = dq
            grads = model.backward(dout, cache)
            model.step(grads, lr)
        if verbose and (ep % 40 == 0 or ep == epochs - 1):
            print(f"    seed={seed} ep={ep} train_loss={tot/max(1,nb):.4f}", file=sys.stderr)
    return model

def predict(model, X, A, mask, S, idxs):
    outs = []
    bs = 256
    for s in range(0, len(idxs), bs):
        bi = np.asarray(idxs[s:s + bs])
        out, _ = model.forward(X[bi], A[bi], mask[bi], S[bi])
        outs.append(out)
    return np.concatenate(outs, axis=0) if outs else np.zeros((0, 4))


if torch is not None:
    class TorchGCN(tnn.Module):
        """Same computation graph as TinyGCN, trained with autograd on GPU."""
        def __init__(self, fn, fg, hidden=32, head=24, seed=0, broadcast_global=False,
                     n_layers=2, residual=False, n_rel=1):
            super().__init__()
            rng = np.random.RandomState(seed)
            self.fn, self.fg, self.d, self.h = fn, fg, hidden, head
            self.broadcast_global = bool(broadcast_global)
            self.n_layers = int(n_layers)
            self.residual = bool(residual)
            self.n_rel = int(n_rel)
            def init(shape, scale):
                return tnn.Parameter(torch.tensor((rng.randn(*shape) * scale).astype(np.float32)))
            in1 = fn + (fg if self.broadcast_global else 0)
            self.Ws, self.bs = tnn.ParameterList(), tnn.ParameterList()
            din = in1
            for _ in range(self.n_layers):
                for _r in range(self.n_rel):
                    self.Ws.append(init((din, hidden), math.sqrt(2.0 / (din * max(1, self.n_rel)))))
                self.bs.append(tnn.Parameter(torch.zeros(hidden)))
                din = hidden
            self.Wh = init((2 * hidden + fg, head), math.sqrt(2.0 / (2 * hidden + fg)))
            self.bh = tnn.Parameter(torch.zeros(head))
            self.Wo = init((head, 4), 0.05)
            self.bo = tnn.Parameter(torch.zeros(4))

        def export(self):
            d = {}
            for l in range(self.n_layers):
                for r in range(self.n_rel):
                    key = f"g{l}_W{r}" if self.n_rel > 1 else f"g{l}_W"
                    d[key] = self.Ws[l * self.n_rel + r].detach().cpu().numpy().astype(np.float64)
                d[f"g{l}_b"] = self.bs[l].detach().cpu().numpy().astype(np.float64)
            for k in ("Wh", "bh", "Wo", "bo"):
                d[k] = getattr(self, k).detach().cpu().numpy().astype(np.float64)
            return d

        def forward(self, X, A, mask, S):
            if A.dim() == 3:
                A = A.unsqueeze(1)
            if self.broadcast_global:
                B, N, _ = X.shape
                Sb = S[:, None, :].expand(B, N, S.shape[1])
                X = torch.cat([X, Sb], dim=2)
            H = X
            for l in range(self.n_layers):
                Z = self.bs[l].expand(H.shape[0], H.shape[1], -1)
                for r in range(self.n_rel):
                    Z = Z + torch.bmm(A[:, r], H) @ self.Ws[l * self.n_rel + r]
                if self.residual and l > 0:
                    Z = Z + H
                H = torch.relu(Z)
            mf = mask[:, :, None]
            cnt = mask.sum(dim=1, keepdim=True)
            meanp = (H * mf).sum(dim=1) / cnt.clamp(min=1.0)
            Hm = H.masked_fill(mf <= 0, -1e9)
            maxp = Hm.max(dim=1).values
            M = torch.cat([meanp, maxp, S], dim=1)
            Hh = torch.relu(M @ self.Wh + self.bh)
            return Hh @ self.Wo + self.bo


def _tensor_view(X, A, mask, S, y_unr, y_bad, y_cost, clean, device):
    t = lambda a, dtype=torch.float32: torch.as_tensor(np.asarray(a), dtype=dtype, device=device)
    return (t(X), t(A), t(mask), t(S), t(y_unr), t(y_bad), t(y_cost), t(clean))


def train_torch_model(X, A, mask, S, y_unr, y_bad, y_cost, clean, idxs,
                      epochs=180, hidden=32, head=24, seed=0, batch=128, lr=0.004,
                      verbose=False, loss_mode="pointwise", pairs=None, q_weight=0.5,
                      broadcast_global=False, device="cuda", n_layers=2, residual=False, n_rel=1,
                      sample_w=None):
    if sample_w is None:
        sw_np = np.ones(len(X), dtype=np.float32)
    else:
        sw_np = np.asarray(sample_w, dtype=np.float32)
    sw_t = torch.as_tensor(sw_np, dtype=torch.float32, device=device)
    model = TorchGCN(X.shape[2], S.shape[1], hidden, head, seed, broadcast_global,
                     n_layers=n_layers, residual=residual, n_rel=n_rel).to(device)
    Xt, At, mt, St, yut, ybt, yct, clt = _tensor_view(X, A, mask, S, y_unr, y_bad, y_cost, clean, device)
    idxs = np.asarray(idxs)
    pos = float(y_bad[idxs].sum())
    neg = float(len(idxs) - pos)
    pos_w = float(np.clip(neg / max(1.0, pos), 1.0, 4.0))
    is_w = lambda n: n.startswith("Ws") or n in ("Wh", "Wo")
    W_params = [p for n, p in model.named_parameters() if is_w(n)]
    b_params = [p for n, p in model.named_parameters() if not is_w(n)]
    opt = torch.optim.Adam([
        {"params": W_params, "weight_decay": 1e-4},
        {"params": b_params, "weight_decay": 0.0},
    ], lr=lr, betas=(0.9, 0.999), eps=1e-8)
    rng = np.random.RandomState(seed + 77)
    pair_i_local = pair_j_local = None
    if loss_mode == "pairwise" and pairs is not None and len(pairs[0]) > 0:
        pos_map = {int(g): k for k, g in enumerate(idxs)}
        pi = [pos_map[int(g)] for g in pairs[0] if int(g) in pos_map]
        pj = [pos_map[int(g)] for g in pairs[1] if int(g) in pos_map]
        pair_i_local = torch.as_tensor(pi, dtype=torch.long, device=device)
        pair_j_local = torch.as_tensor(pj, dtype=torch.long, device=device)
        pair_w = 0.5 * (sw_t[pair_i_local] + sw_t[pair_j_local])
        pair_w_sum = pair_w.sum().clamp(min=1e-8)
    else:
        pair_w = pair_w_sum = None
    for ep in range(epochs):
        if loss_mode == "pairwise":
            batches = [idxs]
        else:
            perm = rng.permutation(idxs)
            batches = [perm[s:s + batch] for s in range(0, len(perm), batch)]
        tot = 0.0
        nb = 0
        for bi in batches:
            bi_np = np.asarray(bi, dtype=np.int64)
            bidx = torch.as_tensor(bi_np, dtype=torch.long, device=device)
            out = model(Xt[bidx], At[bidx], mt[bidx], St[bidx])
            B = len(bi_np)
            sw = sw_t[bidx]
            wsum = sw.sum().clamp(min=1e-8)
            r_u = out[:, 0] - yut[bidx]
            huber_u = torch.where(torch.abs(r_u) <= 1.0, 0.5 * r_u * r_u, torch.abs(r_u) - 0.5)
            loss_u = (huber_u * sw).sum() / wsum
            logit_bad = out[:, 1]
            p_bad = torch.sigmoid(torch.clamp(logit_bad, -30.0, 30.0))
            yb = ybt[bidx]
            eps = 1e-7
            bce = -(pos_w * yb * torch.log(p_bad + eps) + (1 - yb) * torch.log(1 - p_bad + eps))
            loss_bad = (bce * sw).sum() / wsum
            cl = clt[bidx]
            csw = cl * sw
            cwsum = csw.sum()
            r_c = out[:, 2] - yct[bidx]
            if float(cwsum.detach()) > 0:
                huber_c = torch.where(torch.abs(r_c) <= 1.0, 0.5 * r_c * r_c, torch.abs(r_c) - 0.5)
                loss_c = (huber_c * csw).sum() / cwsum.clamp(min=1e-8)
            else:
                loss_c = torch.zeros((), device=device)
            loss_q = torch.zeros((), device=device)
            if pair_i_local is not None and loss_mode == "pairwise":
                q = out[:, 3]
                margin = q[pair_j_local] - q[pair_i_local]
                loss_q = q_weight * (pair_w * tnf.softplus(margin)).sum() / pair_w_sum
            loss = loss_u + loss_bad + 0.3 * loss_c + loss_q
            opt.zero_grad()
            loss.backward()
            torch.nn.utils.clip_grad_norm_(model.parameters(), 5.0)
            opt.step()
            tot += float(loss.detach().cpu()) * B
            nb += B
        if verbose and (ep % 40 == 0 or ep == epochs - 1):
            print(f"    seed={seed} ep={ep} train_loss={tot/max(1,nb):.4f}", file=sys.stderr)
    return model


def predict_torch(model, X, A, mask, S, idxs, device="cuda"):
    outs = []
    bs = 256
    idxs = np.asarray(idxs)
    Xt, At, mt, St, _, _, _, _ = _tensor_view(X, A, mask, S, np.zeros(len(X)), np.zeros(len(X)),
                                              np.zeros(len(X)), np.zeros(len(X)), device)
    with torch.no_grad():
        for s in range(0, len(idxs), bs):
            bi = torch.as_tensor(idxs[s:s + bs], dtype=torch.long, device=device)
            out = model(Xt[bi], At[bi], mt[bi], St[bi])
            outs.append(out.detach().cpu().numpy().astype(np.float64))
    return np.concatenate(outs, axis=0) if outs else np.zeros((0, 4))


def auc_score(y, score):
    y = np.asarray(y)
    s = np.asarray(score)
    pos = y > 0.5
    neg = ~pos
    npos, nneg = int(pos.sum()), int(neg.sum())
    if npos == 0 or nneg == 0:
        return float("nan")
    # rank-based AUC with tie handling
    order = np.argsort(s)
    ranks = np.empty(len(s), dtype=np.float64)
    ranks[order] = np.arange(1, len(s) + 1)
    ss = s[order]
    # average ranks for ties
    i = 0
    while i < len(ss):
        j = i + 1
        while j < len(ss) and ss[j] == ss[i]:
            j += 1
        if j - i > 1:
            ranks[order[i:j]] = 0.5 * (i + 1 + j)
        i = j
    return float((ranks[pos].sum() - npos * (npos + 1) / 2.0) / (npos * nneg))


def evaluate_ranking(rows, preds, mode="model"):
    """rows and preds aligned; returns metrics over boards with >=2 candidates."""
    by = {}
    for i, r in enumerate(rows):
        by.setdefault(r["board_id"], []).append(i)
    n_boards = 0
    clean_avail = 0
    clean_pick = 0
    exact_best = 0
    pct_ranks = []
    cost_regrets = []
    for bid, idxs in by.items():
        if len(idxs) < 2:
            continue
        n_boards += 1
        rs = [rows[i] for i in idxs]
        tk = [true_key(r) for r in rs]
        best = min(tk)
        any_clean = any(t[0] == 0 for t in tk)
        if any_clean:
            clean_avail += 1
        if mode == "model":
            sel = min(range(len(idxs)), key=lambda j: (
                float(sigmoid(preds[idxs[j], 1])), max(0.0, float(preds[idxs[j], 0])),
                float(preds[idxs[j], 2])))
        elif mode == "model_q":
            sel = min(range(len(idxs)), key=lambda j: float(preds[idxs[j], 3]))
        elif mode == "model_mix":
            sel = min(range(len(idxs)), key=lambda j: (
                3.0 * float(sigmoid(preds[idxs[j], 1])) + max(0.0, float(preds[idxs[j], 0])) +
                0.01 * float(preds[idxs[j], 2])))
        elif mode == "heuristic":
            sel = min(range(len(idxs)), key=lambda j: heur_score(rs[j]))
        elif mode == "random":
            sel = random.randrange(len(idxs))
        elif mode == "oracle":
            sel = min(range(len(idxs)), key=lambda j: tk[j])
        else:
            raise ValueError(mode)
        sk = tk[sel]
        if any_clean and sk[0] == 0:
            clean_pick += 1
        if sk[:4] == best[:4]:
            exact_best += 1
        better = sum(1 for t in tk if t < sk)
        pct_ranks.append(better / max(1, len(idxs) - 1))
        if sk[0] == 0 and best[0] == 0 and best[4] > 0:
            cost_regrets.append((sk[4] - best[4]) / best[4])
    out = {
        "boards": n_boards,
        "clean_avail": clean_avail,
        "clean_pick_rate": clean_pick / max(1, clean_avail),
        "exact_best_rate": exact_best / max(1, n_boards),
        "mean_better_frac": float(np.mean(pct_ranks)) if pct_ranks else 0.0,
        "mean_cost_regret": float(np.mean(cost_regrets)) if cost_regrets else 0.0,
    }
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("data")
    ap.add_argument("--folds", type=int, default=5)
    ap.add_argument("--epochs", type=int, default=180)
    ap.add_argument("--hidden", type=int, default=32)
    ap.add_argument("--head", type=int, default=24)
    ap.add_argument("--seeds", type=int, default=2)
    ap.add_argument("--batch", type=int, default=128)
    ap.add_argument("--lr", type=float, default=0.004)
    ap.add_argument("--verbose", action="store_true")
    ap.add_argument("--loss", choices=["pointwise", "pairwise"], default="pointwise")
    ap.add_argument("--q-weight", type=float, default=0.5)
    ap.add_argument("--save-preds", default="")
    ap.add_argument("--save-model", default="", help="fit fresh ensemble on ALL rows after CV and save .npz")
    ap.add_argument("--full-seeds", type=int, default=4, help="seeds for --save-model ensemble")
    ap.add_argument("--split-seed", type=int, default=12345)
    ap.add_argument("--broadcast-global", action="store_true",
                    help="broadcast standardized board scalars into every node before GCN layer 1")
    ap.add_argument("--group-by", choices=["board", "repo", "owner"], default="board",
                    help="group key for CV folds (repo/owner groups near-duplicate boards)")
    ap.add_argument("--device", choices=["auto", "cpu", "cuda"], default="auto",
                    help="training device: auto uses CUDA when PyTorch is available, else numpy CPU")
    ap.add_argument("--backend", choices=["auto", "numpy", "torch"], default="auto",
                    help="training backend: auto uses PyTorch (CPU or CUDA per --device) when importable, else numpy")
    ap.add_argument("--layers", type=int, default=2, help="number of GCN layers (>=2)")
    ap.add_argument("--residual", action="store_true",
                    help="residual connections between GCN layers (l>=1)")
    ap.add_argument("--attempt-weight", action="store_true",
                    help="weight rows by label reliability sqrt(label_attempts/16), clipped [0.5,1.5]")
    ap.add_argument("--relations", type=int, default=3, choices=[1, 3],
                    help="graph edge channels: 1 legacy combined, 3 net/prox-strong/prox-weak")
    args = ap.parse_args()
    if args.layers < 2:
        raise SystemExit("--layers must be >= 2")
    print(f"arch=gnn layers={args.layers} hidden={args.hidden} head={args.head} "
          f"residual={bool(args.residual)} broadcast_global={bool(args.broadcast_global)} "
          f"relations={args.relations}", flush=True)

    device = args.device
    if args.backend == "numpy":
        if device == "cuda":
            raise SystemExit("--device cuda requires --backend torch")
        device = "cpu"
        use_torch = False
    elif args.backend == "torch":
        if torch is None:
            raise SystemExit("--backend torch requested, but PyTorch is unavailable")
        use_torch = True
        if device == "auto":
            device = "cuda" if torch.cuda.is_available() else "cpu"
        if device == "cuda" and not torch.cuda.is_available():
            raise SystemExit("--device cuda requested, but PyTorch CUDA is unavailable")
    else:
        if device == "cuda" and (torch is None or not torch.cuda.is_available()):
            raise SystemExit("--device cuda requested, but PyTorch CUDA is unavailable")
        if torch is not None and (device == "cuda" or (device == "auto" and torch.cuda.is_available())):
            device, use_torch = "cuda", True
        elif torch is not None:
            device, use_torch = "cpu", True
        else:
            device, use_torch = "cpu", False
    if use_torch:
        if device == "cuda":
            print(f"device=cuda torch={torch.__version__} gpu={torch.cuda.get_device_name(0)}", flush=True)
        else:
            print(f"device=cpu torch={torch.__version__} gpu={torch.get_num_threads()} threads", flush=True)
    else:
        print("device=cpu numpy", flush=True)

    rows, X, A, mask, Sraw, y_unr, y_drc, y_bad, y_cost, clean, boards, meta = load_dataset(args.data, relations=args.relations)
    n = len(rows)
    if args.attempt_weight:
        att = np.asarray([max(1.0, float(r.get("label_attempts") or 16)) for r in rows], dtype=np.float64)
        sample_w = np.clip(np.sqrt(att / 16.0), 0.5, 1.5)
    else:
        sample_w = None
    board_list = sorted(set(boards))
    if args.group_by == "repo":
        row_group = [str(r.get("repo") or boards[i]) for i, r in enumerate(rows)]
    elif args.group_by == "owner":
        row_group = [str(r.get("repo") or boards[i]).split("/")[0] for i, r in enumerate(rows)]
    else:
        row_group = list(boards)
    group_list = sorted(set(row_group))
    rng = random.Random(args.split_seed)
    rng.shuffle(group_list)
    k = max(2, min(args.folds, len(group_list)))
    group_fold = {g: i % k for i, g in enumerate(group_list)}
    folds = [np.array([i for i in range(n) if group_fold[row_group[i]] == f], dtype=int) for f in range(k)]
    # continuous severity used for pairwise listwise ranking inside each board
    sev = 10.0 * y_bad + y_unr + y_drc + 0.001 * np.maximum(0.0, np.asarray(
        [float(r.get("copper_cost") or 0.0) for r in rows]))
    print(f"rows={n} boards={len(board_list)} groups={len(group_list)}({args.group_by}) folds={k} max_n={meta['max_n']} "
          f"node_feat={meta['n_node_feat']} scalar={meta['n_scalar']} dropped={meta['dropped']}")
    print(f"bad={int(y_bad.sum())}/{n} clean={int(clean.sum())}/{n} "
          f"drc_err_rows={int((y_drc > 0).sum())}")

    # collect out-of-fold predictions averaged over seeds
    pred_sum = np.zeros((n, 4), dtype=np.float64)
    pred_cnt = np.zeros(n, dtype=np.float64)
    fold_reports = []
    for f in range(k):
        te = folds[f]
        tr = np.concatenate([folds[g] for g in range(k) if g != f])
        # standardize node + scalar features on training rows
        node_sum = np.zeros(X.shape[2])
        node_sq = np.zeros(X.shape[2])
        node_cnt = float(mask[tr].sum())
        for i in tr:
            m = mask[i] > 0
            node_sum += X[i, m].sum(axis=0)
            node_sq += (X[i, m] ** 2).sum(axis=0)
        nmu = node_sum / max(1.0, node_cnt)
        nsd = np.sqrt(np.maximum(1e-8, node_sq / max(1.0, node_cnt) - nmu ** 2))
        nsd = np.where(nsd < 1e-3, 1.0, nsd)
        smu = Sraw[tr].mean(axis=0)
        ssd = Sraw[tr].std(axis=0)
        ssd = np.where(ssd < 1e-5, 1.0, ssd)
        Xn = (X - nmu[None, None, :]) / nsd[None, None, :]
        Xn = np.clip(Xn, -5.0, 5.0) * mask[:, :, None]
        Sn = np.clip((Sraw - smu[None, :]) / ssd[None, :], -5.0, 5.0)

        pairs = None
        if args.loss == "pairwise":
            tr_set = set(int(i) for i in tr)
            pi, pj = [], []
            by_board = {}
            for i in range(n):
                by_board.setdefault(boards[i], []).append(i)
            for bid, members in by_board.items():
                mem = [i for i in members if i in tr_set]
                for a in range(len(mem)):
                    for b in range(len(mem)):
                        if a != b and sev[mem[a]] > sev[mem[b]] + 0.05:
                            pi.append(mem[a])
                            pj.append(mem[b])
            pairs = (np.asarray(pi, dtype=int), np.asarray(pj, dtype=int))
        preds_seeds = []
        for s in range(args.seeds):
            if use_torch:
                model = train_torch_model(Xn, A, mask, Sn, y_unr, y_bad, y_cost, clean, tr,
                                          epochs=args.epochs, hidden=args.hidden, head=args.head,
                                          seed=1000 * f + 37 * s + 1, batch=args.batch, lr=args.lr,
                                          verbose=args.verbose, loss_mode=args.loss, pairs=pairs,
                                          q_weight=args.q_weight, broadcast_global=args.broadcast_global,
                                          device=device, n_layers=args.layers, residual=args.residual,
                                          n_rel=args.relations, sample_w=sample_w)
                p = predict_torch(model, Xn, A, mask, Sn, te, device=device)
            else:
                model = train_model(Xn, A, mask, Sn, y_unr, y_bad, y_cost, clean, tr,
                                    epochs=args.epochs, hidden=args.hidden, head=args.head,
                                    seed=1000 * f + 37 * s + 1, batch=args.batch, lr=args.lr,
                                    verbose=args.verbose, loss_mode=args.loss, pairs=pairs,
                                    q_weight=args.q_weight, broadcast_global=args.broadcast_global,
                                    n_layers=args.layers, residual=args.residual,
                                    n_rel=args.relations, sample_w=sample_w)
                p = predict(model, Xn, A, mask, Sn, te)
            preds_seeds.append(p)
        p_te = np.mean(preds_seeds, axis=0)
        pred_sum[te] += p_te
        pred_cnt[te] += 1.0
        # fold stats
        yb = y_bad[te]
        pu = p_te[:, 0]
        pb = sigmoid(p_te[:, 1])
        mae_u = float(np.mean(np.abs(np.maximum(0, pu) - y_unr[te])))
        fold_reports.append({
            "fold": f, "n_val": int(len(te)), "n_boards": len(set(boards[i] for i in te)),
            "mae_unrouted": mae_u, "auc_bad": auc_score(yb, pb),
            "acc_bad": float(((pb >= 0.5) == (yb >= 0.5)).mean()),
            "mean_p_bad": float(pb.mean()), "mean_y_bad": float(yb.mean()),
        })
        print(f"fold {f}: val={len(te)} boards={fold_reports[-1]['n_boards']} "
              f"mae_unr={mae_u:.2f} auc_bad={fold_reports[-1]['auc_bad']:.3f} "
              f"acc_bad={fold_reports[-1]['acc_bad']:.3f}")

    preds = pred_sum / np.maximum(1.0, pred_cnt[:, None])
    p_bad_all = sigmoid(preds[:, 1])
    print("\n== held-out (grouped by board) ==")
    print(f"unrouted MAE={np.mean(np.abs(np.maximum(0,preds[:,0])-y_unr)):.3f} "
          f"corr={np.corrcoef(np.maximum(0,preds[:,0]), y_unr)[0,1]:+.3f}")
    print(f"bad AUC={auc_score(y_bad, p_bad_all):.3f} acc={((p_bad_all>=0.5)==(y_bad>=0.5)).mean():.3f}")
    clean_idx = clean > 0.5
    if clean_idx.sum() > 4:
        pc = preds[clean_idx, 2]
        yc = y_cost[clean_idx]
        print(f"clean copper_cost log MAE={np.mean(np.abs(pc-yc)):.4f} corr={np.corrcoef(pc,yc)[0,1]:+.3f}")

    results = {}
    modes = ["model", "heuristic", "oracle"]
    if args.loss == "pairwise":
        modes = ["model_q", "model_mix", "model", "heuristic", "oracle"]
    for mode in modes:
        results[mode] = evaluate_ranking(rows, preds, mode)
    # random expectation
    random.seed(7)
    r_acc = [evaluate_ranking(rows, preds, "random") for _ in range(30)]
    results["random"] = {kk: float(np.mean([r[kk] for r in r_acc])) for kk in r_acc[0]}
    print("\n== candidate-pool ranking (held-out boards, >=2 cands) ==")
    ordered_modes = ["oracle"] + [m for m in modes if m.startswith("model")] + ["heuristic", "random"]
    for mode in ordered_modes:
        r = results[mode]
        print(f"{mode:9s}: clean_pick={r['clean_pick_rate']:.3f} exact_best={r['exact_best_rate']:.3f} "
              f"better_frac={r['mean_better_frac']:.3f} cost_regret={r['mean_cost_regret']:.3f} "
              f"(boards={r['boards']})")
    # Same comparison restricted to the base auto-placement pool (RS + final).
    base_idx = [i for i, r in enumerate(rows) if not r.get("perturbed")]
    if base_idx:
        rows_b = [rows[i] for i in base_idx]
        preds_b = preds[base_idx]
        print("\n== base-candidate pool only (RS + final, no perturbations) ==")
        for mode in ordered_modes:
            rb = evaluate_ranking(rows_b, preds_b, mode) if mode != "random" else None
            if mode == "random":
                random.seed(9)
                acc = [evaluate_ranking(rows_b, preds_b, "random") for _ in range(30)]
                rb = {kk: float(np.mean([a[kk] for a in acc])) for kk in acc[0]}
            print(f"{mode:9s}: clean_pick={rb['clean_pick_rate']:.3f} exact_best={rb['exact_best_rate']:.3f} "
                  f"better_frac={rb['mean_better_frac']:.3f} cost_regret={rb['mean_cost_regret']:.3f} "
                  f"(boards={rb['boards']})")

    # Subset breakdown: synthetic vs real, old real vs round4 real.
    subsets = {
        "syn": [i for i, r in enumerate(rows) if not r.get("repo")],
        "real": [i for i, r in enumerate(rows) if r.get("repo")],
    }
    def _kb(b):
        if not b or b[0] != "k" or not b[1:].isdigit():
            return -1
        return int(b[1:])
    subsets["real_old"] = [i for i in subsets["real"] if _kb(rows[i].get("board_id")) < 300]
    subsets["real_r4"] = [i for i in subsets["real"] if 300 <= _kb(rows[i].get("board_id")) < 363]
    subsets["real_v3"] = [i for i in subsets["real"] if _kb(rows[i].get("board_id")) >= 363]
    if any(subsets[k] for k in ("syn", "real")) and len(subsets["real"]) and len(subsets["syn"]):
        print("\n== subset breakdown (model_q / heuristic clean_pick, exact_best, cost_regret) ==")
        for sname, idxs in subsets.items():
            if len(idxs) < 2:
                continue
            rs = [rows[i] for i in idxs]
            ps = preds[idxs]
            rq = evaluate_ranking(rs, ps, "model_q")
            rh = evaluate_ranking(rs, ps, "heuristic")
            print(f"{sname:8s} (boards={rq['boards']}): "
                  f"model_q {rq['clean_pick_rate']:.3f}/{rq['exact_best_rate']:.3f}/{rq['mean_cost_regret']:.3f}  "
                  f"heur {rh['clean_pick_rate']:.3f}/{rh['exact_best_rate']:.3f}/{rh['mean_cost_regret']:.3f}")

    if args.save_preds:
        with open(args.save_preds, "w") as f:
            for i, r in enumerate(rows):
                f.write(json.dumps({
                    "board_id": r["board_id"], "tag": r["tag"], "perturbed": r.get("perturbed"),
                    "y_unrouted": float(y_unr[i]), "y_drc": float(y_drc[i]),
                    "y_bad": float(y_bad[i]), "copper_cost": r.get("copper_cost"),
                    "pred_unrouted": float(max(0, preds[i, 0])),
                    "pred_p_bad": float(p_bad_all[i]),
                    "pred_cost_log": float(preds[i, 2]),
                    "pred_quality": float(preds[i, 3]),
                    "heur": heur_score(r),
                }) + "\n")
        print("predictions ->", args.save_preds)

    if args.save_model:
        # Fit a deployable ensemble on all rows (no held-out split) using the
        # same training procedure and normalization as the CV models.
        tr_all = np.arange(n, dtype=int)
        node_sum = np.zeros(X.shape[2])
        node_sq = np.zeros(X.shape[2])
        node_cnt = float(mask.sum())
        for i in tr_all:
            m = mask[i] > 0
            node_sum += X[i, m].sum(axis=0)
            node_sq += (X[i, m] ** 2).sum(axis=0)
        nmu = node_sum / max(1.0, node_cnt)
        nsd = np.sqrt(np.maximum(1e-8, node_sq / max(1.0, node_cnt) - nmu ** 2))
        nsd = np.where(nsd < 1e-3, 1.0, nsd)
        smu = Sraw.mean(axis=0)
        ssd = Sraw.std(axis=0)
        ssd = np.where(ssd < 1e-5, 1.0, ssd)
        Xn_all = (X - nmu[None, None, :]) / nsd[None, None, :]
        Xn_all = np.clip(Xn_all, -5.0, 5.0) * mask[:, :, None]
        Sn_all = np.clip((Sraw - smu[None, :]) / ssd[None, :], -5.0, 5.0)
        pairs_all = None
        if args.loss == "pairwise":
            pi, pj = [], []
            by_board = {}
            for i in range(n):
                by_board.setdefault(boards[i], []).append(i)
            for bid, mem in by_board.items():
                for a in range(len(mem)):
                    for b in range(len(mem)):
                        if a != b and sev[mem[a]] > sev[mem[b]] + 0.05:
                            pi.append(mem[a])
                            pj.append(mem[b])
            pairs_all = (np.asarray(pi, dtype=int), np.asarray(pj, dtype=int))
        saved = {
            "nmu": nmu, "nsd": nsd, "smu": smu, "ssd": ssd,
            "hidden": np.asarray(args.hidden), "head": np.asarray(args.head),
            "n_node_feat": np.asarray(X.shape[2]), "n_scalar": np.asarray(Sraw.shape[1]),
            "node_names": np.asarray(NODE_NAMES), "scalar_names": np.asarray(SCALAR_NAMES),
            "loss": np.asarray(args.loss), "epochs": np.asarray(args.epochs),
            "n_train_rows": np.asarray(n), "n_train_boards": np.asarray(len(board_list)),
            "broadcast_global": np.asarray(bool(args.broadcast_global)),
            "n_layers": np.asarray(args.layers), "residual": np.asarray(bool(args.residual)),
            "n_rel": np.asarray(args.relations),
        }
        print(f"fitting deployable ensemble on all {n} rows ({len(board_list)} boards), "
              f"seeds={args.full_seeds} ...", file=sys.stderr)
        for s in range(args.full_seeds):
            if use_torch:
                model = train_torch_model(Xn_all, A, mask, Sn_all, y_unr, y_bad, y_cost, clean, tr_all,
                                          epochs=args.epochs, hidden=args.hidden, head=args.head,
                                          seed=9000 + 37 * s + 1, batch=args.batch, lr=args.lr,
                                          verbose=args.verbose, loss_mode=args.loss, pairs=pairs_all,
                                          q_weight=args.q_weight, broadcast_global=args.broadcast_global,
                                          device=device, n_layers=args.layers, residual=args.residual,
                                          n_rel=args.relations, sample_w=sample_w)
            else:
                model = train_model(Xn_all, A, mask, Sn_all, y_unr, y_bad, y_cost, clean, tr_all,
                                    epochs=args.epochs, hidden=args.hidden, head=args.head,
                                    seed=9000 + 37 * s + 1, batch=args.batch, lr=args.lr,
                                    verbose=args.verbose, loss_mode=args.loss, pairs=pairs_all,
                                    q_weight=args.q_weight, broadcast_global=args.broadcast_global,
                                    n_layers=args.layers, residual=args.residual,
                                    n_rel=args.relations, sample_w=sample_w)
            for p, val in model.export().items():
                saved[f"m{s}_{p}"] = np.asarray(val, dtype=np.float64)
        saved["n_models"] = np.asarray(args.full_seeds)
        # Uncompressed npz: read natively by src/gnn.rs (Rust inference) and np.load.
        np.savez(args.save_model, **saved)
        print("model ->", args.save_model)


def load_ensemble_npz(z):
    """Load saved place_gnn npz(s) into TinyGCN objects (new + legacy schema)."""
    node_names = [str(x) for x in z["node_names"]]
    scalar_names = [str(x) for x in z["scalar_names"]]
    for nm in node_names:
        if nm not in NODE_NAMES:
            raise SystemExit(f"unknown node feature in model: {nm}")
    for nm in scalar_names:
        if nm not in SCALAR_NAMES:
            raise SystemExit(f"unknown scalar feature in model: {nm}")
    hidden = int(z["hidden"])
    head = int(z["head"])
    n_models = int(z["n_models"])
    n_layers = int(z["n_layers"]) if "n_layers" in z.files else 2
    residual = bool(z["residual"]) if "residual" in z.files else False
    broadcast_global = bool(z["broadcast_global"]) if "broadcast_global" in z.files else False
    n_rel = int(z["n_rel"]) if "n_rel" in z.files else 1
    node_names_model = [str(x) for x in z["node_names"]]
    scalar_names_model = [str(x) for x in z["scalar_names"]]
    nmu, nsd, smu, ssd = z["nmu"], z["nsd"], z["smu"], z["ssd"]
    # Feature-name mapping for legacy v1 checkpoints: columns are selected by name.
    node_idx = [NODE_NAMES.index(n) for n in node_names_model]
    scalar_idx = [SCALAR_NAMES.index(n) for n in scalar_names_model]
    models = []
    for s in range(n_models):
        m = TinyGCN(len(node_names_model), len(scalar_names_model), hidden, head, seed=0,
                    broadcast_global=broadcast_global, n_layers=n_layers, residual=residual,
                    n_rel=n_rel)
        if f"m{s}_g0_W" in z.files or f"m{s}_g0_W0" in z.files:
            for l in range(n_layers):
                for r in range(n_rel):
                    key = f"m{s}_g{l}_W{r}" if n_rel > 1 else f"m{s}_g{l}_W"
                    m.Ws[l][r] = np.asarray(z[key], dtype=np.float64)
                m.bs[l] = np.asarray(z[f"m{s}_g{l}_b"], dtype=np.float64)
            for k in ("Wh", "bh", "Wo", "bo"):
                setattr(m, k, np.asarray(z[f"m{s}_{k}"], dtype=np.float64))
        else:
            if n_layers != 2:
                raise SystemExit("legacy npz only supports 2 layers")
            m.Ws[0][0] = np.asarray(z[f"m{s}_W1"], dtype=np.float64)
            m.bs[0] = np.asarray(z[f"m{s}_b1"], dtype=np.float64)
            m.Ws[1][0] = np.asarray(z[f"m{s}_W2"], dtype=np.float64)
            m.bs[1] = np.asarray(z[f"m{s}_b2"], dtype=np.float64)
            m.Wh = np.asarray(z[f"m{s}_W3"], dtype=np.float64)
            m.bh = np.asarray(z[f"m{s}_b3"], dtype=np.float64)
            m.Wo = np.asarray(z[f"m{s}_W4"], dtype=np.float64)
            m.bo = np.asarray(z[f"m{s}_b4"], dtype=np.float64)
        models.append(m)
    return models, {"nmu": nmu, "nsd": nsd, "smu": smu, "ssd": ssd, "hidden": hidden, "head": head,
                    "n_models": n_models, "n_layers": n_layers, "residual": residual,
                    "broadcast_global": broadcast_global, "n_rel": n_rel,
                    "node_names_model": node_names_model, "scalar_names_model": scalar_names_model,
                    "node_idx": node_idx, "scalar_idx": scalar_idx}


if __name__ == "__main__":
    main()
