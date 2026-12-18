#!/usr/bin/env python3
"""Placement dataset generator + baseline analyzer for sculta-pcb.

Generates synthetic small boards (two or three SOIC logic ICs, a header and
0402 R/C), asks the native auto-placer for its restart candidates, adds local
perturbations of good layouts as hard candidates, routes each candidate with
the native grid router and records placement features (scalars + graph) and
routing/DRC labels as JSONL.

Usage:
  place_dataset.py gen --out data.jsonl [--boards 30] [--candidates 12]
                       [--perturb 16] [--route-attempts 12] [--workers 6]
                       [--seed 1] [--workdir /tmp/sculta_place_dataset]
                       [--sculta ~/sculta-pcb/target/release/sculta-pcb]
  place_dataset.py analyze data.jsonl

Then train the tiny GNN baseline with:
  place_gnn.py data.jsonl
"""
import argparse, json, math, os, random, re, shutil, subprocess, sys
from concurrent.futures import ThreadPoolExecutor

# (ref, value, footprint, symbol, npins, gnd_pin, vcc_pin)
IC_DEFS = [
    ("U1", "74HC164", "Package_SO:SOIC-14_3.9x8.7mm_P1.27mm", "74xx:74HC164", 14, 7, 14),
    ("U2", "74HC4024", "Package_SO:SOIC-14_3.9x8.7mm_P1.27mm", "74xx:74HC4024", 14, 7, 14),
    ("U3", "74HC595", "Package_SO:SOIC-16_3.9x9.9mm_P1.27mm", "74xx:74HC595", 16, 8, 16),
]
J_DEF = ("J1", "Conn_01x04", "Connector_PinHeader_2.54mm:PinHeader_1x04_P2.54mm_Vertical", "Connector_Generic:Conn_01x04", 4, None, None)
PASSIVE_DEFS = [(f"R{i}", "10k", "Resistor_SMD:R_0402_1005Metric", "Device:R", 2, None, None) for i in range(1, 7)] \
             + [(f"C{i}", "100nF", "Capacitor_SMD:C_0402_1005Metric", "Device:C", 2, None, None) for i in range(1, 7)]


def make_template(seed):
    rng = random.Random(seed)
    three_ic = rng.random() < 0.35
    ics = IC_DEFS[:3] if three_ic else IC_DEFS[:2]
    if three_ic:
        w = rng.choice([26, 28, 30])
        h = rng.choice([16, 18, 20])
    else:
        w = rng.choice([20, 22, 24])
        h = rng.choice([14, 16, 18])
    defs = ics + [J_DEF] + PASSIVE_DEFS
    lines = []
    for ref, val, fp, sym, _np, _g, _v in defs:
        lines.append(f"part {ref} {val} fp={fp} sym={sym}")
    lines.append(f"board {w}x{h}")
    pins = [f"{ref}.{k}" for ref, _val, _fp, _sym, npins, _g, _v in defs for k in range(1, npins + 1)]
    used = set()

    def take(cands):
        c = [p for p in cands if p not in used]
        if not c:
            return None
        p = rng.choice(c)
        used.add(p)
        return p

    gnd = [f"{ref}.{g}" for ref, _val, _fp, _sym, _np, g, _v in ics if g] + ["J1.4"]
    p33 = [f"{ref}.{v}" for ref, _val, _fp, _sym, _np, _g, v in ics if v] + ["J1.1"]
    for p in (take([f"C{i}.2" for i in range(1, 7)]), take([f"C{i}.2" for i in range(1, 7)])):
        if p:
            gnd.append(p)
    for p in (take([f"C{i}.1" for i in range(1, 7)]), take([f"C{i}.1" for i in range(1, 7)])):
        if p:
            p33.append(p)
    for p in gnd + p33:
        used.add(p)
    nets = [("GND", gnd), ("3V3", p33)]
    rest = [p for p in pins if p not in used]
    rng.shuffle(rest)
    groups = []
    idx = 0
    while idx < len(rest):
        left = len(rest) - idx
        if left < 2:
            break
        n = rng.choice([2, 2, 3, 4]) if left >= 4 else rng.choice([2, 3])
        groups.append(rest[idx:idx + n])
        idx += n
    if idx < len(rest):
        # attach a single leftover pin to a random existing signal net
        if groups:
            rng.choice(groups).extend(rest[idx:])
    for ni, group in enumerate(groups):
        if len(group) >= 2:
            nets.append((f"N{ni}", group))
    for name, ps in nets:
        lines.append(f"net {name}: " + ", ".join(ps))
    return "\n".join(lines) + "\n"


