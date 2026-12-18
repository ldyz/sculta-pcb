#!/usr/bin/env python3
"""Real-board placement dataset from imported open-source KiCad boards.

  kicad_dataset.py select [--in data/kicad_boards.jsonl] [--out data/kicad_selected.jsonl]
  kicad_dataset.py gen [--in data/kicad_selected.jsonl] [--out data/place_dataset_kicad.jsonl]
      [--limit 24] [--perturb 12] [--route-attempts 16] [--workers 6] [--workdir /tmp/sculta_kicad_ds]

Reuses the feature/label schema of place_dataset.py so place_gnn.py / place_rank.py
work unchanged. Runs the native board flow with --no-schematic and
SCULTA_PCB_FP_EXTRA=<per-board embedded footprint library>.
"""
import argparse, hashlib, json, math, os, random, re, shutil, subprocess, sys
from concurrent.futures import ThreadPoolExecutor

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from place_dataset import parse_board_stats, heuristic_score, poses_key

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def run_cmd(cmd, env=None, timeout=600):
    e = os.environ.copy()
    if env:
        e.update(env)
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, env=e)
        return p.returncode, p.stdout, p.stderr
    except subprocess.TimeoutExpired:
        return 124, "", "timeout"


def cmd_select(args):
    rows = [json.loads(l) for l in open(args.inp) if l.strip()]
    ok = [r for r in rows if r.get("ok")]
    # 1) physical/scale filters
    keep = []
    for r in ok:
        p = r["parts"]; n = r["nets"]; w = r["board_w"]; h = r["board_h"]
        if p < 8 or p > 140: continue
        if n < 6 or n > 130: continue
        if max(w, h) > 135.0 or min(w, h) < 8.0: continue
        if w * h > 9000.0: continue
        if (r.get("pins") or 0) > 700: continue
        keep.append(r)
    # 2) dedupe copies/releases by layout signature: part count + rounded
    # board-relative placement of every ref + net connectivity (refs only).
    seen_sig = {}
    dedup = []
    for r in sorted(keep, key=lambda x: (-(x.get("stars") or 0), x["repo"])):
        sp = os.path.join(ROOT, r["spipe"])
        try:
            _, poses = read_template(sp)
            if not poses:
                continue
            minx = min(v[0] for v in poses.values())
            miny = min(v[1] for v in poses.values())
            pose_sig = sorted((ref, round((v[0] - minx) * 2) / 2, round((v[1] - miny) * 2) / 2,
                               round(v[2] % 360)) for ref, v in poses.items())
            sig = hashlib.sha1((str(r["parts"]) + "|" + str(r["nets"]) + "|" +
                                json.dumps(pose_sig)).encode()).hexdigest()
        except Exception:
            continue
        if sig in seen_sig:
            seen_sig[sig]["dups"] = seen_sig[sig].get("dups", []) + [r["repo"] + ":" + r["rel"]]
            continue
        r = dict(r); r["sig"] = sig
        seen_sig[sig] = r
        dedup.append(r)
    with open(args.out, "w") as f:
        for r in dedup:
            f.write(json.dumps(r) + "\n")
    print(f"selected {len(dedup)} boards from {len(ok)} importable ({len(rows)} found)")


def read_template(spipe_path):
    tpl_lines, poses = [], {}
    for line in open(spipe_path):
        s = line.strip()
        if s.startswith("place "):
            t = s.split()
            if len(t) >= 4:
                poses[t[1]] = [float(t[2]), float(t[3]), float(t[4]) if len(t) > 4 else 0.0]
            continue
        tpl_lines.append(line.rstrip("\n"))
    return "\n".join(tpl_lines) + "\n", poses


def drc_extra_errors(cats, base_cats):
    """New DRC errors beyond the base layout, ignoring cosmetic silkscreen
    overlaps (autoplace does not optimize silk; they are not routing errors)."""
    return sum(max(0, v - base_cats.get(k, 0)) for k, v in cats.items()
               if not k.startswith("silk"))



