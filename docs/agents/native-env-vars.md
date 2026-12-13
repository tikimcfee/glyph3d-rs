# native: debug env vars

Moved out of `native/AGENTS.md` on 2026-12-05 (t37), unchanged, the terminal wall's included.

## Debug env vars

- `GLYPH_PROFILE=1` — builds a wgpu-profiler (and requests
  TIMESTAMP_QUERY_INSIDE_PASSES; TIMESTAMP_QUERY itself is requested
  wherever the adapter has it, with or without the variable);
  per-pass GPU timings print (windowed: 1 Hz; offscreen: once per run).
  Without it every profiling call site is a no-op `Option`. The profiler
  holds at most `gpu::PROFILER_PENDING_FRAMES` frames unread, because each
  is a Metal counter sample buffer and the M2 has 32 (C36); offscreen waits
  for the oldest frame at that cap, so it measures every frame. The wait
  costs no throughput there: `g-pick-repo`, 600 frames on the M2, 324-325
  fps unprofiled and 326-327 profiled (2026-10-24; the run is GPU-bound).
- `GLYPH_TRACE=<filter>` — the load path's span instrument: `repo.{walk,backend,verify,views,layout,staged,segments}` and
  `hyper.{pass1,pass2,emoji_tints,pass2.blocks}`, printed on span CLOSE with busy/idle times. The filter is a tracing EnvFilter string (fallback
  `RUST_LOG`; unset = off, one atomic per span).
  `glyph_engine=info,glyph_layout=info` is the useful setting (the `repo.*`
  spans are `glyph-engine`'s since F6, the walk's and `hyper.*` are
  `glyph-layout`'s since F3, 2026-12-05) — a bare `info` also admits wgpu's own
  tracing records, which is loud. The spans mirror the
  LoadStats Instant boundaries exactly so the two can be
  cross-checked; the prints stay the presentation contract.
- (`GLYPH_STAGING=host|single`, the discrete-GPU fallbacks of C22's windowed
  device emission, went with that path on 2026-10-31: the slots land in host
  blocks on every machine.)
- `GLYPH_HYPER_ORACLE_STRICT=1` — the hyper-oracle gate's form: besides
  refusing zero records, refuse a corpus in which the reference resolved no
  sequence or no ASCII-led one.
- `GLYPH_PERMUTE_GROUP_ROWS=1` — repo loads (and `--render-file`, a
  one-item repo load since 2026-10-11): files the views under their group
  rows in REVERSE, with row 0 a spare no view draws with
  (`repo::group_rows_of_views`), so no view's group row equals its index.
  The view registry's witness (`crate::views`, 2026-10-11):
  `native/tests/view_registry.rs` renders `g-pick-repo` with and without it
  and requires byte-equal frames in every field. Every pick line names both
  (`view=… group=…`).
- `GLYPH_PICK_DEBUG=1` — pick-path diagnostics: pixel ray, AABB hits, local
  point, candidate records (glyph_scene/pick.rs pick functions).
- `GLYPH_CULL_DEBUG=1` — at t=0.0 prints cull stats: visible draw ranges,
  instance count, backdrop count.
- `GLYPH_LIBRARY_TIMING=1` — `--layout-mode library` (2026-10-10,
  `native/src/library.rs`): one `LIBTIME` line per animated frame — nodes
  moved (dir and sheet local rows written), the CPU stages (`ease_ms`, the
  easing loop with its local-row writes; `note_ms`, noting the moved nodes
  for their deferred group rows and the tree cull), `local_bytes` (the local
  rows written, 32 B each), the PREVIOUS frame's flush
  (`last_flush_resolved`: nodes the CPU resolve reached;
  `last_flush_rows` / `last_flush_bytes`: group rows that changed and the
  bytes queued for them, whole runs; `last_flush_ms`: resolve, row rebuild
  and queueing), the last face update that did anything (`last_faces`,
  `last_faces_bytes`, `last_faces_ms`: the same for the page faces of the
  resolved sheets, `glyph_scene/faces.rs`) and the previous frame's
  tree cull (`last_cull_ms`, refit included; `last_cull_visited`: nodes
  walked; `last_cull_candidates`: segments handed to the exact test).
  Since 2026-10-26 the resolve, the faces and the regions are the host's
  (no compute pass): a move costs CPU and upload in proportion to the
  subtrees it moved, and nothing outside them. The move itself is still
  O(moved nodes): no bevy propagation, no per-file row rebuild (it waits
  for the flush, or for pick or a verb reading the group table first) and
  no `sync_segment` (the library culls top-down from the tree,
  `glyph_scene/tree_cull.rs`). Animations run on the
  offscreen 1/60 s clock (`SceneLike::animate`), so `--verb page-next
  --frames 120` is a deterministic page turn. With `[library] regions` on
  (E20, `glyph_scene/regions.rs`) a `REGIONTIME` line follows every frame
  whose regions did anything: `refits` (tree-cull slots refit, any library
  node), `composed` (instances recomposed: a refit box or a resolved
  directory), `uploaded` / `upload_bytes` (64 B instances whose bytes
  changed, and the bytes queued — whole runs, or the table past 15 %) and
  `prepare_ms`. A settled library prints nothing: it does no work. `out/LIBRARY-LAYOUT-FINDINGS-2026-10-10.md` has
  the measured figures.
- `GLYPH_G_DUMP=<slot>[,<len>]` — offscreen only: reads back instance bytes
  at `slot` from the glyph arena and prints hex (buffer write-path audits).
  It runs AFTER the frames and the readback wait. The PNG is untouched.
  `offscreen::parse_dump_spec` is the parser.
- `GLYPH_K4_SELFTEST=1` — windowed, dev-only (Stage K): at t≈3 s moves the
  Debug panel's "Show glyphs" slider programmatically (1.0 → 16.0 px per text
  row) and logs the cull counters before/after — exercises the panel → probe
  → CullState → cull path without a human at the mouse. (The panel's LOD
  block since C26, 2026-10-10: "Text detail" = `[lod] text_detail_px`, the
  greeking onset, with the fuzz toggle and smooth/pure beside it; "Show
  glyphs" = `[lod] show_glyphs_px`, the backdrop tier; the panel keeps
  them ordered, the moved handle winning — `UiProbeState::keep_lod_order`.
  CLI: `--text-detail-px`, `--show-glyphs-px`; the old `--greek-onset-px` /
  `--lod-min-px` and launch_config keys still parse.)