# 433-like larger boards: QFN MCU + USB-C + SOIC USB-UART + SOT-23 regulator,
# crystal, passives and inductors on 18-26 x 26-34 mm boards. Footprints/symbols
# mirror the real 433 MHz project so the scorer sees similar node sizes/pad counts.
LARGE_QFN = ("U1", "CC430F5137", "Package_DFN_QFN:VQFN-48-1EP_7x7mm_P0.5mm_EP4.1x4.1mm_ThermalVias",
             "MCU_Texas_MSP430:CC430F5137xRGZ",
             ["5", "6", "7", "8", "13", "22", "25", "26", "27", "28", "29", "30", "31", "32",
              "33", "34", "39", "40", "41", "42", "45", "49"])
LARGE_USB = ("J1", "USB-C", "Connector_USB:USB_C_Plug_Molex_105444", "Connector:USB_C_Plug_USB2.0",
             ["A1", "A4", "A5", "A6", "A7", "A9", "B1", "B4", "B9", "S1", "A12", "B12"])
LARGE_UART = ("U2", "CH340C", "Package_SO:SOIC-16_3.9x9.9mm_P1.27mm", "Interface_USB:CH340C",
              ["1", "2", "3", "4", "5", "6", "13", "14", "16"])
LARGE_LDO = ("U3", "MCP1703A-3302E", "Package_TO_SOT_SMD:SOT-23", "Regulator_Linear:MCP1703Ax-330xxTT", ["1", "2", "3"])
LARGE_XTAL = ("Y1", "26MHz", "Crystal:Crystal_SMD_3225-4Pin_3.2x2.5mm", "Device:Crystal_GND24", ["1", "2", "3", "4"])
LARGE_Q = ("Q1", "MMBT3904", "Package_TO_SOT_SMD:SOT-23", "Transistor_BJT:Q_NPN_BEC", ["1", "2", "3"])
LARGE_D = ("D1", "LED", "LED_SMD:LED_0603_1608Metric", "Device:LED", ["1", "2"])
LARGE_TP = [("TP1", "RST", "TestPoint:TestPoint_Pad_D1.0mm", "Connector:TestPoint", ["1"]),
            ("TP2", "TEST", "TestPoint:TestPoint_Pad_D1.0mm", "Connector:TestPoint", ["1"]),
            ("TP3", "3V3", "TestPoint:TestPoint_Pad_D1.0mm", "Connector:TestPoint", ["1"]),
            ("TP4", "GND", "TestPoint:TestPoint_Pad_D1.0mm", "Connector:TestPoint", ["1"])]