def parse_drc_cats(line):
    cats = {}
    for tok in line.split()[6:]:
        m = re.match(r"^([A-Za-z_]+)x(\d+)$", tok)
        if m:
            cats[m.group(1)] = int(m.group(2))
    return cats


def make_row(sculta, template_txt, poses, fp_dir, cdir, board_id, tag,
             route_attempts, perturbed=False, base_tag=None, timeout=420):
    shutil.rmtree(cdir, ignore_errors=True)
    os.makedirs(cdir, exist_ok=True)
    txt = template_txt + "\n# candidate placement\n"
    for ref, (x, y, r) in sorted(poses.items()):
        txt += f"place {ref} {x:.5f} {y:.5f} {r:.3f}\n"
    sp = os.path.join(cdir, "cand.spipe")
    open(sp, "w").write(txt)
    ws = os.path.join(cdir, "ws")
    env = {"SCULTA_PCB_FP_EXTRA": os.path.abspath(fp_dir),
           "SCULTA_PCB_ROUTE_ATTEMPTS": str(route_attempts),
           "SCULTA_PCB_AP_DUMP_DIR": cdir}
    rc, out, err = run_cmd([sculta, "board", sp, "--out", ws, "--no-fab", "--no-schematic"],
                           env=env, timeout=timeout)
    rec = {"board_id": board_id, "tag": tag, "perturbed": bool(perturbed),
           "base_tag": base_tag, "rc": rc, "label_attempts": route_attempts}
    jf = os.path.join(cdir, "rs_candidates.jsonl")
    if os.path.exists(jf):
        lines = [l for l in open(jf) if l.strip()]
        if lines:
            try:
                dump = json.loads(lines[-1])
                for k in ("hpwl", "overlap", "edge", "attract", "cross",
                          "poses", "region", "nodes", "nets", "feat"):
                    if k in dump:
                        rec[k] = dump[k]
            except Exception as ex:
                rec["dump_error"] = str(ex)[:200]
    m = re.search(r"ROUTE:\s+(\w+)\s+unrouted=(\d+)\s+in\s+([\d.]+)s", out)
    if m:
        rec["route_status"] = m.group(1)
        rec["unrouted"] = int(m.group(2))
        rec["route_seconds"] = float(m.group(3))
    else:
        rec["route_status"] = "error"
        rec["unrouted"] = None
        rec["error"] = (err or out)[-300:]
    m = re.search(r"DRC: errors=(\d+) warnings=(\d+) unconnected=(\d+)(.*)", out)
    if m:
        rec["drc_errors_raw"] = int(m.group(1))
        rec["drc_errors"] = int(m.group(1))
        rec["drc_warnings"] = int(m.group(2))
        rec["drc_unconnected"] = int(m.group(3))
        rec["drc_categories"] = parse_drc_cats(m.group(0))
    m = re.search(r"BOARD:\s+([\d.]+)\s+x\s+([\d.]+)\s+mm", out)
    if m:
        rec["board_w"], rec["board_h"] = float(m.group(1)), float(m.group(2))
    length, vias, cost = parse_board_stats(os.path.join(ws, "out", "board.kicad_pcb"))
    rec["track_len"] = length
    rec["vias"] = vias
    rec["copper_cost"] = cost
    rec["_cdir"] = cdir
    shutil.rmtree(ws, ignore_errors=True)
    return rec


