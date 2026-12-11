# Wall strips: niri's ideas on the terminal wall (2026-12-11)

A proposal, not yet built. The wall has grown into a tiling manager for
terminals that lives inside an app, and the scrollable-tiling window managers
(niri, PaperWM) already worked out much of what we've been reinventing. This
note maps their model onto the wall, lists what to take and what to skip, and
stages the work. `wall.arrange` (d21faca6) is the first step on the same road.

## What's wrong today (audit of d21faca6, wall-core)

- **Fullscreen picks the group, not the terminal.** `⌘↵` runs
  `enter_default` (`fullscreen.rs`), which fullscreens the terminal's group
  whenever that group has two or more shown members. `agentTeams` is on by
  default, so most agents sit in a team group and `⌘↵` almost never gives
  the terminal you're looking at. Only `⌘⇧↵` does.
- **Fullscreen doesn't see nesting.** `shown_of` counts direct members only.
  A team holding a lead plus a sub-team counts one member and goes solo. A
  team with two members plus a sub-team fullscreens without the sub-team. A
  group made only of sub-groups can't fullscreen at all. Fullscreen tiles with
  its own grid code, not the canvas's.
- **Fullscreen follows focus.** Focusing a terminal in another group while in
  group fullscreen re-runs `enter_default` there. So jumping around leaves the
  fullscreen target moving underneath you.
- **Four ways to hold terminals together:** Tile groups, Split groups,
  Freeform groups, and nesting (Tile only, up to `groupNestDepth` 3). Teams are
  Tile groups with a tag. Splitting a grouped terminal (`⌘D`) pulls it out
  into a new top-level split group.
- **Three definitions of a "unit":** `top_units` (nested groups are peers),
  `arrange_units` (top-level only, used by `⌘1…9`), `go_to_unit` (walks
  parents itself). Three notions of neighbour: `wall.pane` (spatial over all
  terminals), `wall.pane.move`, `⌘[`/`⌘]` (group members, then loose ones).
- **Placement is free.** Everything can sit anywhere. That's what makes the
  canvas feel like a desk, and why you travel so much: nothing has a slot, so
  nothing is where your hands expect it.

## The niri model, in one paragraph

Each workspace is an endless horizontal strip of **columns**. A column holds
one or more windows stacked top to bottom, or shown as tabs. A new window
opens as a new column right of the focused one. Focus moves column to column
(`focus-column-left/right`) and window to window inside a column
(`focus-window-up/down`); the view scrolls to keep the focused column on
screen, centring it only when it has to (`center-focused-column
"on-overflow"`). Workspaces stack vertically, and an empty one always waits
at the bottom. Columns take preset widths (1/3, 1/2, 2/3, cycled with one
key). **Maximize** (`maximize-column`) makes a column fill the view and
leaves the strip in place; **fullscreen** (`fullscreen-window`) is always one
window. The **overview** zooms out on every workspace; you drag windows
there to reorder or move them. Struts reserve screen edges for bars.
Floating windows live in their own layer above the strip.

## The mapping

| niri | wall |
|---|---|
| window | terminal |
| column (stacked or tabbed) | group, one level deep |
| workspace (a strip) | a row: a host, a project, or one you name |
| the strip's order | **slots**: a persisted order per row |
| overview | zoom-out view of every row, plus a minimap |
| floating layer | terminals left off the strips (the canvas as today) |
| struts | the kit's rail and panel (`ui_covers_left`, already in) |
| urgent border | an agent waiting on you |

## What to take

1. **Slots: a persisted order per row.** Each row keeps an ordered list of
   units. Name order becomes a one-off "sort" verb rather than the law, so a
   new agent goes **right of the one you're focused on** (or right of its
   lead), and nothing else moves. This fixes `wall.arrange auto`'s cost (an
   early-sorting name pushes everything along).
2. **No wrapping.** A row is one strip, as long as it needs to be. Wrapping is
   what makes an insertion jump things between rows. To see it all you zoom
   out (8).
3. **Columns, one level deep.** A group is a column: terminals stacked or
   tabbed. No nesting, no split trees inside it, no freeform groups. Side by
   side means two columns. Teams become a column (lead on top, workers below
   or as tabs), or adjacent columns that move together. That retires Tile,
   Split, Freeform and nesting into one shape.
4. **Fullscreen is always the terminal; maximize is the column.** `⌘↵`
   fullscreens the focused terminal, every time. A new maximize key fills the
   view with the focused column at reading size and keeps the strip around it.
   Neither follows focus to somewhere else; both leave on `Esc` or the same
   key. Both respect the kit's panel.
5. **Directional focus along the strip.** `⌘←/→`: the previous or next column,
   with the camera scrolling only as far as it must. `⌘↑/↓`: up and down
   inside a column, and past its ends to the row above or below.
   `⌘Home/End`: the first or last column of the row. One definition of
   neighbour, and it's the order, not the geometry.
6. **Move verbs.** `⌘⇧←/→` moves the column along the row, `⌘⇧↑/↓` moves
   it to the row above or below. Consume and expel pull a terminal into the
   neighbouring column or push it out to its own.
7. **Width presets.** One key cycles a column through 1/3, 1/2 and 2/3 of the
   view at reading size, so terminals resize to a few known widths rather than
   by dragging.
8. **Overview and minimap.** One key zooms out to every row at once: click to
   go, drag to reorder (with an insert hint while dragging). A small minimap
   in a corner shows the rows as bars, where the view is, and dots for agents
   waiting on you. PaperWM shows one while you switch windows. This is what
   replaces scrolling around to find things.
9. **Attention.** A jump to the next agent waiting on you, and that agent's
   column marked in the minimap and its border.
10. **Rules for where things open.** An agent's row comes from its host (or
    project); a spawned agent opens right of its lead, in the lead's column
    when teams are on.

## What to skip

- Monitors and per-output workspaces: the wall is one window.
- Workspace numbering by position and `focus-workspace N`: `⌘1…9` already
  jumps to units, which fits a wall better.
- Hot corners, layer-shell layers, Super-alone release binds (KDE takes
  Super alone).
- Animations beyond the camera's existing ease.

## How it builds

Each stage is usable alone and lands as its own batch.

1. **Fullscreen and focus fixes** (small; no model change). `⌘↵` always
   fullscreens the focused terminal; group fullscreen becomes "maximize",
   on its own key; neither re-targets on focus; fullscreen leaves room for the
   panel. One `units()` definition shared by `⌘1…9`, group cycling and
   arrange.
2. **Rows and slots.** A persisted order per row in the store; `wall.arrange`
   lays rows out from it (no wrap); new units insert right of focus;
   `⌘←/→/↑/↓` move along the strip with the camera following; `⌘⇧` arrows
   move units; drag to reorder with an insert hint. Auto-arrange becomes the
   normal state once you're in strips; terminals you pull off a row float.
3. **Columns.** Groups flatten to one level (stack or tabs); teams become
   columns. This touches the store: a one-time migration, tried on a copy of
   the real store first, keeping every panel id.
4. **Overview, minimap, width presets, attention jump.**

## Open calls

- Flatten nesting into columns (stage 3)? Recommended: yes. It's where most
  of the fullscreen and grouping confusion comes from.
- Rows by host, by project, or rows you name? Recommended: by host to start
  (it's what arrange does now), named rows after.
- Keys: `⌘←/→/↑/↓` change from spatial pane focus to strip focus, and
  `⌘⇧` arrows from pane move to column move. Recommended: take niri's
  meaning; on an arranged wall they mostly agree anyway.
