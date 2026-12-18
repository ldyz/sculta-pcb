# sculta-pcb

AI-native schematic + PCB tool, implemented **entirely in Rust**. The AI manipulates an
**event log** (parts, nets, placements, board edits); every artifact a human looks at —
schematic SVG/PNG, KiCad files, board PNG, Gerbers, 3D preview — is derived from it.

```
 .spipe / MCP tool calls
        │  events (append-only)
        ▼
   events.jsonl ──fold──► State ──► Design (KiCad symbols) ──► schematic.svg/.png / .kicad_sch ──► ERC (native)
                              │
                              ├─► board.kicad_pcb (native: .kicad_mod merge, nets, Edge.Cuts, autoplace, patch ops)
                              │        ├─► native autorouter (grid A*) + native copper pour + native DRC
                              │        ├─► board.svg / board.png (native renderer)
                              │        ├─► fab/: Gerbers, .drl, pos.csv, bom.csv, board_fab.zip (native)
                              │        └─► 3D: OBJ / STL / PNG preview (KiCad STEP/models, native parser+rasterizer)
                              └─► read-only web viewer (serve)
```

Everything in the pipeline — readable schematic generation, schematic routing, ERC, board
build, autoplace, autoroute, pours, DRC, board render, fab export, 3D export — is native
Rust. No Python, no pcbnew, no kicad-cli, no Freerouting needed at runtime. External data
read from the KiCad installation: symbol libraries (`/usr/share/kicad/symbols`), footprint
libraries (`/usr/share/kicad/footprints`) and 3D models (`~/.local/share/kicad/3dmodels`,
`/usr/share/kicad/3dmodels`, `$KICAD9_3DMODEL_DIR`, …).

A complete self-contained distribution (release binary + KiCad 9 symbols, footprints and
3D models bundled under `libs/`) is produced in `~/sculta-pcb-standalone/`; the binary
auto-discovers `libs/{symbols,footprints,3dmodels}` next to itself, so no environment
variables or KiCad installation are needed.

## Install / build

```bash
export PATH=$HOME/.cargo/bin:$PATH
cargo build --release
cp target/release/sculta-pcb ~/bin/sculta-pcb
```

Data source resolution (first existing wins):

1. environment variables: `KICAD_SYMBOL_DIR`, `KICAD_FOOTPRINT_DIR`,
   `KICAD9_3DMODEL_DIR` (also `KICAD8/7/6/5_3DMODEL_DIR`, `KICAD_3DMODEL_DIR`)
2. bundled directories next to the executable: `libs/symbols`, `libs/footprints`,
   `libs/3dmodels` (or `kicad/...`, `../libs/...`, `../share/kicad/...`)
3. system paths: `/usr/share/kicad/{symbols,footprints,3dmodels,packages3d}`,
   `~/.local/share/kicad/3dmodels`

Run `sculta-pcb info` to see which paths are resolved.
For KiCad schematic/board file viewing: `~/.config/kicad/9.0/{sym,fp}-lib-table` copied from
`/usr/share/kicad/template/`.

## CLI