def perturb_any(row, region, rng, tries=400):
    """Generate a legal but harder placement candidate on a real board:
    relocate/swap any moderate-size part (not connectors-like giant
    footprints, mounting holes or test points), with moves up to ~6 mm and
    occasional global relocation into free board space."""
    p0 = {ref: list(map(float, xyz)) for ref, xyz in row["poses"].items()}
    w, h = region
    nodes = {n["ref"]: n for n in (row.get("nodes") or [])}
    boxes = {ref: list(n["bbox"]) for ref, n in nodes.items()}
    board_area = max(1.0, w * h)
    movable = []
    for ref, b in boxes.items():
        if ref not in p0:
            continue
        if ref.startswith(("HOLE", "MH", "TP", "H")):
            continue
        area = max(0.0, b[1] - b[0]) * max(0.0, b[3] - b[2])
        if area <= min(0.20 * board_area, 600.0):
            movable.append(ref)
    if not movable:
        return None
    small = [r for r in movable if max(0.0, boxes[r][1]-boxes[r][0])*max(0.0, boxes[r][3]-boxes[r][2]) <= 40.0]

    def overlap(a, b, gap=0.0):
        return (a[0] < b[1] + gap and b[0] < a[1] + gap and
                a[2] < b[3] + gap and b[2] < a[3] + gap)

    def ok(nb, moved):
        for ref in moved:
            b = nb[ref]
            bw, bh = b[1] - b[0], b[3] - b[2]
            if bw <= 0 or bh <= 0:
                return False
            if b[0] < 0.0 or b[2] < 0.0 or b[1] > w or b[3] > h:
                return False
            for oref, ob in nb.items():
                if oref != ref and overlap(b, ob):
                    return False
        return True

    for _ in range(tries):
        p = {r: list(v) for r, v in p0.items()}
        nb = {r: list(b) for r, b in boxes.items()}
        mode = rng.random()
        if mode < 0.22 and len(movable) >= 2:
            # swap two parts with similar footprint sizes (keeps parts legal)
            a = rng.choice(movable)
            aw, ah = boxes[a][1] - boxes[a][0], boxes[a][3] - boxes[a][2]
            same = [x for x in movable if x != a and abs((boxes[x][1]-boxes[x][0]) - aw) < 1.0
                    and abs((boxes[x][3]-boxes[x][2]) - ah) < 1.0]
            b = rng.choice(same) if same else rng.choice([x for x in movable if x != a])
            ax, ay, ar = p[a]; bx, by, br = p[b]
            ox = ax - boxes[a][0]; oy = ay - boxes[a][2]
            ox2 = bx - boxes[b][0]; oy2 = by - boxes[b][2]
            p[a] = [round(bx - boxes[b][0] + boxes[a][0], 3), round(by - boxes[b][2] + boxes[a][2], 3), ar]
            p[b] = [round(ax - boxes[a][0] + boxes[b][0], 3), round(ay - boxes[a][2] + boxes[b][2], 3), br]
            nb[a] = list(boxes[b]); nb[b] = list(boxes[a])
            if ok(nb, {a, b}) and poses_key(p) != poses_key(p0):
                return p
            continue
        pool = small if (small and mode < 0.65) else movable
        n_moves = rng.randint(1, min(4, len(pool)))
        refs = rng.sample(pool, n_moves)
        moved = set(refs)
        for ref in refs:
            x, y, r = p[ref]
            b = boxes[ref]
            bw, bh = b[1] - b[0], b[3] - b[2]
            if mode > 0.78:
                # global relocation into a random free spot
                nx = rng.uniform(0.0, max(0.0, w - bw))
                ny = rng.uniform(0.0, max(0.0, h - bh))
                p[ref] = [round(x + (nx - b[0]), 3), round(y + (ny - b[2]), 3), r]
                nb[ref] = [nx, nx + bw, ny, ny + bh]
            else:
                ang = rng.random() * 2.0 * math.pi
                mag = math.exp(rng.uniform(math.log(0.3), math.log(6.0)))
                dx = math.cos(ang) * mag; dy = math.sin(ang) * mag
                p[ref] = [round(x + dx, 3), round(y + dy, 3), r]
                nb[ref] = [b[0] + dx, b[1] + dx, b[2] + dy, b[3] + dy]
        if ok(nb, moved) and poses_key(p) != poses_key(p0):
            return p
    return None