def make_template_large(seed):
    rng = random.Random(seed)
    w, h = rng.choice([(28.0, 36.0), (30.0, 34.0), (30.0, 36.0), (32.0, 34.0), (32.0, 36.0), (34.0, 36.0)])
    nr = rng.randint(6, 9)
    nc = rng.randint(12, 17)
    nl = rng.randint(3, 6)
    defs = [LARGE_QFN, LARGE_USB, LARGE_UART, LARGE_LDO, LARGE_XTAL, LARGE_Q, LARGE_D] + LARGE_TP
    for i in range(1, nr + 1):
        defs.append((f"R{i}", "10k", "Resistor_SMD:R_0402_1005Metric", "Device:R", ["1", "2"]))
    for i in range(1, nc + 1):
        fp = rng.choice(["Capacitor_SMD:C_0402_1005Metric", "Capacitor_SMD:C_0402_1005Metric", "Capacitor_SMD:C_0603_1608Metric"])
        defs.append((f"C{i}", "100nF", fp, "Device:C", ["1", "2"]))
    for i in range(1, nl + 1):
        defs.append((f"L{i}", "10nH", "Inductor_SMD:L_0402_1005Metric", "Device:L", ["1", "2"]))
    lines = []
    for ref, val, fp, sym, _pins in defs:
        lines.append(f"part {ref} {val} fp={fp} sym={sym}")
    lines.append(f"board {w:g}x{h:g}")
    pinmap = {ref: [f"{ref}.{p}" for p in pins] for ref, _v, _f, _s, pins in defs}
    used = set()

    def take(cands):
        c = [p for p in cands if p not in used]
        if not c:
            return None
        p = rng.choice(c)
        used.add(p)
        return p

    gnd = ["U1.34", "U1.42", "U1.49", "U2.1", "U3.1", "Y1.2", "Y1.4", "Q1.2", "D1.1",
           "J1.A1", "J1.A12", "J1.B1", "J1.B12", "J1.S1", "TP4.1"]
    p33 = ["U1.8", "U1.22", "U1.27", "U1.28", "U1.31", "U1.32", "U1.41", "U1.45", "U3.2", "U2.16", "TP3.1"]
    vbus = ["J1.A4", "J1.A9", "J1.B4", "J1.B9", "U3.3"]
    # decoupling caps on 3V3 / GND and VBUS
    for _ in range(min(nc, rng.randint(2, 4))):
        p = take([f"C{i}.1" for i in range(1, nc + 1)])
        if p:
            p33.append(p)
    for _ in range(min(nc, rng.randint(2, 4))):
        p = take([f"C{i}.2" for i in range(1, nc + 1)])
        if p:
            gnd.append(p)
    for _ in range(min(nc, rng.randint(1, 2))):
        p = take([f"C{i}.1" for i in range(1, nc + 1)])
        if p:
            vbus.append(p)
    for p in gnd + p33 + vbus:
        used.add(p)
    nets = [("GND", gnd), ("3V3", p33), ("VBUS", vbus)]
    all_pins = [p for ref, _v, _f, _s, _pins in defs for p in pinmap[ref]]
    rest = [p for p in all_pins if p not in used]
    rng.shuffle(rest)
    groups = []
    idx = 0
    while idx < len(rest):
        left = len(rest) - idx
        if left < 2:
            break
        n = rng.choice([2, 2, 3, 4]) if left >= 4 else rng.choice([2, 3])
        groups.append(rest[idx:idx + n])
        idx += n
    if idx < len(rest) and groups:
        rng.choice(groups).extend(rest[idx:])
    for ni, group in enumerate(groups):
        if len(group) >= 2:
            nets.append((f"N{ni}", group))
    for name, ps in nets:
        lines.append(f"net {name}: " + ", ".join(ps))
    # Shrink the USB-C plug pads to the values used by the real 433 board so
    # 0.5mm-pitch pads do not trip the 0.2mm default DRC clearance rule.
    for side in ("A", "B"):
        for i in range(1, 13):
            lines.append(f"pad_edit J1 {side}{i} from 0.38 1.0 size 0.29 1.0")
    lines.append("pad_edit U1 49 drill 0.3")
    return "\n".join(lines) + "\n"


def run_cmd(cmd, env=None, timeout=300):
    e = os.environ.copy()
    if env:
        e.update(env)
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, env=e)
        return p.returncode, p.stdout, p.stderr
    except subprocess.TimeoutExpired:
        return 124, "", "timeout"


def parse_board_stats(path):
    try:
        s = open(path).read()
    except Exception:
        return 0.0, 0, 0.0
    length = 0.0
    for m in re.finditer(r"\(segment\s+\(start ([\d.\-]+) ([\d.\-]+)\)\s+\(end ([\d.\-]+) ([\d.\-]+)\)", s):
        x1, y1, x2, y2 = map(float, m.groups())
        length += math.hypot(x2 - x1, y2 - y1)
    vias = len(re.findall(r"\(via\s+\(at", s))
    # rough copper segment cost proxy: length + via equivalents
    return round(length, 2), vias, round(length + 8.0 * vias, 2)


