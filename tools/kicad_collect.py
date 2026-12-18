#!/usr/bin/env python3
"""Collect open-source KiCad PCB boards for placement datasets.

  kicad_collect.py search [--max-size-kb N] [--out data/kicad_candidates.json]
  kicad_collect.py clone  [--limit 60] [--max-size-kb 12000] [--min-stars 1]
  kicad_collect.py scan   [--out data/kicad_boards.jsonl] [--fp-root data/kicad_fp]
"""
import argparse, json, os, subprocess, sys, time
from concurrent.futures import ThreadPoolExecutor

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
REPOS = os.path.join(ROOT, "data", "kicad_repos")
CAND = os.path.join(ROOT, "data", "kicad_candidates.json")
LICENSES = ["mit", "apache-2.0", "bsd-3-clause", "bsd-2-clause", "cc0-1.0",
            "cc-by-4.0", "cc-by-sa-4.0", "cern-ohl-p-2.0", "cern-ohl-s-2.0", "cern-ohl-w-2.0"]
QUERIES = ["kicad pcb in:name,description,readme", "kicad board in:name,description,readme",
           "kicad hardware in:name,description,readme", "kicad breakout in:name,description,readme"]


def cmd_search(args):
    import urllib.parse, urllib.request
    seen = {}
    if os.path.exists(args.out):
        seen = {r["full_name"]: r for r in json.load(open(args.out))}
    for q in QUERIES:
        for lic in LICENSES:
            if q != QUERIES[0] and lic not in ("mit", "apache-2.0", "cc-by-sa-4.0"):
                continue
            url = "https://api.github.com/search/repositories?" + urllib.parse.urlencode({
                "q": f"{q} license:{lic}", "sort": "stars", "order": "desc", "per_page": 100})
            req = urllib.request.Request(url, headers={"User-Agent": "sculta-pcb-collector",
                                                       "Accept": "application/vnd.github+json"})
            try:
                data = json.load(urllib.request.urlopen(req, timeout=30))
            except Exception as e:
                print("search ERR", q, lic, e, flush=True); time.sleep(8); continue
            for r in data.get("items", []):
                seen.setdefault(r["full_name"], {
                    "full_name": r["full_name"], "stars": r["stargazers_count"],
                    "size_kb": r["size"], "license": (r.get("license") or {}).get("spdx_id"),
                    "clone_url": r["clone_url"], "desc": (r.get("description") or "")[:120],
                    "default_branch": r["default_branch"]})
            print("search", q, lic, len(data.get("items", [])), flush=True)
            time.sleep(6.5)
            if len(seen) >= args.max_repos:
                break
        if len(seen) >= args.max_repos:
            break
    json.dump(list(seen.values()), open(args.out, "w"), indent=1)
    print("candidates", len(seen))


def _slug(full_name):
    return full_name.replace("/", "_")


def cmd_clone(args):
    cands = json.load(open(CAND))
    cands.sort(key=lambda r: (-r["stars"], r["size_kb"]))
    os.makedirs(REPOS, exist_ok=True)
    meta_path = os.path.join(REPOS, "meta.jsonl")
    done = {}
    if os.path.exists(meta_path):
        for l in open(meta_path):
            try:
                r = json.loads(l); done[r["full_name"]] = r
            except Exception:
                pass
    todo = []
    for r in cands:
        if r["full_name"] in done:
            continue
        if r["size_kb"] < 80 or r["size_kb"] > args.max_size_kb:
            continue
        if r["stars"] < args.min_stars:
            continue
        todo.append(r)
    todo = todo[:args.limit]
    print("cloning", len(todo), flush=True)

    def one(r):
        dst = os.path.join(REPOS, _slug(r["full_name"]))
        if os.path.isdir(os.path.join(dst, ".git")):
            subprocess.run(["git", "-C", dst, "pull", "--ff-only", "-q"], timeout=120)
        else:
            try:
                p = subprocess.run(["git", "clone", "--depth", "1", "-q", r["clone_url"], dst],
                                   timeout=180, capture_output=True, text=True)
                if p.returncode != 0:
                    return {"full_name": r["full_name"], "ok": False, "err": p.stderr.strip()[:200]}
            except Exception as e:
                return {"full_name": r["full_name"], "ok": False, "err": str(e)[:200]}
        try:
            rev = subprocess.run(["git", "-C", dst, "rev-parse", "HEAD"], capture_output=True, text=True, timeout=20).stdout.strip()
        except Exception:
            rev = ""
        return {**r, "ok": True, "dir": os.path.relpath(dst, ROOT), "commit": rev}

    with ThreadPoolExecutor(max_workers=args.workers) as ex, open(meta_path, "a") as f:
        for res in ex.map(one, todo):
            f.write(json.dumps(res) + "\n"); f.flush()
            print("clone", res["full_name"], res.get("ok"), res.get("err", ""), flush=True)


