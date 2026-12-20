#!/usr/bin/env python3
"""Refresh graph/feature fields of an existing placement dataset using the
preserved candidate .spipe files (no routing / relabeling).

  refresh_features.py --in data/place_dataset_syn_kicad_r4.jsonl \
      --out data/place_dataset_v2.jsonl [--workers 4] [--sculta ~/bin/sculta-pcb]

The candidate .spipe is re-run through `sculta-pcb board --no-route` with the
current binary, which recomputes placement_feat/candidate_row (schema v2).
Labels and metadata from the input rows are preserved.
"""
import argparse, glob, hashlib, json, os, shutil, subprocess, sys, tempfile
from concurrent.futures import ThreadPoolExecutor

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from kicad_dataset import read_template

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def strip_poses_txt(txt):
    lines = []
    for line in txt.splitlines():
        s = line.strip()
        if s.startswith("place "):
            continue
        if s.startswith("# candidate placement") or s.startswith("# fixed"):
            continue
        lines.append(line)
    return "\n".join(lines)


def build_fp_map():
    sel = []
    by_repo_rel = {}
    by_key = {}
    by_tpl = {}
    meta = {}
    offs = {"kicad_selected_v3.jsonl": 363, "kicad_selected_v3b.jsonl": 367}
    direct = {}
    for sf in sorted(glob.glob(os.path.join(ROOT, "data", "kicad_selected*.jsonl"))):
        rows = [json.loads(l) for l in open(sf) if l.strip()]
        sel += rows
        off = offs.get(os.path.basename(sf))
        for i, s in enumerate(rows):
            if "fp_dir" not in s or "spipe" not in s:
                continue
            fp = os.path.join(ROOT, s["fp_dir"])
            by_repo_rel[(s["repo"], s["rel"])] = fp
            if off is not None:
                direct.setdefault("k%d" % (off + i), (s.get("repo"), s.get("rel")))
            if os.path.basename(sf) == "kicad_selected_v2.jsonl":
                by_key.setdefault((s["repo"], round(s["board_w"], 2), round(s["board_h"], 2), s["parts"]), []).append((s, fp))
                try:
                    tpl, _ = read_template(os.path.join(ROOT, s["spipe"]))
                    by_tpl.setdefault(hashlib.sha1(strip_poses_txt(tpl).encode()).hexdigest(), []).append((s, fp))
                except Exception:
                    pass
    # Actual generation summaries are authoritative (board ids can be reused
    # across selection batches); selection-file order is only a fallback.
    for f in sorted(glob.glob("/tmp/sculta_kicad*/summary.json")):
        try:
            for e in json.load(open(f)):
                meta.setdefault(e["board_id"], (e.get("repo"), e.get("rel")))
        except Exception:
            pass
    for k, v in direct.items():
        meta.setdefault(k, v)
    return sel, by_repo_rel, by_key, by_tpl, meta


def build_spipe_index(workdirs):
    idx = {}
    for wd in workdirs:
        if not os.path.isdir(wd):
            continue
        for bid in os.listdir(wd):
            bd = os.path.join(wd, bid)
            if not os.path.isdir(bd):
                continue
            for sub in os.listdir(bd):
                sp = os.path.join(bd, sub, "cand.spipe")
                if os.path.exists(sp):
                    idx[(wd, bid, sub)] = sp
    return idx


def find_spipe(idx, bid, tag, workdirs):
    cands = [tag]
    if tag.startswith("ap_"):
        cands.append("c_" + tag[3:])
    cands.append("c_" + tag)
    cands.append(f"cand_{bid}_{tag}")
    for wd in workdirs:
        for c in cands:
            sp = idx.get((wd, bid, c))
            if sp:
                return sp, wd
    return None, None


def resolve_fp(bid, sp, maps, cache, row=None):
    if bid in cache:
        return cache[bid]
    sel, by_repo_rel, by_key, by_tpl, meta = maps
    fp = None
    if bid in meta:
        repo, rel = meta[bid]
        fp = by_repo_rel.get((repo, rel))
    if fp is None and row is not None:
        try:
            k = (row.get("repo"), round(float(row.get("board_w") or 0.0), 2),
                 round(float(row.get("board_h") or 0.0), 2), len(row.get("nodes") or []))
            hits = by_key.get(k, [])
            if len(hits) == 1:
                fp = hits[0][1]
        except Exception:
            pass
    if fp is None:
        try:
            tpl, poses = read_template(sp)
            h = hashlib.sha1(strip_poses_txt(tpl).encode()).hexdigest()
            hits = by_tpl.get(h, [])
            if len(hits) == 1:
                fp = hits[0][1]
        except Exception:
            pass
    cache[bid] = fp
    return fp


