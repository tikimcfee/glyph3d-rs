# Repository layout

Moved out of root `AGENTS.md` on 2026-12-05 (task t37) so that file fits the ~24 KB some agents read; it is the full map, as canonical as the root file. Section names cited across the tree (§ Layout, § Build, § The tool, § Tools, § What the checks actually do, § Earning a green, § Fences, § Vocabulary) live in `docs/agents/`: see root `AGENTS.md` § Reference.

- `native/` — the pure-Rust renderer and layout engine binary (`glyph3d-native`).
  The engine itself (the scene, layout stacks, repo loads, relayout, staging,
  the op stream, the scene builders, the offscreen driver) lives in
  `crates/glyph-engine` (2026-12-05). `native/src/` imports the workspace crates
  directly; the old move re-exports are gone, and `native/src/lib.rs` keeps
  only the documented external facade linked by `experiments/` (`fieldzed` and
  `gpu-direction/jit-text`: `glyph_scene`, `offscreen`, `build_scene_from_staged`,
  `Op`, `SceneChoice`, `SceneCullOptions`, `gpu`, `layout`, `seam`, `atlas`,
  `default_emoji_sheet`, `fold`, and minimal `repo::{load_items, RepoLayoutMode,
  RepoParams, Strategy, WalkResult, RepoFile}`, beside native's own `windowed`).
  Features sub-200ms repo loading (`HyperLayout`) and modularized Slug WGSL rendering.
  The wgpu renderer is the `wgpu` cargo feature (2026-10-31) and the window
  (`native/src/windowed/`, winit) the `windowed` one (2026-10-26), which
  implies it, as `egui-ui` and `launcher` imply `windowed`; all four are
  default. `--no-default-features` is the engine's host side alone, no
  wgpu, winit or egui in its tree, for a host that brings its own window
  and renderer (the makepad port): it builds a scene with
  `SceneLoad::host()`, drives it through `SceneLike` with `scene::SceneKey`
  for keys, draws its `FrameData` (the field's host blocks, the tables, the
  atlas), and rebuilds one for a layout change with
  `relayout::rebuild_for_relayout`. A scene holds no device type; the wgpu
  drivers build its `SceneRenderer` from it (`SceneLike::make_renderer`).
  A bare `glyph3d-native` invocation (or `--wall`, 2026-11-26; `--launcher`
  opens the TUI launcher) opens **the terminal wall** (`native/src/wall/`): an
  infinite orthographic canvas of live `g3d-termd` terminals with no HTTP/WebSocket
  relay. Its render set (`camera`, `cell`, `chrome`, `describe`, `glyph_assets`,
  `glyphs`, `golden`, `labels`, `locate`, `metrics`, `paper`, `replay`, `shapes`,
  `startup`, `style`, `test_pattern`, `renderer/` and
  `wall_{cells,paper,shapes}.wgsl`) lives in `crates/wall-render` (2026-12-05; CPU
  modules compile under `--no-default-features` and `wgpu` adds `renderer/`,
  `GlyphSource` and offscreen goldens). `WallAgents`, the wall's client of
  the rmuxai bus's `control.sock`, lives in `crates/wall-agents` (2026-12-05;
  on `control.sock` since Stage 5c, 2026-12-09);
  `options_from_launch_config` stays in `native/src/wall/agents/`, and the egui
  Agent View panel bridge (`WallAgentsPanel`) is `wall-app`'s. The shell lives
  in `crates/wall-app` (2026-12-05), turned on by native's `windowed`, so
  `native/src/wall/` holds only `agents/launch.rs` (`options_from_launch_config`).
  `wall-app` holds `app/` (winit event loop joining `Wall`,
  `Sessions`, `WallRenderer`, and `wall_control::Server`: `mod.rs` holds `App`
  and the event dispatch, and `pointer`, `keyboard`, `clipboard`, `lifecycle`,
  `effects`, `control`, `pump`, `frame` and `scripted` one job each,
  2026-12-05), `wake` (the event loop's `Wake`), `window/` (`mod.rs` the
  window's lifecycle, cursor and scale; `placement` the saved window and where
  it opens), `keys`, `perf` (`WallPerf` frame/pump/idle probe), `latency`
  (keypress-to-glyph timing and each frame's phases, `app.latency`,
  2026-11-28), `script/` (`app.*` synthetic input/clipboard/screenshot/state
  verbs: `mod.rs` parses them, `chords` key chords and typed text;
  `app.where`'s report is `wall_render::locate::format_where`),
  `run_mode`, and, under `egui-ui`,
  `agents_panel`. The egui layer lives in `crates/wall-ui` (2026-12-05), turned
  on by `egui-ui`: `ui`
  (on-demand egui host + `F1` debug HUD), `mount`, and `panels/` (`topbar`,
  `bar_buttons`, `palette`, `sidebar`, `docked/{settings,status,fleet}`,
  `menus/{context_menu,help}`, `agent_view`, `resize`: the grips on a
  panel's edges, 2026-11-27, and `card`: a framed card of key/value rows,
  bars and actions in a wrapping grid, the Fleet panel's Usage tab,
  2026-12-05). Panel text is sans (DejaVu Sans) in every panel; ids, paths,
  numbers and code ask for monospace (Cousine) by name; card titles are bold
  (DejaVu Sans Bold, `WrapText::bold`, the `wall_bold` family). Panel text
  wraps (`panels/text.rs`, `WrapText`).
- `glyph/` — the build/verify tool: the gate runner. (The launcher
  TUI moved into the renderer on 2026-10-10, C27: `native/src/launcher/`.)
- `crates/` — the glyph field, split by render mode (2026-10): `glyph-field` is the
  mode-neutral contract (`GlyphField` trait, `GlyphFieldMode`, the shared records and
  binding map); `glyph-field-derived` is the Derived mode
  (20 B `DerivedSlot`, GPU vertex-stage Y/Z derivation, and `glyph_field_derived.wgsl`;
  its slots live in host blocks that are its chunks, 2026-10-26, so a makepad
  renderer draws from the same copy the wgpu field uploads from; for a host
  that draws them itself, `GpuContext::host_draws_glyphs`, the field uploads
  nothing).
  **Derived is the one mode since 2026-10-31** (`--field-mode derived`, the
  default; `GlyphFieldMode` stays the seam a next mode lands in). Two others
  were deleted: Visible (`glyph-field-visible`: no slot per glyph, the lines
  in view laid out per frame by a GPU compute kernel;
  `out/history/VISIBLE-MODE.md`) on 2026-10-26, because the makepad port has
  no compute; and Instanced (`glyph-field-instanced`: one full 32 B
  `RenderSlot` per glyph, read by the vertex stage as-is) on 2026-10-31, in
  three steps. Step 1 (2026-10-11) made Derived the default: no pixel moved,
  the plain golden frames rendering Derived byte-equal to the baselines they
  always had. Step 2 (2026-10-11) made `--render-file` a one-item repo load
  (`repo::load_file`: HyperLayout, the shared colourisers, with `--copies
  N` as N views over the one buffer, tiled); it moved the pixels of `text`,
  `emoji` and `emoji-cluster`, adopted on vulkan-nvidia (pixel-ab, `checks.md`).
  Step 3 (2026-10-31) deleted the crate, layout's device-direct slot
  emission and the `--field-mode instanced` golden equivalent, and turned
  the whole-load fall-back past the Derived lanes into a per-file drop (a
  file past a lane is laid out empty and named; torvalds/linux must always
  load). The agent-session Carrel stages one item per text block
  (`agent_transcript::staging::block_item`) so Derived lands its glyphs
  where the absolute positions put them.
  `crates/glyph-scene-graph` (2026-10-10) is the transform tree: pooled nodes
  behind generation handles, CPU depth-first topology, dirty marks, and a
  CPU resolve of world transforms over the dirty depth-first ranges; every
  group row is a node of it (`crates/glyph-engine/src/glyph_scene/nodes.rs`), whose
  flush rebuilds the resolved nodes' group rows and uploads the ones that
  changed (the library's page faces and regions follow the same way). The
  default (Derived) frame dispatches no compute since 2026-10-26: the
  resolve, the face pass and the region compose were GPU passes until then
  (the makepad port draws with no compute dispatch). `resolve-bench` (in the crate, run by hand) times the resolve;
  `out/DESIGN-VIEWS-AND-TRANSFORMS-2026-10-10.md` § "Step 1: as built" has
  the GPU form's figures.
  Agent sessions come from rmuxai's `agent` CLI, the one reader of agent
  transcripts: `agent sessions --json` lists them (the F7 browser and the
  launcher), `agent transcript <session>` prints one session's events, and
  `native/src/agent_transcript/` reads that stream (rmuxai's `docs/EVENTS.md`).
  Nothing in this tree parses a harness's transcript or scans its directories;
  where rmuxai looks is the launch config's `claude_projects_dir`,
  `agy_brain_dir` and `kimi_sessions_dir`, passed to it as its app config
  (`launch_config.example.toml`). The terminal wall runs no `agent` process:
  it reads sessions and transcripts from the local bus's `control.sock` and
  `stream.sock` (`crates/wall-agents`), which discover and scrub them, so
  those three settings reach only the standalone viewer.
- **The foundation crates** (2026-12-05): what the engine and the wall both
  read, lifted out of `native/` so neither builds the other's code to get it.
  The temporary move re-exports are gone; every crate and `native` imports
  each crate at its canonical path (aside from `native/src/lib.rs`'s
  documented `experiments/` facade).
  - `crates/glyph-text` — `fold` (the serial layout fold and its wrap, page and
    tab-stop rules), `glyph_trie`, `atlas` (the baked Slug and colour-emoji
    atlas loaders, `default_trie`, `MAX_SEQ_KEY`), `float_tables`, `text`
    (cell metrics, `fu_to_world`, `reference_layout`), and the runtime asset
    paths (`resolve_runtime_asset`, `default_emoji_sheet`, `atlas_dir`). Its
    `wgpu` feature gates the atlas's upload types. Must not depend on the
    scene, layout, a window or egui. `text_scene::StagedText` (what a producer
    hands `GlyphScene::new`) lives in `crates/glyph-engine`.
  - `crates/glyph-config` — `Settings`, the compiled-in `config/defaults.toml`,
    the `settings()` singleton and its runtime override (`install`), and the
    library's `Stack`, `Sort`, `Form`, `DepthAlign`. Depends on `glyph-text`
    (tab widths) alone; its `wgpu` feature gates `wgpu_color`.
  - `crates/glyph-gpu` — `GpuContext`, `GpuProfile`, device init and the
    profiling scopes (`gpu`), the memory budget (`budget`; VK_EXT_memory_budget
    through `ash` off Apple), `create_depth`, `OFFSCREEN_WIDTH`/`HEIGHT`, and
    the serialized test device (`gpu::test_device`). Without its `wgpu`
    feature only the host-side budget and the offscreen size remain. The repo
    prefetch is no longer in `GpuContext`: `main.rs` owns it and hands it to
    `SceneLoad::with_prefetch`.
  - `crates/glyph-scene-data` — the engine's plain data records, lifted out of
    `native/src/` (all old move re-exports removed; callers import
    `glyph_scene_data` directly): `instance` (`GlyphInstance`,
    `GroupRow`, `FrameUniform`, `Params`), `cull` (`BlockCull`, `SegCull`,
    `BackdropInst`, cull padding constants), `tint` (`seg_tint`, `SegTintAccum`,
    `srgb_to_linear_table`), `mesh` (`MeshVertex`, `MeshInstance`, `UnitMesh`,
    `FaceSpec`, `face_instance`), `pick` (`PickFileInfo`, `PickContext`,
    `PickCommand`, `PickGlyph`, `PickHit`), `verb` (`Page`, `FormCmd`,
    `LibraryVerb`, `Verb`, `VERB_HEADS`, `parse_verb`), `frame` (`EnvUniform`,
    `UploadCost`, `RegionInstance`, `RegionParams`, `RegionCost`, `ChunkRanges`,
    `FrameSelection`, `FrameCosts`, `FrameData`), `layout_types` (`GlyphRecord`,
    `ItemParams`, `GlyphArena`, `BackendOutput`, `BackendPhases`, `RepoFile`,
    `EmittedSlots`, `LayoutGlyphs`, `VerifyLayout`, `compact_records_into`,
    `diff_backends`), `views` (`Views`, `View`), and `seam` (provider envelopes,
    fold normalization, content-hash versioning). Pure host data — no `wgpu`
    feature; depends only on `glyph-text` (bare), `glyph-config` (bare),
    `glyph-field` (bare), `glyph-scene-graph`, `bytemuck`, `encase`, `glam`,
    and `memchr`. Must not depend on `wgpu`, `winit`, `egui`, `clap`, `bevy_*`,
    `glyph_scene`, layout dispatch, `repo`, `library` or `agents`.
    `text_scene::StagedText` lives in `crates/glyph-engine` because it carries
    `LayoutController`.
  - `crates/glyph-layout` — the parallel layout engine (`layout_hyper/`:
    Pass 1 prepass, Pass 2 host & Derived device-slot emission into host
    blocks, chunking, pagination, tab stops, cluster resolution, rederivation),
    `layout` (`LayoutEngine` dispatch and layout contract surface), the
    self-contained `repo` modules (`walk`, `params`, `cull_blocks`, `rederive`,
    `Strategy`, `LoadStats`, `PrefetchedRepo`, `prefetch_repo`, `tile_views`,
    `place_views`), `hyper_oracle` and `fixture` (the oracle tooling the
    `reference-port` and `hyper-oracle` gates invoke through `native`'s CLI).
    Callers import `glyph_layout` directly (while `glyph-engine`'s `repo.rs`
    holds the `RepoLoad`/`load_repo*`/`into_staged` orchestration alongside
    `LayoutController` and `StagedText`, and `native/src/lib.rs` re-exports
    `layout` and the minimal `repo` facade for `experiments/`). Pure host crate — no `wgpu`
    feature (`glyph-gpu` is bare host-side `budget` only); `clap` `ValueEnum`
    derives on `Strategy`/`RepoLayoutMode` sit behind its optional `clap`
    feature. Must not depend on `wgpu`, `winit`, `egui`, `glyph_scene`,
    `library`, `layout_stack`, `spatial_scene` or `agents`.
  - `crates/glyph-library` — the 3D library layout scheme (`--layout-mode
    library`), lifted out of `native/src/library*` (the `native/src/library.rs`
    shim is gone; callers import `glyph_library` directly): `book` (deck/splay slot laws, splay grid,
    contain-fit, frame-rate-independent easing), `plan` (directory tree, sort,
    stack extents, serpentine child tiers), `runtime` (`Library`, `LibNodes`,
    `LibraryTick`, `attach`, `insert_nodes`, `tick`, `page`, `form`,
    `set_stack`, `set_sort`, `move_zone`), and `seated_rows`. Pure host logic —
    no `wgpu` feature; depends only on `glyph-scene-data`, `glyph-config`
    (bare), and `glyph-scene-graph`. Must not depend on `wgpu`, `winit`,
    `egui`, `clap`, `bevy_*`, `glyph_scene`, `spatial_scene`, `layout`, `repo`
    or `agents`. The cross-subsystem witness test (`library_witness`) lives in
    `crates/glyph-engine`, and the GPU offscreen region integration test stays
    in `native/tests/library_regions.rs`.
  - `crates/agent-scene` — the Agent Carrel and 3D spatial scene subsystem,
    lifted out of `native/src/` (old re-exports removed; callers import
    `agent_scene` directly):
    `revision` ($R(n)$ multi-edit file revision engine and patch algebra:
    `engine`, `patch`, `types`), `spatial_scene` (Bevy ECS 3D spatial scene
    graph: `agent_carrel`, `alignment`, `deck`, `query`, `spawner`, `sync`,
    `turn_card`, `workdesk`), and `agent_transcript`'s pure event/beat model
    (`events`, `types`, `LoadedSession`, hidden `test_stream` for tests).
    Pure host logic — no `wgpu` feature; depends only on `glyph-scene-data`,
    `glyph-config` (bare), `bevy_ecs`, `bevy_transform`, `glam`, `log`,
    `serde`, and `serde_json`. Must not depend on `wgpu`, `winit`, `egui`,
    `clap`, `glyph-layout`, `glyph-library`, `glyph_scene`, `layout_stack`,
    `cli`, `launch_config`, or wall crates. Since F6 (2026-12-05) it also
    holds `agent_transcript::agent_cli` (`AgentCli`, `home_dir`) and
    `load_session`; the launch-config constructor stays native
    (`agent_transcript::agent_cli_from_launch_config`), and
    `agent_transcript/staging.rs` (builds `LayoutController` + `StagedText`)
    and the 8 tests over it and `agent_cli` are `glyph-engine`'s.
  - `crates/glyph-engine` (2026-12-05) — the glyph engine, lifted out of
    `native/src/` (old move re-exports removed; `native/src/lib.rs` keeps only
    the documented `experiments/` facade): `glyph_scene/`
    (the 3D glyph scene: setup, pipelines, render, frame, cull, picks,
    nodes, faces, regions, library, environment, interaction), `scene`
    (`SceneLike`, `DemoScene`, `SceneRenderer` under `wgpu`), `layout_stack/`
    (`LayoutController`), `repo` (load orchestration), `relayout`,
    `text_scene` (`StagedText`), `staging` (agent sessions staged as an
    Agent Carrel), `ops` (`Op`, `apply_op`: the scripted op stream, which
    native's `cli` parses), the scene builders (`SceneChoice`,
    `SceneLoad`, `Prefetch`, `SceneCullOptions`, `build_scene*`,
    `build_text_scene`) and, under its `wgpu` feature, `offscreen`. Its
    shaders are `crates/glyph-engine/shaders/{composite,cull,environment,
    library_regions,mesh,quad_field}.wgsl` (validated by
    `crates/glyph-engine/tests/wgsl.rs`). Tests: the modules' own,
    `transcript_tests` (staging and `agent_cli` over the vendored rmuxai
    corpus) and `library_witness` (`glyph-library` bit-exact against
    `SpatialScene`). Depends on `agent-scene`, the glyph foundation crates,
    `glyph-library`, `glyph-scene-graph`, `glyph-field(-derived)`, bevy;
    `wgpu` only behind its feature, so native's bare build holds the
    engine's host side. Must not depend on native (`cli`, `launch_config`,
    `windowed`, `launcher`), the wall crates, winit or egui.
  - `crates/wall-render` — the terminal wall's render set, lifted out of
    `native/src/wall/` (old re-exports removed; callers import `wall_render`
    directly): CPU modules
    (`camera`, `cell`, `chrome`, `describe`, `glyph_assets` sparse emoji
    archive, `golden`'s `WallGoldenScene`, `labels`,
    `locate` (`format_where`, `app.where`'s report, 2026-12-05), `metrics`, `paper`, `replay`, `shapes`, `startup` including `PendingTermd`
    over `term-session`, `style`, `test_pattern`, `srgb_hex`) build under
    `--no-default-features`; its `wgpu` feature adds `renderer/`
    (`WallRenderer` in `mod.rs`; `setup`, `pipelines`, `shader_watch`,
    `cursor`, `cells`, `frame`, `offscreen`), `glyphs::GlyphSource`,
    `golden::render_wall_golden_offscreen`, and the three shaders in
    `crates/wall-render/shaders/wall_{cells,paper,shapes}.wgsl` (validated by
    `crates/wall-render/tests/wgsl.rs`; default `GLYPH_WALL_SHADER_DIR` in
    `tools/wall-{relax,fps}.sh`). Must not depend on `winit`, `egui`, the
    engine (`glyph_scene`, `layout`, `repo`), `agents`, `panels`, `ui`,
    `mount` or `app`.
  - `crates/wall-agents` (2026-12-05) — the wall's `rmuxai` integration,
    lifted out of `native/src/wall/agents/` (old re-exports removed; callers
    import `wall_agents` directly):
    `WallAgents` (`lib.rs`: state, `pump`, `set_visible`, the store and termd
    sync; `views_host` and `apply_stick_bottom_changes` for a UI host's
    panel). Since Stage 5c (2026-12-09) it is a plain client of the local
    bus: `control` (the persistent `<bus_dir>/control.sock` client: `hello`,
    `rpc`, `events_subscribe`, `focus_set`/`focus_clear`; reconnects on
    `inotify`/`kqueue` events on the bus directory, zero timers), its
    `wall-agents-worker` thread (`worker`, `feed`, `slices`: answers
    `agent-manager-core`'s `Model` effects with bus `view`/`rpc` requests,
    condvar-parked with no timeout), `transcripts` (live follow over
    `stream.sock` `transcript/<agent>`), `focus` (`wall.focus.publish`, one
    request in flight, cleared by the bus on EOF), `projection` (the bus's
    view straight onto the bus snapshot, Agent View sessions and Fleet panel
    types), `verbs` (decode, parse and validate fleet actions into typed
    `Action`s that `Action::to_rpc` sends), `hosts` (`HostFilter`),
    `options` and `host` (`WallHostAdapter`). It runs no `agent` subprocess. Tests by
    area in `src/tests/` against `fake_bus` (an in-process `control.sock` +
    `stream.sock`, also exported under the `test-support` feature), with zero
    sleeps. Depends on rmuxai's `agent-wire` and `agent-manager-core` (by git
    rev, without `cli-runner`), `wall-core`, `term-session`, `termd-client`,
    `chrono`, `log` and `serde`/`serde_json`: must not depend on a window,
    GPU, egui, the engine, an async runtime or native's launch config. The egui bridge (`WallAgentsPanel`,
    whose panel state `App` owns) is `crates/wall-app`'s `agents_panel`;
    `options_from_launch_config` stays in `native/src/wall/agents/`.
  - `crates/ui-kit` (2026-12-09) — the wall's UI described as plain data, so
    any backend (egui now; Makepad or gpui later) can draw it: `Theme` (the
    tokens, read from `[wall.theme]` in `config/defaults.toml`), the view
    primitives (`ListView` → `Section` → `Row`, `Detail` and its `Block`s,
    `ActivityBar`, `StatusBar`, `Toast`, `Modal`, together a `Shell`; a
    `Block::Field` is a text a person types, its value held by the view), and
    `gallery()` (sample views, `wall.kit`). Every click is an `Intent`, a wall
    verb line, so a backend only draws and reports. serde only: no backend, no
    wall types. Its egui backend is `crates/wall-ui`'s `kit` (codicons from the
    bundled Meslo Nerd Font; Noto Sans for UI text).
  - `crates/wall-ui` (2026-12-05) — the wall's egui layer, lifted out of
    `native/src/wall/` (old re-exports removed; turned on under native's
    `egui-ui` optional dependency): `ui` (`WallUi`, the on-demand egui host over
    egui-winit and egui-wgpu, the `F1` debug HUD, `headless_pass` for tests
    that draw to no GPU, and the composite pass onto the wall's surface with
    `crates/wall-ui/shaders/wall_ui_composite.wgsl`, validated by
    `crates/wall-ui/tests/wgsl.rs`), `panels/` (the topbar, bar buttons,
    palette, sidebar, docked panels, menus, Agent View cards, resize grips,
    cards, and offscreen PNG helpers) and `mount` (`Panels`: the panels
    mounted on a wall, their verbs and `format_where` lines). Depends on
    `wall-render`, `wall-core`, `glyph-config`, `glyph-gpu`, `glyph-field`,
    egui, winit and wgpu: must not depend on the shell (`app`, `window`,
    `script`, `keys`, `perf`, `latency`), the engine or
    `wall-agents`. The egui bridge for `WallAgents` (`WallAgentsPanel`) is
    `crates/wall-app`'s.
  - `crates/wall-app` (2026-12-05) — the wall's shell, lifted out of
    `native/src/wall/` (old re-exports removed; turned on under native's
    `windowed` optional dependency with default features off; native's
    `egui-ui` turns on `wall-app/egui-ui`): `app/`
    (`App`, the winit event loop and `run`; `mod.rs` the dispatch, then
    `pointer`, `keyboard`, `clipboard`, `lifecycle`, `effects`, `control`,
    `pump`, `frame`, `scripted`), `window/` (`mod.rs` and `placement`),
    `script/` (`mod.rs` and `chords`), `keys`, `perf`, `latency`,
    `run_mode`, `wake`, and `agents_panel`
    (`WallAgentsPanel`). Its `egui-ui` feature (default) brings in `wall-ui`
    and egui; off, the windowed rung holds `wall-app` without them. It never
    reads the launch config: `WallOptions::agent_options`, a one-shot builder
    `main.rs` supplies, gives `open` the agent feeds' options after the
    first frame. Depends on `wall-render`, `wall-core`, `wall-agents`,
    `wall-control`, `wall-history`, `term-session`, `term-cells`, the glyph
    foundation crates, winit, wgpu and arboard: must not depend on the
    engine or native's CLI or launch config.
- `crates/definition-engine` (2026-10-31) — the definition engine's core,
  UI-free (the note `definition-engine-root`): a definition-run is a passage,
  the words selected in it (a tap's byte resolves to its word), their
  expansions (definitions, translations, related topics, substitutes,
  answered by an agent), and the stack of substitution diffs, each a card;
  any version can be checked out or forked into a run of its own. Runs live
  as JSON files in a store directory (`$DEFN_STORE`), the one state its
  `defn` CLI, an agent and a renderer share: no socket, no provider protocol.
  It also files a tree by layer (code, binary, directory, extension-named; a
  path sits in each it belongs to). An agent answers through `defn pending
  --wait` (blocks until a reader asks), per the `definition-engine` skill.
  Its `view` module lays a run out as panels (passage, options, the card
  stack) and says what a tap on each does, for a host to draw through the
  engine's `build_text_scene` (in-memory texts at given offsets,
  `repo::load_texts`) and `SceneLike::picked_glyph` (a pick's view and byte);
  the makepad host that drew them was removed on 2026-12-04 (git history keeps it). No golden view
  renders it. A store's static dictionaries (`<store>/dictionaries/*.json`,
  `{word: text}`, e.g. Webster's 1913 from glyph3d-js, linked in, not
  vendored) answer a selected word at once, before any agent
  (`definition_engine::dictionary`).
- **The terminal-wall crates** (2026-11-26, `out/WALL-PLAN-2026-11-26.md`):
  - `crates/term-cells` — plain-data `Screen`, `Cell` (final sRGB RGBA8 with
    inverse, conceal, and `boldIsBright` already resolved), `Cursor`, `Modes`,
    and SGR `attrs` bits. Zero dependencies: must not depend on an emulator,
    socket, window, or GPU.
  - `crates/termd-client` — Unix-socket client for the protocol `msg::PROTO` names (`Termd`,
    `TermdHandle`, `Target`, `Event`), frame codec, same-UID peer check
    (`getpeereid` / `SO_PEERCRED`), `connect_or_start`, and brain-restart
    reconnect. Depends on `std` and `serde`/`serde_json` alone: must not depend
    on an emulator, window, GPU, or async runtime.
  - `crates/glyph-vt` — passive terminal viewer (`Vt`, `VtEvent`, scrollback,
    `fill`, `text`), vendoring Makepad's pure-Rust port of Ghostty's VT core and
    UAX #29 `cell_width` with attributions and local diff notes in
    `crates/glyph-vt/NOTICE` (MIT + Unicode-3.0). Depends on `term-cells` alone:
    must not depend on a socket, window, or GPU.
  - `crates/glyph-font` — runtime TrueType / variable-TTF / OpenType-CFF font
    loader, Slug quadratic-curve encoder (`assets/atlas/FORMAT.md`), procedural
    cell sprites (box drawing, blocks, braille, legacy computing, powerline),
    combining-mark clusters, `G3ES` sparse emoji index, system monospace lookup,
    and growable `FontAtlas` with dirty-texel spans. Depends on `term-cells`,
    `ttf-parser`, and `icu_normalizer`: must not depend on wgpu or a window.
  - `crates/wall-core` — pure `f64` model and rules ported from JS `wall/`
    (`Wall`, `WallModel`, `Groups` (columns, one level deep: a group
    stacks its terminals top to bottom or shows them as tabs, 2026-12-11;
    older tile, split, freeform and nested groups load as stacks), `teams`
    (agent teams: each agent and the agents it spawned gathered into a
    column from the graph's spawn edges, a sub-team a column of its own:
    `wall.agents.teams`, the `agentTeams` knob, 2026-12-04), `split` (the
    pane tree a column lays out with), `WallFullscreen` (fullscreen is one
    terminal, maximize one column), `WallNames`,
    `WallPointer`, `PressedKeys`, `TerminalSelection`, `AgentViews`,
    `CommandRouter` with `wall.*` and `terminal.*` verbs, `WallConfig`,
    `run_mode` (live or compiled, and the switch, `wall.mode`, restart
    included), `views` (the shell as `ui-kit` views while `uiShell` is on, the
    default: the activity bar (icons, or icons and names: `wall.view.rail`),
    the Wall list (the wall by group, an agent's terminal as its agent's
    row), the Agents list (the fleet's agents not on the wall), the "needs
    you" sort, an agent's detail page; `views/work.rs`: the Tasks list (by
    the work store's states: open, active, blocked, done, cancelled), a
    task's page acting on its offers, closing it (done, cancelled) with the
    resolution a person writes there (decisions left with the store's schema
    v3, 2026-12-12); the status bar, confirm dialogs; `wall.view*`, 2026-12-09), `graph` (who is related to whom: spawn edges from the fleet,
    message edges from the fleet feed's message lines, every host's, links
    drawn with `wall.graph.link`;
    `wall.graph`, 2026-11-28; a live message is an event that travels its
    edge and goes, its standing line only as faint history, `messageHistory`,
    2026-12-04), `bundle` (each edge's curve routed through the group frames
    between its ends, Holten's hierarchical edge bundling as a B-spline, the
    `edgeBundling` knob its strength, 2026-12-04), `clips` (clips a person
    places on the wires, `wall.clip.*`: the wires a clip holds run through it
    as a ribbon with tie marks between clips, routed instead of bundled; kept
    in the store and the layout history; placed by a ⌥⇧-drag across wires
    (a tie line), dragged, turned with ⇧, 2026-12-04), `team_chips` (an agent
    team's header shows its members' open tasks from the fleet's work as chips,
    the lead's first; a click opens the task, `wall.fleet.open tasks <id>`;
    a team header on screen keeps the tasks wanted, 2026-12-05), `focus_publish` (the focused agent or
    terminal as one `focus_set` record for client `wall` on the bus's
    `control.sock`, for a voice bot; off by default: `wall.focus.publish`, the `focusPublish`/`focusForBot` knobs;
    the voice bot's `docs/research/wall-focus-voice-contract.md`),
    `WallStore`, and `import` for browser `localStorage` exports). Depends on
    `term-cells` and `serde`/`serde_json` alone: must not depend on a window,
    GPU, or socket.
  - `crates/wall-control` — local `AF_UNIX` control `Server`, `Client`, and
    `wallctl` CLI (`wall-<ns>.sock` beside `termd-<ns>.sock`, directory `0700`,
    socket `0600`, same-UID peer check, stale-socket replacement vs live
    `AlreadyRunning` refusal, line-in / `<byte_len>\n<reply>\n` wire protocol,
    plus `wallctl [--ns NAME] wall.import <file>` live or offline). Its library
    modules use `std` alone and `wallctl` adds `wall-core` only for offline
    store import: must not depend on a window, GPU, emulator, or `termd-client`.
  - `crates/wall-history` (2026-12-02) — the wall's layout history, kept in
    memory for one wall (nothing syncs or persists): `wall.undo`, `wall.redo`, `wall.history
    [n] [by]` and `wall.history.begin agent NAME` / `.end` (an agent's burst is
    one step). `wall_core::history` is the seam (`LayoutProjection`, the
    `LayoutHistory` trait), so `wall-core` keeps its dependencies: after each
    verb, gesture and chord the wall hands the history its layout, and a change
    is one step labelled with the verb and who ran it. Cols/rows are the
    durable size (another viewer's take never reaches it), per the multiview
    spec draft. Terminals coming and going and termd's answers are `sys:`
    entries, logged but never undone. The log is a bounded list of who changed
    what; undo is linear and exact (2026-12-03): a
    step is the whole layout before and after, an agent's burst folds into one
    step from its begin to its end (a person's steps during it included, and
    undo says so), no timer or bus closes a burst, and another begin ends it.
    Snapshots are capped at 8 MB (~32 KB each at 200 terminals). It ran over
    a Loro document until 2026-12-03, which only mirrored the layout and held
    the log; sync, when it comes, goes behind `LayoutHistory`. Depends on
    `wall-core` alone.
  - `crates/term-session` — background per-terminal `Vt` worker threads, 16 ms /
    16 KiB leading-edge coalescer (with DECSET 2026 sync hold, outbound
    resize coalescing, and a post-resize redraw hold, 2026-11-29: for 300 ms
    after a resize a program's redraw is published once quiet, and a screen that
    has lost most of its text is held until it paints again; and for a program
    that uses synchronized output, a clear outside a frame is held until its
    next frame ends: agy's resize redraw), an opt-in per-terminal trace of what
    each session saw and published (`term_session::trace`, `wallctl app.trace
    <dir>|off` in a running wall), lock-free window-owned `front_screen` swapped on
    `Sessions::pump()`, and non-blocking IO writer. Depends on `termd-client`,
    `glyph-vt`, `term-cells`, `wall-core`, `log`, and `serde_json`: must not
    depend on winit or wgpu.
  - **Control socket and scratch daemons:** `wallctl [--ns NAME | --socket
    PATH] <verb...>` reaches a running wall window on `wall-<ns>.sock` in the
    same directory as `termd-<ns>.sock` (`$G3D_TERMD_DIR`, else
    `/run/user/<uid>/g3d`, else `/tmp/g3d-<uid>`; default namespace `rs-wall`).
    For fleet/agent action verbs (`wall.agent.*`, `wall.task.*`,
    `wall.friction.resolve`, `wall.fleet.*`),
    `wallctl` waits for the action to finish (no client timeout) and returns
    its real `OK`/`ERR` reply; closing the wall leaves a running action to
    finish in its own process group, and `wallctl` sees the connection close.
    The smoke scripts start a daemon of their own in a short private
    `G3D_TERMD_DIR` under `/tmp`, because they spawn, resize and kill
    terminals and want an empty store (Unix socket paths cap at ~100 bytes on
    macOS, so `$TMPDIR` under `/var/folders/...` overflows; the variable also
    redirects `wall-<ns>.json` via `wall_core::store::default_store_dir`), and
    they stop the exact PIDs they started rather than `pkill` by command line,
    which would take other runs' windows with them. Reading or driving the
    live wall and its namespaces (`wallctl`, `g3d --ns rs-wall capture …`) is
    allowed. Until 2026-11-27 this said never to touch the live namespaces
    `wall`, `agents`, `default` or `rs-wall`: a caution agents wrote for
    themselves, which was lifted that day.
- `engine/` — `fixtures/`, the conformance corpus recorded from the JS oracle
  (26 `.pipe.bin`, their generator and vendored inputs), and
  `glyph_schema.mjs`, generated from the schema.
- `tools/` — check scripts, generators, `bench_hyper.py` performance harness,
  repro helpers, and the terminal-wall scripts (2026-11-26):
  `tools/wall-latency.sh` (2026-11-28: keypress-to-glyph latency against a
  scratch daemon, typed into `cat` or the shell, read from `app.latency`;
  its window must be on screen and uncovered, or it measures the
  compositor's throttling instead),
  `crates/fleet-client/src/bin/fake_bus.rs` (`fake-bus` binary built under
  `fleet-client`'s `test-support` feature; the wall smokes' stand-in for `agent bus
  run`: serves `control.sock` and `stream.sock` beside the stub `agent` from the
  smoke's fixture files and records what the wall asked; the wall smokes feed
  the wall through it), `tools/wall-smoke-focus.sh` (2026-11-28: focus
  publishing, read back as the `focus_set`/`focus_clear` the fake bus
  recorded, and a bus that refuses one), `tools/wall-smoke-graph.sh` (2026-11-28:
  the relationship graph against a fake fleet and command log: spawn, backlog
  and live message edges, and the `wall.graph` verbs), `tools/wall-smoke.sh` and
  `tools/wall-smoke-text.sh` (end-to-end scratch-daemon + window + `wallctl`
  gesture and selection-lifetime smoke checks), `tools/wall-relax.sh` (runs the wall under Makepad's `relax` JIT
  against a scratch daemon with `GLYPH_WALL_SHADER_DIR=crates/wall-render/shaders` live
  shader reload), `tools/vt-diff.sh` (differential VT corpus check comparing
  `glyph-vt` against reference emulators), `tools/wall-perf.sh` (flood
  throughput, wake-rate, and zero-frame idle CPU harness against scratch
  daemons), `tools/wall-mode.sh` (2026-11-27: switches a wall between live
  editing under relax and compiled: `live`, `compiled`, or `finish`, which
  builds, installs and starts the build; `wall.mode restart` boots the
  mode the wall is in again, for an edit relax holds until a restart; the
  topbar's `edit live` / `live · finish` and `restart` buttons and `wallctl wall.mode` run it in a terminal of the
  `wall-host` termd namespace, which then hosts the new wall (run from
  any other shell, `tools/wall-mode.sh live` opens that terminal itself
  and returns, 2026-11-28; `--here` runs in the shell), and the new
  wall takes the namespace over from the old one once it has booted,
  terminals and layout included), and `tools/wall-bundle.sh` (packages `target/bundle/Glyph3D Wall.app`
  on macOS with `glyph3d-native`, `wallctl`, `Info.plist`, generated `.icns`,
  and bundled `assets/atlas/emoji-sheet.bin`). `tools/wall-install.sh` is how
  a person gets the wall (2026-11-26): it copies that app into
  `~/Applications` on macOS, or the binary, its fonts and emoji sheet, a
  desktop entry and an icon into `~/.local` on Linux, and writes `g3d-wall`
  (open the wall; arguments pass through; `--fg` stays in the shell;
  `--installed` names the build) and `wallctl` into `~/.local/bin`. The
  install is a copy and needs no checkout afterwards; it does not install
  `g3d-termd`, which comes from its own repository, g3d-termd (glyph3d-js's
  `make termd` refuses since that repository was archived).
- `.agents/` — agent house rules (`rules/rust-engineering.md`), the operational testing skill
  (`skills/glyph-engine-testing/SKILL.md`), and the definition engine's
  answering skill (`skills/definition-engine/SKILL.md`, 2026-10-31).
- `assets/atlas/` — prebaked glyph-geometry binaries (+ `FORMAT.md`).
- `schema/glyph-identity.json` — layout source of truth (vendored, hash-pinned).
- `out/` — the live board (`MAINTENANCE-NOTES-2026-10-08.md`),
  design records still cited by code (`EMOJI.md`, `GPU-DIRECTION-2026-10-09.md`),
  open plans, proof PNGs, `tooling-ab/baseline/` (the pixel oracle), and
  `out/history/`: dated reports and executed plans, each bannered as history
  (moved there 2026-10-10).
- `research/` — background surveys and GPU architecture studies.
- `experiments/` — its own workspace, outside every gate: the Zed-integration
  spikes and `gpu-direction/` (the GPU-layout research behind the deleted visible mode;
  some of its scripts still name the retired CubeCL engine).
- `config/defaults.toml` — every named, tunable value (colours, spacings, LOD
  thresholds), compiled in; `launch_config.toml` `[section]`s override it.
- `.claude/worktrees/` — untracked. `.claude/skills/` is tracked: links into
  `.agents/skills/`, so Claude Code loads those skills.
- `pixi.toml` — the one tool declaration (§ Tools).