```
sculta-pcb eval  <file.spipe> [--out WS] [--erc]      validate + write WS/out/schematic.{svg,png,kicad_sch} + ERC
sculta-pcb sch   [--dir WS] [--out DIR] [--erc]       regenerate human-readable schematic (native KiCad-9 layout)
sculta-pcb board <file.spipe> [--out WS] [--no-route] [--no-fab]
                                                      schematic → ERC → board → autoplace → route → DRC → render → fab
sculta-pcb mcp   [--dir WS]                           stdio MCP server (default WS = ./ws)
sculta-pcb serve [--dir WS] [--port 7141]             read-only web viewer, auto-refresh 2 s
sculta-pcb sym   <query> [--limit N]                  search KiCad symbol libraries
sculta-pcb fingerprint <board.kicad_pcb>              UUID-free geometry fingerprint + item counts
sculta-pcb replay [--dir WS]                          rebuild board from events, compare fingerprint with out/board.kicad_pcb
sculta-pcb snapshot [--dir WS] [--apply]              emit (or append to events.jsonl) patch events for off-log board edits
sculta-pcb dsn <board.kicad_pcb> <out.dsn>            export Specctra DSN natively
sculta-pcb import-ses <board.kicad_pcb> <in.ses>      import Specctra SES tracks/vias natively
sculta-pcb drc <board.kicad_pcb>                      native DRC on a board file
sculta-pcb route <board.kicad_pcb> [--out DIR]        native autoroute in place
sculta-pcb render <board.kicad_pcb> [--out DIR]       native SVG/PNG render
sculta-pcb fab <board.kicad_pcb> [--out DIR]          native Gerber/drill/pos/bom/zip export
sculta-pcb 3d <board.kicad_pcb> [--out DIR]           native 3D export (OBJ/STL/PNG preview)
sculta-pcb model-search <query> [--lib L] [--limit N] search KiCad 3D model libraries
sculta-pcb model-stats <model.step|stl|obj|wrl>       triangle count + bbox of a 3D model
sculta-pcb info                                       show resolved library / model paths and counts
sculta-pcb version
```

`--out` is the **workspace directory**: `WS/events.jsonl` holds the event log, `WS/out/`
the generated artifacts. Default workspace for a file `foo.spipe` is `foo.spcb/`.

## DSL (`.spipe`)

```
# line-oriented; '#' starts a comment
part  R1   10k                 # symbol inferred from ref+value (R*, C*, LED*, D*, L*, Y*, *555*)
part  U1   NE555
part  R4   330  fp=Resistor_SMD:R_0603_1608Metric   # explicit footprint
part  U2   whatever sym=Timer:NE555D fp=Package_SO:SOIC-8_3.9x4.9mm_P1.27mm  # explicit symbol
net   VCC: U1.8, U1.4, R1.1    # REF.PIN list; a pin may be in only one net
board 40x30                    # mm, optional (auto-sized otherwise)
place R1 10 10 90              # mm, degrees, optional (others auto-placed by native autoplace)
pour  GND                      # copper pour (zone) on B.Cu (default); pour GND F.Cu | pour GND both
page  input: J1, C1            # schematic page (child sheet); unlisted parts stay on the root sheet
```

Symbols are loaded from real KiCad `.kicad_sym` libraries (embedded verbatim into
`lib_symbols`). Footprint resolution: explicit `fp=` → built-in defaults (0805 R/C/L/LED,
SOD-123 diode, HC49 crystal, SOIC-8 NE555) → the library symbol's own `Footprint` property.
`sculta-pcb sym <query>` / MCP `sym_search`, `fp_search` find symbol and footprint names.

## Event log

`WS/events.jsonl`, one JSON object per line, `op` tagged:

| op | payload |
|---|---|
| `part_add` | `reference, value, footprint?, symbol?` |
| `part_remove` | `reference` |
| `net_set` | `name, pins:["REF.PIN",...]` |
| `net_remove` | `name` |
| `board` | `width, height` |
| `place` | `reference, x, y, rot` |
| `pour` | `net, layer?` (zone on `B.Cu` default, `F.Cu`, or `both`) |
| `pour_remove` | `net` |
| `page_set` | `name, parts:[ref...]` (moves listed parts onto child sheet `name`) |
| `page_remove` | `name` (parts return to root) |
| `track_add` | `net, x1,y1, x2,y2, width?=0.2, layer?=F.Cu` |
| `track_remove` | `x1,y1, x2,y2, net?, tol?=0.02` (endpoints may be reversed) |
| `via_add` | `net, x, y, size?=0.6, drill?=0.3` |
| `via_remove` | `x, y, tol?=0.02` |
| `pad_edit` | `reference, pad?, from_size?, size?, from_drill?, drill?` |
| `keepout_add` | `x1,y1, x2,y2, layers?=[F.Cu,B.Cu], no_pour?=true, no_tracks?, no_vias?` |
| `keepout_remove` | `x1,y1, x2,y2, tol?=0.02` |
| `model_set` | `reference, path?(null clears), offset?=[x,y,z], rotate?=[x,y,z], scale?=[x,y,z]` |
| `routed` | — (marks the board as routed; any other event clears it) |

