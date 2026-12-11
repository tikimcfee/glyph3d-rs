# niri's tiling layout: behaviour rules (research, 2026-12-11)

Read from niri's source (`src/layout/scrolling.rs`, `workspace.rs`, `tile.rs`, parts of
`mod.rs`, main branch, 2026-12-11) and its wiki, for the wall's desktops
(`out/WALL-DESKTOPS-2026-12-11.md`). **niri is GPL-3.0.** This note paraphrases behaviour;
the wall reimplements from these rules and copies no niri code. Not read: `monitor.rs`,
`floating.rs`, the middle of `mod.rs`.

## Model
- A workspace holds a scrolling space: an ordered list of columns, the active column, and a
  view offset kept relative to the active column (view x = active column x + offset), so
  activating another column shifts the offset first and nothing jumps.
- A column holds one or more tiles (windows), the active tile (remembered per column), a width
  (a proportion of the working width, or fixed pixels, plus an optional preset index), a
  full-width flag, and a display mode (normal or tabbed).
- A tile's height is Auto (with a weight), Fixed, or a preset. At most one Fixed tile per column.
- Working area = the output minus bars and struts; gaps go around and between everything.

## Sizes
- Width of a proportion p: (W - g) * p - g, so two halves plus gaps fill W exactly; full width
  is W - 2g. Clamped to the tiles' min/max.
- Preset cycling: with a stored preset index, step with wraparound; otherwise jump to the first
  preset wider (or last narrower) than now, 1 px tolerance. Setting a preset clears full width.
- Heights: what's left after gaps and the Fixed tile is shared by the Auto tiles by weight; a tile
  below its minimum is pinned there and the rest re-shared. Setting one tile's height turns the
  others into Auto weights proportional to their current heights. Tabbed: every tab one height.

## Insertion and removal
- A new window opens as a new column immediately right of the active column (or next to a named
  window), and is activated; removing it straight away returns to the previous column and view.
- Adding a tile to a column appends it by default; removing the column's last tile removes the
  column. Removing the active tile activates the next one (or the previous if it was last).
- Removing the active column activates the previous column if it was opened from there, else the
  same index clamped (the right neighbour, or the left one if it was last).

## Consume and expel
- Consume-or-expel left: a lone tile joins the END of the left column; a tile in a multi-tile
  column leaves as a new column at its column's place. Right mirrors it.
- Consume-into-column pulls the right neighbour's first tile to the end of the active column.
- Expel-from-column pushes the active column's last tile out as a new column to its right.
- Moving a column left/right stops at the ends (no wrap); first/last and by index exist. Moving a
  tile up/down swaps within its column.

## The view
- Fit: a column at least as wide as the view is left-aligned. Otherwise, with padding =
  min(gap, slack/2): if it's fully visible the view doesn't move; else align the nearer edge.
- center-focused-column: never = fit; always = centre; on-overflow = fit if the column you came
  from and the new one both fit with gaps, else centre. A lone column can always be centred.
- Entering fullscreen/maximize saves the view offset and restores it when the column is normal.

## Focus
- Left/right stop at the ends; first/last; by index. Up/down step within the column and stop at
  the ends; variants fall through to the next column, wrap within the column, or cross to the
  workspace below/above at the edge.

## Fullscreen and maximize
- A fullscreen column fills the view from the output's origin (ignores struts); maximized fills
  the working area without gaps; both drop borders. A multi-tile non-tabbed column first expels
  the tile to its own column.

## Moving by drag
- After a 256 px drag the window leaves the layout. The drop target is computed at the pointer
  plus half a gap: the nearest column boundary gives "new column at i"; inside a column the
  nearest tile boundary gives "into column c at tile t"; boundaries win ties. Hints: a 300 px
  strip at a column boundary, a 150 px strip at a column's top/bottom, a 300 px band between
  tiles.

## Workspaces
- Per output, dynamic: an empty one is kept at the end; empty unnamed inactive ones vanish.
