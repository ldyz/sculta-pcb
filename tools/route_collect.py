#!/usr/bin/env python3
"""Collect route-attempt logs from native autoplace candidate layouts.

Runs `sculta-pcb board` on candidate .spipe files already produced by
kicad_dataset.py gen, with SCULTA_PCB_ROUTE_LOG pointing at a JSONL file.
Every logged row is one route_attempt: order, routed/failed nets, blockers.

Usage:
  python3 tools/route_collect.py --dataset data/place_dataset_real_kicad_all.jsonl \
      --out data/route_logs_real.jsonl --attempts 8 --workers 6 --max-per-board 2
"""
import argparse, json, os, random, shutil, subprocess, sys, time
from concurrent.futures import ThreadPoolExecutor

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WORK_ROOTS = [
    "/tmp/sculta_kicad_ds_v1", "/tmp/sculta_kicad_ds_v2",
    "/tmp/sculta_kicad_r2", "/tmp/sculta_kicad_r3", "/tmp/sculta_kicad_ds",
]


def find_spipe(bid, tag):
    for r in WORK_ROOTS:
        p = f"{r}/{bid}/{tag}/cand.spipe"
        if os.path.exists(p):
            return p
    return None


def load_fp_map():
    p = os.path.join(ROOT, "data", "kicad_boards_v2.jsonl")
    out = {}
    if os.path.exists(p):
        for l in open(p):
            if not l.strip():
                continue
            x = json.loads(l)
            if x.get("fp_dir"):
                out[(x.get("repo"), x.get("rel"))] = x["fp_dir"]
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--dataset", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--attempts", type=int, default=8)
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--only-bad", action="store_true", default=True)
    ap.add_argument("--include-clean", action="store_true")
    ap.add_argument("--max-per-board", type=int, default=2)
    ap.add_argument("--limit", type=int, default=0)
    ap.add_argument("--seed", type=int, default=7)
    ap.add_argument("--workdir", default="/tmp/sculta_route_logs")
    ap.add_argument("--sculta", default="~/bin/sculta-pcb")
    ap.add_argument("--timeout", type=int, default=300)
    ap.add_argument("--tags", default="", help="comma-separated board_tag to force include")
    ap.add_argument("--append", action="store_true", help="append to existing --out, skipping tags already logged")
    args = ap.parse_args()

    sculta = os.path.abspath(os.path.expanduser(args.sculta))
    fp_map = load_fp_map()
    rows = [json.loads(l) for l in open(args.dataset) if l.strip()]
    by_board = {}
    for r in rows:
        sp = find_spipe(r["board_id"], r["tag"])
        if not sp:
            continue
        bad = (r.get("unrouted") or 0) > 0 or (r.get("drc_errors") or 0) > 0
        if not args.include_clean and not bad:
            continue
        by_board.setdefault(r["board_id"], []).append((r, sp, bad))
    rng = random.Random(args.seed)
    chosen = []
    forced = {t.strip() for t in args.tags.split(",") if t.strip()}
    for bid, items in sorted(by_board.items()):
        rng.shuffle(items)
        # prefer bad layouts; include clean only when --include-clean
        picks = [x for x in items if x[2]]
        if args.include_clean:
            picks += [x for x in items if not x[2]][:1]
        else:
            picks = picks[:args.max_per_board]
        for r, sp, bad in picks:
            tag = f"{r['board_id']}_{r['tag']}"
            if forced and tag not in forced:
                continue
            chosen.append((r, sp, tag))
    if forced:
        chosen = [c for c in chosen if c[2] in forced]
    rng.shuffle(chosen)
    existing = set()
    if args.append and os.path.exists(args.out):
        for line in open(args.out):
            try:
                existing.add(json.loads(line).get("tag"))
            except Exception:
                pass
        chosen = [c for c in chosen if c[2] not in existing]
        print(f"append: {len(existing)} logged tags, {len(chosen)} new layouts", flush=True)
    if args.limit > 0:
        chosen = chosen[:args.limit]
    os.makedirs(args.workdir, exist_ok=True)
    per_tag_log = os.path.join(args.workdir, f"log_{os.getpid()}.jsonl")
    open(per_tag_log, "w").close()

    def run(item):
        r, sp, tag = item
        d = os.path.join(args.workdir, "ws", tag)
        shutil.rmtree(d, ignore_errors=True)
        os.makedirs(d, exist_ok=True)
        env = os.environ.copy()
        env["SCULTA_PCB_ROUTE_ATTEMPTS"] = str(args.attempts)
        env["SCULTA_PCB_ROUTE_LOG"] = per_tag_log
        env["SCULTA_PCB_ROUTE_TAG"] = tag
        fp = fp_map.get((r.get("repo"), r.get("rel")))
        if fp:
            env["SCULTA_PCB_FP_EXTRA"] = fp
        t = time.time()
        try:
            p = subprocess.run([sculta, "board", sp, "--out", d, "--no-fab", "--no-schematic"],
                               capture_output=True, text=True, env=env, timeout=args.timeout)
            rc = p.returncode
            out = p.stdout
            err = (p.stderr or out)[-160:] if rc else ""
        except subprocess.TimeoutExpired:
            rc, out, err = 124, "", "timeout"
        shutil.rmtree(d, ignore_errors=True)
        m = re.search(r"ROUTE:\s+(\w+)\s+unrouted=(\d+)", out) if out else None
        status = (m.group(1), int(m.group(2))) if m else ("ERR", None)
        return tag, rc, status, round(time.time() - t, 2), err

    import re
    t0 = time.time()
    done = 0
    with ThreadPoolExecutor(max_workers=max(1, args.workers)) as ex:
        for tag, rc, status, secs, err in ex.map(run, chosen):
            done += 1
            if done % 10 == 0 or rc != 0:
                print(f"[{done}/{len(chosen)}] {tag} rc={rc} {status} {secs}s {err}", flush=True)
    # move/append log to out
    if args.append and os.path.exists(args.out):
        with open(args.out, "a") as out_f, open(per_tag_log) as in_f:
            shutil.copyfileobj(in_f, out_f)
        os.remove(per_tag_log)
    else:
        shutil.move(per_tag_log, args.out)
    n = sum(1 for _ in open(args.out)) if os.path.exists(args.out) else 0
    print(f"wrote {n} log rows from {len(chosen)} layouts in {time.time()-t0:.1f}s -> {args.out}")


if __name__ == "__main__":
    main()