def cmd_gen(args):
    sculta = os.path.abspath(os.path.expanduser(args.sculta))
    sel = [json.loads(l) for l in open(args.inp) if l.strip()]
    if args.only:
        pats = args.only.split(",")
        sel = [r for r in sel if any(p in r["repo"] or p in r["rel"] for p in pats)]
    sel = sel[:args.limit] if args.limit > 0 else sel
    os.makedirs(args.workdir, exist_ok=True)
    rows_all = []
    summary = []
    for bi, b in enumerate(sel):
        bid = f"k{args.id_start + bi:03d}"
        tpl, base_poses = read_template(os.path.join(ROOT, b["spipe"]))
        fp_dir = os.path.join(ROOT, b["fp_dir"])
        bdir = os.path.join(args.workdir, bid)
        os.makedirs(bdir, exist_ok=True)
        # base: features from a no-route build (fast), then route for labels
        base = make_row(sculta, tpl, base_poses, fp_dir, os.path.join(bdir, "base"),
                        bid, "base", args.route_attempts, timeout=args.timeout)
        base["repo"] = b["repo"]; base["license"] = b.get("license"); base["rel"] = b["rel"]
        if base.get("unrouted") is None or "nodes" not in base:
            print(f"[{bi+1}/{len(sel)}] {bid} SKIP {b['repo']} {b['rel']}: {base.get('error','no dump')[-120:]}", flush=True)
            shutil.rmtree(bdir, ignore_errors=True)
            continue
        # build perturbation source row from base dump
        cands = [base]
        if args.perturb > 0 and base.get("region"):
            src = base
            rng = random.Random(1000 + bi * 7919 + args.seed)
            seen_keys = {poses_key(base.get("poses") or {})}
            pert_poses = []
            tries = 0
            while len(pert_poses) < args.perturb and tries < args.perturb * 6:
                tries += 1
                pp = perturb_any(src, src["region"], rng)
                if not pp:
                    continue
                k = poses_key(pp)
                if k in seen_keys:
                    continue
                seen_keys.add(k)
                pert_poses.append(pp)
            def _one_pert(pi_pp):
                pi, pp = pi_pp
                rec = make_row(sculta, tpl, pp, fp_dir, os.path.join(bdir, f"p{pi}"),
                               bid, f"p{pi}", args.route_attempts, perturbed=True,
                               base_tag="base", timeout=args.timeout)
                if "nodes" not in rec:
                    shutil.rmtree(rec.get("_cdir", ""), ignore_errors=True)
                    return None
                rec["repo"] = b["repo"]; rec["license"] = b.get("license"); rec["rel"] = b["rel"]
                return rec
            with ThreadPoolExecutor(max_workers=max(1, args.workers)) as ex:
                for rec in ex.map(_one_pert, list(enumerate(pert_poses))):
                    if rec is not None:
                        cands.append(rec)
            cands.sort(key=lambda r: r["tag"])
        # baseline-subtracted DRC labels: footprint-inherent errors are not layout errors
        base_cats = base.get("drc_categories") or {}
        for r in cands:
            cats = r.get("drc_categories") or {}
            extra = drc_extra_errors(cats, base_cats)
            r["drc_baseline"] = base.get("drc_errors_raw", 0)
            r["drc_baseline_categories"] = base_cats
            r["drc_errors"] = extra
            r["drc_unrouted_label"] = int(r.get("unrouted") or 0)
            r["route_ok"] = bool(r.get("unrouted") == 0 and extra == 0)
            r.pop("_cdir", None)
        # keep cand.spipe for relabel; remove ws already removed
        rows_all.extend(cands)
        with open(args.out, "w") as f:
            for r in rows_all:
                f.write(json.dumps(r) + "\n")
        nclean = sum(1 for r in cands if r["route_ok"])
        summary.append({"board_id": bid, "repo": b["repo"], "rel": b["rel"], "parts": b["parts"],
                        "nets": b["nets"], "base_unrouted": base.get("unrouted"),
                        "base_drc_raw": base.get("drc_errors_raw"), "clean": nclean, "rows": len(cands),
                        "base_s": base.get("route_seconds")})
        print(f"[{bi+1}/{len(sel)}] {bid} {b['repo'][:32]} {b['rel'][-30:]} parts={b['parts']} nets={b['nets']} "
              f"base unr={base.get('unrouted')} drc={base.get('drc_errors_raw')} {base.get('route_seconds')}s "
              f"cands={len(cands)} clean={nclean}", flush=True)
    with open(os.path.join(args.workdir, "summary.json"), "w") as f:
        json.dump(summary, f, indent=1)
    nclean = sum(1 for r in rows_all if r["route_ok"])
    print(f"wrote {len(rows_all)} rows / {len(summary)} boards, clean {nclean} -> {args.out}")


