#!/usr/bin/env python3
"""sculta-pcb <-> KiCad pcbnew bridge.

Subcommands (all emit a single JSON object on stdout; coords in mm):
  build_board --spec spec.json         build/place a .kicad_pcb from a JSON spec
  export_dsn  --board b.kicad_pcb --dsn out.dsn
  import_ses  --board b.kicad_pcb --ses in.ses
"""
import argparse
import json
import os
import sys

import pcbnew

FP_ROOT = os.environ.get("KICAD_FOOTPRINT_DIR", "/usr/share/kicad/footprints")


def to_mm(v):
    return pcbnew.ToMM(int(v))


def vec(x_mm, y_mm):
    return pcbnew.VECTOR2I(pcbnew.FromMM(x_mm), pcbnew.FromMM(y_mm))


def cmd_build_board(args):
    spec = json.load(open(args.spec))
    board = pcbnew.BOARD()

    # nets
    netmap = {}
    for n in spec.get("nets", []):
        ni = pcbnew.NETINFO_ITEM(board, n["name"])
        board.Add(ni)
        netmap[n["name"]] = ni
    pin_net = {}
    for n in spec.get("nets", []):
        for ref, pin in n["pins"]:
            pin_net[(ref, str(pin))] = n["name"]

    # footprints
    fps = []
    for p in spec["parts"]:
        lib_dir = os.path.join(FP_ROOT, p["lib"] + ".pretty")
        fp = pcbnew.FootprintLoad(lib_dir, p["fp"])
        if fp is None:
            raise SystemExit("footprint not found: %s:%s in %s" % (p["lib"], p["fp"], lib_dir))
        fp.SetReference(p["ref"])
        fp.SetValue(p["value"])
        try:
            fp.SetFPID(pcbnew.LIB_ID(p["lib"], p["fp"]))
        except Exception:
            pass
        for pad in fp.Pads():
            nm = pin_net.get((p["ref"], pad.GetNumber()))
            if nm is not None and nm in netmap:
                pad.SetNet(netmap[nm])
        board.Add(fp)
        fps.append((p, fp))

    # placement: explicit x/y respected; parts without coordinates auto-placed in a row grid
    gap = 3.0
    margin = 5.0
    per_row = spec.get("per_row", 4)
    placed_mm = []
    maxy = 0.0
    for p, fp in fps:
        if "x" in p and "y" in p:
            fp.SetPosition(vec(p["x"], p["y"]))
            if p.get("rot"):
                fp.SetOrientationDegrees(p["rot"])
            bb = fp.GetBoundingBox()
            maxy = max(maxy, to_mm(bb.GetBottom()))
            placed_mm.append({"ref": p["ref"], "x": p["x"], "y": p["y"], "rot": p.get("rot", 0)})
    cur_x, cur_y, row_h, count = margin, (maxy + gap if maxy else margin), 0.0, 0
    for p, fp in fps:
        if "x" in p and "y" in p:
            continue
        bb = fp.GetBoundingBox()
        w = to_mm(bb.GetWidth())
        h = to_mm(bb.GetHeight())
        if count and count % per_row == 0:
            cur_x = margin
            cur_y += row_h + gap
            row_h = 0.0
        dx = to_mm(fp.GetPosition().x - bb.GetLeft())
        dy = to_mm(fp.GetPosition().y - bb.GetTop())
        x = cur_x + dx
        y = cur_y + dy
        fp.SetPosition(vec(x, y))
        placed_mm.append({"ref": p["ref"], "x": round(x, 3), "y": round(y, 3), "rot": 0})
        cur_x += w + gap
        row_h = max(row_h, h)
        count += 1

    # board outline
    w_spec = spec.get("width")
    h_spec = spec.get("height")
    if not w_spec or not h_spec:
        maxx = maxy2 = 0.0
        for _, fp in fps:
            bb = fp.GetBoundingBox()
            maxx = max(maxx, to_mm(bb.GetRight()))
            maxy2 = max(maxy2, to_mm(bb.GetBottom()))
        w_spec = maxx + 5.0
        h_spec = maxy2 + 5.0
    rect = pcbnew.PCB_SHAPE(board)
    rect.SetShape(pcbnew.SHAPE_T_RECT)
    rect.SetStart(vec(0, 0))
    rect.SetEnd(vec(w_spec, h_spec))
    rect.SetLayer(pcbnew.Edge_Cuts)
    rect.SetWidth(pcbnew.FromMM(0.1))
    board.Add(rect)

    # bring the outline into view / set page
    pcbnew.SaveBoard(spec["out"], board)
    json.dump({"ok": True, "parts": placed_mm, "width": w_spec, "height": h_spec}, sys.stdout)