State = fold over events. `undo n` truncates the last n events. Everything else is rebuilt
from the state, so undo is always consistent.

The `.kicad_pcb` is built natively in Rust (`src/kicad_pcb.rs`: `.kicad_mod` → board
s-expression, native autoplace, then patch events applied in order). Manual `track_add` /
`via_add` / `keepout_add` / `pad_edit` / `model_set` events survive `pcb_route` (the native
router treats them as fixed obstacles). `sculta-pcb replay` rebuilds the board from
`events.jsonl` and compares a UUID-free canonical geometry fingerprint against
`out/board.kicad_pcb`; `snapshot --apply` records off-log geometry edits as patch events.

## Native engines

- **Autoplace** (`src/autoplace.rs`): simulated annealing on HPWL + rotated courtyard
  overlap + region bounds; fixed parts keep explicit `place` events; deterministic.
- **Autorouter** (`src/autoroute.rs`): 2-layer grid A* (0.1 mm pitch, 0.2 mm tracks,
  0.6/0.3 mm vias, 0.2 mm clearance, hole-to-hole spacing), rip-up & retry; preserves
  manual board edits.
- **Pour** (`src/pour.rs`): 0.2 mm grid solid fill on F.Cu/B.Cu with clearance to foreign
  copper, keepouts and board edge; thermal reliefs.
- **DRC** (`src/drc.rs`): clearance, track width, hole-to-hole, unconnected nets, keepouts.
- **ERC** (`src/erc.rs` in `project.rs`): single-pin nets, power pins without driver, NC, …
- **Readable schematic** (`src/readable.rs`): native KiCad-style schematic layout/sheet
  writer (hand-organized functional blocks for the 433 MHz reference design; generic
  connectivity-ordered fallback for any design), emits KiCad 9 `.kicad_sch` + SVG + PNG.
- **Render** (`src/render_pcb.rs`, `src/render_svg.rs`, `src/raster.rs`): SVG + PNG.
  PCB renderer uses a KiCad dark-theme palette (red top / blue bottom copper, gold
  through-hole pads, cream silkscreen, yellow edge cuts); the built-in rasterizer draws a
  KiCad-like vector stroke font, honors text rotation, and writes compressed PNGs with a
  built-in fixed-Huffman DEFLATE encoder.
- **Fab** (`src/fab.rs`): Gerbers (F/B Cu, mask, silk, Edge.Cuts), Excellon drill, pos.csv,
  bom.csv, zip.
- **3D** (`src/export3d.rs`): parses KiCad/STEP (AP214/AP203 solids: PLANE, CYLINDRICAL_SURFACE,
  CIRCLE/arcs, B_SPLINE), STL, OBJ, VRML; transforms per footprint model (scale/rotate/offset,
  bottom mirror); writes binary STL and OBJ; z-buffered orthographic PNG preview. Missing
  models fall back to courtyard boxes.

## MCP server

`sculta-pcb mcp --dir WS` — newline-delimited JSON-RPC 2.0 over stdio, tools:

