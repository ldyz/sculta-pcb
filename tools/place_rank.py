#!/usr/bin/env python3
"""Rank placement candidates with a saved place_gnn ensemble.

Usage:
  python3 tools/place_rank.py MODEL.npz CANDIDATES.jsonl [--out ranked.jsonl] [--top 8]

CANDIDATES.jsonl rows need graph/feature fields (nodes, nets, feat, region/hpwl/...).
Rows may or may not have routing labels; if they do, ranking accuracy vs heuristic is also reported.
Lower pred_quality is better (same convention as training: worse candidates get larger q).
"""
import argparse
import json
import math
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import numpy as np
import place_gnn as pg


def featurize(rows, n_rel=1, node_idx=None, scalar_idx=None):
    max_n = max(len(r["nodes"]) for r in rows)
    Xlist = [pg.build_node_features(r) for r in rows]
    if node_idx is not None:
        Xlist = [x[:, node_idx] for x in Xlist]
    nf = Xlist[0].shape[1]
    X = np.zeros((len(rows), max_n, nf), dtype=np.float64)
    mask = np.zeros((len(rows), max_n), dtype=np.float64)
    for i, xi in enumerate(Xlist):
        n = xi.shape[0]
        X[i, :n] = xi
        mask[i, :n] = 1.0
    A = np.stack([pg.build_adjacency(r, max_n, relations=n_rel) for r in rows])
    if A.ndim == 3:
        A = A[:, None, :, :]
    A = A.astype(np.float64)
    S = np.stack([pg.build_scalar_features(r) for r in rows]).astype(np.float64)
    if scalar_idx is not None:
        S = S[:, scalar_idx]
    return X, A, mask, S


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("model")
    ap.add_argument("data")
    ap.add_argument("--out", default="")
    ap.add_argument("--top", type=int, default=0, help="print only top N rows (default all)")
    ap.add_argument("--clip", type=float, default=5.0, help="clip standardized features to [-clip,clip] (0 disables)")
    args = ap.parse_args()

    z = np.load(args.model, allow_pickle=False)
    models, mi = pg.load_ensemble_npz(z)
    hidden, head, n_models = mi["hidden"], mi["head"], mi["n_models"]
    nmu, nsd, smu, ssd = mi["nmu"], mi["nsd"], mi["smu"], mi["ssd"]

    rows = []
    for line in open(args.data):
        line = line.strip()
        if not line:
            continue
        r = json.loads(line)
        if not r.get("nodes") or not r.get("nets") or "feat" not in r:
            continue
        rows.append(r)
    if not rows:
        raise SystemExit("no usable candidate rows with graph/features")
    X, A, mask, Sraw = featurize(rows, n_rel=mi["n_rel"],
                                 node_idx=np.asarray(mi["node_idx"]) if mi["node_idx"] != list(range(len(pg.NODE_NAMES))) else None,
                                 scalar_idx=np.asarray(mi["scalar_idx"]) if mi["scalar_idx"] != list(range(len(pg.SCALAR_NAMES))) else None)
    Xn = (X - nmu[None, None, :]) / nsd[None, None, :] * mask[:, :, None]
    Sn = (Sraw - smu[None, :]) / ssd[None, :]
    if args.clip > 0:
        Xn = np.clip(Xn, -args.clip, args.clip) * mask[:, :, None]
        Sn = np.clip(Sn, -args.clip, args.clip)

    outs = []
    for m in models:
        out, _ = m.forward(Xn, A, mask, Sn)
        outs.append(out)
    P = np.mean(outs, axis=0)

    recs = []
    for i, r in enumerate(rows):
        rec = {
            "board_id": r.get("board_id", "?"),
            "tag": r.get("tag", f"c{i}"),
            "perturbed": bool(r.get("perturbed", False)),
            "pred_unrouted": float(max(0.0, P[i, 0])),
            "pred_p_bad": float(pg.sigmoid(P[i, 1])),
            "pred_cost_log": float(P[i, 2]),
            "pred_quality": float(P[i, 3]),
            "heur": float(pg.heur_score(r)),
        }
        if r.get("unrouted") is not None:
            rec["unrouted"] = int(r.get("unrouted") or 0)
            rec["drc_errors"] = int(r.get("drc_errors") or 0)
            rec["copper_cost"] = r.get("copper_cost")
            rec["bad"] = bool(rec["unrouted"] > 0 or rec["drc_errors"] > 0)
        recs.append(rec)
    # lower quality = better; heuristic lower = better
    recs_sorted = sorted(recs, key=lambda x: x["pred_quality"])
    print(f"model={args.model} rows={len(recs)} models={n_models} "
          f"loss={str(z['loss'])} train_rows={int(z['n_train_rows'])} train_boards={int(z['n_train_boards'])}")
    print("rank  tag             quality    p_bad   unr_pred  cost_log    heur   [actual unr/drc/cost]")
    show = args.top if args.top > 0 else len(recs_sorted)
    for k, rec in enumerate(recs_sorted[:show], 1):
        act = ""
        if "bad" in rec:
            act = f"  [{rec['unrouted']}/{rec['drc_errors']}/{rec['copper_cost']}]"
        print(f"{k:4d}  {rec['tag']:14s} {rec['pred_quality']:9.3f} {rec['pred_p_bad']:7.3f} "
              f"{rec['pred_unrouted']:8.3f} {rec['pred_cost_log']:8.3f} {rec['heur']:8.2f}{act}")

    if all("bad" in r for r in recs) and len(recs) > 1:
        by = {}
        for r in recs:
            by.setdefault(r["board_id"], []).append(r)
        n_clean_avail = 0
        clean_m = clean_h = 0
        cost_m = cost_h = 0.0
        for bid, rs in by.items():
            best_m = min(rs, key=lambda x: x["pred_quality"])
            best_h = min(rs, key=lambda x: x["heur"])
            oracle = min(rs, key=lambda x: (int(x["bad"]), x["unrouted"] + x["drc_errors"],
                                            x["unrouted"], x["drc_errors"],
                                            float(x.get("copper_cost") or 0.0)))
            clean_av = any(not x["bad"] for x in rs)
            if clean_av:
                n_clean_avail += 1
                clean_m += int(not best_m["bad"])
                clean_h += int(not best_h["bad"])
            cost_m += float(best_m.get("copper_cost") or 0.0)
            cost_h += float(best_h.get("copper_cost") or 0.0)
            print(f"select {bid}: model={best_m['tag']}(bad={best_m['bad']},q={best_m['pred_quality']:.2f}) "
                  f"heur={best_h['tag']}(bad={best_h['bad']},h={best_h['heur']:.1f}) "
                  f"oracle={oracle['tag']}(cost={oracle.get('copper_cost')})")
        print(f"clean_pick: model={clean_m}/{n_clean_avail} heuristic={clean_h}/{n_clean_avail}; "
              f"mean copper_cost: model={cost_m/len(by):.1f} heuristic={cost_h/len(by):.1f}")

    if args.out:
        with open(args.out, "w") as f:
            for rec in recs_sorted:
                f.write(json.dumps(rec) + "\n")
        print("ranked ->", args.out)


if __name__ == "__main__":
    main()