- `GLYPH_ZSPACE_SELFTEST=1` — windowed, dev-only: at t≈3 s drives the Debug
  panel's z_wrap_spacing dial to 2× and fires the SAME scene-rebuild arm the
  slider's drag-release uses, logging instance count (must not change —
  z_step moves no slot counts) and the field's z extent (must ~double)
  before/after. Exercises the panel → probe → pending_relayout → rebuild
  path without a human.
- `GLYPH_CLUSTER_SELFTEST=1` — windowed, dev-only: toggles the Debug panel's
  cluster-mode button through the SAME rebuild arm, logging the instance
  count before/after (on cluster-bearing content the count moves — trailers
  enter/leave the arena; the DIRECTION follows the starting mode: with
  cluster the default since 2026-09-22, the hook's toggle goes OFF and the
  count rises. Measured leader→cluster on fixtures/g-cluster-repo: 359 →
  345; on fixtures/emoji-corpus-small.txt, a TEXT scene: 893 → 801).
  The button shows on repo and text scenes; demo and agent-session scenes carry
  no mode and hide it.
- (`GLYPH_FIELDMODE_SELFTEST=1`, which cycled the field mode Instanced →
  Derived through the Debug panel's selector, went with the Instanced field
  and the selector on 2026-10-31.)
- `GLYPH_GRAB_SELFTEST=file[:dx:dy]` — windowed, dev-only (C29, 2026-10-10):
  the GRAB path through the window's own entry points — `apply_pick` on
  `file` (row 0 col 0), `on_cursor` to park the cursor at the centre,
  `on_key(G)` to grab, ten `on_cursor` steps along (dx, dy) px (default 0,
  400: straight down), `on_key(G)` to release — one step every fourth frame
  from t≈3 s, printing the HUD line after each (`GRAB-SELFTEST step N …`)
  and the group's offset at the end (`move-group 0 0 0`). Pair it with
  `--cam-pose` so the drag lands where you want.
