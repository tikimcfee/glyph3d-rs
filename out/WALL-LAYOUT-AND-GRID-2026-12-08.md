# Wall Group Layout Centralization & Grid/Content 1:1 Alignment (2026-12-08)

Summary of two terminal-wall fixes on branch `wt/wlui` and the resulting intentional golden baseline updates on `vulkan-nvidia`.

## Single Owners

1. **Group layout (`wall_core::groups::Groups`, `crates/wall-core/src/groups.rs`)**
   - `Groups` is now the single owner of group layout across every add, remove, drag, nest, team-formation, boot-restore, and font-geometry path.
   - `Groups::tile_grid` owns tile grid reconstruction and proportional vertical height scaling (`resize_tile_height_for_rows`) whenever a top-level `GroupLayout::Tile` group changes row count (adding/removing terminals or nested groups, or changing column count), preserving each cell's row height rather than crushing members into the initial 1-row rectangle. `Groups::add` and `Groups::nest` also grow `split.w` proportionally (`resize_tile_width_for_added_cols`) when newly added/nested cells fill out additional columns (`old_cols < new_cols`), and `Groups::create_with_children` packs initial members + child sub-teams together in one `tile_grid` pass so nested sub-teams are never clamped to a 1-column width.
   - `Groups::remove`, `ungroup`, `set_layout` (to `Freeform`), `create_with_children`, and `commit` (for members taken from another group) call `WallHost::restore_terminal_box` when non-owner terminals leave a Tile/Split group or enter a new group's `packed_extent`.
   - `Groups::reconcile_pruned_tile` reconciles a saved tile group's `split.h` when `WallStore::prune` drops a dead bottom row at boot before siblings adopt.
   - `WallModel::set_terminal_box_size` (beside `restore_box_to_durable`) lets `GroupsBridge::resize_terminal` fit passive non-owner (`Attach`/`Watch`) panels inside their assigned pane (`fit_ratio()` letterboxing) without touching live PTY `(cols, rows)`, durable size, rollback maps, or emitting `ResizeTerminal`/`TakeTerminal`. Leaving a group, undoing a group add (`WallCore::apply_layout`), or exiting fullscreen (`WallCore::with_fullscreen`, before `flush_cross_effects` re-fits grouped panes) restores durable box size cleanly.
   - `WallCore::apply_layout` delegates Tile tree rebuilds and height scaling on closed members to `Groups::tile_grid` (removing the duplicate `split::from_members` builder in `apply_layout`).
   - `WallCore::terminal_appeared` defers `Groups::relayout` while adopted siblings in the same group subtree have not finished mounting, and `Wall::terminal_adopt_failed` (wired from `wall-app` reconnect `adopt` errors) unblocks surviving siblings immediately so a failed adopt never defers relayout indefinitely.
   - `WallCore::form_team` creates parent teams with nested child sub-teams via `Groups::create_with_children`.
   - `PointerBridge::move_into_group` refreshes z-order and model change notifications after `Groups::add`.
   - `Wall::set_geometry_preserving_panels` routes `Split` and `Tile` relayout through `Groups::relayout_all` instead of legacy `WallModel::relayout_all_groups`, preserving `!role.is_owner()` and `!conn_state.is_live()` guards. Legacy `WallModel` group layouter and rect helpers (`relayout_group`, `relayout_all_groups`, `group_frame_rect`, `group_header_rect`, `group_box_rect`, `group_divider_at`) are made private (`set_geometry` removed, `set_geometry_preserving_panels` test-only) so nothing outside `WallModel` can call a second layouter.
   - `survivor_layout_changed` treats automatic tile row shrinkage on pure `wall.close` as a `sys:terminals` barrier in `wall-history`.

2. **World coordinates & drawn rectangles (`wall-core` -> `wall-render`)**
   - `wall-core` owns every world rectangle (`TerminalEntry::body_rect`, `Groups::frame_rect`, `Groups::header_rect`, `TitleBarFrame::rect`).
   - `WallPointer::snap_group_delta` snaps `Groups::frame_rect`'s top-left corner `(min_x, max_y)` onto the backing grid (matching standalone terminals' `body_rect` snapping); `WallPointer::split_rect_for` snaps dragged outer frame edges (`± group_pad`) onto grid lines and unpads back to the inner split rect.
   - `wall-render`'s `describe_frame_chrome_full` passes `WallFrame`'s exact `bar.rect` (`TitleBarDesc::strip_rect`) and `group.header_rect` (`GroupFrameDesc::header_rect`) straight through to `chrome.rs` instead of recomputing them in `f32`.
   - `crates/wall-render/shaders/wall_paper.wgsl` (`on_line`) applies the same half-open screen-pixel interval `[center - half_line, center + half_line)` on both X and Y (`ceil` on world X, `floor` on world Y), fixing the 1 px X-vs-Y boundary tie asymmetry so world `(0, 0)` and every grid crossing `(k * step, m * step)` light exact pixel `(floor(sx), floor(sy))`, matching `WallCamera::world_to_screen`, `wall_shapes.wgsl`, and `wall_cells.wgsl`.