def refresh_one(args, r, spipe, fp_dir):
    sculta = os.path.abspath(os.path.expanduser(args.sculta))
    tmp = tempfile.mkdtemp(prefix="rf_", dir=args.tmpdir if args.tmpdir else None)
    try:
        ws = os.path.join(tmp, "ws")
        dump = os.path.join(tmp, "dump")
        os.makedirs(dump, exist_ok=True)
        env = os.environ.copy()
        if fp_dir:
            env["SCULTA_PCB_FP_EXTRA"] = os.path.abspath(fp_dir)
        env["SCULTA_PCB_AP_DUMP_DIR"] = dump
        env["SCULTA_PCB_AP_GNN_SEARCH"] = "0"
        try:
            p = subprocess.run([sculta, "board", spipe, "--out", ws, "--no-route", "--no-fab", "--no-schematic"],
                               capture_output=True, text=True, timeout=args.timeout, env=env)
        except subprocess.TimeoutExpired:
            return None, "timeout"
        jf = os.path.join(dump, "rs_candidates.jsonl")
        if not os.path.exists(jf):
            return None, "no dump"
        lines = [l for l in open(jf) if l.strip()]
        if not lines:
            return None, "empty dump"
        d = json.loads(lines[-1])
        rec = dict(r)
        for k in ("hpwl", "overlap", "edge", "attract", "cross", "poses", "region", "nodes", "nets", "feat"):
            if k in d:
                rec[k] = d[k]
        rec["feature_schema"] = 2
        return rec, None
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--in", dest="inp", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--workers", type=int, default=4)
    ap.add_argument("--sculta", default="~/bin/sculta-pcb")
    ap.add_argument("--workdirs", default="")
    ap.add_argument("--timeout", type=int, default=180)
    ap.add_argument("--tmpdir", default="")
    ap.add_argument("--keep-missing", action="store_true", help="keep rows whose spipe was not found (old features)")
    args = ap.parse_args()

    workdirs = [w for w in args.workdirs.split(",") if w] if args.workdirs else sorted(
        glob.glob("/tmp/sculta_kicad*") + glob.glob("/tmp/sculta_place*"))
    rows = [json.loads(l) for l in open(args.inp) if l.strip()]
    maps = build_fp_map()
    idx = build_spipe_index(workdirs)
    cache = {}
    jobs = []
    missing = 0
    for i, r in enumerate(rows):
        bid = r.get("board_id")
        sp, wd = find_spipe(idx, bid, r.get("tag", ""), workdirs)
        if not sp:
            missing += 1
            if args.keep_missing:
                jobs.append((i, r, None, None))
            continue
        if r.get("repo"):
            fp = resolve_fp(bid, sp, maps, cache, r)
            if not fp or not os.path.isdir(fp):
                missing += 1
                if args.keep_missing:
                    jobs.append((i, r, None, None))
                continue
        else:
            fp = ""
        jobs.append((i, r, sp, fp))
    print(f"rows={len(rows)} resolvable={len(jobs)} missing={missing}", flush=True)
    out = [None] * len(rows)
    fails = {}
    def work(j):
        i, r, sp, fp = j
        if sp is None:
            return i, r, None
        rec, err = refresh_one(args, r, sp, fp)
        return i, rec, err
    done = 0
    with ThreadPoolExecutor(max_workers=max(1, args.workers)) as ex:
        for i, rec, err in ex.map(work, jobs):
            done += 1
            if rec is None:
                fails[err or "error"] = fails.get(err or "error", 0) + 1
                if args.keep_missing:
                    out[i] = rows[i]
            else:
                out[i] = rec
            if done % 100 == 0 or done == len(jobs):
                print(f"  {done}/{len(jobs)} fails={fails}", flush=True)
    n_out = 0
    with open(args.out, "w") as f:
        for r in out:
            if r is not None:
                f.write(json.dumps(r) + "\n")
                n_out += 1
    print(f"wrote {n_out} rows -> {args.out} (fails={fails})")


if __name__ == "__main__":
    main()