- `GLYPH_DRAG_SCRIPT=g|c:DX:DY[:EVENTS[:FRAMES]]` — offscreen (2026-10-10): a grab
  drag scripted through the window's own entry points — cursor parked at
  the viewport centre, the grab key (`g` the picked file, `c` its zone; pick
  first with `--pick-file`; after a `--pick-px` that landed in a library
  region, both grab that region's directory), then EVENTS cursor moves per frame (default 1)
  totalling (DX, DY) px, for the first FRAMES frames (default every frame: a
  drag that stops, so a later ease can be seen keeping it). A drag is applied ONCE per frame (`apply_drag`,
  from `animate`), however many moves arrived; `GLYPH_DRAG_PER_EVENT=1`
  applies each move as it arrives, as before, for the A/B.
  `GLYPH_DRAG_TIMING=1` (offscreen or windowed) prints one `DRAGTIME` line
  per applied drag: moves folded in, groups synced, `move_ms` (the
  transform write; for a bevy-backed controller — the carrel — plus
  `update_transforms`, split into bevy propagation and scene-mesh
  re-extraction, both 0 for a library, whose files and zones are tree
  nodes), `sync_ms` (the controller's rows into the group table, adopted;
  for a tree move, noting it), `upload_ms` (0 for a tree move: the frame's
  flush resolves and uploads), `seg_ms`. Bevy propagation is
  O(every entity): 0.39 ms for one moved card on a 9,241-file library
  before the library left bevy (2026-10-10).
- `GLYPH_FRAME_SCRIPT="FRAME:STEP[;FRAME:STEP...]"` — offscreen (C32,
  2026-10-11): scene changes applied before frame FRAME (0-based) renders,
  so a frame can follow a DIFFERENT one, as every windowed frame does and
  no static offscreen run did. STEP is `pose X Y Z YAW PITCH` (the
  `--cam-pose` form, degrees) or `show-glyphs-px PX` (the panel's "Show
  glyphs" slider, set live). Built for C32 (a defect of the since-deleted
  Visible field that only a frame following a different one showed):
  `GLYPH_FRAME_SCRIPT="0:pose <elsewhere>;1:pose <target>" --frames 4`
  against a static render of the target. Use `--frames` past the last step.
- `GLYPH_REPEAT_CHECK=1` — offscreen (C35, 2026-10-24): every frame is
  read back and compared with frame 0. It prints `repeat: frame K: N px
  differ from frame 0 (max delta D)` per frame and a closing `repeat: F
  frames, M differ from frame 0`. A still scene must repeat inside one
  process. The per-frame GPU wait is part of the check: it is the stall under
  which the M2 showed both footprint states. `native/tests/oblique_repeat.rs`
  drives it at the `repo-back-oblique` pose.
- `GLYPH_POSE_PRINT=1` — windowed: F2 (screenshot) also prints the frame's
  camera as the `--cam-pose X Y Z YAW PITCH` argument (degrees) that
  reproduces it — the same line the Debug panel's "copy pose" button puts on
  the clipboard — so a view seen once can become a golden view's command.
- **F8** toggles the field HUD (windowed, egui): a top-left readout, separate
  from the F1 Debug window, of the field mode, engine, segments/hidden,
  backdrops, CPU cull ms, fps, and the instance and draw-range counts. It
  also shows the selection (the slot or slot range) and the pick's
  `file byte N`.
- `GLYPH_L3_SHADER_COMPOSITE=1` — offscreen, dev-only (Stage L): makes the
  offscreen target Bgra8UnormSrgb, forcing the WINDOWED shader-composite
  path (composite.wgsl) under the deterministic oracle driver; the readback
  swizzles BGRA→RGBA so the PNG compares directly against the Rgba
  baselines. The live-display-free proof of the composite shader.

The dev-only CubeCL instruments (`--cubecl-*`) and their env vars
(`GLYPH_CHAIN_*`, `GLYPH_RECORD_CHUNK`, `GLYPH_REPO_CHECK_*`) were retired with
the engine on 2026-10-09; `git show 659efdb:native/AGENTS.md` has their
documentation.

### Terminal wall env vars (2026-11-26)

- `G3D_TERMD_DIR=<dir>` — overrides the socket and state directory (`/run/user/<uid>/g3d`
  on Linux when present, else `/tmp/g3d-<uid>`) for `termd-client`
  (`termd-<ns>.sock`), `wall-control` (`wall-<ns>.sock`), daemon logs, and
  `wall_core::store::default_store_dir` (`wall-<ns>.json`). Tests and scratch
  probes set this to a short path under `/tmp` so they run against a daemon
  and a store of their own, not the live ones or `~/Library/Application
  Support/glyph3d/wall` / `${XDG_STATE_HOME:-~/.local/state}/glyph3d/wall`.
- `G3D_TERMD_BIN=<path>` — explicit path to the `g3d-termd` executable used by
  `termd_client::paths::find_termd` before searching sibling binaries, sibling
  `glyph3d-js/bin/g3d-termd`, or `PATH`.
- `GLYPH_WALL_MODE=live`, `GLYPH_WALL_TREE=<dir>` — windowed
  (`wall/run_mode.rs`, 2026-11-27): the wall runs live under relax from
  `<dir>` (`tools/wall-relax.sh` sets both), so its topbar offers
  `live · finish`; otherwise it is compiled, its tree read from the install's
  `BUILD` stamp (`tree <path>`, `tools/wall-install.sh`) or from a
  `<tree>/target/release` binary's place, and offers `edit live`.
  `GLYPH_WALL_TAKEOVER=1` (set by `tools/wall-mode.sh`): when the
  namespace's control socket is held, ask that wall to `app.quit` and bind
  once it has gone (30 s), instead of refusing. `GLYPH_WALL_LOG=<command>`
  (set by the same script): what `wall.mode` names as the command that
  prints this wall's output.
- `GLYPH_WALL_HUD=1` — windowed (`egui-ui`): opens the `F1` wall debug HUD on
  startup (any non-empty value other than `"0"`; `wallctl app.hud` toggles it
  live).
- `GLYPH_WALL_STARTUP=1` (`wall/startup.rs`) — prints `[wall-startup]
  t=+...ms dt=...ms phase=<name>` phase spans from `process_start` through
  first-frame paper paint and background `termd` connect/adopt (`OnceLock`-gated,
  zero syscalls when unset).
- `GLYPH_WALL_PERF=1` (plus `GLYPH_WALL_PERF_MAX_MS`,
  `GLYPH_WALL_PERF_IDLE_MS`, `GLYPH_WALL_PERF_SETTLE_MS`, `wall/perf.rs`) —
  windowed: activates `WallPerf` per-frame `App::pump` vs `App::draw` CPU
  timing, upload counters, optional idle zero-frame settle/measure window, and
  optional flood stall watchdog, printing one `wall-perf:` summary line on exit
  (`wallctl app.perf [reset]` queries live counters).
- `GLYPH_WALL_CLIPBOARD=memory` — windowed: routes wall copy/paste and
  `wallctl app.clipboard` through an in-process clipboard buffer instead of the
  OS clipboard so smoke scripts never touch a user's clipboard.
- `GLYPH_WALL_VISIBILITY=always` — windowed, for smoke scripts: the agents
  feed runs as if the window were visible while the OS reports it covered
  (`WindowEvent::Occluded`) or minimised, where it would otherwise stop until
  the window is shown again. Unset, empty or `window` keeps that default; any
  other value (a typo such as `alwyas`, or `1`) prints a `wall:` warning naming
  it on stderr at startup and keeps the default too.
  The `wall-smoke*.sh` scripts set it, since anything on a person's desktop
  can cover their window mid-run; `wallctl app.where`'s `window` line says
  `visible=`, `occluded=`, how many times the window was `covered=` since it
  opened, and `agents_feed=always|window`, and `tools/lib/window-note.sh`
  prints it with each smoke's summary.
- `GLYPH_WALL_SHOT=<path.png>` — counted `--frames N` wall run: renders the
  final frame (`N`) offscreen (including the `egui` panel overlay) and saves it
  as an RGBA PNG (`wallctl app.shot <path.png>` captures a live window frame at
  any time).
- `GLYPH_WALL_SPAWN=<count>` — counted `--frames N` wall run: executes
  `wall.spawn` `<count>` times at frame 10.
- `GLYPH_WALL_RUN="verb1; verb2; ..."` — counted `--frames N` wall run: executes
  `;`-separated wall verb lines at frame 10 and prints each `wall> <line>` and
  reply.
- `GLYPH_WALL_PASTE=<text>` — counted `--frames N` wall run: pastes `<text>`
  into the focused terminal at frame 30.
- `GLYPH_WALL_TYPE=<text>` — counted `--frames N` wall run: feeds `<text>` one
  character at a time (`\n` as `Enter`) through `Wall::key` at frame 30.
- `GLYPH_WALL_HOVER=<terminal-id>` — windowed: moves the cursor onto
  `<terminal-id>`'s title bar right after `open()` so hovered title-bar chrome
  (`bar_buttons`) is active from frame 0.
- `GLYPH_WALL_SHADER_DIR=<dir>` — `WallRenderer`: loads
  `wall_{cells,paper,shapes}.wgsl` from `<dir>` and watches them with the
  shared `inotify`/`kqueue` `PathWatcher` (zero polling timers), waking the
  event loop on changes, validating edits with `naga`, and hot-swapping
  pipelines on the next frame (on compile error, keeps the working pipeline and
  surfaces the error on the wall notice banner; set automatically by
  `tools/wall-relax.sh`).
- `GLYPH_WALL_EDGE_SHOT`, `GLYPH_WALL_LINK_SHOT`, `GLYPH_WALL_SCROLL_SHOT` —
  `crates/wall-render/src/renderer/tests/{cells,chrome}.rs` `#[cfg(test)]` only: optional PNG dump paths
  for the offscreen edge-glyph, OSC-8 link underline, and scroll-upload GPU
  unit tests.
- `WGPU_BACKEND`, `WGPU_*` (`wgpu::InstanceFlags::from_env_or_default()`) —
  standard `wgpu` backend/instance overrides honored by `glyph_gpu::init`. When
  `WGPU_BACKEND` is unset, `init` tries `PRIMARY` (Vulkan/Metal/DX12) first and
  falls back to `GL` (GLES 3.1 downlevel limits) only when `PRIMARY` yields no
  adapter and `compatible_surface` is `None` (intended for headless GLES 3.1
  targets such as Adreno 509 / FD509; windowed GL presentation requires an
  instance created with a native display handle).