def cmd_scan(args):
    meta_path = os.path.join(REPOS, "meta.jsonl")
    meta = {}
    for l in open(meta_path):
        try:
            r = json.loads(l)
            if r.get("ok"):
                meta[r["full_name"]] = r
        except Exception:
            pass
    sculta = os.path.expanduser(args.sculta)
    out_rows = []
    boards = []
    for full, r in meta.items():
        d = os.path.join(ROOT, r["dir"])
        for dp, dn, fn in os.walk(d):
            if ".git" in dn:
                dn.remove(".git")
            for f in fn:
                if f.endswith(".kicad_pcb"):
                    boards.append((full, r, os.path.join(dp, f)))
    print("boards found:", len(boards), flush=True)

    def one(item):
        full, r, path = item
        rel = os.path.relpath(path, os.path.join(ROOT, r["dir"]))
        bslug = "".join(c if c.isalnum() or c in "-_." else "_" for c in (full.replace("/", "_") + "__" + rel))[:120]
        spipe = os.path.join(ROOT, "data", "kicad_spipe", bslug + ".spipe")
        fpdir = os.path.join(ROOT, "data", "kicad_fp", bslug)
        p = subprocess.run([sculta, "import-kicad", path, "--spipe", spipe, "--fp-dir", fpdir],
                           capture_output=True, text=True, timeout=60)
        rec = {"repo": full, "license": r.get("license"), "commit": r.get("commit"),
               "stars": r.get("stars"), "path": os.path.relpath(path, ROOT), "rel": rel,
               "slug": bslug, "spipe": os.path.relpath(spipe, ROOT) if os.path.exists(spipe) else None,
               "fp_dir": os.path.relpath(fpdir, ROOT), "ok": p.returncode == 0}
        if rec["ok"]:
            try:
                rec.update(json.loads(p.stdout.strip().splitlines()[-1]))
            except Exception as e:
                rec["ok"] = False; rec["err"] = f"parse: {e}"
        else:
            rec["err"] = p.stderr.strip()[-300:]
        return rec

    with ThreadPoolExecutor(max_workers=args.workers) as ex:
        for rec in ex.map(one, boards):
            out_rows.append(rec)
    with open(args.out, "w") as f:
        for rec in out_rows:
            f.write(json.dumps(rec) + "\n")
    ok = [r for r in out_rows if r["ok"]]
    from collections import Counter
    print("import ok:", len(ok), "/", len(out_rows))
    print("errors:", Counter(r.get("err", "").split(":")[0][:60] for r in out_rows if not r["ok"]).most_common(12))
    print("parts histogram:", Counter((r["parts"] // 10) * 10 for r in ok).most_common())


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("search"); s.add_argument("--out", default=CAND); s.add_argument("--max-repos", type=int, default=700)
    s = sub.add_parser("clone"); s.add_argument("--limit", type=int, default=60); s.add_argument("--workers", type=int, default=4)
    s.add_argument("--max-size-kb", type=int, default=12000); s.add_argument("--min-stars", type=int, default=1)
    s = sub.add_parser("scan"); s.add_argument("--out", default=os.path.join(ROOT, "data", "kicad_boards.jsonl"))
    s.add_argument("--sculta", default="~/bin/sculta-pcb"); s.add_argument("--workers", type=int, default=8)
    args = ap.parse_args()
    {"search": cmd_search, "clone": cmd_clone, "scan": cmd_scan}[args.cmd](args)


if __name__ == "__main__":
    main()