## Pixel Attribution (`out/tooling-ab/baseline/vulkan-nvidia/`)

All 10 classic views (`demo`, `text`, `repo-wide`, `repo-down`, `repo-zoom`, `repo-back-oblique`, `emoji`, `emoji-cluster`, `repo-cluster`, `repo-highlight`) plus `wall-fullscreen` and `wall-mixed` remained **byte-equal** on `vulkan-nvidia` (NVIDIA GeForce RTX 5090, Vulkan, driver 620.73.04; `ADAPTER.txt` unchanged).

- **Re-baselined (3 existing `vulkan-nvidia` wall views):**
  - `wall-split.png`: 152 differing pixels, max delta 14, solely at columns `x = 79 <-> 80` (`world x = 0.0` 1 px vertical grid line shifted onto exact pixel `80` by the `wall_paper.wgsl` X/Y symmetry fix).
  - `wall-tile.png`: 154 differing pixels, max delta 14, solely at columns `x = 79 <-> 80` (same `wall_paper.wgsl` `world x = 0.0` 1 px vertical grid line fix).
  - `wall-labels.png`: 39,472 differing pixels inside `x = 489..794, y = 410..611` — the 1-column Tile group `logs` (`wall.group t1 t2` followed by `wall.group.columns g-1 1`) now grows to 2 full-height rows instead of crushing `files` and `graph` to half-height; map labels remain clear of group headers.
- **Adopted (3 previously absent `vulkan-nvidia` wall views, verified visually and via `cargo glyph drift` vs `metal-apple`):**
  - `wall-edges.png`: visually verified; 1-column Tile groups `left` (1×3) and `right` (1×2) now grow to full terminal height instead of crushing panes (same Bug 1 fix; `metal-apple` will re-adopt `wall-split`, `wall-tile`, `wall-labels`, and `wall-edges` at landing).
  - `wall-clips.png`: visually verified; `cargo glyph drift` vs `metal-apple`: 2.27% edge noise, 0 clustered high-delta pixels.
  - `wall-chips.png`: visually verified; `cargo glyph drift` vs `metal-apple`: 2.26% edge noise, 0 clustered high-delta pixels.

## Verification

- Counterfactuals proven red on base `42bc69df` / review tip `90d95317`, then green with fixes:
  - `wall-core` scenarios (9 new tests): `tile_group_resizes_on_every_add_path_and_restores_on_remove`, `non_owner_attach_agents_in_team_group_resize_group_and_fit_without_overlap_or_take`, `boot_restore_adopted_tile_group_keeps_rect_until_all_siblings_adopt`, `font_geometry_change_relays_out_tile_and_nested_groups_through_groups_owner`, `group_header_drag_and_frame_resize_snap_drawn_frame_rect_to_grid`, `exiting_fullscreen_keeps_grouped_non_owner_fitted_and_restores_standalone_non_owner`, `non_owner_box_restores_on_freeform_switch_and_group_transfer`, `tile_group_grows_horizontally_for_nested_subteams_and_added_columns`, `boot_restore_adopt_failure_unblocks_and_relays_out_surviving_group_siblings`.
  - `wall-history` undo/redo (2 new tests): `undo_and_redo_group_add_restores_non_owner_box_without_resize`, `undo_back_to_tile_group_with_closed_bottom_row_scales_height_via_groups`.
  - `wall-render` GPU test (1 new test): `gpu_grid_and_content_rects_agree_on_world_origin_and_crossings_at_1px`.
- Visual scratch-wall verification (`app.shot` inspected pixel-by-pixel): group header drag snap, group edge resize snap, Own Tile 2->3->4 add/drag, and `Attach` agent team 2->3->4 layout.
- Workspace & gate suite: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo nextest run --workspace`, `cargo test --workspace --doc`, `cargo glyph gate cargo-doc`, `cargo glyph gate cargo-check-no-ui`, `cargo glyph gate cargo-test` (1750 tests, `test_floor = 1750`), `cargo glyph test render` (18/18 byte-equal on `vulkan-nvidia`), `tools/wall-smoke.sh` (27/27), `tools/wall-smoke-agents.sh` (19/19).