| tool | args | does |
|---|---|---|
| `sym_search` | `query, limit?` | search KiCad symbol libs → `lib:name \| description \| fp` |
| `fp_search` | `query, lib?, limit?` | search KiCad footprint names |
| `design_reset` | — | clear events (backup to `events.bak.jsonl`) |
| `part_add` | `reference, value, footprint?, symbol?` | add/update a part; returns symbol + pins |
| `part_remove` | `reference` | remove part (also from nets/places) |
| `net_set` | `name, pins[]` | create/replace a net |
| `net_remove` | `name` | remove a net |
| `sch_check` | — | netlist validation + pin/net table |
| `sch_render` | `erc?` | write human-readable schematic.svg/.png/.kicad_sch (single-page: native block layout; multi-page: hierarchical sheets), run native ERC (cached) |
| `page_set` | `name, parts[]` | assign parts to a named schematic page (child sheet) |
| `page_remove` | `name` | delete a page (its parts return to the root sheet) |
| `board_build` | `width?, height?` | build board.kicad_pcb; auto-placed parts recorded as `place` events |
| `pcb_place` | `reference, x, y, rot?` | log a placement (call `pcb_route` after) |
| `pcb_place_auto` | `all?` | native autoplace (all parts if `all`, else unplaced only); logs `place` events + rebuilds |
| `pcb_pour` | `net?=GND, layer?=B.Cu` | add/replace a copper pour (`B.Cu`, `F.Cu`, `both`) |
| `pcb_pour_remove` | `net` | remove a copper pour |
| `pcb_track_add` | `net, x1,y1, x2,y2, width?, layer?` | log a manual track (kept by `pcb_route`) |
| `pcb_track_remove` | `x1,y1, x2,y2, net?, tol?` | remove a manual track |
| `pcb_via_add` | `net, x, y, size?, drill?` | log a manual via |
| `pcb_via_remove` | `x, y, tol?` | remove a manual via |
| `pcb_keepout_add` | `x1,y1, x2,y2, layers?, no_pour?, no_tracks?, no_vias?` | log a keepout |
| `pcb_keepout_remove` | `x1,y1, x2,y2, tol?` | remove a keepout |
| `pcb_pad_edit` | `reference, pad?, from_size?, size?, from_drill?, drill?` | edit footprint pad size/drill |
| `pcb_model_set` | `reference, path?, offset?, rotate?, scale?` | set/override a footprint's 3D model |
| `pcb_check` | — | native DRC on current board |
| `pcb_route` | — | rebuild board (keeping manual edits) → native autoroute → pour → native DRC; marks `routed` if clean |
| `pcb_render` | — | native board.svg/.png (F.Cu + B.Cu + silk + outline) |
| `pcb_export_3d` | `prefix?=board` | native 3D export → out/<prefix>_3d.{obj,stl,png} |
| `model_search` | `query, lib?, limit?` | search KiCad 3D model libraries |
| `model_info` | `path` | load a 3D model (STEP/STL/OBJ/WRL) → triangle count + bbox |
| `export_fab` | — | native Gerbers/drill/pos/bom + zip; **refused** unless routed and DRC clean |
| `undo` | `n?` | drop last n events |
| `status` | — | state summary + files present |
| `events` | `since?` | list events |

Recommended agent loop:
`design_reset → part_add/net_set → sch_check → sch_render (view schematic.png) →
board_build → pcb_place_auto or pcb_place → pcb_route → pcb_render / pcb_export_3d →
export_fab`.

Registered for Claude Code in `~/.claude.json` → `mcpServers.sculta-pcb`
(workspace `~/sculta-pcb/ws`).

## Workspace layout

```
WS/events.jsonl            source of truth
WS/out/schematic.svg|png   human-readable schematic (own renderer + KiCad stroke font)
WS/out/schematic.kicad_sch KiCad 9 schematic (single page: readable block layout / A4-A0;
                           multi-page: hierarchical sheets with routed wires + labels)
WS/out/schematic_<page>.*  one .svg/.kicad_sch per named page (child sheets; root links them)
WS/out/schematic.erc.json  native ERC report (+ erc.cache.json)
WS/out/board.kicad_pcb     board
WS/out/board.dsn / .ses    optional Specctra export/import
WS/out/drc.json            native DRC report (+ drc.cache.json)
WS/out/board.svg|png       board drawing (both copper layers)
WS/out/board_3d.obj|.stl|.png  3D export + preview
WS/out/fab/                board-F_Cu.gtl ... board-B_Cu.gbl, .drl, pos.csv, bom.csv
WS/out/board_fab.zip       fab/ zipped
```