def score_candidate(sculta, template_txt, poses, workdir, board_id, route_attempts,
                    tag, perturbed=False, base_tag=None):
    cdir = os.path.join(workdir, f"cand_{board_id}_{tag}")
    if os.path.isdir(cdir):
        shutil.rmtree(cdir)
    os.makedirs(cdir, exist_ok=True)
    txt = template_txt + "\n# candidate placement\n"
    for ref, (x, y, r) in sorted(poses.items()):
        txt += f"place {ref} {x:.5f} {y:.5f} {r:.3f}\n"
    sp = os.path.join(cdir, "cand.spipe")
    open(sp, "w").write(txt)
    ws = os.path.join(cdir, "ws")
    rc, out, err = run_cmd(
        [sculta, "board", sp, "--out", ws, "--no-fab"],
        env={"SCULTA_PCB_ROUTE_ATTEMPTS": str(route_attempts),
             "SCULTA_PCB_AP_DUMP_DIR": cdir},
        timeout=300)
    rec = {
        "board_id": board_id, "tag": tag,
        "perturbed": bool(perturbed), "base_tag": base_tag,
        "rc": rc,
    }
    # Merge placement features dumped by the native build.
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
    if "hpwl" not in rec:
        # keep contract with older analyzer if dump missing
        rec["hpwl"] = None
    m = re.search(r"ROUTE:\s+(\w+)\s+unrouted=(\d+)", out)
    if m:
        rec["route_status"] = m.group(1)
        rec["unrouted"] = int(m.group(2))
    else:
        rec["route_status"] = "error"
        rec["unrouted"] = None
        rec["error"] = (err or out)[-300:]
    m = re.search(r"DRC:\s+errors=(\d+)\s+warnings=(\d+)\s+unconnected=(\d+)", out)
    if m:
        rec["drc_errors"] = int(m.group(1))
        rec["drc_warnings"] = int(m.group(2))
        rec["drc_unconnected"] = int(m.group(3))
    m = re.search(r"BOARD:\s+([\d.]+)\s+x\s+([\d.]+)\s+mm", out)
    if m:
        rec["board_w"], rec["board_h"] = float(m.group(1)), float(m.group(2))
    length, vias, cost = parse_board_stats(os.path.join(ws, "out", "board.kicad_pcb"))
    rec["track_len"] = length
    rec["vias"] = vias
    rec["copper_cost"] = cost
    shutil.rmtree(ws, ignore_errors=True)
    return rec


def poses_key(poses):
    return json.dumps({k: [round(float(v), 4) for v in xyz] for k, xyz in sorted(poses.items())}, sort_keys=True)


def perturb_poses(row, region, rng, tries=18):
    """Local legal perturbation of a placement: 1-3 passives moved or a passive
    position swap, keeping courtyard boxes inside the board and non-overlapping
    so the candidate stays feasible but routing congestion changes."""
    p0 = {ref: list(map(float, xyz)) for ref, xyz in row["poses"].items()}
    w, h = region
    nodes = {n["ref"]: n for n in (row.get("nodes") or [])}
    boxes = {ref: list(n["bbox"]) for ref, n in nodes.items()}
    passives = [ref for ref in p0 if ref[0] in "RC" and ref in boxes]
    movable = [ref for ref in p0 if not ref.startswith("J") and ref in boxes]

    def overlap(a, b, gap=0.05):
        return (a[0] < b[1] + gap and b[0] < a[1] + gap and
                a[2] < b[3] + gap and b[2] < a[3] + gap)

    def ok(boxes_new, moved):
        for ref, b in boxes_new.items():
            if ref in moved:
                if b[0] < 0.1 or b[2] < 0.1 or b[1] > w - 0.1 or b[3] > h - 0.1:
                    return False
                for oref, ob in boxes_new.items():
                    if oref != ref and overlap(b, ob):
                        return False
        return True

    for _ in range(tries):
        p = {ref: list(xyz) for ref, xyz in p0.items()}
        nb = {ref: list(b) for ref, b in boxes.items()}
        if len(passives) >= 2 and rng.random() < 0.20:
            a, b = rng.sample(passives, 2)
            ax, ay, ar = p[a]
            bx, by, br = p[b]
            p[a] = [bx, by, ar]
            p[b] = [ax, ay, br]
            nb[a] = list(boxes[b])
            nb[b] = list(boxes[a])
            if ok(nb, {a, b}) and poses_key(p) != poses_key(p0):
                return p
            continue
        pool = passives if (passives and rng.random() < 0.88) else movable
        if not pool:
            return p0
        n_moves = rng.randint(1, 3)
        refs = rng.sample(pool, min(n_moves, len(pool)))
        moved = set(refs)
        for ref in refs:
            x, y, r = p[ref]
            ang = rng.random() * 2.0 * math.pi
            mag = math.exp(rng.uniform(math.log(0.25), math.log(2.0)))
            dx = math.cos(ang) * mag
            dy = math.sin(ang) * mag
            p[ref] = [round(x + dx, 3), round(y + dy, 3), r]
            b = boxes[ref]
            nb[ref] = [b[0] + dx, b[1] + dx, b[2] + dy, b[3] + dy]
        if ok(nb, moved) and poses_key(p) != poses_key(p0):
            return p
    return {ref: list(xyz) for ref, xyz in p0.items()}

