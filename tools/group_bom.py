#!/usr/bin/env python3
"""Group a per-reference BOM into JLCPCB SMT format (one row per part,
comma-separated designators in the first column).

Input accepts either the sculta-pcb fab/bom_lcsc.csv format
(Reference,Value,Footprint,LCSC,MPN,Note) or the already-expanded JLC format
(Designator,Comment,Footprint,LCSC Part #,Manufacturer Part #).
Rows without an LCSC part number are dropped (not SMT-placed).

Usage: group_bom.py IN.csv OUT.csv
"""
import csv
import re
import sys


def nat_key(s):
    return [int(t) if t.isdigit() else t for t in re.split(r"(\d+)", s)]


def read_rows(path):
    with open(path, newline="", encoding="utf-8-sig") as f:
        rows = list(csv.DictReader(f))
    if not rows:
        return []
    cols = {k.strip().lower(): k for k in rows[0].keys()}
    def pick(*names):
        for n in names:
            if n.lower() in cols:
                return cols[n.lower()]
        return None
    cref = pick("Reference", "Designator")
    cval = pick("Value", "Comment")
    cfp = pick("Footprint")
    clcsc = pick("LCSC", "LCSC Part #", "LCSC Part Number", "Supplier Part")
    cmpn = pick("MPN", "Manufacturer Part #", "Manufacturer Part")
    if not cref or not clcsc:
        sys.exit("missing Reference/Designator or LCSC column in %s" % path)
    out = []
    for r in rows:
        lcsc = (r.get(clcsc) or "").strip()
        if not lcsc:
            continue
        refs = [x.strip() for x in (r.get(cref) or "").split(",") if x.strip()]
        for ref in refs:
            out.append({
                "ref": ref,
                "value": (r.get(cval) or "").strip(),
                "fp": (r.get(cfp) or "").strip(),
                "lcsc": lcsc,
                "mpn": (r.get(cmpn) or "").strip() if cmpn else "",
            })
    return out


def main():
    if len(sys.argv) != 3:
        sys.exit("usage: group_bom.py IN.csv OUT.csv")
    rows = read_rows(sys.argv[1])
    groups = {}
    for r in rows:
        key = (r["value"], r["fp"], r["lcsc"], r["mpn"])
        groups.setdefault(key, []).append(r["ref"])
    # stable order: sort by part category prefix then natural designator order
    def sort_key(item):
        refs = sorted(item[1], key=nat_key)
        return nat_key(refs[0])
    out_rows = []
    for (value, fp, lcsc, mpn), refs in sorted(groups.items(), key=sort_key):
        refs = sorted(refs, key=nat_key)
        out_rows.append([",".join(refs), value, fp, lcsc, mpn])
    with open(sys.argv[2], "w", newline="", encoding="utf-8") as f:
        w = csv.writer(f, lineterminator="\n")
        w.writerow(["Designator", "Comment", "Footprint", "LCSC Part #", "Manufacturer Part #"])
        w.writerows(out_rows)
    print("%s: %d references -> %d part rows" % (sys.argv[2], len(rows), len(out_rows)))


if __name__ == "__main__":
    main()