## Source map

| file | role |
|---|---|
| `src/symlib.rs` | s-expression parser, KiCad `.kicad_sym` loader, symbol/footprint search, inference + default footprints |
| `src/model.rs` | Design/Part/Net, netlist checks |
| `src/dsl.rs` | `.spipe` → events |
| `src/project.rs` | Event/State, workspace I/O, ERC, board build, DRC wrapper, routing, fab, render, replay/snapshot |
| `src/sexpr.rs` | S-expression parser/serializer (round-trip preserving) |
| `src/kicad_pcb.rs` | native `.kicad_pcb` read/write/patch, `.kicad_mod` footprint merge, autoplace glue, geometry fingerprint/diff |
| `src/autoplace.rs` | native simulated-annealing placement optimizer |
| `src/autoroute.rs` | native 2-layer grid A* autorouter with rip-up |
| `src/pour.rs` | native copper pour creation + fill |
| `src/drc.rs` | native DRC |
| `src/specctra.rs` | native DSN export / SES import (optional interop) |
| `src/readable.rs` | native human-readable schematic layout + KiCad 9 / SVG / PNG emitter |
| `src/kicad_sch.rs`, `src/render_svg.rs`, `src/layout.rs` | schematic writer (multi-page/hierarchical), SVG renderer, grid placement |
| `src/schroute.rs` | orthogonal schematic maze router (1.27 mm grid, A*, crossing rules, junctions) |
| `src/render_pcb.rs`, `src/raster.rs` | native board renderer, PNG rasterizer |
| `src/fab.rs` | native Gerber/Excellon/pos/BOM/zip writer |
| `src/export3d.rs` | native STEP/STL/OBJ/WRL parser, model transform, OBJ/STL/PNG 3D export |
| `src/mcp.rs` | MCP stdio server |
| `src/viewer.rs` | read-only web viewer |
| `src/main.rs` | CLI |

## Verified

- `examples/blinker555.spipe` (NE555 astable, 7 parts / 7 nets): ERC 0/0, schematic
  netlist round-trip identical, native autoplace + autoroute CLEAN in ~0.4 s, DRC 0/0/0,
  Gerbers+drill+pos+BOM zipped, 3D export.
- `examples/regulator7805.spipe` (LM7805 + caps + diode + 2 pin headers, 6 parts / 3 nets):
  ERC 0/0, native autoplace + autoroute CLEAN, DRC 0/0/0, fab exported; TO-220 footprint
  picked automatically from the library symbol's Footprint property.
- `examples/regulator7805_pages.spipe` (pages `input`, `output` + `pour GND`):
  KiCad 9 hierarchical sheets, ERC 0/0, full `board` flow, DRC 0/0/0, GND pour in B_Cu Gerber.
- Workspace `ws` (29 nets, 18.5×33 mm): native route 29/29 CLEAN, 0 errors / 0 warnings /
  0 unconnected in ~0.25 s; 3D export 10264 triangles with real KiCad STEP models
  (VQFN-48, 0402/0603 passives, U.FL, crystal, LED, SOT-23, SOIC-16).
- Native readable schematic for the 433 MHz design: KiCad ERC 0 violations, exported
  netlist matches `events.jsonl` on all 29 nets / 134 pins; 3742×2646 PNG with stroke font.
- Standalone distribution verified with bundled symbols (223 libs), footprints (155
  `.pretty` libs) and full KiCad 9 3D model set (3.2 GB, 105 `.3dshapes`, 7286 files).
- MCP full loop verified: part_add/net_set/sch_check/sch_render/pcb_place_auto/
  pcb_track_add/pcb_via_add/pcb_keepout_add/pcb_pad_edit/pcb_model_set/model_search/
  model_info/board_build/pcb_export_3d/pcb_route/pcb_check/export_fab.
