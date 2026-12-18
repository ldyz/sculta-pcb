#!/usr/bin/env python3
"""Evaluate net priority orders with the native router.

Runs `sculta-pcb board` on selected candidate layouts once per mode
(default, heuristics, GNN model priority) and records structured route
summary rows via SCULTA_PCB_ROUTE_LOG.

Modes: default, hpwl_desc, hpwl_asc, pins_desc, model, random
"""
import argparse, json, os, random, re, shutil, subprocess, sys, time
from concurrent.futures import ThreadPoolExecutor

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import route_gnn as rg


def load_fp_map():
    p = os.path.join(rg.ROOT, "data", "kicad_boards_v2.jsonl")
    out = {}
    if os.path.exists(p):
        for l in open(p):
            if not l.strip():
                continue
            x = json.loads(l)
            if x.get("fp_dir"):
                out[(x.get("repo"), x.get("rel"))] = x["fp_dir"]
    return out


def build_order(mode, model_bundle, row, spipe_path):
    if mode == "default":
        return None
    if mode == "random":
        lay = rg.extract_layout(row, spipe_path)
        names = list(lay["net_names"]); random.Random(row.get("tag", "x")).shuffle(names)
        return names
    if mode in ("model", "model_asc"):
        model, meta, mean, std = model_bundle
        order, _s, _lay = rg.rank_layout(model, meta, mean, std, row, spipe_path, device="cpu")
        return order if mode == "model" else list(reversed(order))
    lay = rg.extract_layout(row, spipe_path)
    names = lay["net_names"]; X = lay["X"]
    if mode == "hpwl_desc":
        idx = rg.ALL_FEATS.index("hpwl_center"); sign = -1
    elif mode == "hpwl_asc":
        idx = rg.ALL_FEATS.index("hpwl_center"); sign = 1
    elif mode == "pins_desc":
        idx = rg.ALL_FEATS.index("n_pins"); sign = -1
    else:
        raise SystemExit(f"unknown mode {mode}")
    order = sorted(range(len(names)), key=lambda i: (sign * float(X[i, idx]), names[i]))
    return [names[i] for i in order]


