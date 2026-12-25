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
  A bare `glyph3d-native` invocation prints `--help` and exits 2: a run names a
  scene; `--launcher` opens the TUI launcher. Terminals live in Stage
  (`glyph3d-stage`, `docs/stage.md`).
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
  `crates/agent-scene/src/agent_transcript/` reads that stream (rmuxai's `docs/EVENTS.md`).
  Nothing in this tree parses a harness's transcript or scans its directories;
  where rmuxai looks is the launch config's `claude_projects_dir`,
  `agy_brain_dir` and `kimi_sessions_dir`, passed to it as its app config
  (`launch_config.example.toml`).
- **The foundation crates** (2026-12-05): what the engine and its hosts
  read, lifted out of `native/` so none builds another's code to get it.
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
    `place_views`), `hyper_oracle` and `fixture` (the `hyper-oracle` gate's
    check, invoked through `native`'s CLI, and the recorded corpus's reader and tests).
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
    `cli` or `launch_config`. Since F6 (2026-12-05) it also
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
    `windowed`, `launcher`), winit or egui.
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
- **Stage and its terminals** (`term-cells`, `glyph-vt`, `termd-client`,
  `term-session`, `local-sock`, `fleet-client`, `glyph-motion`, `glyph-verify`, `glyph-sim`,
  `glyph-wm`,
  `glyph-port`, `glyph-ui`, `glyph-compose`, `glyph-wayland`, `glyph-plugin-abi`,
  `glyph-ui-live`, `glyph-host`): `docs/stage.md` has the
  crate map, what each owns and must not depend on, and how a terminal
  reaches the screen. `crates/glyph-vt/NOTICE`,
  `crates/glyph-motion/NOTICE`, `crates/glyph-verify/NOTICE`, `crates/glyph-sim/NOTICE`,
  `crates/glyph-ui/NOTICE`, and `crates/glyph-plugin-abi/NOTICE` hold the Unicode-3.0 and MIT
  third-party
  attributions. Shared with the renderer:
  - `crates/glyph-motion` — zero-dependency closed-form analytical springs, motion tokens,
    analytic easing curves with exact derivatives, and measured `Reach`/`Pulse` timelines.
    No external dependencies, no GPU, no window, no `serde`.
  - `crates/glyph-verify` — zero-dependency formal verification and deterministic testing
    suite (BFS + certified symmetry folding, iterative Tarjan SCC Weak/Strong fairness
    liveness, Wing–Gong linearizability with Lowe's memo and `:info` calls, stateless
    DFS/DPOR with sleep sets + `RelayDetector` + `WeakMem`, SUT conformance/refinement,
    Antithesis `ReachTracker` + 64-bit Groce `SwarmMask`, `Tape` + `bt1_` codec +
    ShortLex `ShrinkCursor`, PBT/compare/simulate, `break_gate`, Mermaid statecharts).
    No external dependencies, no GPU, no window, no `serde`.
  - `crates/glyph-sim` — zero-dependency `#![forbid(unsafe_code)]` deterministic fault-injection
    simulation harness (`ChoiceSource`, `SimTape`, `SimClock`, `SimEnv`, two-tier crash-consistent
    `SimFs` with 512 B subsector write tears and cut sweeps, and partitionable virtual
    `SimNet`/`SimPoll`). No external dependencies, no real OS I/O, no GPU, no window.
  - `crates/glyph-vt` — thin `term-cells::Screen` adapter over upstream `g3d-vt` and
    `glyph-unicode` (pinned from `g3d-termd` in root `Cargo.toml` alongside `g3d-wire`;
    `glyph-font` and `glyph-ui` share the same upstream `glyph-unicode` UCD 15.1.0 tables).
  - `crates/glyph-font` — runtime TrueType / variable-TTF / OpenType-CFF font
    loader, Slug quadratic-curve encoder (`assets/atlas/FORMAT.md`), procedural
    cell sprites (box drawing, blocks, braille, legacy computing, powerline),
    combining-mark clusters, `G3ES` sparse emoji index, system monospace lookup,
    and growable `FontAtlas` with dirty-texel spans. Depends on `term-cells`,
    `ttf-parser`, and `icu_normalizer`: must not depend on wgpu or a window.
  - **Scratch daemons:** tests that spawn, resize and kill terminals start a
    daemon of their own in a short private `G3D_TERMD_DIR` under `/tmp` (Unix
    socket paths cap at ~100 bytes on macOS, so `$TMPDIR` under
    `/var/folders/...` overflows), and stop the exact PIDs they started rather
    than `pkill` by command line.
- `engine/` — `fixtures/`, the conformance corpus recorded from the JS oracle
  (26 `.pipe.bin`, their generator and vendored inputs), and
  `glyph_schema.mjs`, generated from the schema.
- `tools/` — check scripts, generators, `bench_hyper.py` performance harness,
  repro helpers. The differential VT corpus check, `glyph-vt` against the daemon's
  emulator, is `cargo run --release -p termd-client --example vt_diff`. Stage's
  installer is `cargo glyph install`. `g3d-termd` comes from its own repository, g3d-termd.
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
  spikes and `gpu-direction/` (the GPU-layout research behind the deleted visible mode).
- `config/defaults.toml` — every named, tunable value (colours, spacings, LOD
  thresholds), compiled in; `launch_config.toml` `[section]`s override it.
- `.claude/worktrees/` — untracked. `.claude/skills/` is tracked: links into
  `.agents/skills/`, so Claude Code loads those skills.
- `pixi.toml` — the one tool declaration (§ Tools).

