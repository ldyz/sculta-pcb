# sculta-pcb

AI-native schematic + PCB tool in Rust. The AI manipulates an **event log** (parts, nets,
placements); every artifact a human looks at — schematic SVG, board PNG, KiCad files,
Gerbers — is derived from it. Humans only browse what the AI did.

```
 .spipe / MCP tool calls
        │  events (append-only)
        ▼
   events.jsonl  ──fold──►  State ──► Design (KiCad symbols) ──► schematic.svg / .kicad_sch ──► ERC
                                      │
                                      ├─► board.kicad_pcb  (pcbnew via bridge.py: footprints, nets, Edge.Cuts)
                                      │        │
                                      │        ├─► DSN ─► Freerouting ─► SES ─► board ─► DRC
                                      │        ├─► board.svg / board.png (kicad-cli + rsvg-convert)
                                      │        └─► fab/: Gerbers, .drl, pos.csv, bom.csv, board_fab.zip
                                      └─► read-only web viewer (serve)
```

Backend organs (unchanged upstream tools, driven as libraries): KiCad 9 (`kicad-cli`,
`pcbnew` Python API), Freerouting 2.6 native CLI, KiCad symbol/footprint libraries.

## Install / build

```bash
export PATH=$HOME/.cargo/bin:$PATH
cargo build --release
cp target/release/sculta-pcb ~/bin/sculta-pcb
```

Requires: `kicad-cli` + `/usr/share/kicad/{symbols,footprints}`, `python3` with `pcbnew`,
Freerouting (`SCULTA_PCB_FREEROUTING=/path/to/freerouting`, else auto-found under
`~/.local/share/easyeda-mcp/routers/` or PATH), `zip`, optional `rsvg-convert` (PNG).
Headless KiCad needs `~/.config/kicad/9.0/{sym,fp}-lib-table` copied from
`/usr/share/kicad/template/`.

## CLI

```
sculta-pcb eval  <file.spipe> [--out WS] [--erc]      validate + write WS/out/schematic.{svg,kicad_sch}
sculta-pcb board <file.spipe> [--out WS] [--no-route] [--no-fab]
                                                      schematic → ERC → board → route → DRC → render → fab
sculta-pcb mcp   [--dir WS]                           stdio MCP server (default WS = ./ws)
sculta-pcb serve [--dir WS] [--port 7141]             read-only web viewer, auto-refresh 2 s
sculta-pcb sym   <query> [--limit N]                  search KiCad symbol libraries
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
place R1 10 10 90              # mm, degrees, optional (others auto-placed in a row grid)
```

Symbols are loaded from real KiCad `.kicad_sym` libraries (embedded verbatim into
`lib_symbols`). Footprint resolution: explicit `fp=` → built-in defaults (0805 R/C/L/LED,
SOD-123 diode, HC49 crystal, SOIC-8 NE555) → the library symbol's own `Footprint` property
(e.g. `Regulator_Linear:LM7805_TO220` → `Package_TO_SOT_THT:TO-220-3_Vertical`).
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
| `routed` | — (marks the board as routed; any other event clears it) |

State = fold over events. `undo n` truncates the last n events. Everything else is rebuilt
from the state, so undo is always consistent.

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
| `sch_render` | `erc?` | write schematic.svg/.png/.kicad_sch, run ERC |
| `board_build` | `width?, height?` | build board.kicad_pcb; auto-placed parts recorded as `place` events |
| `pcb_place` | `reference, x, y, rot?` | log a placement (call `pcb_route` after) |
| `pcb_check` | — | DRC on current board |
| `pcb_route` | — | rebuild board → DSN → Freerouting → SES → DRC; marks `routed` if clean |
| `pcb_render` | — | board.svg/.png (F.Cu + B.Cu + silk + outline) |
| `export_fab` | — | Gerbers/drill/pos/bom + zip; **refused** unless routed and DRC clean |
| `undo` | `n?` | drop last n events |
| `status` | — | state summary + files present |
| `events` | `since?` | list events |

Recommended agent loop:
`design_reset → part_add/net_set → sch_check → sch_render (view schematic.png) →
board_build → pcb_place (optional) → pcb_route → pcb_render (view board.png) → export_fab`.

Registered for Claude Code in `~/.claude.json` → `mcpServers.sculta-pcb`
(workspace `~/sculta-pcb/ws`).

## Workspace layout

```
WS/events.jsonl            source of truth
WS/out/schematic.svg|png   schematic drawing (own renderer)
WS/out/schematic.kicad_sch KiCad 9 schematic (A4, wires+labels, PWR_FLAG on power nets)
WS/out/schematic.erc.json  kicad-cli ERC report
WS/out/board.kicad_pcb     board
WS/out/board.dsn / .ses    Specctra route request / result
WS/out/drc.json            kicad-cli DRC report
WS/out/board.svg|png       board drawing (both copper layers)
WS/out/fab/                board-F_Cu.gtl ... board-B_Cu.gbl, .drl, pos.csv, bom.csv
WS/out/board_fab.zip       fab/ zipped
```

## Source map

| file | role |
|---|---|
| `src/symlib.rs` | s-expression parser, KiCad `.kicad_sym` loader, symbol/footprint search, inference + default footprints |
| `src/model.rs` | Design/Part/Net, netlist checks |
| `src/dsl.rs` | `.spipe` → events |
| `src/project.rs` | Event/State, workspace I/O, ERC, board build (bridge), DRC, routing, fab, render |
| `src/bridge.py` | pcbnew bridge (`build_board`, `export_dsn`, `import_ses`), embedded in the binary |
| `src/kicad_sch.rs`, `src/render_svg.rs`, `src/layout.rs` | schematic writer, SVG renderer, grid placement |
| `src/mcp.rs` | MCP stdio server |
| `src/viewer.rs` | read-only web viewer |
| `src/main.rs` | CLI |

## Verified

- `examples/blinker555.spipe` (NE555 astable, 7 parts / 7 nets): ERC 0/0, schematic
  netlist round-trip identical, board routed in ~5 s, DRC 0 errors / 0 warnings /
  0 unconnected, Gerbers+drill+pos+BOM zipped.
- MCP full loop (2-part LED circuit) driven via piped JSON-RPC: build → route → export,
  gate refuses export before routing, undo works.
- Explicit `place` + `board` and `sym=`/`fp=` overrides tested (D, L, crystal, NE555).
- `examples/regulator7805.spipe` (LM7805 + caps + diode + 2 pin headers, 6 parts / 3 nets):
  ERC 0/0, board 45.3×30.0 mm routed in ~5.5 s, DRC 0/0/0, fab exported; the TO-220
  footprint was picked automatically from the library symbol's Footprint property.
- Schematic layout orders parts by connectivity (most-connected seed, greedy neighbors).
