# Strips batch: the contract (2026-12-11)

The build contract for `out/WALL-STRIPS-2026-12-11.md`. Three lanes build on
the integration branch `wt/arng`; the lead merges them, reviews the whole diff
once, and lands it as one batch. Decided (not to re-open): groups flatten into
one-level columns; rows are by host to start; arrow keys take niri's meanings.

## State model

1. **Single authority.** `wall-core`'s `WallStore` owns everything persisted:
   - `strips` (new, lane A): the rows, each `{ id, slots: Vec<unit id> }` in
     order top to bottom, and `floating: BTreeSet<unit id>`. A unit id is a
     group id (a column) or a lone terminal's id. Old stores read as no rows
     (every unit gets placed on first layout).
   - groups (lane B): `WallGroup.layout` becomes `Stack | Tabs` for columns;
     `parent` is always `None` after load. Old `Tile | Split | Freeform`
     and nested groups migrate at load (below). Group ids and terminal ids
     are kept, every one.
   - fullscreen (lane B): `FullscreenState` keeps its role; it names one
     terminal (fullscreen) or one column (maximize).
2. **Version and wire.** No wire change. The kit reads `Wall::strips_view()`
   each pass (read-only, built on call). Verbs are the only writers.
3. **Downstream views.** `StripsView` (`crates/wall-core/src/strips.rs`) for
   the minimap and overview: plain data, never written back. Its fields are
   the contract; lane A may fill them differently, not rename them.
4. **One controller per side effect.**
   - Layout: `keep_arranged()` at the top of `record_layout` is the one place
     units get placed (lane A turns it into the strips layout).
   - Camera follow on focus: one `reveal(rect)` in `WallCore` (lane A); no
     other verb pans for focus. Framing verbs (`wall.go`, fit) stay as they are.
   - Fullscreen re-targeting on focus: only `FullscreenController` (lane B).
5. **Cross-app.** All of it is `wall-core` plus the kit's widget in `wall-ui`.

## Shared vocabulary

- **unit**: a column (top-level group) or a lone shown terminal. One function
  lists them: `WallCore::units()` (lane A writes it; `top_units`,
  `arrange_units`, `units_in_reading_order` go through it).