def heuristic_score(r):
    ov = float(r.get("overlap") or 0.0)
    ed = float(r.get("edge") or 0.0)
    at = float(r.get("attract") or 0.0)
    h = float(r.get("hpwl") or 0.0)
    cr = float(r.get("cross") or 0.0)
    return h + ov + ed + at + 5.0 * cr


def cmd_gen(args):
    sculta = os.path.abspath(os.path.expanduser(args.sculta))
    os.makedirs(args.workdir, exist_ok=True)
    rows = []
    for b in range(args.boards):
        bid = f"b{args.seed}_{b}"
        bdir = os.path.join(args.workdir, bid)
        base_ws = os.path.join(bdir, "base")
        if os.path.isdir(bdir):
            shutil.rmtree(bdir)
        os.makedirs(base_ws, exist_ok=True)
        seed = args.seed * 1009 + b * 7919 + 17
        tpl = make_template_large(seed) if getattr(args, "style", "small") == "large" else make_template(seed)
        tpl_path = os.path.join(bdir, "template.spipe")
        open(tpl_path, "w").write(tpl)
        rc, out, err = run_cmd(
            [sculta, "board", tpl_path, "--out", base_ws, "--no-route"],
            env={"SCULTA_PCB_AP_RS": str(args.candidates), "SCULTA_PCB_AP_DUMP_DIR": base_ws,
                 "SCULTA_PCB_AP_KICKS": "1", "SCULTA_PCB_AP_SWEEPS": "3"},
            timeout=600)
        jf = os.path.join(base_ws, "rs_candidates.jsonl")
        if not os.path.exists(jf):
            print(f"board {bid}: initial build failed rc={rc}: {(err or out)[-300:]}", file=sys.stderr)
            continue
        cands = []
        seen = set()
        for line in open(jf):
            try:
                rr = json.loads(line)
            except Exception:
                continue
            k = poses_key(rr["poses"])
            if k in seen:
                continue
            seen.add(k)
            cands.append(rr)
        rs = [c for c in cands if c.get("tag") != "final"]
        finals = [c for c in cands if c.get("tag") == "final"]
        if args.candidates > 0 and len(rs) > args.candidates:
            rs = rs[:args.candidates]
        cands = rs + finals
        if not cands:
            print(f"board {bid}: no candidates", file=sys.stderr)
            continue
        tasks = []
        for rr in cands:
            tasks.append((dict(rr["poses"]), rr.get("tag", "c"), False, None))
        # Perturbations from the best few layouts by the current heuristic.
        if args.perturb > 0:
            top = sorted(cands, key=heuristic_score)[:min(4, len(cands))]
            rng = random.Random(seed * 31 + 7)
            for pi in range(args.perturb):
                base = rng.choice(top)
                region = base.get("region") or [20.0, 15.0]
                pp = perturb_poses(base, region, rng)
                if poses_key(pp) == poses_key(base["poses"]):
                    pp = perturb_poses(base, region, rng)
                tasks.append((pp, f"p{pi}", True, base.get("tag", "c")))
        print(f"board {bid}: {len(cands)} base + {max(0, len(tasks) - len(cands))} perturb candidates", file=sys.stderr)
        with ThreadPoolExecutor(max_workers=args.workers) as ex:
            futs = [ex.submit(score_candidate, sculta, tpl, poses, bdir, bid,
                              args.route_attempts, tag, pert, btag)
                    for poses, tag, pert, btag in tasks]
            for fut in futs:
                rec = fut.result()
                if rec.get("hpwl") is not None:
                    rows.append(rec)
        # persist incrementally so long runs are resumable by the written file
        with open(args.out, "w") as f:
            for r in rows:
                f.write(json.dumps(r) + "\n")
        nf = sum(1 for r in rows if r.get("unrouted") not in (0, None) or (r.get("drc_errors") or 0) > 0)
        print(f"board {bid}: done; total rows={len(rows)} nonclean={nf}", file=sys.stderr)
    print(f"wrote {len(rows)} rows -> {args.out}")