def cmd_add_pour(args):
    board = pcbnew.LoadBoard(args.board)
    ni = board.FindNet(args.net)
    if ni is None:
        raise SystemExit("net not found: %s" % args.net)
    layers = ["B.Cu", "F.Cu"] if args.layer in ("both", "B.Cu+F.Cu") else [args.layer]
    bb = board.GetBoardEdgesBoundingBox()
    inset = pcbnew.FromMM(float(args.inset))
    x0, y0 = bb.GetLeft() + inset, bb.GetTop() + inset
    x1, y1 = bb.GetRight() - inset, bb.GetBottom() - inset
    added = []
    for lname in layers:
        lid = board.GetLayerID(lname)
        zone = pcbnew.ZONE(board)
        zone.SetLayer(lid)
        zone.SetNet(ni)
        try:
            zone.SetPadConnection(pcbnew.ZONE_CONNECTION_THERMAL)
        except Exception:
            pass
        try:
            zone.SetLocalClearance(pcbnew.FromMM(float(args.clearance)))
            zone.SetMinThickness(pcbnew.FromMM(0.25))
        except Exception:
            pass
        outline = zone.Outline()
        outline.NewOutline()
        for x, y in ((x0, y0), (x1, y0), (x1, y1), (x0, y1)):
            outline.Append(int(x), int(y))
        board.Add(zone)
        added.append(lname)
    filler = pcbnew.ZONE_FILLER(board)
    filler.Fill(board.Zones())
    pcbnew.SaveBoard(args.board, board)
    json.dump({"ok": True, "net": args.net, "layers": added}, sys.stdout)


def cmd_export_dsn(args):
    board = pcbnew.LoadBoard(args.board)
    ok = pcbnew.ExportSpecctraDSN(board, args.dsn)
    json.dump({"ok": bool(ok), "dsn": args.dsn}, sys.stdout)


def cmd_import_ses(args):
    board = pcbnew.LoadBoard(args.board)
    ok = pcbnew.ImportSpecctraSES(board, args.ses)
    if ok:
        pcbnew.SaveBoard(args.board, board)
    json.dump({"ok": bool(ok)}, sys.stdout)


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    b = sub.add_parser("build_board")
    b.add_argument("--spec", required=True)
    b.set_defaults(fn=cmd_build_board)
    p = sub.add_parser("add_pour")
    p.add_argument("--board", required=True)
    p.add_argument("--net", required=True)
    p.add_argument("--layer", default="B.Cu")
    p.add_argument("--inset", default="0.5")
    p.add_argument("--clearance", default="0.5")
    p.set_defaults(fn=cmd_add_pour)
    e = sub.add_parser("export_dsn")
    e.add_argument("--board", required=True)
    e.add_argument("--dsn", required=True)
    e.set_defaults(fn=cmd_export_dsn)
    i = sub.add_parser("import_ses")
    i.add_argument("--board", required=True)
    i.add_argument("--ses", required=True)
    i.set_defaults(fn=cmd_import_ses)
    args = ap.parse_args()
    try:
        args.fn(args)
    except Exception as ex:
        json.dump({"ok": False, "error": str(ex)}, sys.stdout)
        sys.exit(1)


if __name__ == "__main__":
    main()
