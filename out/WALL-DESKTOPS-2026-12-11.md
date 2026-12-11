# Wall desktops: groups become niri workspaces (2026-12-11, proposal)

Asked for: real pane handling taken from niri, "panes, splits, all that jazz", because the
wall's groups are really desktops. Builds on `WALL-STRIPS-2026-12-11.md` (rows on the canvas)
and replaces its one-level stack|tabs columns. niri's rules are in
`research/niri-layout-semantics-2026-12-11.md`; niri is GPL-3.0, so the wall reimplements
from those rules and copies no niri code.

## The model
- **Canvas**: rows of desktops, one row per host (the strips layer as built). Zoomed out, the
  rows of desktops are the overview, and the minimap shows desktops.
- **Desktop** (today's group): a niri workspace. An ordered strip of **columns**; each column a
  stack of **panes** (terminals), shown stacked or tabbed; widths as fractions of the desktop's
  view (1/3, 1/2, 2/3, full) or fixed; pane heights shared by weight, fixed or preset. The
  desktop remembers its active column, each column its active pane, and its own view offset.
- **The desktop's view is the canvas viewport.** A desktop lays its columns out for the size of
  the wall's viewport at reading zoom, beside the kit's covers. So **entering a desktop is a
  camera move**: it frames exactly the desktop's view, every pane already the right size, no
  resize. Inside, moving between columns scrolls the view the niri way (fit, or centre when
  the one you came from won't fit beside it). On the canvas a desktop draws its whole strip.
- **Panes split both ways**: side by side = columns, top to bottom = panes in a column.

## Keys inside a desktop (niri's meanings)
| key | does |
|---|---|
| `⌘←` `⌘→` | previous / next column (the view follows) |
| `⌘↑` `⌘↓` | pane above / below; past a column's end, the desktop above / below |
| `⌘D` | split right: a new terminal as a new column right of this one |
| `⌘⇧D` | split down: a new terminal below this one in its column |
| `⌘[` `⌘]` | consume or expel: a lone pane joins the column beside; a stacked one leaves as its own |
| `⌘⇧←` `⌘⇧→` | move the column; `⌘⇧↑` `⌘⇧↓` move the pane, then to the desktop above / below |
| `⌘R` `⌘⇧R` | column width presets; with `⌥`, pane height presets |
| `⌘F` | the column at full width; `⌘↵` one pane fills the view (temporary hold) |
| `⌘E` | the column stacked / tabbed |
| `Esc`, `⌘O` | leave to the canvas (the overview); `⌘1`…`⌘9` enter a desktop by number |

Dragging a pane uses niri's drop rule: near a column boundary it becomes a new column there,
near a pane boundary it joins that column there, with the hint drawn where it will land; dropped
on another desktop it moves there.

## What this replaces
- Groups as stack|tabs columns become desktops; columns move inside them.
- Maximize (a column filling the view) becomes "enter the desktop", or `⌘F` full width.
- Fullscreen keeps its meaning: one pane fills the view, with the temporary hold for terminals
  the wall doesn't own.
- Rows of loose terminals on the canvas go: see call 1.

## Decided (2026-12-11)
1. **Every terminal lives in a desktop**; a terminal on its own is a one-pane desktop. Panes hold
   *content*: terminals now, other viewers later under the same rules. Nothing in the model is
   terminal-only.
2. **Migration**: the running wall's groups become desktops, each member its own column at half
   width; grouping UX (drag, split, move between) grows from that end state.
3. **Desktops fit the viewport by default**, so entering never resizes, but nothing is locked: a
   desktop can be scaled (drawn larger or smaller) and resized (its own pixel size), for two big
   reading panes or a dense dashboard alike.
4. **`⌘↑` `⌘↓` cross to the desktop above / below** at a column's end.
5. `⌘D` splits right, `⌘⇧D` splits down (defaults; configurable).
6. **The look is config**: desktops get backgrounds their panes rest on, padding between panes
   and around them, softer corner radii.

## Stages
1. The desktop interior in `wall-core`: columns, panes, widths, heights, insert and remove,
   consume and expel, moves, view offset and the fit / centre rules, the drop rule; pure and
   unit-tested against the research note's rules.
2. Desktops on the canvas: enter / leave as a camera move, keys, rows of desktops, migration
   (tried on a copy of a real store; every id kept), lone terminals as one-pane desktops.
3. Drag with hints, minimap and overview showing desktops, fullscreen over the new layout.