def relabel_one(sculta, rec, workdir, route_attempts):
    bid = rec["board_id"]; tag = rec["tag"]
    sp = os.path.join(workdir, bid, f"cand_{bid}_{tag}", "cand.spipe")
    if not os.path.exists(sp):
        rec["relabel_error"] = "missing cand.spipe"
        return rec
    ws = os.path.join(workdir, bid, f"cand_{bid}_{tag}", "ws_relabel")
    shutil.rmtree(ws, ignore_errors=True)
    rc, out, err = run_cmd(
        [sculta, "board", sp, "--out", ws, "--no-fab"],
        env={"SCULTA_PCB_ROUTE_ATTEMPTS": str(route_attempts)}, timeout=600)
    rec["rc"] = rc
    m = re.search(r"ROUTE:\s+(\w+)\s+unrouted=(\d+)", out)
    if m:
        rec["route_status"] = m.group(1)
        rec["unrouted"] = int(m.group(2))
    else:
        rec["route_status"] = "error"
        rec["error"] = (err or out)[-300:]
    m = re.search(r"DRC:\s+errors=(\d+)\s+warnings=(\d+)\s+unconnected=(\d+)", out)
    if m:
        rec["drc_errors"] = int(m.group(1))
        rec["drc_warnings"] = int(m.group(2))
        rec["drc_unconnected"] = int(m.group(3))
    length, vias, cost = parse_board_stats(os.path.join(ws, "out", "board.kicad_pcb"))
    rec["track_len"] = length
    rec["vias"] = vias
    rec["copper_cost"] = cost
    rec["label_attempts"] = route_attempts
    shutil.rmtree(ws, ignore_errors=True)
    return rec


def cmd_relabel(args):
    sculta = os.path.abspath(os.path.expanduser(args.sculta))
    rows = [json.loads(l) for l in open(args.data) if l.strip()]
    with ThreadPoolExecutor(max_workers=args.workers) as ex:
        futs = [ex.submit(relabel_one, sculta, r, args.workdir, args.route_attempts) for r in rows]
        outf = open(args.out, "w")
        for k, fut in enumerate(futs):
            rec = fut.result()
            outf.write(json.dumps(rec) + "\n")
            if (k + 1) % 50 == 0:
                outf.flush()
                print(f"relabeled {k+1}/{len(rows)}", file=sys.stderr)
        outf.close()
    print(f"wrote {len(rows)} rows -> {args.out}")



def refresh_one(sculta, rec, workdir):
    bid = rec["board_id"]; tag = rec["tag"]
    sp = os.path.join(workdir, bid, f"cand_{bid}_{tag}", "cand.spipe")
    cdir = os.path.join(workdir, bid, f"cand_{bid}_{tag}", "feat_refresh")
    ws = os.path.join(cdir, "ws")
    if not os.path.exists(sp):
        rec["refresh_error"] = "missing cand.spipe"
        return rec
    shutil.rmtree(cdir, ignore_errors=True)
    os.makedirs(cdir, exist_ok=True)
    rc, out, err = run_cmd([sculta, "board", sp, "--out", ws, "--no-route"],
                           env={"SCULTA_PCB_AP_DUMP_DIR": cdir}, timeout=300)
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
                rec["refresh_error"] = str(ex)[:200]
    else:
        rec["refresh_error"] = (err or out)[-200:]
    shutil.rmtree(cdir, ignore_errors=True)
    return rec


def cmd_refresh(args):
    sculta = os.path.abspath(os.path.expanduser(args.sculta))
    rows = [json.loads(l) for l in open(args.data) if l.strip()]
    with ThreadPoolExecutor(max_workers=args.workers) as ex:
        futs = [ex.submit(refresh_one, sculta, r, args.workdir) for r in rows]
        outf = open(args.out, "w")
        for k, fut in enumerate(futs):
            rec = fut.result()
            outf.write(json.dumps(rec) + "\n")
            if (k + 1) % 100 == 0:
                outf.flush()
                print(f"refreshed {k+1}/{len(rows)}", file=sys.stderr)
        outf.close()
    print(f"wrote {len(rows)} rows -> {args.out}")


