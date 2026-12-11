# Desktops batch: the contract (2026-12-11)

Build contract for `out/WALL-DESKTOPS-2026-12-11.md`. Rules to follow:
`research/niri-layout-semantics-2026-12-11.md` (niri is GPL-3.0: reimplement from the rules,
copy no niri code, don't paste niri source into this repo). Integration branch: `wt/desk`
(off main d3cd8cc9). Lanes branch from it; the lead merges, reviews the whole batch on two models,
lands once.

## Decided (2026-12-11, not to re-open)
- A group is a **desktop**: a niri workspace. Columns side by side, each a stack of **panes**
  shown normal (stacked) or tabbed; widths as proportions of the desktop's view (presets 1/3,
  1/2, 2/3, full) or fixed; pane heights Auto (weight), Fixed or a preset.
- **Panes hold content, not terminals.** Today every pane's content is a terminal, but the
  desktop model names panes by an opaque id and never asks what's in them. Other viewers will
  follow the same rules.
- **Every terminal lives in a desktop**; a terminal on its own is a one-pane desktop.
- **Migration:** the live wall's groups become desktops with each member its own column at half
  width; lone terminals become one-pane desktops. Every terminal id and group id is kept.
- **A desktop fits the canvas viewport by default** (the viewport at reading zoom, beside the
  kit's covers), so entering it is a camera move with no resize. **Never locked:** a desktop can
  also be scaled (drawn larger/smaller) and resized (its own pixel size).
- **Keys:** `⌘D` split right (new column), `⌘⇧D` split down (new pane below), both configurable.
  `⌘↑` `⌘↓` cross to the desktop above/below at a column's end.
- Canvas: rows of desktops by host (the strips layer as landed).
- The look (desktop backgrounds, padding, softer radii) is config; a compositor/design agent is
  joining for it.

## State model
1. **Single authority:** `WallStore` in wall-core. `WallGroup` grows into the desktop record
   (same map, same ids, new fields `#[serde(default)]`): `columns: Vec<StoredColumn>`
   (`panes: Vec<{id, height}>`, `width`, `preset`, `full_width`, `display`, `active`),
   `active_column`, `view_offset`, `size: Option<(w, h)>` (None = fits the viewport), `scale`
   (1.0). `members` stays readable for old stores and is derived from `columns` when written.
   Strips rows hold desktop ids only. Old layouts migrate at load (lane D1).
2. **Version & wire:** no wire change. Downstream views (`StripsView`, a new `DesktopView` for
   the minimap/overview) are built on call, never written back.
3. **Downstream:** render reads terminal positions and box sizes from the model as today; the
   desktop layout is what writes them.
4. **One controller per side effect:**
   - Pane rects: one pure function, `desktop::Desktop::layout`, applied at the one choke point
     (`record_layout` → `keep_arranged`: desktops first, then the rows place desktops).
   - PTY sizes: the existing resize paths (owned → resize; vacant → `if_vacant` take; owned
     elsewhere → letterbox). Nothing new talks to termd.
   - Camera inside a desktop (enter, leave, column scroll): one desktop-view controller in
     `WallCore`, using `Desktop::view_target`. `reveal` stays for the canvas.
   - Fullscreen (one pane fills the view): `FullscreenController` with its transient hold, as now.
5. **Cross-app:** all wall-core (+ the kit's minimap in wall-ui, + render for the look).

## The pure module: `crates/wall-core/src/desktop.rs` (lane D1)
Plain data and pure functions, no wall types beyond `geom`. Desktop-local coordinates, x right,
y down, origin at the strip's top-left; the wall maps them to world (y up). Names are the
contract; D1 may add, not rename:
- types: `PaneId` (String), `Width { Proportion(f64) | Fixed(f64) }`,
  `Height { Auto(f64) | Fixed(f64) | Preset(usize) }`, `Display { Normal | Tabbed }`,
  `Pane { id, height }`, `Column { panes, active, width, preset, full_width, display }`,
  `Desktop { columns, active, view_offset, prev_on_removal, size, scale }`,
  `Spacing { gap, pad }`, `Placed { id, rect, shown }`, `Insert { NewColumn(usize) |
  InColumn { column, pane } }`, `Centering { Never | Always | OnOverflow }`, `Side { Left | Right }`,
  `Vert { Up | Down }`.
- edits: `add_column(id, width, at: Option<usize>, activate)` (default right of active),
  `add_pane(column, at: Option<usize>, id, activate)`, `remove(id) -> bool`,
  `consume_or_expel(Side)`, `consume_into_column()`, `expel_from_column()`, `move_column(Side)`,
  `move_column_to(usize)`, `move_pane(Vert)`, `insert(id, Insert)`, `set_display(Display)`.
- focus: `focus_column(Side) -> bool`, `focus_column_first/last()`, `focus_pane(Vert) -> bool`,
  `focus(id) -> bool`, `active_pane() -> Option<&PaneId>`.
- sizes: `cycle_width(presets, forward, view_w, spacing)`, `set_width(Width)`,
  `toggle_full_width()`, `cycle_height(presets, forward, view_h, spacing)`, `reset_height()`.
- geometry: `layout(view: (w, h), spacing) -> Vec<Placed>` (tabbed: inactive panes `shown:
  false`, no room), `strip_width(view_w, spacing)`, `view_target(view_w, spacing, centering,
  came_from: Option<usize>) -> f64`, `insert_position(point, view, spacing) -> Insert`.
Each rule in the research note gets a unit test named for it.

## Keys (inside a desktop; outside, on the canvas, the strips keys move between desktops)
| chord | verb | |
|---|---|---|
| `⌘←` `⌘→` | `wall.desk.focus left\|right` | column; at the ends, nothing (canvas keys move desktops) |
| `⌘↑` `⌘↓` | `wall.desk.focus up\|down` | pane; past a column's end, the desktop above/below |
| `⌘Home` `⌘End` | `wall.desk.focus first\|last` | |
| `⌘D` / `⌘⇧D` | `wall.split right\|down` | new column right / new pane below (knobs `splitRightChord`…) |
| `⌘[` `⌘]` | `wall.desk.consume left\|right` | consume or expel |
| `⌘⇧←` `⌘⇧→` | `wall.desk.move left\|right` | the column |
| `⌘⇧↑` `⌘⇧↓` | `wall.desk.move up\|down` | the pane; past the end, to the desktop above/below |
| `⌘R` `⌘⇧R` | `wall.desk.width next\|prev` | `⌘⌥R` `⌘⌥⇧R` heights |
| `⌘F` | `wall.desk.full toggle` | column full width |
| `⌘E` | `wall.desk.display toggle` | normal / tabbed |
| `⌘↵` | `wall.fullscreen toggle` | one pane fills the view (hold) |
| `Esc` `⌘O` | `wall.desk.leave` / overview | back to the canvas |
| `⌘1`…`⌘9` | `wall.go <n>` | enter desktop n |
Verbs to retire or alias: `wall.strip.consume`, `wall.maximize` (= enter), `wall.column.*`.

## Lanes
- **D1 (colm): the desktop interior.** `desktop.rs` as above with tests (first commit: the types
  and signatures, pushed early so D2 can build against them; tell the lead). Then: the store
  record and migration (tried on a copy of the live store; every id kept), groups.rs laying
  desktops through `Desktop::layout`, panes' PTY sizes through the existing resize paths, the
  in-desktop verbs and keys above, fullscreen over the new layout.
- **D2 (strp): desktops on the canvas.** Rows hold desktops; enter/leave as a camera move
  (`wall.desk.enter <id>`, `⌘1…9`, a click on a desktop's header, overview click), the
  desktop-view controller (column scroll with `view_target`), `⌘↑↓` crossing desktops, moving a
  pane/column to another desktop, `⌘D`/`⌘⇧D` from the canvas, drag with niri's drop rule and an
  insert hint (inside a desktop and onto another desktop), desktop `size`/`scale` verbs
  (`wall.desk.size <w> <h>|fit`, `wall.desk.scale <f>`), lone terminals as one-pane desktops.
- **D3 (mmap): minimap, overview, and views.** `DesktopView` for readers; the minimap draws
  desktops (columns inside as slivers, the entered one lit, attention dots); the overview
  (`⌘O`) is the canvas zoomed to every row, click enters; the kit's Wall list shows desktops
  and their panes. Coordinates the look with the compositor agent when it arrives.

## For every lane
As before (`/var/tmp/wall-ui-lead/briefs/common.md`): own worktree and branch off `wt/desk`,
commit there, gates (nextest wall crates, clippy -D warnings, fmt, check-private-names, cargo-doc),
earn each green, scratch-wall captures for anything visible, never touch the live wall. Report
to `/var/tmp/wall-ui-lead/briefs/<lane>-desk-report.md`, one line to the lead.