- **row**: an ordered strip of units. Row ids: `host:` (this host's agents),
  `host:<name>`, `shells`, `row:<n>` (made by a person moving a unit past the
  last row). A new unit's row is its section (`ArrangeBy::section_of`).
- **column**: a group, one level deep, shown `stack` (members top to bottom)
  or `tabs` (one member shown, a tab per member in the header).

## Keys and verbs (owner in brackets)

| chord | verb | meaning |
|---|---|---|
| `⌘←` `⌘→` | `wall.strip.focus left\|right` [A] | previous / next unit on the row |
| `⌘↑` `⌘↓` | `wall.strip.focus up\|down` [A] | within a column, then to the row above / below |
| `⌘Home` `⌘End` | `wall.strip.focus first\|last` [A] | ends of the row |
| `⌘⇧←` `⌘⇧→` | `wall.strip.move left\|right` [A] | move the unit along the row |
| `⌘⇧↑` `⌘⇧↓` | `wall.strip.move up\|down` [A] | within a column, then the unit to the row above / below |
| `⌘[` `⌘]` | `wall.strip.consume left\|right` [A] | niri's consume-or-expel |
| (menu, palette) | `wall.strip.float [toggle]` [A] | take the unit off the rows / put it back |
| (menu, palette) | `wall.strip.sort` [A] | one-off name order within each row |
| `⌘↵` | `wall.fullscreen toggle` [B] | always the focused terminal |
| `⌘⇧↵`, `⌘F` | `wall.maximize toggle` [B] | the focused terminal's column fills the view |
| `⌘E` | `wall.column.tabs toggle` [B] | stack ↔ tabs |
| `⌘D` / `⌘⇧D` | `wall.split` [B] | new terminal below in the column / as a new column to the right |
| `⌘R` `⌘⇧R` | `wall.column.width next\|prev` [C] | width presets 1/3, 1/2, 2/3 of the view |
| `⌘O` | `wall.overview toggle` [C] | zoom out to every row; click goes, Esc returns |
| `⌘J` `⌘⇧J` | `wall.attention next\|prev` [C] | next agent waiting on you |
| `⌘1`…`⌘9` | `wall.go <n>` (exists) | unit by reading order; [C] adds `wall.go <unit id>` |

`⌃⇧[` `⌃⇧]` (group cycle), `⌃,` `⌃.` (history) stay. Old meanings that go:
`⌘[ ⌘]` cycle (now `⌘↑↓` inside a column), `⌘` arrows spatial pane focus,
`⌘⇧` arrows pane move. With the strips knob off, `wall.strip.focus/move`
fall back to the old spatial `wall.pane` / `wall.pane.move`.

Knobs: `strips` (bool, default **true**, label "Lay out in rows") replaces
`autoArrange`; `arrangeBy`, `arrangeGap` stay; `teamTabsOver` (number,
default 3) [B]: a team column with more members opens as tabs;
`columnWidths` (string, default `"0.333,0.5,0.667"`) [C].

## Lanes

### A: strips (`wt/strp`)
Rows and slots in the store; reconcile on every layout (drop gone units, place
new ones right of the focused unit when it's on the same row, else right of
the unit of the agent that spawned it, else at the row's end); lay rows out
with no wrapping from a fixed origin (row height = tallest unit, rows
`section_gap` apart, units `gap` apart, top-aligned); `units()`; the strip
verbs and keys; `reveal(rect)` (pan the least that brings the focused unit
into the view beside the UI, zoom out only if it can't fit); drag a unit by
its title bar or header to a new slot, with an insert hint drawn while
dragging, dropping off every row band floats it; `strips_view` from the rows
(floating units in `floating`). Undo covers every move (history records per
verb already). Arrange's "inserting shifts everything" goes away: name order
is only `wall.strip.sort`.

### B: columns and fullscreen (`wt/colm`)
Groups become columns: layouts `Stack` and `Tabs`, one level deep. Load-time
migration: `Tile`/`Split`/`Freeform` → `Stack` (members in their current pane
order); a nested group becomes its own column (parent cleared), and lane A's
reconcile places it right of its old parent. Retire nesting (`wall.group.nest`
answers with an error saying columns are one level), split trees and freeform
groups from creation paths; delete their code where nothing else reads it.
Teams form columns (lead first, then workers; a sub-team's lead gets its own
column). Tabs: inactive members aren't drawn and take no space; the header
shows one tab per member; clicking a tab or `⌘↑↓` switches. Fullscreen:
`⌘↵` is always the focused terminal; `wall.maximize` fills the view with the
column (its stack or its shown tab); while either is on, focus moving to
another terminal carries the mode to that terminal / its column; both leave
room for the kit's rail and panel (`ui_covers_left`). Test the migration on a
copy of a real store before handing back.

### C: minimap, overview, attention, widths (`wt/mmap`)
The kit's minimap (`crates/wall-ui`): a small panel in a corner drawing
`Wall::strips_view()`: rows as bands, units as boxes (focused one lit,
attention ones dotted), the viewport as an outline; click a unit to go there,
drag the viewport outline to pan. `wall.go <unit id>`. Overview: `⌘O` saves
the camera and fits every row; a click on a unit focuses and frames it and
leaves the overview; `Esc` or `⌘O` puts the camera back. Attention: fill
`UnitView.attention` from the agents' status (`waiting`), and
`wall.attention next|prev` focuses the next such terminal in row order.
Width presets: resize every member of the focused column so the column is
that fraction of the view at reading zoom (`arrange_zoom`).

## For every lane

- Branch from `wt/arng`, in your own seeded worktree; commit there. The lead
  merges lanes into `wt/arng` and resolves the verb, knob and chord count
  tests; don't wait on other lanes.
- Gates before you hand back: `cargo nextest run -p wall-core -p wall-ui -p
  wall-app` (debug), `cargo clippy -p <crates you touched> --tests -- -D
  warnings`, `cargo fmt --check`, and `tools/check-private-names.sh` if
  present. A scratch-wall look (private `G3D_TERMD_DIR` under `/tmp`, its own
  wall namespace) for anything you can see, with captures.
- Earn each green (root AGENTS.md § Earning a green): break what a new test
  watches, see it fail for that reason, put it back.
- Never touch the live wall or its namespace; never stop a process you didn't
  start, and stop yours by PID.