def solve_linear(A, b):
    n = len(A)
    M = [A[i][:] + [b[i]] for i in range(n)]
    for col in range(n):
        piv = max(range(col, n), key=lambda r: abs(M[r][col]))
        M[col], M[piv] = M[piv], M[col]
        d = M[col][col]
        if abs(d) < 1e-12:
            continue
        for j in range(col, n + 1):
            M[col][j] /= d
        for r in range(n):
            if r != col and M[r][col] != 0:
                fac = M[r][col]
                for j in range(col, n + 1):
                    M[r][j] -= fac * M[col][j]
    return [M[i][n] for i in range(n)]


def fit_linear(X, y, ridge=1e-4):
    d = len(X[0])
    A = [[0.0] * d for _ in range(d)]
    b = [0.0] * d
    for x, yy in zip(X, y):
        for i in range(d):
            b[i] += x[i] * yy
            for j in range(d):
                A[i][j] += x[i] * x[j]
    for i in range(1, d):
        A[i][i] += ridge
    return solve_linear(A, b)


def pearson(x, y):
    n = len(x)
    if n < 2:
        return 0.0
    mx, my = sum(x) / n, sum(y) / n
    sx = math.sqrt(sum((a - mx) ** 2 for a in x))
    sy = math.sqrt(sum((a - my) ** 2 for a in y))
    if sx < 1e-12 or sy < 1e-12:
        return 0.0
    return sum((a - mx) * (b - my) for a, b in zip(x, y)) / (sx * sy)


def feature_vec(r):
    hpwl = float(r.get("hpwl") or 0)
    cross = float(r.get("cross") or 0)
    attr = float(r.get("attract") or 0)
    edge = float(r.get("edge") or 0)
    ov = float(r.get("overlap") or 0)
    feat = r.get("feat") or {}
    areas = float(r.get("region")[0] * r.get("region")[1]) if r.get("region") else 1.0
    n_nets = max(1, len(r.get("nets") or []))
    v = [1.0, hpwl, cross, attr, edge, ov,
         hpwl / max(1.0, math.sqrt(areas)), cross / n_nets,
         float(feat.get("bbox_util") or 0), float(feat.get("cu_util") or 0),
         float(feat.get("ic_cu_gap_pen") or 0), float(feat.get("ic_ring_pen") or 0),
         float(feat.get("pad_close_1mm") or 0), float(feat.get("pad_close_06mm") or 0),
         float(feat.get("pad_cell_max") or 0), float(feat.get("ic_pin_foreign") or 0),
         float(feat.get("ray_blocked_short_frac") or 0), float(feat.get("ray_blocked_long_frac") or 0),
         float(feat.get("net_box_overlap") or 0) / max(1.0, areas),
         float(feat.get("pad_cell_occupied") or 0)]
    return v