def parse_summary(log_path):
    if not os.path.exists(log_path):
        return None
    rows = []
    for l in open(log_path):
        if not l.strip():
            continue
        try:
            x = json.loads(l)
        except Exception:
            continue
        if x.get("result"):
            rows.append(x)
    return rows[-1] if rows else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--dataset", default="data/place_dataset_real_kicad_all.jsonl")
    ap.add_argument("--spipe-template", default="", help="e.g. /tmp/place433_rerun/scored/{tag}/cand.spipe")
    ap.add_argument("--tags", default="")
    ap.add_argument("--split-file", default="data/route_splits.json")
    ap.add_argument("--split", default="test", choices=["train", "val", "test"])
    ap.add_argument("--modes", default="default,hpwl_desc,model")
    ap.add_argument("--model", default="data/route_gnn.pt")
    ap.add_argument("--attempts", type=int, default=16)
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--timeout", type=int, default=300)
    ap.add_argument("--out", required=True)
    ap.add_argument("--workdir", default="/tmp/sculta_route_eval")
    ap.add_argument("--sculta", default="~/bin/sculta-pcb")
    ap.add_argument("--clean-only-tags", action="store_true", help="skip layouts whose dataset label is clean")
    ap.add_argument("--skip-clean-tags", action="store_true")
    args = ap.parse_args()

    sculta = os.path.abspath(os.path.expanduser(args.sculta))
    rows = [json.loads(l) for l in open(args.dataset) if l.strip()]
    tag_to_row = {}
    for r in rows:
        t = r["tag"] if args.spipe_template else f"{r['board_id']}_{r['tag']}"
        tag_to_row[t] = r
    if args.tags:
        tags = [t.strip() for t in args.tags.split(",") if t.strip()]
    else:
        sp = json.load(open(args.split_file))
        tags = sp.get(f"{args.split}_tags", [])
        tags = [t for t in tags if t in tag_to_row]
    if args.skip_clean_tags:
        keep = []
        for t in tags:
            r = tag_to_row[t]
            if (r.get("unrouted") or 0) > 0:
                keep.append(t)
        tags = keep
    modes = [m.strip() for m in args.modes.split(",") if m.strip()]
    model_bundle = None
    if "model" in modes or "model_asc" in modes:
        model_bundle = rg.load_model(args.model, device="cpu")
    fp_map = load_fp_map() if not args.spipe_template else {}
    os.makedirs(args.workdir, exist_ok=True)
    jobs = []
    for t in tags:
        row = tag_to_row[t]
        if args.spipe_template:
            spipe = args.spipe_template.format(tag=row["tag"], board_id=row["board_id"])
            tag_id = t
        else:
            spipe = rg.find_spipe(row["board_id"], row["tag"])
            tag_id = t
        if not spipe or not os.path.exists(spipe):
            print(f"skip {t}: missing spipe {spipe}", file=sys.stderr)
            continue
        orders = {}
        for m in modes:
            orders[m] = build_order(m, model_bundle, row, spipe)
        for m in modes:
            jobs.append((t, row, spipe, m, orders[m]))

    def run(job):
        t, row, spipe, mode, order = job
        key = f"{mode}__{t}"
        d = os.path.join(args.workdir, "ws", key)
        shutil.rmtree(d, ignore_errors=True)
        os.makedirs(d, exist_ok=True)
        lg = os.path.join(args.workdir, "logs", key + ".jsonl")
        os.makedirs(os.path.dirname(lg), exist_ok=True)
        if os.path.exists(lg):
            os.remove(lg)
        env = os.environ.copy()
        env["SCULTA_PCB_ROUTE_ATTEMPTS"] = str(args.attempts)
        env["SCULTA_PCB_ROUTE_LOG"] = lg
        env["SCULTA_PCB_ROUTE_TAG"] = key
        if order is not None:
            env["SCULTA_PCB_ROUTE_PRIORITY"] = ",".join(order)
        fp = fp_map.get((row.get("repo"), row.get("rel")))
        if fp:
            env["SCULTA_PCB_FP_EXTRA"] = fp
        t0 = time.time()
        try:
            p = subprocess.run([sculta, "board", spipe, "--out", d, "--no-fab", "--no-schematic"],
                               capture_output=True, text=True, env=env, timeout=args.timeout)
            rc = p.returncode; out = p.stdout or ""
            err = (p.stderr or "")[-200:]
        except subprocess.TimeoutExpired:
            rc, out, err = 124, "", "timeout"
        secs = round(time.time() - t0, 2)
        summ = parse_summary(lg)
        if summ is None:
            m = re.search(r"ROUTE:\s+(\w+)\s+unrouted=(\d+)", out)
            unr = int(m.group(2)) if m else None
            status = m.group(1) if m else "ERR"
            used = None; failed = None
            if rc != 0:
                status = "ERR"
        else:
            unr = summ.get("unrouted"); status = "CLEAN" if unr == 0 else "INCOMPLETE"
            used = summ.get("used"); failed = summ.get("nets_failed")
        shutil.rmtree(d, ignore_errors=True)
        return {"tag": t, "mode": mode, "row_unrouted": row.get("unrouted"), "unrouted": unr,
                "status": status, "used": used, "wall_seconds": secs, "rc": rc,
                "nets_failed": failed, "error": err if rc != 0 else ""}

    t0 = time.time(); results = []
    with ThreadPoolExecutor(max_workers=max(1, args.workers)) as ex:
        for r in ex.map(run, jobs):
            results.append(r)
            if len(results) % max(1, len(modes)) == 0:
                print(f"[{len(results)}/{len(jobs)}] {r['mode']:10s} {r['tag']:14s} unr={r['unrouted']} used={r['used']} {r['wall_seconds']}s", flush=True)
    with open(args.out, "w") as f:
        for r in results:
            f.write(json.dumps(r) + "\n")
    # summary per mode
    print(f"\n== summary attempts={args.attempts} layouts={len(tags)} wall={time.time()-t0:.1f}s")
    by_mode = {}
    for r in results:
        by_mode.setdefault(r["mode"], []).append(r)
    for m in modes:
        rs = by_mode.get(m, [])
        if not rs: continue
        clean = sum(1 for r in rs if r["unrouted"] == 0)
        uns = [r["unrouted"] for r in rs if r["unrouted"] is not None]
        secs = [r["wall_seconds"] for r in rs]
        used = [r["used"] for r in rs if r["used"] is not None]
        print(f"{m:10s} n={len(rs):2d} clean={clean}/{len(rs)} mean_unr={sum(uns)/max(1,len(uns)):.2f} "
              f"mean_used={sum(used)/max(1,len(used)):.2f} mean_sec={sum(secs)/max(1,len(secs)):.2f}")
    # paired comparisons vs default
    if "default" in by_mode:
        base = {r["tag"]: r for r in by_mode["default"]}
        for m in modes:
            if m == "default": continue
            wins = losses = ties = 0; clean_gain = clean_loss = 0
            for r in by_mode.get(m, []):
                b = base.get(r["tag"])
                if not b or r["unrouted"] is None or b["unrouted"] is None: continue
                if r["unrouted"] < b["unrouted"]: wins += 1
                elif r["unrouted"] > b["unrouted"]: losses += 1
                else: ties += 1
                if b["unrouted"] > 0 and r["unrouted"] == 0: clean_gain += 1
                if b["unrouted"] == 0 and r["unrouted"] > 0: clean_loss += 1
            print(f"vs default {m:10s}: better_unr={wins} worse={losses} tie={ties} clean_gain={clean_gain} clean_lost={clean_loss}")


if __name__ == "__main__":
    main()