def cmd_ap(args):
    """Generate native auto-place candidates on real boards (connectors and
    mounting holes fixed at their original pose) and label them with the
    native router. Produces hard negatives/positives that vary topology."""
    sculta = os.path.abspath(os.path.expanduser(args.sculta))
    sel = [json.loads(l) for l in open(args.inp) if l.strip()]
    if args.only:
        pats = args.only.split(",")
        sel = [r for r in sel if any(p in r["repo"] or p in r["rel"] for p in pats)]
    sel = sel[:args.limit] if args.limit > 0 else sel
    os.makedirs(args.workdir, exist_ok=True)
    # base rows for DRC baseline categories (optional)
    base_by = {}
    if args.base_rows and os.path.exists(args.base_rows):
        for l in open(args.base_rows):
            r = json.loads(l)
            if r.get("tag") == "base":
                base_by[r["board_id"]] = r

    def one_board(bi_b):
        bi, b = bi_b
        bid = f"k{args.id_start + bi:03d}"
        if args.max_parts > 0 and b.get("parts", 0) > args.max_parts:
            return bid, b, [], "skip:parts"
        tpl, base_poses = read_template(os.path.join(ROOT, b["spipe"]))
        fp_dir = os.path.join(ROOT, b["fp_dir"])
        bdir = os.path.join(args.workdir, bid)
        os.makedirs(bdir, exist_ok=True)
        # fixed: connectors, mounting holes, test points keep original pose
        fixed_lines = ""
        for ref, (x, y, r) in sorted(base_poses.items()):
            if ref.startswith(("J", "H", "HOLE", "TP", "MH")):
                fixed_lines += f"place {ref} {x:.5f} {y:.5f} {r:.3f}\n"
        ap_sp = os.path.join(bdir, "ap.spipe")
        open(ap_sp, "w").write(tpl + "\n# fixed connectors/mounts\n" + fixed_lines)
        ws = os.path.join(bdir, "ap_ws")
        shutil.rmtree(ws, ignore_errors=True)
        os.makedirs(ws, exist_ok=True)
        dump_dir = os.path.join(bdir, "ap_dump")
        shutil.rmtree(dump_dir, ignore_errors=True); os.makedirs(dump_dir, exist_ok=True)
        rc, out, err = run_cmd([sculta, "board", ap_sp, "--out", ws, "--no-route", "--no-fab", "--no-schematic"],
                               env={"SCULTA_PCB_FP_EXTRA": os.path.abspath(fp_dir),
                                    "SCULTA_PCB_AP_RS": str(args.candidates),
                                    "SCULTA_PCB_AP_KICKS": "1", "SCULTA_PCB_AP_SWEEPS": "3",
                                    "SCULTA_PCB_AP_DUMP_DIR": dump_dir}, timeout=args.ap_timeout)
        jf = os.path.join(dump_dir, "rs_candidates.jsonl")
        if not os.path.exists(jf):
            return bid, b, [], f"ap failed rc={rc} {(err or out)[-150:]}"
        cands = {}
        for l in open(jf):
            try:
                r = json.loads(l)
            except Exception:
                continue
            cands[r["tag"]] = r
        rows = []
        # baseline categories
        base = base_by.get(bid)
        if base is None:
            rec0 = make_row(sculta, tpl, base_poses, fp_dir, os.path.join(bdir, "base"),
                            bid, "base", args.route_attempts, timeout=args.timeout)
            base = rec0
        base_cats = base.get("drc_categories") or {}
        for tag in sorted(cands, key=lambda t: (t == "final", t)):
            c = cands[tag]
            poses = c.get("poses") or {}
            if not poses:
                continue
            rec = make_row(sculta, tpl, poses, fp_dir, os.path.join(bdir, "c_" + tag),
                           bid, "ap_" + tag, args.route_attempts, perturbed=True,
                           base_tag="base", timeout=args.timeout)
            if "nodes" not in rec:
                continue
            cats = rec.get("drc_categories") or {}
            extra = drc_extra_errors(cats, base_cats)
            rec["drc_baseline"] = base.get("drc_errors_raw", 0)
            rec["drc_baseline_categories"] = base_cats
            rec["drc_errors"] = extra
            rec["drc_unrouted_label"] = int(rec.get("unrouted") or 0)
            rec["route_ok"] = bool(rec.get("unrouted") == 0 and extra == 0)
            rec["repo"] = b["repo"]; rec["license"] = b.get("license"); rec["rel"] = b["rel"]
            rec.pop("_cdir", None)
            rows.append(rec)
        shutil.rmtree(ws, ignore_errors=True)
        return bid, b, rows, None

    all_rows = []
    with ThreadPoolExecutor(max_workers=max(1, args.workers)) as ex:
        for bid, b, rows, err in ex.map(one_board, list(enumerate(sel))):
            if err:
                if err != "skip:parts":
                    print(f"{bid} SKIP {b['repo']}: {err}", flush=True)
                continue
            if not rows:
                print(f"{bid} {b['repo']}: no ap candidates", flush=True)
                continue
            all_rows.extend(rows)
            nc = sum(1 for r in rows if r["route_ok"])
            print(f"{bid} {b['repo'][:30]} {b['rel'][-28:]} ap_cands={len(rows)} clean={nc} "
                  f"unr={[r.get('unrouted') for r in rows]}", flush=True)
            with open(args.out, "w") as f:
                for r in all_rows:
                    f.write(json.dumps(r) + "\n")
    print(f"wrote {len(all_rows)} autoplace rows -> {args.out}")


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("select")
    s.add_argument("--in", dest="inp", default=os.path.join(ROOT, "data", "kicad_boards.jsonl"))
    s.add_argument("--out", default=os.path.join(ROOT, "data", "kicad_selected.jsonl"))
    s = sub.add_parser("gen")
    s.add_argument("--in", dest="inp", default=os.path.join(ROOT, "data", "kicad_selected.jsonl"))
    s.add_argument("--out", default=os.path.join(ROOT, "data", "place_dataset_kicad.jsonl"))
    s.add_argument("--limit", type=int, default=24)
    s.add_argument("--perturb", type=int, default=12)
    s.add_argument("--route-attempts", type=int, default=16)
    s.add_argument("--workers", type=int, default=1)
    s.add_argument("--seed", type=int, default=11)
    s.add_argument("--id-start", type=int, default=0)
    s.add_argument("--timeout", type=int, default=420)
    s.add_argument("--only", default="")
    s.add_argument("--workdir", default="/tmp/sculta_kicad_ds")
    s.add_argument("--sculta", default="~/bin/sculta-pcb")
    s = sub.add_parser("ap")
    s.add_argument("--in", dest="inp", default=os.path.join(ROOT, "data", "kicad_selected_v1.jsonl"))
    s.add_argument("--out", default=os.path.join(ROOT, "data", "place_dataset_kicad_ap.jsonl"))
    s.add_argument("--limit", type=int, default=0)
    s.add_argument("--candidates", type=int, default=6)
    s.add_argument("--max-parts", type=int, default=0)
    s.add_argument("--route-attempts", type=int, default=16)
    s.add_argument("--workers", type=int, default=4)
    s.add_argument("--ap-timeout", type=int, default=180)
    s.add_argument("--timeout", type=int, default=180)
    s.add_argument("--only", default="")
    s.add_argument("--id-start", type=int, default=0)
    s.add_argument("--base-rows", default=os.path.join(ROOT, "data", "place_dataset_kicad_v2.jsonl"))
    s.add_argument("--workdir", default="/tmp/sculta_kicad_ap")
    s.add_argument("--sculta", default="~/bin/sculta-pcb")
    args = ap.parse_args()
    {"select": cmd_select, "gen": cmd_gen, "ap": cmd_ap}[args.cmd](args)


if __name__ == "__main__":
    main()