def cmd_analyze(args):
    rows = [json.loads(l) for l in open(args.data) if l.strip()]
    rows = [r for r in rows if r.get("unrouted") is not None]
    if not rows:
        print("no usable rows")
        return
    labels = ["unrouted", "drc_errors"]
    boards = sorted(set(r["board_id"] for r in rows))
    print(f"rows={len(rows)} boards={len(boards)}")
    print("clean rate:", round(sum(1 for r in rows if r.get("unrouted") == 0 and (r.get("drc_errors") or 0) == 0) / len(rows), 3))
    print("perturbed rows:", sum(1 for r in rows if r.get("perturbed")),
          "clean:", round(sum(1 for r in rows if r.get("perturbed") and r.get("unrouted") == 0 and (r.get("drc_errors") or 0) == 0) / max(1, sum(1 for r in rows if r.get("perturbed"))), 3))
    feat_names = ["hpwl", "cross", "attract", "edge", "overlap", "track_len", "vias"]
    for f in sorted((rows[0].get("feat") or {}).keys()):
        if f not in ("board_area", "ray_total"):
            feat_names.append("feat:" + f)
    for lab in labels:
        ys = [float(r.get(lab) or 0) for r in rows]
        print(f"\nlabel {lab}: mean={sum(ys)/len(ys):.2f} min={min(ys):.0f} max={max(ys):.0f} nonzero={sum(1 for y in ys if y>0)}")
        corrs = []
        for f in feat_names:
            if f.startswith("feat:"):
                xs = [float((r.get("feat") or {}).get(f[5:]) or 0) for r in rows]
            else:
                xs = [float(r.get(f) or 0) for r in rows]
            corrs.append((abs(pearson(xs, ys)), pearson(xs, ys), f))
        for _, c, f in sorted(corrs, reverse=True)[:12]:
            print(f"  corr({f:28s}, {lab}) = {c:+.3f}")
        X = [feature_vec(r) for r in rows]
        w = fit_linear(X, ys)
        pred = [sum(a * b for a, b in zip(w, x)) for x in X]
        mae_in = sum(abs(a - b) for a, b in zip(pred, ys)) / len(ys)
        cv_pred = []
        for b in boards:
            tr = [i for i, r in enumerate(rows) if r["board_id"] != b]
            te = [i for i, r in enumerate(rows) if r["board_id"] == b]
            if len(tr) < len(X[0]) + 2 or not te:
                cv_pred += [sum(ys) / len(ys)] * len(te)
                continue
            wt = fit_linear([X[i] for i in tr], [ys[i] for i in tr])
            cv_pred += [sum(a * bb for a, bb in zip(wt, X[i])) for i in te]
        mae_cv = sum(abs(a - b) for a, b in zip(cv_pred, ys)) / len(ys)
        mean_base = sum(abs(y - sum(ys) / len(ys)) for y in ys) / len(ys)
        ss_res = sum((a - b) ** 2 for a, b in zip(cv_pred, ys))
        ss_tot = sum((y - sum(ys) / len(ys)) ** 2 for y in ys) + 1e-12
        print(f"  rich linear baseline: train_mae={mae_in:.2f} lobo_mae={mae_cv:.2f} mean_mae={mean_base:.2f} lobo_R2={1 - ss_res/ss_tot:+.3f}")
    # ranking comparison on boards with >1 candidate
    by_b = {}
    for r in rows:
        by_b.setdefault(r["board_id"], []).append(r)
    def true_key(r):
        unr = r.get("unrouted") or 0
        drc = r.get("drc_errors") or 0
        return (unr > 0 or drc > 0, unr * 10 + drc * 10, r.get("copper_cost") or 0)
    sel = {"heuristic": 0, "oracle": 0, "n": 0}
    for bid, rs in by_b.items():
        if len(rs) < 2:
            continue
        sel["n"] += 1
        pk = min(rs, key=heuristic_score)
        if true_key(pk)[0] is False:
            sel["heuristic"] += 1
        if any(true_key(r)[0] is False for r in rs):
            sel["oracle"] += 1
    print(f"\nboards with >=2 cands: {sel['n']}; heuristic top-1 clean boards: {sel['heuristic']} ({sel['heuristic']/max(1,sel['n']):.2f}); oracle clean available: {sel['oracle']} ({sel['oracle']/max(1,sel['n']):.2f})")


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    g = sub.add_parser("gen")
    g.add_argument("--out", required=True)
    g.add_argument("--boards", type=int, default=30)
    g.add_argument("--candidates", type=int, default=12)
    g.add_argument("--perturb", type=int, default=16)
    g.add_argument("--route-attempts", type=int, default=12)
    g.add_argument("--workers", type=int, default=6)
    g.add_argument("--seed", type=int, default=1)
    g.add_argument("--style", choices=["small", "large"], default="small")
    g.add_argument("--workdir", default="/tmp/sculta_place_dataset")
    g.add_argument("--sculta", default=os.path.expanduser("~/sculta-pcb/target/release/sculta-pcb"))
    g.set_defaults(func=cmd_gen)
    a = sub.add_parser("analyze")
    a.add_argument("data")
    a.set_defaults(func=cmd_analyze)
    r = sub.add_parser("relabel")
    r.add_argument("data")
    r.add_argument("--out", required=True)
    r.add_argument("--workdir", default="/tmp/sculta_place_dataset")
    r.add_argument("--route-attempts", type=int, default=64)
    r.add_argument("--workers", type=int, default=6)
    r.add_argument("--sculta", default=os.path.expanduser("~/sculta-pcb/target/release/sculta-pcb"))
    r.set_defaults(func=cmd_relabel)
    f = sub.add_parser("refresh")
    f.add_argument("data")
    f.add_argument("--out", required=True)
    f.add_argument("--workdir", default="/tmp/sculta_place_dataset")
    f.add_argument("--workers", type=int, default=6)
    f.add_argument("--sculta", default=os.path.expanduser("~/sculta-pcb/target/release/sculta-pcb"))
    f.set_defaults(func=cmd_refresh)
    args = ap.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
