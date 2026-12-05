# AGENTS.md — glyph3d-native (root)

Orientation for anyone, human or agent, working in this tree. The renderer's
output is the contract: **every refactor must be provably output-neutral**,
proven by running the checks, not by argument.

**This file is canonical for anything repo-wide** — what the checks do, what is
fenced, what the vocabulary means. `native/AGENTS.md` is canonical for the Rust
crate (style, module contracts, debug env vars), and the module headers in
`native/src` for pipeline internals. When they disagree about a repo-wide fact,
this file wins and the other is stale — say so in your commit rather than
patching a correction on top of the stale text, which is how this file rotted
the last time. (It rotted again: until 2026-10-09 the check section below
described sixteen gates when `build.toml` declared nine. It was rewritten
against `build.toml` that day; `cargo glyph gates` is the live list.)

## Layout

- `native/` — the pure-Rust renderer and layout engine binary (`glyph3d-native`).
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
  relay. Its CPU/host modules (`agents` background `agent-feed` coordinator,
  `camera`, `cell`, `chrome`, `describe`, `glyphs` sparse emoji archive,
  `labels`, `metrics`, `paper`, `replay`, `shapes`, `startup`, `test_pattern`)
  compile under `--no-default-features`; `wgpu` adds `renderer` (`WallRenderer`,
  `wall_{cells,paper,shapes}.wgsl`, runtime `GlyphSource` atlas textures,
  offscreen PNG capture); `windowed` adds `app` (winit event loop joining `Wall`,
  `Sessions`, `WallRenderer`, and `wall_control::Server`), `keys`, `perf`
  (`WallPerf` frame/pump/idle probe), `latency` (keypress-to-glyph timing and each
  frame's phases, `app.latency`, 2026-11-28), `script` (`app.*` synthetic
  input/clipboard/screenshot/state verbs), and `session`; `egui-ui` adds `ui`
  (on-demand egui host + `F1` debug HUD), `mount`, and `panels/` (`topbar`,
  `bar_buttons`, `palette`, `sidebar`, `docked/{settings,status,fleet}`,
  `menus/{context_menu,help}`, `agent_view`, `resize`: the grips on a
  panel's edges, 2026-11-27, and `card`: a framed card of key/value rows,
  bars and actions in a wrapping grid, the Fleet panel's Usage tab,
  2026-12-05). Panel text is sans (DejaVu Sans); ids, paths, numbers and
  code ask for monospace (Cousine) by name.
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
  `emoji` and `emoji-cluster`, adopted on vulkan-nvidia (pixel-ab, below).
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
  group row is a node of it (`native/src/glyph_scene/nodes.rs`), whose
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
  (`launch_config.example.toml`).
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
    (`Wall`, `WallModel`, `Groups` (a tile group holds other groups, one
    cell each, `wall.group.nest`/`.unnest`, up to `groupNestDepth` levels,
    2026-12-03), `teams` (agent teams: each agent and the agents it
    spawned gathered into a group from the graph's spawn edges, sub-teams
    nested, off by default: `wall.agents.teams`, the `agentTeams` knob,
    2026-12-04), `split`, `WallFullscreen`, `WallNames`,
    `WallPointer`, `PressedKeys`, `TerminalSelection`, `AgentViews`,
    `CommandRouter` with `wall.*` and `terminal.*` verbs, `WallConfig`,
    `run_mode` (live or compiled, and the switch, `wall.mode`, restart
    included), `graph` (who is related to whom: spawn edges from the fleet,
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
    terminal as `agent focus --client wall ...` for a voice bot, off by
    default: `wall.focus.publish`, the `focusPublish`/`focusForBot` knobs;
    tinybot's `docs/research/wall-focus-voice-contract.md`),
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
  - `crates/agent-feed` — `rmuxai` integration for the wall: host CLI
    discovery (`AgentCli::to_manager_cli`), pure projection from
    `agent-manager-core`'s shared `Model` / `View` (`agent -q events
    --all-hosts --json --all-kinds` + sliced `agent manage view --json --only
    ...`) onto `FleetSnapshot`, deduplicated backlog + live message edges, and
    Agent View `SessionInfo` lists (retiring `agent export --follow` and the
    10 s `agent sessions` poll), plus `TranscriptFollower` and `LineFollower`
    over `agent transcript <id> --follow` with tail-window `load_earlier`.
    Depends on `agent-manager-core` (`default-features = false`,
    `relaunch-watch` off), `agent-manage`, `chrono`, and `serde`/`serde_json`
    alone: must not depend on a window, GPU, or async runtime.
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
    `wall.decision.answer`, `wall.friction.resolve`, `wall.fleet.*`),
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
    themselves, which Ivan lifted that day.
- `engine/` — `fixtures/`, the conformance corpus recorded from the JS oracle
  (26 `.pipe.bin`, their generator and vendored inputs), and
  `glyph_schema.mjs`, generated from the schema.
- `tools/` — check scripts, generators, `bench_hyper.py` performance harness,
  repro helpers, and the terminal-wall scripts (2026-11-26):
  `tools/wall-latency.sh` (2026-11-28: keypress-to-glyph latency against a
  scratch daemon, typed into `cat` or the shell, read from `app.latency`;
  its window must be on screen and uncovered, or it measures the
  compositor's throttling instead),
  `tools/wall-smoke-focus.sh` (2026-11-28: focus publishing against a stub
  `agent` that records each `agent focus` argv and can reject the flags as
  an older CLI does), `tools/wall-smoke-graph.sh` (2026-11-28: the relationship graph against a
  stub fleet and command log: spawn, backlog and live message edges, and the
  `wall.graph` verbs), `tools/wall-smoke.sh` and `tools/wall-smoke-text.sh` (end-to-end
  scratch-daemon + window + `wallctl` gesture and selection-lifetime smoke
  checks), `tools/wall-relax.sh` (runs the wall under Makepad's `relax` JIT
  against a scratch daemon with `GLYPH_WALL_SHADER_DIR=native/src/shaders` live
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
  `g3d-termd`, which is glyph3d-js's `make`.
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

## Build

```sh
cargo build --release -p glyph3d-native   # the renderer
cargo test --workspace                    # every test binary + WGSL validation
cargo run -p glyph -- validate            # build.toml against its schema
```

The layout engine is `HyperLayout` (`native/src/layout_hyper.rs`): a parallel,
cache-blocked CPU layout written with Rayon, writing the Derived field's
slots into host blocks that are the field's chunks (device-direct emission,
the Instanced field's, was retired with it on 2026-10-31).

**Performance characteristics:**
- Flagship corpus: the retired JS repo, glyph3d-js (1,306 files, 97.0 MB source,
  95.2 million glyph instances) loaded and laid out in **~168 ms** backend (576.9 MB/s) /
  **~177 ms** total visual init in `--color-mode flat`, and **~215 ms** backend (450.9 MB/s) /
  **~226 ms** total visual init in `--color-mode syntax` on Apple Silicon Metal.
  These figures are from late 2026-09, before C22's windowed staging; they have not been
  re-measured since. `--color-mode` itself is RETIRED (2026-10-11, with the
  syntax heuristic): every load now paints flat, so the flat figure is the
  one that describes today's load path, and the syntax figure is history.
  `tools/bench_hyper.py` reproduces the flat one; re-measure before quoting.
  Benchmark tools read its location from `GLYPH_FLAGSHIP_REPO`; nothing in the
  tree hardcodes where a checkout lives.
- CubeCL, the GPU compute-layout engine (`--repo-engine cubecl`), was RETIRED on
  2026-10-09. Its kernels ran at memory speed, but its upload, shader compile and
  launch overhead never beat HyperLayout, and HyperLayout's host staging recovers
  its one discrete-GPU advantage. The measurements and the case are in
  `out/GPU-DIRECTION-2026-10-09.md`; the GPU's next role (laying out only the
  visible lines from resident bytes) shipped as the visible field mode on
  2026-10-10 and was deleted on 2026-10-26 (the makepad port has no compute).
- Colour is byte spans, never guessed: `ByteSpan` and `Paint::ByteSpans` carry
  byte-range colour from AST/LSP analyses (the `--highlight` sidecar, the
  seam's style runs). Every load
  paints flat; the lexical syntax heuristic that guessed keywords, strings
  and comments at load (`Paint::SyntaxHeuristic`, `--color-mode syntax`) was
  retired on 2026-10-11 (Ivan: "it should be gone in general"), and with it
  the agent cards' comment-line guess in shown source.
- Modularized renderer: `glyph_scene.rs` is factored into `setup.rs`, `pipelines.rs`
  (composite) and `render.rs`; a frame is two halves (2026-10-26): `frame.rs`'s
  `GlyphScene::prepare_frame` computes it on the CPU into a `FrameData` with
  no wgpu type (`SceneLike::prepare_frame` for a host holding a boxed scene),
  and `render.rs` uploads and draws that; a host with its own renderer (the
  makepad port) draws the same `FrameData`. The glyph field itself — slot storage, upload, glyph
  pipeline, WGSL — lives behind the `GlyphField` trait in `crates/` (one crate per
  render mode, chosen with `--field-mode`; the scene never touches slot bytes).

**Build profiles** (2026-11-01). `Cargo.toml`'s `[profile.release]` is
incremental, with line tables and no LTO: measured separately on workstation and
the M2, both landed on those three, every golden byte-equal, and a one-line
edit's build went from 18 s to 2 s (workstation) and 62-96 s to 3-4 s (M2).
Full debug info for a debugger: `CARGO_PROFILE_RELEASE_DEBUG=true`, which
marks the products stale. A machine that ever needs different settings gets
`.cargo/hosts/<host>.toml` (`hostname -s`), selected per checkout by an
untracked symlink, `ln -s hosts/<host>.toml .cargo/host.toml`, which
`.cargo/config.toml` includes (optional). A worktree nested in a checkout
inherits the checkout's selection through cargo's ancestor configs; a sibling
worktree needs its own link, and `cargo glyph` prints a NOTE when this host
has a profile its checkout does not select. None exists today. A host file
may change how the build is made, never what it computes: it lands with a
full `cargo glyph test` green on that host, every golden byte-equal, and says
what it measured.

**The dependency graph is declared in `build.toml`** (artifact, input globs,
build command, class) and executed by `glyph` (`glyph/src/`: `manifest.rs` the
types, `gates.rs`, `golden.rs`, `relax.rs`, `products.rs`, `main.rs` the CLI). The baseline PNGs are class **golden**: verified,
never built — the runner refuses. Red on any compiler warning, test failure or gate mismatch.

## The tool

```sh
cargo glyph build          bring the renderer up to date
cargo glyph test           run everything; nonzero if anything is wrong
cargo glyph test --inner   after each change: every gate but the merge tier
cargo glyph test rust      only what you changed: rust | render | corpus
cargo glyph test --frozen  assert currency instead of building it
cargo glyph test --relax   the inner tier under makepad's relax JIT, nothing
                           built natively; never a landing run
cargo glyph run --demo     build if stale, then launch the renderer; arguments
                           pass through, and none opens the wall (--launcher
                           opens its terminal launcher)
```

`run` executes in YOUR directory, so a file argument means what it says relative
to where you typed it. The checks `cd` to `native/` because they pass
native-relative fixture paths deliberately — that is their business, not yours.
The `cargo glyph` alias is repo-scoped (it lives in `.cargo/config.toml`), so
from outside the workspace call the binary directly:
`<repo>/target/release/glyph3d-native --load-repo .`

**The alias works in nested worktrees too** (`.claude/worktrees/<name>`,
since 2026-10-09). Cargo merges `.cargo/config.toml` from every ancestor
directory and concatenates alias ARRAYS, so there the tool receives
`run --quiet --release -p glyph --` before its verb; it strips every leading
copy (`strip_doubled_alias`, pinned to the config by a test). Keep the alias
an array: a string is not merged, but a checkout on one form and a worktree on
the other make cargo refuse to load its config at all (measured).

**Use it rather than the pieces.** Do not hand-run `cargo build`, the `tools/`
scripts, or the binary's own check flags in place of a gate: the ordering
between them is exactly what the tool exists to hold for you, and getting it
wrong is how a stale binary once made a check test the previous build for a
day. `tools/check-all.sh` still works; it is a thin door onto `cargo glyph test`.

- **Scope is an argument, not a verb.** The scopes answer "I changed X, what
  should I run": `rust` (native/, crates/, glyph/), `render` (layout, shaders,
  anything that moves a pixel), `corpus` (fixtures, generators, vendored
  inputs). Every verdict line says how many gates ran ("5 of 15 gates ran,
  scope rust"), and a selection of ZERO gates is refused as `CHECK-ALL:
  NOTHING RAN`, never green: a scope once outlived its last gate and printed
  ALL GATES GREEN over nothing until it was removed (2026-10-09).
- **The gates run at once** (2026-10-26, `glyph/src/schedule.rs`), each a
  child `glyph gate`, their output printed in `build.toml` order as each
  finishes. A gate waits only for an earlier gate that provides an artifact
  it `needs`, and never beside a gate either one declares `apart_from`:
  pixel-ab and pick-oracle are apart from cargo-test, whose GPU
  integration binaries were measured to slow a pixel-ab beside them from
  7 s to 21 s, so overlapping them saved nothing; the two run beside each
  other, and hyper-oracle, CPU-only since its Visible tier went, beside
  everything (measured: no cost either way);
  cargo's lock orders the cargo gates sharing `target/`. The run ends with a
  TIME line: wall, products, gate seconds summed, the slowest. Measured on
  the 32-core Linux host under sibling load, at the end of the branch that
  brought it (`out/GATETIME-2026-10-26.md`): a full run after a one-line
  edit in `native/src` 53 s (111 s serially), with nothing changed 27-41 s
  (95 s).
- **A red gate keeps its evidence** (2026-10-26) under
  `target/glyph-scratch/kept/`, named by time, process and what, and
  prints the path: the child gate's whole output, the whole output of the
  command that failed under it (each failing test binary's, not just its
  FAILED lines), and a diverging pixel-ab frame. A flake seen once can be
  read afterwards; one was lost before this existed.
- **Every process a gate runs is bounded** (2026-11-01,
  `glyph/src/bounded.rs`): each test binary, each golden render, each
  `kind = "cmd"` gate's command (pick-oracle, reference-port, hyper-oracle,
  the corpus scripts) and each test target `test --relax` runs, by
  `build.toml [settings] process_timeout_secs` (600). Past it the process
  is killed with every process under it, the gate goes red naming it
  (`FAIL  <binary> timed out after N s`, then each test it never finished
  as `still running: <test>`), and its output is kept. On Linux, before the
  kill, the kept file gets each process's threads (name, state, CPU
  seconds, the kernel function a sleeping one waits in) and the stacks of
  every thread of the processes at the bottom of the tree: they are sent
  SIGABRT and systemd-coredump records the stacks `coredumpctl info`
  prints. That is how a stack is had where gdb cannot attach (workstation's
  `kernel.yama.ptrace_scope` is 1). Until then nothing was bounded: on
  workstation on 2026-11-01 the renderer's unit-test binary stopped making
  progress four times in half an hour (one GPU test at 100% CPU, four
  more waiting on it), and a run held the battery 353 s until killed by
  hand. The device's own waits fail first, at `[gpu] wait_timeout_secs`
  (60, config/defaults.toml), panicking with the wait's name
  (`glyph_field::wait_for`). Not bounded: the compiles (products, the
  cargo gates, the test build) and committed-artifacts' generators; and
  inside wgpu, a queue's
  wait for idle on drop and device creation, which only the process limit
  reaches. That is where the 2026-11-01 hang was: caught again by this
  limit the same day, its core showed the renderer lib's GPU tests in
  TEARDOWN (one in `vkDestroyDevice`, a driver thread of its device
  spinning at 100% CPU in libnvidia-eglcore under the test's inherited
  thread name, the rest blocked on the Vulkan loader's mutex in
  `vkDestroyInstance`): concurrent device teardown in one process, NVIDIA
  615.78.08, at load 2.
- **Two tiers, declared per gate.** `tier = "inner"` gates are what
  `--inner` runs after each change; `tier = "merge"` gates run only in a
  full `glyph test`, and `--inner` names each one it skipped. The merge
  tier is the compiler's diagnostics — warnings, clippy, rustdoc, the
  no-default-features builds, orphan modules: they judge the code's form,
  not what it computes — and the corpus checks (committed artifacts, the
  atlas, vendored hashes), whose inputs a renderer change does not touch.
  Inside pixel-ab, `[settings] golden_equivalents_merge` can put a golden
  equivalent in the merge tier too (test diet step 6, 2026-10-26: the
  `--field-mode instanced` one, until that field's retirement on
  2026-10-31; none today). An `--inner` verdict says "not a landing run";
  land on a full one.
- **`test` builds; `--frozen` refuses to.** Building is the iterating intent.
  `--frozen` is the validating intent: if something is stale, that IS the
  finding, and a check that silently rebuilds could never report it.
- **`test --relax` runs the tree under relax instead of building it**
  (2026-11-01). **It expects a relax built in a makepad checkout**
  (`cargo build --release -p relax-runner --bin relax`, then
  `target/release/relax`), named by `GLYPH_RELAX`, else the makepad checkout
  beside this repository's main checkout (`../makepad/target/release/relax`),
  never `relax` on PATH (2026-12-04). Stock upstream relax does: this runs no overlay and sets no
  variable, so no patch to makepad is needed for it. The inner tier only, since the
  merge tier is rustc's, clippy's and rustdoc's diagnostics: cargo-test is
  every test target under `relax test --release` (the cargo-test gate's
  profile: upstream relax honours cargo's profiles, and without the flag
  builds tests under `test`, so every `debug_assert!` ran live under relax
  and compiled out natively; 2026-11-24), `--jobs` (default 4) at once,
  judged by the same floor, and the renderer gates run `GLYPH_RENDERER` = the
  renderer under `relax run`. Its verdict says "under relax — not a landing
  run": land on the native `glyph test`. What it is for is fidelity and a
  tree with no native build, NOT speed. Measured on the M2 under sibling load
  (8-40), after a one-line edit in `native/src`: the native `--inner`
  420 s (401 s of it the release build, 18 s the gates), `--relax` 836 s,
  green, every metal-apple frame BYTE-EQUAL and every gate volume the
  native one's. relax pays a process boot and baseline-JIT speed per
  renderer launch, and pick-oracle and pixel-ab launch many. The fast loop
  under relax is one target or one test (`relax --allow-c test <pkg> --lib
  -- <filter>` from the package's directory: 4.5-30 s after an edit), one
  render (`relax --allow-c run glyph3d-native -- <args>`, 18 s warm), and
  the live wall (`tools/wall-relax.sh`).
  relax runs a test in the directory it was started in, where cargo starts
  each test binary in its package's: the runner starts `relax test` there
  (`relax::package_dir`), or a test's relative path means something
  else under relax (`tests/oblique_repeat.rs` drew an empty repo and failed
  as if the JIT rendered nothing).
- **Mutation testing is retired** (2026-11-24). `cargo glyph prove` applied
  each `[[mutation]]` declared in `build.toml` (115 at the end), required its
  gate to redden for the stated reason, restored byte-exact and reported
  coverage; from 2026-10-26 it proved most of them in parallel under makepad's
  relax JIT, through a source overlay (`RELAX_OVERLAY`) that only a patched
  makepad carried. Ivan retired it (2026-11-24) rather than keep a makepad
  patch for it: the prover, the mutations, the gates' `relax = ` routes and
  the overlay went together. The record is git history before that date and
  `out/PROVE-ON-RELAX-2026-10-26.md`. What it taught still holds (§ Earning a
  green): a check is a claim about a counterfactual, and the way to know it
  can fail is to break what it watches and watch it go red, now by hand.
  `GLYPH_RENDERER` (default: the built product) is still the renderer every
  gate command, script and golden render reads, and `GLYPH_SCRATCH`,
  `GLYPH_SWEEP` and `GLYPH_GOLDEN_VIEWS` still move or narrow a run's scratch,
  renders and views.
- **`cargo glyph gates`** prints what each check compares and cannot see;
  **`graph`** the artifact graph; **`validate`** the manifest against its schema.

**Run it in a worktree if anyone else is working in this repo.** It reads the
WORKING TREE, not HEAD, so another thread's uncommitted edits fail your checks
and tell you nothing about your own change. This has happened. It is a
property of the runner, so it applies just as much to tooling work —
`native/AGENTS.md` has the worktree setup commands.

Everything the tool does is declared in `build.toml` and typed in
`glyph/src/manifest.rs`. A key the code does not know is a parse error; a field the
code does not read is a `dead_code` warning against a zero-warning gate. That is
deliberate: this repo shipped a manifest whose `needs` edges were declared and
read by nothing at all.

## Tools, and how to read and edit code with them

**`pixi.toml` is the one declaration of the tools this repo uses** (since
2026-10-11, when `mise.toml` and the `justfile` were retired into it; both were
earlier agents' picks that no gate used). `pixi install` brings up what
conda-forge carries: fontTools (the emoji-sheet gate runs in this env),
ast-grep, difftastic, nextest, samply. `pixi run setup` builds the cargo-only
tools into `.pixi/cargo-tools`: naga-cli pinned to `Cargo.lock`'s naga
(cargo-modules, the orphans gate's tool until 2026-10-26, went when the gate
began reading rustc's dep-info). Under `pixi run` both sets are on PATH. **Rust and
rust-analyzer stay per host**, so rust-analyzer matches the host's rustc
(`rustup component add rust-analyzer`, or `brew install rust-analyzer` where
Rust came from Homebrew). `pixi task list` shows the doors: `check [scope]`,
`test` (nextest), `outline`, `profile`, the generators.

Reading and editing, in order of preference (measured 2026-10-11,
`out/AGENT-TOOLING-2026-10-11.md`):

- **The LSP first** (rust-analyzer, Claude Code's LSP tool): definitions,
  references, hover, call hierarchy, `documentSymbol`. Read-only; it does not
  rename. A cold start indexes for about 30 s, and an empty answer before then
  means nothing. `documentSymbol` puts a symbol on its doc comment's first line,
  where a position query finds nothing, so aim at the item's own line. Its
  check-on-save builds into `target/debug`. Every gate runs `--release` (or its
  own target dir), so no gate waits on rust-analyzer's lock. A project
  `rust-analyzer.toml` cannot move that check: rust-analyzer reads its flycheck
  config with no source root, which skips project files
  (`out/AGENT-TOOLING-2026-10-11.md`).
- **`pixi run outline <file.rs>`**: every item with its exact start-end lines
  (`tools/ast-grep/outline.yml`).
- **ast-grep** for syntactic sweeps and rewrites: a dry run by default, `-U`
  applies. Its matching is untyped (every `.records()`, whatever the receiver),
  and **it does not see inside macro or attribute token trees** (`assert!`,
  `format!`, `vec![]`, `#[cfg]`). After a rewrite, the witness is the compile
  and `cargo glyph test rust`, not the diff.
- **`rust-analyzer ssr`** resolves paths, but writes in place with no dry run.
  Run it on a clean tree, then read `git diff`.
- **`rg`** for prose, comments, WGSL and TOML. A grep is worth exactly its match
  set (§ Earning a green).
- **`naga <file.wgsl>`** for a fast shader check while editing. The witness is
  still cargo-test's naga tests, and only pixel-ab sees what a shader draws.
- **`difft`** to read a diff by syntax rather than by line.

## What the checks actually do

Fifteen gates (2026-10-26; `cargo glyph gates` is the live list), in `build.toml` order. For each: what it compares, what makes it
red, and **what it cannot see**. The last is the part worth reading. A check is
a claim about a counterfactual, and a check whose blind spot you don't know is
a green you can't price. (Gates were once numbered positions in one shell
script, `N/9`, renumbered twice; old reports use the numbers — map by name.)

**The mutation names below are history** (mutation testing was retired on
2026-11-24, § The tool). Where a gate says "`atlas-pin-moved` proves it", the
name is a defect class that gate was once shown to catch, by a mutation that
reddened it; its declaration, with its `why`, is in `build.toml` before that
date. Nothing re-proves it today.

**Products — `glyph build`, and the first thing `test` does.** Not a check, and
it cannot catch anything; it is here because everything below is a statement
about an artifact, and a stale one makes every statement false. The renderer
is a *product*: nothing to compare against, it only has to be CURRENT.
Currency is a content hash of the declared inputs — `native/src`, `crates/`,
`native/Cargo.toml`, `glyph/Cargo.toml`, and the root `Cargo.toml`,
`Cargo.lock` and `.cargo/config.toml` — stamped at build time, rebuilt only
when that hash moved. Its build makes the test binaries too
(`cargo build --release --lib --bins --tests`, 2026-10-26): one cargo
compiles the renderer crate and its `cfg(test)` twin side by side, and
cargo-test finds them built. It is built at WORKSPACE scope, the scope cargo-build
and cargo-test rebuild it at: a package-scope build resolves features for the
renderer alone and links different bytes, so until 2026-10-09 the stamp
vouched for one binary and every gate after cargo-build ran another (which
is also why `glyph/Cargo.toml`, whose dependencies' features reach the
renderer, is an input). Red only on a compile error, which is FATAL (the battery stops): a
stale binary makes every gate below a statement about the wrong build. Blind
to an input the list does not name: until 2026-10-09 it named a lockfile that
no longer existed and omitted the real one, so a dependency bump left the
renderer "current" (measured). `manifest` now refuses an input that matches no
file. Nor is the tree all cargo builds from: since 2026-11-01 the stamp also
hashes the build environment (`glyph/src/build_env.rs`): every cargo config
file cargo reads for the checkout (`.cargo/config.toml` in it and its
ancestors, `$CARGO_HOME`'s, and what each `include`s, the host's build profile
among them), the `CARGO_PROFILE_*`, `CARGO_TARGET_*`, `CARGO_BUILD_*`,
`RUSTFLAGS` and `RUSTC*` variables, and `rustc -vV`. A profile, flag or
toolchain changed outside the tree stales the renderer like an edit, and the
products step prints what moved. Blind to a `--config` argument (no product
build passes one). `stamp-blind-to-build-env` and
`build-env-includes-unfollowed` prove it.
The stamp judges by content and cargo by mtime, so the two can disagree: an
input put back with an OLDER mtime than the last build (`rsync -a`, `cp -p`,
`tar x`, some checkouts and stashes) made the stamp say "rebuild" and cargo
say "fresh", and the stamp then vouched for a binary built from the other
content (2026-11-01, workstation: a test binary kept a branch's scratch
tests). Since then the stamp keeps each input's hash beside it
(`target/.glyph-stamps/<product>.inputs`), and before a build every input
whose content differs from that record, or that it does not name (all of
them, the first time), has its mtime moved to now, so cargo rebuilds what
reads it and no more. Blind to a product rebuilt by a cargo
outside the runner (a hand `cargo build` of other content, then the content
put back old): the record says what the runner last built, not what is on
disk. `stale-input-untouched` proves it.

**manifest.** `build.toml` against itself: every `needs` resolves and orders,
every gate names a real target, every golden output is keyed by
`{gpu}`, and every product input — glob or literal — matches at least one
file. Blind to whether the declared inputs are the RIGHT ones: it proves a
pattern matches something, never that it matches everything that matters.

**committed-artifacts.** One mechanism per generator, all driven from
build.toml: generator-native check modes for the schema (`gen_schema.py
--check`, which also runs the schema's own invariant validation), the emoji
sheet (`gen_emoji_sheet.py --check`), the cluster class table
(`gen_cluster_table.py --check`) and the emoji demo corpus
(`gen_emoji_corpus.py --check`); the four atlas bins are rebuilt by
`export-atlas.mjs` into a scratch dir and `cmp`'d. (The schema was ungated from the engine's retirement
until 2026-10-09: its generator still emitted a half for the retired engine,
so `--check` was red and no artifact declared it.) Red when a generated
artifact is hand-edited, or a generator changes behaviour. Blind to
whether the *inputs* are right: it proves each artifact is what its generator
makes, not that what it makes is correct. For the atlas's lookup tables,
atlas-tables (next) checks part of that.

**atlas-tables** (`tools/check_atlas.py`, 2026-10-09). What `codepoints.bin`
and `glyphs.bin` MEAN, where it can be checked: the two agree (magic, version,
shape, upem, missing-block metrics, the sequence slots ending at glyphs.bin's
slot count), pinned lookups resolve where they must ('A' 34, ' ' 1, RAT 3839,
ROCKET 4759, TAG SPACE missing, the ZWJ family 6819), every entry is one em
tall and block 0 is the missing block. These checks lived in the generator of
`engine-trie.bin`, a re-containering of the same tables for the retired engine
that no Rust code read; the blob was retired (D9) and its checks kept. Its
domain sweep — the font-unit → world conversion is the NEAREST f32 to the
exact quotient, ties to even, over every u16 — now runs in Rust against the
conversion that ships (`text::tests::fu_to_world_is_the_nearest_f32`).
`atlas-pin-moved` proves this gate, `fu-to-world-wrong-denominator` the
sweep. Blind to every codepoint and sequence outside the pins.

The same gate rebuilds the **fixture corpus** in a **scratch copy** of
`engine/fixtures` (generators + vendored inputs + the `../glyph_schema.mjs`
edge) and byte-compares against the committed 26 — an older form deleted the
committed fixtures in place and restored them with `git checkout`, which
needed the restore to be exactly right. The expected count (26 pipe)
is **declared in build.toml**, never derived from the tree under test: the
old gate `ls`-counted the tree it was checking, so a deleted fixture lowered
both sides of the comparison and stayed green (measured 2026-09-06: eleven of
twelve gates green on a shrunken corpus; only the fixture.rs pin caught it).
The Rust-side pins stay — declared count in build.toml and hard pin in the
test suite are two independent witnesses, not duplicate coverage. Blind to
whether the oracle is *correct* — it proves reproducibility, not truth. And
it only proves the corpus is what it was: whether the Rust layout still
AGREES with the corpus is the job of the reference-port gate (below).

**atlas-verify** (`tools/verify_atlas.py`, gated 2026-10-11). The other half
of what the atlas MEANS: the curve texture (header, width, two texels per
curve, payload sized to the curve count, coordinates that fit u16, zero row
padding), the glyph-map texture (every outline range inside the curve count,
`curveStart` monotonic, bitmap entries of the one shape), `glyphs.bin` against
the glyph map texel for texel, `codepoints.bin`'s section layout (the sequence
section ending exactly where the class section starts, and that section equal
to `cluster-classes.bin` byte for byte), the sequence rows, a handful of
lookups, and every bitmap slot's cell inside the emoji sheet. The script had
asserted all of this since the export was written and was run by nothing: the
previous version of this file listed it under "What the whole battery cannot
see". `atlas-glyphmap-disagreement` proves it. Blind to what a curve DRAWS
(the texture is checked for shape and range, never rendered: only pixel-ab
sees a glyph), to which curves the glyph map assigns to which glyph, and, like
atlas-tables, to every codepoint outside its lookups.

**vendor-hashes.** The hashes of the vendored + derived files
(`vendor-manifest.py --check`; the two `hb.*` files are additionally re-derived
from their ref sources and byte-compared — a semantic pin, not just a hash;
third-party files are also held to their recorded fetch hash). Blind to
upstream drift **by design** (a difference there is information, not a
failure), and blind to a vendored file that matches its own recorded hash while
being the wrong revision for the fixtures that depend on it — which has
happened here, and is caught today only by the fixture rebuild above.

**cargo-build.** `cargo build --release`, zero warnings. Red on any
warning rustc emits; a build ERROR is fatal (the battery stops). Blind to
anything silenced with `#[expect(..., reason)]` (an expectation that stops
being met is itself a warning, so a silence cannot outlive its cause).

**cargo-check-no-ui** (2026-10-09). `cargo check` of the renderer with
`--no-default-features`, all targets, zero warnings, twice, in its own
`target/no-ui` so the changed feature sets never invalidate the main build:
with `--features windowed` (the window without the egui overlay) and bare
(since 2026-10-26: the engine with no window, what a host that owns its
window and event loop links; since 2026-10-31 with no wgpu either, the
`wgpu` feature off: the scene, layout, picks, verbs and frames, drawn by
the host's own renderer). The bare build's `cargo tree` must hold the
renderer and no `winit`, `egui` or `wgpu` crate. It exists because these
builds are supported and nothing compiled the first: an `egui` use outside
the `egui-ui` gate broke it unnoticed (C24, found by the GPU research agent).
`egui-use-ungated` proves the windowed half, `windowed-module-ungated` and
`renderer-module-ungated` the bare compile, `winit-unconditional` and
`wgpu-unconditional` the tree. Blind to whether either build RUNS correctly
— they are checked, not executed — and to a windowing or GPU crate in the
bare tree whose name starts with none of the three.

**cargo-clippy.** `cargo clippy --release`, zero warnings. Same, for lints.
It runs with `--all-targets` (since 2026-10-09), so test code is linted too:
until then 14 test-only lints had piled up unseen, one of them deny-level.
Lint levels live in the root `Cargo.toml`'s `[workspace.lints]` (2026-10-11),
one lint per commit with all of its fixes. Blind to anything silenced with
`#[expect(..., reason)]`; a bare `#[allow]` is itself a warning.

**cargo-fmt.** `cargo fmt --all --check`, no diffs (2026-12-04). `rustfmt.toml` pins
`edition` and `style_edition` 2021, so the Mac and Linux format alike. The one
formatting-only commit is listed in `.git-blame-ignore-revs`
(`git config blame.ignoreRevsFile .git-blame-ignore-revs`). Run `cargo fmt --all` before
committing. Blind to the excluded workspace (`experiments/`).

**cargo-doc.** `cargo doc --workspace --release --no-deps`, zero warnings (every
workspace crate since 2026-10-11; before that the renderer alone, so a dead
link in `crates/` or `glyph/` was read by nothing: a planted one measured
0 warnings under the old command and 2 under the new one). Red when a doc comment names
a symbol that no longer exists, or leaves an HTML tag open. It exists because
renames are constant here and this was the one class the battery could not see:
two links to `Engine::records` survived its rename to `read_back` through a full
green run. Blind to whether the prose is TRUE — it checks that the symbols named
still exist, not that the sentence around them is current.

**What proves cargo-build, cargo-clippy and cargo-doc** (2026-10-26). Their
value is the runner counting each tool's warnings and running rustdoc over
the workspace, so the runner's own unit tests hold that
(`warn_count_counts_each_tools_warnings_once`,
`the_doc_gate_documents_the_workspace`, f99d8e0), which still run in
cargo-test.

**orphans** (2026-10-11; read off rustc since 2026-10-26). A `.rs` file
that no `mod` declaration reaches is not compiled at all, and rustc says
nothing about it. The gate lists every `.rs` file under each workspace
package's `src/` that no unit of the test build read, by rustc's own
dep-info (`glyph/src/test_build.rs`): every unit `cargo test --release
--no-run` builds — each lib, its `cfg(test)` harness, the bins and theirs,
the integration tests — which is the build cargo-test runs, so the gate
costs a parse. The realistic loss is a dropped `#[cfg(test)] mod tests;`:
the file's tests stop existing, and until this gate only the cargo-test
floor might have noticed, by count. `tests-mod-dropped` proves it. Until
2026-10-26 it was `tools/check-orphans.sh` over cargo-modules, which loaded
the workspace again for each of its 9 targets (24 s after an edit, 48 s
with nothing changed, measured under load) and could not check the
renderer's bin (its modules live in the lib). Blind to a file reached only
under a cfg the host does not set (target_os branches; non-default
features, of which there are none today).

**cargo-test.** Every test binary in the workspace: naga WGSL validation (the
renderer's and each field-mode crate's), CLI parity, encase lane layout,
`ItemParams` validation, the layout-seam suites, the fixture loader and its
refusals, the fold unit suites (wrap, paginate and tab-stop
rules), `text::reference_layout` bit-exact against every in-domain fixture's
recorded answers, the agent event reader against rmuxai's vendored
conformance corpus (`tools/vendor/rmuxai/`), the launcher, and the runner's own
verdict logic. The count is deliberately not written here — `cargo glyph test`
prints it next to the floor on every run, and a number in this paragraph would
be one more thing to forget. Red when a test fails, when a whole test binary
stops reporting, or when **fewer than `test_floor` tests actually run** — the
floor lives in `build.toml [settings]`. That floor is a ratchet, not an
equality: adding tests never reddens it, and when the real count rises above
it every green run prints a NOTE naming the number to raise it to — so it
cannot decay into a figure far below reality without saying so. Raise it in
the same commit that adds the tests. The runner runs the binaries itself, not `cargo test` (2026-10-26): the
ones `cargo test --release --no-run` names, each from its package's
directory with `CARGO_MANIFEST_DIR` set as cargo sets it, plus `cargo test
--doc`, all at once (cargo ran them one after another: 29 s serially, 22 s
at once, measured under load). A failing binary no longer stops the ones
after it, and a binary that reports no result is red by name. The long
pole was one test, `hyper_oracle::tests::tab_stops_agree_on_every_tier`:
a grid of 24 cases run one after another, 11 s; run at once, 2.7 s.
Each binary is bounded by `process_timeout_secs` (above, 2026-11-01), and
every green run prints its slowest binary against that limit.

The floor exists because the previous form could not fail. It counted
`test result: ok` summary lines and required two; at the time there were
exactly two binaries, so the threshold was met by the tree's SHAPE rather than
by anything running. Verified 2026-09-06: marking three tests `#[ignore]` left
the old check printing `PASS tests green` and the new one printing
`FAIL — 82 tests ran, floor is 85`. The realistic loss was never deletion — it
is a dropped `mod` declaration or an `#[ignore]` that outlives its reason,
neither of which rustc says a word about. **This matters more than it looks**,
because the pin that keeps the fixture corpus from silently shrinking
(`native/src/fixture.rs`, 26 pipe, worded "update deliberately") lives inside
this check.

**pick-oracle** (`tools/check-pick-oracle.sh`). Scripted picks and pixel-ray
round trips from the native binary against an independent Python fold oracle.
Red on any pick resolving to the wrong record. Since 2026-09-10 it also probes
`native/fixtures/emoji-view.txt`: a row/col pick never sees a glyph's advance
(col is a leader count on both sides), so the emoji probes are pixel-ray
round trips on a double-advance cell and on the cell two leaders AFTER it —
the place a mis-sized rect would put the ray in the wrong glyph. The oracle
itself knows nothing of advances, which is why it is a witness here. One
mechanical caution: under `set -euo pipefail` an oracle that exits nonzero
inside a command substitution aborts the script mid-run. The wrapper still
reports FAIL, but every check after the abort point silently did not run.
Blind to pick paths outside the scripted set.

**reference-port** (`tools/check-fixture-parity.sh`; re-gated 2026-10-09).
The Rust layout forms against the JS oracle's recorded answers, three halves,
with the volumes they clear — quote these when you change it, because a count
that quietly drops is how this check would go vacuous without going red:
`--fixture-trie` (26 fixtures, 23,552 trie entries rebuilt from bytes),
`--fixture-fold` (the serial fold, 155,222 leaders, 1,874,328 per-byte lanes
bit-exact) and `--fixture-reference` (text.rs over its domain: 4 fixtures,
5,332 records). The script declares the corpus size (26) and refuses any
other; the reference fails if nothing was in domain. Red on any lane that
differs. (The scan form and the bake, `scan.rs`/`bake.rs`, held here until
2026-10-26, were deleted: nothing shipped them; the scan was the retired GPU
compute layout's dispatch structure.) `phantom-row` and `advance-zeroed` prove it reddens
through the fold, `fixture-deleted` that a shrunken corpus is refused. Blind
to the engines that SHIP — these are `fold.rs`/`text.rs` and the trie,
not HyperLayout — to the atlas trie (each fixture carries its own
synthetic one), and silently to the 22 fixtures outside text.rs's domain. The
parse is checked only through the lanes computed from it: the second loader
it was once diffed against (Mojo) is retired.

**hyper-oracle** (`--hyper-oracle-check`, `native/src/hyper_oracle.rs`; new
2026-10-09; **green** since the C10/C13 fix the same day, and over the paged
fixtures too since the C14 fix, dd6fe01). HyperLayout —
the production layout engine — against an oracle-backed reference:
`fold::run_pipeline` (decode, sequence pass, fold, paginate — the form
reference-port holds bit-exact to the oracle), its records compacted by
`layout::compact_records_into` and diffed through `layout::diff_backends`
plus a per-record tally that names the byte and both glyph ids. Four tiers:
records (HyperLayout's recording path), host instances and placements (its
host Pass 2, what a device-less load runs), and the DEVICE Pass 2
(`pass2_device.rs`, what every GPU load runs) in the Derived slot format
plus its placements (in both formats until the Instanced field's RenderSlot
went, 2026-10-31). The device tier runs the production emitter into host
memory: every destination hands the same `EmitInputs::run` a raw address of
writable memory, so only where the bytes land is swapped. Corpus: the 26 pipe fixtures' bytes and item params (each item
its own buffer, as a repo file is, in its own cluster mode; `paged-rows`,
`paged-cols` and `scroll-only` carry the `page_rows`/`page_cols`/`scroll_rows`
classes), the IMMUTABLE
`cubecl-fork` corpus, `g-cluster-repo`, `overflow-leads.txt` (the
out-of-range decode input no check read after 2026-09-30), `g-pick-repo`
(every repo golden's corpus; `wide.txt` is cut inside its long line) and the
IMMUTABLE `chunk-cut.txt` and `chunk-cut-paint.txt` (built for the
intra-line cut classes, below) in cluster mode, then those six again in leader
mode. STRICT refuses zero records, zero
resolved sequences, and zero ASCII-led sequences; both runs refuse zero device
slots. **History**: red on arrival, 6 of 29 corpora. The keycap class
(HyperLayout's ASCII fast path never asked whether `1` starts a sequence, so
`1️⃣` laid out as `1` plus a stray mark) and the cluster MODE (ignored:
leader-mode ZWJ zeroed in `cluster-zwj`; 29,826 records of `cubecl-fork` +
`g-cluster-repo` under `--cluster-mode leader`) were fixed together; the
device tier, added with the fix, then found the device Pass 2's page extent
dropping the newline's own record (fixed too; page extents feed no pixel).
The three paged fixtures were split out to a red `hyper-oracle-paged` gate
until C14 was fixed (both Pass 2 paths paginated them unlike the fold:
`row + scroll_rows`, `y_page` from the unscrolled row, `x_page` dropped
without `page_rows`; the device line path never turned a column page; Pass 1's
stride took an unterminated line's x after its last advance). Records agreed
throughout — the recording path had its own, correct paginate. The emitters
now share one transcription of `fold::paginate`, `layout_hyper/page.rs`.
Note that every REPO load is paged (`file_item_params` sets `has_page` and
`page_rows`; only `scroll_rows` and `page_cols` are unset), so this code is
on the common path. What the two sides SHARE, and this therefore cannot see: the atlas trie
(`TrieTable::lookup`, `fu_to_world` — the fixtures' own tries are world-unit
and HyperLayout resolves font units, so the oracle has never seen the atlas
trie), and `fold::{rows_for_line, wrap_segment_of, wrap_row_of}`, which
HyperLayout borrows from the reference (reference-port fences those:
`phantom-row` reddens it and leaves this gate's count unmoved). Also blind to
the device path past the emitter (the staging copy, buffer chunking), the
Derived field's vertex-stage Y/Z, and the Pass 1 prefetch. Two paging
classes no gate corpus reaches — a column page that turns inside a fold unit
(`page_cols` under a different `wrap_width`) and an unterminated widest last
line in a multi-page item — are fenced by the unit grid
`hyper_oracle::tests::pagination_agrees_on_every_tier` instead (cargo-test).
Mutations: `hyper-head-advance`, `hyper-keycap-lookahead-dropped`,
`hyper-leader-mode-ignored`, `hyper-page-scroll-sign`, and three only the
device tier can see, `hyper-device-leader-mode-ignored`,
`hyper-device-newline-page` and `hyper-device-x-page-dropped`; on cargo-test,
`hyper-device-page-cols-run` and `hyper-pass1-stride-after-advance` (the two
classes above).
**Intra-line chunk cuts (C15, fixed 2026-10-09).** A line with no newline
within 64 KiB of the chunk threshold is cut INSIDE the line, and the chunk
after the cut inherits the line's column and advances. Two defects lived
there, both found and re-derived on this gate's device tier: the inherited
segment advance was a product (`(col % fold_unit) * ascii_adv`), not the
fold's running f32 sum (65 slots of `g-pick-repo/wide.txt` an ulp off), and
the cut fell on any codepoint boundary, so a sequence across it was resolved
in two halves by the chunked passes (the device emitted the pieces; Pass 1's
survivor count outran the host emission). Now a cut lands only before an
ASCII byte (the atlas asserts no sequence has an ASCII member after its
first), the seed is the running sum, and Pass 1 measures a continued line's
width with its true seed wherever the page stride reaches an output.
`chunk-cut.txt` carries a sequence across each of its three 64 KiB targets,
non-ASCII advances before each cut, and continuations wider than any ASCII
segment past the first page; mutations `hyper-chunk-seed-product`,
`hyper-chunk-cut-splits-sequences` and `hyper-continued-line-unmeasured`.
**The paint tier** (C17, 2026-10-09; RETIRED 2026-10-11 with the syntax
heuristic). A fifth tier held the device Pass 2's line-by-line syntax
colouring to the whole-item colouriser. Red on arrival, it found four
disagreements, each fixed then, one of which moved pixels (the device
restarted its colouring at every intra-line cut: 578 of `wide.txt`'s
glyphs). When every load began painting flat there was nothing left for it
to compare, and it went with its five mutations (`hyper-cut-head-own-share`,
`hyper-cut-tail-own-share`, `hyper-comment-line-indent-painted`,
`colorizer-fills-any-word-colour`, `colorizer-last-word-unflushed`). Its
input, `chunk-cut-paint.txt`, stays: the layout tiers and the windowed-emission
test read it as an intra-line-cut input.
Per-glyph colour through the device Pass 2 is seen by cargo-test alone:
`hyper_byte_spans_painting` and `resolve_spans_and_inplace_update_slot_colors`
(byte spans), `windowed_emission_matches_unwindowed` (per-record paint
through the windows). (A visible tier's span half saw it too, from
2026-10-10 until the Visible field was deleted on 2026-10-26; that tier was
the gate's only GPU use, so every tier now runs on the CPU.)
Measured but ungated (2026-10-09): a 94 MB tree of crates.io sources
is bit-exact on every tier in both modes (99 M records).
**Tab stops** (2026-10-11, `fold::TabWidth`; `[layout] tab_width_cells` /
`--tab-width`, default 1). A tab advances to the next multiple of N display
cells counted from the start of its LOGICAL line (a double-width glyph counts
two; a wrap segment or column page does not restart the count); one cell is
the layout before tab stops, and every golden and fixture is taken at one.
Every engine recovers the line's cells from what it already carries — the
f64 line advance is exactly `cells x cell` — and a chunk inside a long line that holds a tab is walked again from the
true line state by the aggregation (the per-chunk walk measured it from its
own start). Two more runs of this gate hold every tier to the serial fold at
`--tab-width 4` (strict: `tab-stops`, `g-cluster-repo`, `g-pick-repo`;
413,131 records, 658 tabs wider than a cell) and `--tab-width 8` (leader:
`tab-stops`; 5,311 records, 695 tabs, stops of 5 and 7 cells whose `f32(k) x
cell` rounds); each refuses a corpus in which no tab spanned more than one
cell. **No oracle has tab stops**: past one cell the reference is fold.rs's
own rule, held by `fold::tests` to `text::reference_layout` (the independent
lineage, which computes the stop itself) and to the oracle-backed one-cell
fold over the spaces a tab stands for. A TABBED line long enough to be cut
into chunks reaches no gate corpus; `hyper_oracle::tests::tab_stops_agree_on_every_tier`
(cargo-test) carries a 135 KB one, asserted to cut where its line is off a
stop. **An item past a Derived lane** (2026-11-27). The device tier applies the
load's own rule before it emits (`layout_hyper::derived_lane_overflow`, the
same code): an item past a lane is laid out EMPTY, and the tier holds the
emitter to exactly that (no slot, the empty item's placement, the items after
it where the stream then has them), counted apart (`device_lane_items`). Until
then it emitted every item as given, which no load does. In release
`glyph_field_derived::pack_row` clamps a lane it cannot hold, and the
reference slot was built through the same `pack_row`, so the two agreed on
the clamp: the tab-stop grid's column-paged shape (six cells a page over a
135 KB line: tens of thousands of column pages against a lane of 255) passed
having compared nothing true about that lane, and in a debug build the
assertion in `pack_row` failed the test instead. Neither the paging nor the
assertion was wrong. No gate corpus holds such an item (the gate's volumes
did not move), and the grid has a second column-paged shape, 2,048 cells a
page, where the long line turns its pages inside the lane across its chunk
cuts. `hyper_oracle::tests::the_device_tier_holds_an_item_past_a_lane_to_laid_out_empty`
is the small form.
Mutations: `hyper-device-tab-stop-ignored` here;
`hyper-tab-chunk-rewalk-skipped`, `fold-tab-line-advance-rounded` and
`tab-cells-always-a-whole-stop` on cargo-test. `native/tests/tab_stops.rs`
renders the `tab-stops` frame at widths 1, 4 and 8 in every field (Derived
and Instanced, held to the same frame, until 2026-10-31). `--render-file` is a one-item
repo load since 2026-10-11 and lays its tabs out by this same rule, at its
own default `[layout] render_file_tab_width_cells = 4` (the stops its
retired CPU stager had; `text.png` has tabs), `--tab-width` overriding it.
The agent-session cards stage through their own CPU code, which keeps fixed
4-cell stops and reads no setting.

**pixel-ab.** The golden views re-rendered and byte-compared against
`out/tooling-ab/baseline/<key>/` — `cargo glyph graph` lists them, and the count
is deliberately not repeated here because it has changed. This is the **only**
check that sees pixels. In build.toml those PNGs are class **golden**: verified,
with NO build path — the runner refuses to regenerate them, because re-baselining
is a human act. Red on any change to camera, shading, layout, shaping or culling
that reaches one of those frames. Blind to everything outside them, and it cannot
distinguish a regression from an intentional change, which is deliberate. A
commit that moves a pixel on purpose re-baselines in the same commit and says
why; one that does not leaves every later change unprovable on that platform
(2026-10-07/08: a camera recentre and a palette change landed without
re-baselining, and both platforms' sets went red until 2026-10-09, when both
were re-adopted — `21f9aef` names the commit behind every pixel that had
moved, and the walk found two regressions the red gate had hidden: a perf
commit that culled `long.md`'s far lines (`048d403`, repaired by `9c96ad1`)
and per-chunk syntax colouring (`8b28f1f`, C17). A red gate stops seeing the
NEXT change too).

**Re-adopted on vulkan-nvidia 2026-10-11 (step 2 and C33), and on
metal-apple 2026-10-24 (the same two, with C35); vulkan-nvidia again
2026-12-03 for the NVIDIA 620.73.04 driver, no pixel from code** (23 px
across eight frames, lone edge pixels a level or two off, every one the
driver's: the Oct 11 tree renders them on the new driver, and its commit
says how that was shown). Pixel-ab had been red on vulkan-nvidia from the
driver update until then, so no change in that stretch was pixel-checked
there. For the Oct 11 adoption: two changes moved frames, and one adoption took both. The syntax
heuristic's retirement (C33) took the token colour out of eight frames, each
new frame byte-equal to the old code's flat render, so nothing but colour
moved (the table is § 10 of
`out/DESIGN-VIEWS-SLABS-POSES-2026-10-11.md`). Step 2 — `--render-file`
became a one-item repo load — moved `text`, `emoji` and `emoji-cluster`
beyond colour, attributed as follows. Every moved pixel is
attributed, each cause measured by toggling it, in
`out/DESIGN-VIEWS-SLABS-POSES-2026-10-11.md` § 9 (re-measured 2026-10-11
after `--render-file` took 4-cell tab stops, `[layout]
render_file_tab_width_cells`): `text` 200 px of edge flips (max delta 4;
it was 71,020 at one-cell tabs), the fold's f32 running-sum x and the camera
fit an ulp wider from it acting together, neither moving a pixel alone;
`emoji` 3,372 px of edge flips from the same two causes; `emoji-cluster`
2,217 px (1,121 the shared colouriser's `#` comment painting `bare:` after a
keycap, the rest the same summation). No tab-stop pixel remains. The camera fit stays measured by ink, not rounded to whole
cells: the ink is the width (Ivan, at adoption). All nine pixel-ab mutations
were re-proven against the new frames. **metal-apple was re-adopted on
2026-10-24**, once C35 (below) had made its oblique frame byte-stable: one
adoption took step 2, C33 and C35 together, and its commit carries the
attribution. Until then the gate was red there on those eight frames, and
every pixel-ab mutation's gate read ALREADY RED.

**One golden set per rasterizer, since 2026-09-07.** `<key>` is what the
renderer prints from `--gpu-key`: `<backend>-<vendor>` off the adapter wgpu
actually picked (`metal-apple`, `vulkan-nvidia`), resolved by the runner from
the `{gpu}` token in build.toml. The first Linux run showed why: against the
Metal set, NVIDIA's Vulkan rasterizer differs by ~1 level over 1-4% of pixels
plus a few dozen ISOLATED single-pixel coverage flips at quad edges, while every
numeric check — fold, picks — is bit-exact. Pixels
are a property of the rasterizer; the layout is not. Making vendors agree is
not a goal and nothing here tries. The key is deliberately coarser than the
hardware (a 5090 and a 4090 share a set until a diff proves otherwise); each set
carries an `ADAPTER.txt` from `--gpu-profile` naming the exact device and
driver that made it, and the gate prints a NOTE when the live adapter disagrees
with the record, so a driver update that moves a pixel explains itself.
Escalating the key to device level is a change to `GpuProfile::key` alone.

The gate has three states, not two: byte-equal, DIVERGES (the renderer
changed on this hardware — fix or re-baseline by hand), and **no set for this
host's key** — red, with the adoption commands printed. Adoption is still by
hand: look at the frames, run `cargo glyph drift`, copy, record the adapter,
say why in the commit. `drift` is an INSTRUMENT, not a gate: this host's fresh
renders against every OTHER set, reporting differing pixels, max delta, and
whether the high-delta pixels are isolated (edge flips) or clustered (something
has a shape). The day that line stops saying "edge noise" is the day to look at
the shader; until then a cross-vendor difference is expected and uninteresting.

**One frame once said "clustered", and it was looked at (2026-09-07).**
`repo-back-oblique` drifted metal-apple vs vulkan-nvidia by 8.93% of pixels with
236 clustered high-delta — every other view isolated edge flips, 0 clustered.
(At the 2026-10-09 re-adoption it drifts 9.87% with 0 clustered; what removed the cluster was not
traced. The reasoning below still holds for the band.)
Both frames were inspected side by side: identical structure, identical text in
front of the receding column, difference confined to the dense far band where
thousands of coplanar quads overlap and the two rasterizers reject depth in a
different order. That band is the whole point of this view, so it is the frame
where vendors are LEAST likely to agree, and every numeric check is bit-exact
across both. Expected, not a defect — but the instrument was right to make
someone look, and this note exists so the next person does not look twice.
What a set proves is the renderer ON THE HARDWARE THAT MADE IT — a green here on
Linux says nothing about Metal, and `validate` refuses a golden output that is
not keyed.

**`repo-back-oblique` was not byte-stable on Apple TBDR, and the glyph
footprint is per rasterizer since (C35, 2026-10-24).**
- **The symptom.** On the M2 the frame flipped 1-2 px at delta 1 between
  fresh processes. In one process a still camera flickered 63-81 px, and
  frame 0 (what the golden's `--frames 2` captures) sat about 880 px from
  the frames after it. The 5090 rendered it 36 of 36 identical.
- **The cause** (measured; `out/APPLE-TBDR-FOOTPRINT-2026-10-24.md`). It
  was not depth precision and not draw order. A stencil count showed the
  set of fragments passing the depth test identical every frame, one per
  pixel, and the depth buffer identical too. What moved was the winning
  fragment's own `fwidth(glyph_uv)`. That is a difference across a 2x2
  quad, and a quad-mate lane hidden behind a nearer glyph was sometimes
  depth-rejected before shading and sometimes after, with GPU timing, in a
  pass that blends, writes depth and discards.
- **The fix.** Apple-on-Metal takes the footprint from the quad's
  projective map (`glyph_field::Footprint::Analytic`, selected by
  `GpuProfile::glyph_footprint`, derived from each glyph shader in
  `crates/glyph-field/src/footprint.rs`). Every other adapter compiles the
  shader source byte for byte as before: the vulkan-nvidia frames do not
  move, and the 5090 does not pay the 10-17% of fps the analytic path cost it there
  (on the M2 it is faster: 156 → 178 fps oblique, 250 → 316 repo-wide).
- **What it moved, on Metal only** (against the pre-fix renders). 0 to
  35,598 px per frame, all at delta 1, except 73 px of the oblique frame at
  ≥ 16 (max 138). The 43-45 of those at ≥ 64 were traced to two
  hard thresholds the frame happens to cross, and the rest are attributed to
  the same two, untraced. Not a formula error: the
  analytic and hardware `fw` agree to the probe's resolution (±0.6%) at
  99.9995% of covered pixels.
  - Greeking's default hard cut (`em_px <= greek_onset_px`, 10 px): its
    isoline crosses the receding column at y ≈ 803, where `em_px` is
    10.006 under the hardware's finite difference and 9.994 under the
    analytic derivative at the pixel centre, so a pixel flips between the glyph and its full greek bar.
  - The depth-written fringe: a near fragment whose coverage is exactly 0
    is discarded and writes no depth, so whether the far ink behind it shows
    turns on that zero.

  Either threshold amplifies a 0.1% footprint change into a whole-ink step.
- **The witness.** `native/tests/oblique_repeat.rs` renders the pose 12
  frames in one process (`GLYPH_REPEAT_CHECK`), in every field mode, and
  requires every frame equal to frame 0. It is red on the hardware
  footprint on the M2 (mutation `footprint-selection-dropped`,
  `gpu = "metal-apple"`), and runs the unchanged shader everywhere else.
- **Adoption (2026-10-24).** The metal-apple set, pending since 2026-10-11
  (C33, step 2), was re-adopted with this change after Ivan looked at the
  frames. Against the pre-fix renders, every moved pixel is this one cause,
  by construction: the only change is the footprint source.
- **For `drift`.** metal-apple and vulkan-nvidia now differ by a footprint
  formula as well as a rasterizer. That is isolated delta-1 edge noise on
  every frame, and the greek isoline's few whole-ink pixels on this one.

**Golden equivalents: a second field, without a second set (2026-10-09).**
`build.toml [settings] golden_equivalents` lists argument lists under which
every golden view must render its baseline's exact bytes; the gate renders
each view again with each list appended and compares against the SAME PNG
(`PASS  text.png BYTE-EQUAL under <args>`). Its first entry was
`--field-mode derived`: the Derived field renders every golden frame
identically to Instanced on both sets (measured when it was added), so its
upload, storage, vertex-stage Y/Z and edit paths were covered with nothing new
to adopt. Before it, no golden rendered Derived at all, and a Derived edit
defect that emptied a frame (C19, below) was invisible. **Since 2026-10-11 the
plain frames ARE Derived** (the default), so that entry became
`--field-mode instanced`, holding the Instanced field to the same frames until
its crate was deleted (step 3, 2026-10-31). No equivalent is declared today.
A divergence under an equivalent with the plain frame equal is the VARIANT
breaking — never a reason to re-baseline.
`drift` compares the plain frames only.

**Exemptions.** An equivalent that legitimately differs on a frame can
exempt that view (`[[golden_view.exempt]]`, with its why): the frame is
still rendered and its distance printed as a NOTE with the pixel count, an
exempt frame that turns out byte-equal is flagged as a possibly stale
exemption, `validate` refuses an exemption naming no declared equivalent or
no why, and `cargo glyph gates` lists every exemption under pixel-ab — a
named blind spot, priced like the rest, never a quiet drop. None exists
today. (`--field-mode visible` was the second equivalent from 2026-10-10
until the Visible field was deleted on 2026-10-26; five syntax-painted
views were exempt from it until the syntax heuristic's retirement on
2026-10-11.)

**Which view covers what, because the answer is not uniform.** `repo-wide`
renders the default wrap mode (`back` — a wrap costs DEPTH); `repo-down` exists
to keep the non-default row-per-wrap geometry covered, and was added when the
default moved, because otherwise making one mode default silently retires pixel
coverage of the other. `repo-zoom` covers **neither** meaningfully: `alpha.rs`'s
longest line is 24 columns and never wraps in either mode, so that view is
pinning a camera angle, not a layout. `repo-back-oblique` (2026-09-07) is the
camera pitched down over `wide.txt` so its receding column converges up into
`long.md`'s pages: the only frame in which a glyph at one depth overlaps a
glyph at another, and therefore the only one that can see z-ORDER. It was
added when the glyph pass was found to test depth without writing it, so a
later-drawn file painted over a nearer one — and `repo-wide` had carried that
wrong picture in every baseline since `back` became the default, byte-equal
throughout, because a golden cannot tell a wrong picture from a right one.
The `depth-write-off` mutation proves the new frame reddens on that class.
`emoji` (2026-09-10) is the only frame that samples the colour-emoji sheet —
web-era slots re-pointed at it, appended slots, slots the font cannot draw,
and emoji-in-the-font-that-stay-text, all through `--render-file` (a
one-item repo load since 2026-10-11, the CPU text stager before) — so
it is the only frame that can see a cell placement, inset, flip or alpha
error, none of which any numeric gate can see because the layout is
untouched. `emoji-uv-flip` proves it reddens. Expect MORE cross-vendor drift
on it than on text: filtered sampling of a mipmapped sRGB texture is not
analytic coverage, and two rasterizers' filters need not agree to the bit.
The alpha contract those pixels rest on is stated once, in the shader header
of `glyph_field_derived.wgsl` (moved there from the Instanced shader,
`glyph_field.wgsl`, when that field was retired on 2026-10-31), so a
platform whose emoji edges differ while its text does not has a checklist.
`emoji-cluster` and `repo-cluster` (2026-09-20) pin the SEQUENCE PASS — one
frame per path: the former through `--render-file`, the latter through
`--load-repo` (the repo load end to end). Until 2026-10-11 the former was
the CPU text stager's own copy of the sequence pass; both frames run
HyperLayout's since, the one-file load and the five-file one. One line per
sequence class the trie resolves (families, flags, skin tones, keycaps, tag
flags) plus the fallbacks (unlisted chains stay pieces, ZWJ/VS16 zero-width);
the `cluster-static-zero-off` mutation proves they redden. The `emoji` view
pins LEADER mode by hand — its fixture is immutable, and the default flipped
to cluster on 2026-09-22, so its command carries `--cluster-mode leader`
explicitly and the pairing now reads one level up: the default gets its pixel
coverage from the unpinned repo views (g-pick-repo carries no sequences — the
flip moves no pixel there), and leader stays pinned here.
Known cost of the depth-write fix, measured: in the dense far region of
`repo-down`, ~1,400 of 1.6M pixels lose a little ink where coplanar quads
overlap and the later fragment's interpolated depth lands an ulp behind — the
price of a blended pass writing depth, accepted over draw-order visibility.

`repo-highlight` (2026-10-09) is the only frame through the highlight
sidecar (`--highlight`), the byte-range styling path the AST/LSP colouring
will arrive by: `alpha.rs` whole, six spans recoloured and every glyph no
span covers written back at the default colour (`style_file` repaints the
whole file, which is why the syntax paint its command asked for until
2026-10-11 never reached a pixel of it: byte-equal across the retirement).
It is the witness for C19 — Derived's
`write_placements` rewrote whole slots with the row and wrap zeroed, so every
edited glyph left the frame (`derived-placement-row-zeroed`) — under the
Derived equivalent until 2026-10-11, in the plain frame since. Its sidecar is
deliberately out of byte order, which found a second defect when the frame
was made: `style_file` walks runs as byte-ascending and the sidecar parser
never sorted, so an out-of-order span was silently skipped
(`sidecar-runs-unsorted`).

It is also less all-seeing than it looks. The page-extent origin seed was
renderer-affecting and every view stayed byte-equal, because the seed only binds
for an item with zero records and no fixture had an empty file. It can see that
class today only because `native/fixtures/g-pick-repo/empty.rs` was added for
it. **Do not tidy that file away.** Ask what else these frames cannot see —
`--wrap-mode back` on a repo whose files never wrap is the current example,
and a second, proven one: **the far-LOD backdrop tint never fires in any
golden view** — the cameras keep all five `g-pick-repo` files near enough that
no segment substitutes its backdrop quad, so the seg_tint lane is
pixel-invisible. Its byte-level fence lived in the cubecl-fork gate, retired
with CubeCL (2026-10-09), so that lane is currently watched by nothing.

### Retired 2026-09-30, re-gated 2026-10-09

`5e94de8` ("decouple CubeCL … and clean build.toml") removed seven gates and
26 mutations. Three served only the retired engine (engine-suites,
engine-check, and its Mojo halves). Four checked pure-Rust paths whose
instruments kept shipping and kept passing, run by nothing for nine days;
they came back as reference-port, repo-verify(-direct) and
cubecl-chain/-fork (the last two retired again on 2026-10-09 with the CubeCL
engine itself, repo-verify(-direct) on 2026-10-26: HyperLayout against
itself, which no mutation could make fail; their corpus, `native/fixtures/cubecl-fork/`, stays, read by
hyper-oracle), and the check that never existed — HyperLayout against
the oracle — arrived with them, red. In those nine days HyperLayout became the
only engine, and nothing compared it to anything but itself.

The lessons these gates taught stay true and are the pattern for any new one:
**a check must refuse to pass having compared nothing** (the reference fails
if nothing was in domain, STRICT refuses an unexercised bucket, the parity
script refuses a corpus of the wrong size), and a count that quietly drops is how a check goes
vacuous without going red — quote the volumes. And a gate that compares an
engine to itself is a determinism check: say so in its `blind_to`.

### What the whole battery cannot see

Worth holding in one place, because each check's blind spot is defensible alone
and the union is not:

- **Each glyph footprint is seen in pixels on one rasterizer only** (C35,
  2026-10-24). The analytic footprint (Apple TBDR) reaches pixels only on
  metal-apple, and the hardware one only on every other key. On the 5090
  the analytic form is held by its naga tests alone: it compiles, reads the
  viewport at FrameUniform's offset, and takes no hardware derivative.
  Determinism with hardware derivatives on a TBDR part other than Apple's
  (Mali, Adreno, PowerVR) has never been measured.

- **The device path past the emitter.** Since 2026-10-09 hyper-oracle runs
  the device Pass 2 (`layout_hyper/pass2_device.rs`) into host memory and
  holds it to the oracle; what happens to those bytes afterwards (the
  staging copy into VRAM, the buffer chunking, the Derived vertex stage's
  Y/Z) is seen by pixels alone.
- **The atlas trie's VALUES.** Every oracle comparison runs on the fixtures'
  synthetic tries; hyper-oracle runs both sides on the atlas trie, so a wrong
  advance in `codepoints.bin` moves both sides together.
- **Nothing executes the benches.** `tools/bench_hyper.py` and `resolve-bench` (crates/glyph-scene-graph) are run by hand; the latter at least holds its resolved world rows to the chain walk after each case.
- **`tools/preview_glyphs.py` and `repro_pick_oblique.py`** are manual tools,
  run by **zero** checks, so the oblique-pick repro is exercised by nothing in
  the battery. (`tools/verify_atlas.py` was on this list until 2026-10-11; it
  is the atlas-verify gate now. What the atlas's curves DRAW is still seen by
  pixel-ab alone.)
- **`--layout-mode library` renders in no golden view** (2026-10-10; a
  probe, `native/src/library.rs`). Its arithmetic is held to the JS
  scheme's numbers and its scene binding (group rows, page turns) by
  `library::tests`; its pixels, the page faces and the animation path past
  the group rows are seen by nothing. Candidate frames and the commands
  that made them are in `out/LIBRARY-LAYOUT-FINDINGS-2026-10-10.md`. Its
  bounding regions (E20, `glyph_scene/regions.rs`) are held to the tree
  cull's boxes, a brute-force pick and (read back from the device) their
  boxes carried through their directories' worlds by `regions::tests`,
  and seen in pixels only by `tests/library_regions.rs`'s one-region
  on/off comparison on `g-pick-repo`; their depth order against the glyph
  pass is seen by nothing.
- **Tab stops wider than one cell have no oracle** (2026-10-11). The JS
  oracle and the fixture corpus know only one-cell tabs, so a wide stop is
  held to this tree's own serial fold and its independent twin
  (`text::reference_layout`) and nothing recorded; `fold::TabWidth::tab_cells`
  is shared by every engine and every witness but that twin. No golden view
  lays a stop wider than one cell, so their pixels are `tests/tab_stops.rs`'s
  three-field agreement and nothing more.
- **The terminal wall (`native/src/wall/`) has eight golden views and no
  windowed gate** (golden views since 2026-12-03: `wall-split`, `wall-tile`,
  `wall-fullscreen`, `wall-mixed`, `wall-labels`, rendered offscreen by
  `--wall-golden` from fixed `native/fixtures/wall-replay/*.vt` through the
  real `wall.*` verbs, adopted on metal-apple and vulkan-nvidia; `wall-edges`,
  the graph's bundled edges and a message caught in flight, and `wall-clips`,
  a ribbon between two clips with its tie marks and a ghosted pinned clip,
  since 2026-12-04; `wall-chips`, an agent team's header with its members'
  open tasks as chips, one hovered, since 2026-12-05; adopted on metal-apple).
  They see the wall's chrome, layout and cells in those eight layouts only: nothing live
  (termd, input, resize timing, the window, egui panels) reaches them. Its crate unit tests
  (`term-cells`, `termd-client`, `glyph-vt`, `glyph-font`, `wall-core`,
  `wall-control`, `agent-feed`, `term-session`) and `native::wall::*` unit/GPU
  tests (including offscreen `WallRenderer` cell/shape/chrome renders and
  headless egui panel passes) run inside `cargo-test`, and `cargo-build`,
  `cargo-clippy`, `cargo-fmt`, `cargo-doc`, `cargo-check-no-ui` (every feature rung), and
  `orphans` check its code; `tools/wall-smoke.sh`,
  `tools/wall-smoke-text.sh`, `tools/vt-diff.sh`, `tools/wall-perf.sh`, and
  `tools/wall-bundle.sh` and `tools/wall-install.sh` run outside `build.toml`.
- **PROVENANCE.md's prose is generated but only partially validated.** The
  fixture count is READ FROM build.toml at generation time — the generator
  refuses to write an unverifiable number — but the rest of the prose is
  hand-written inside `tools/vendor-manifest.py` and nothing re-validates it;
  the vendor-hashes gate only ever compares hashes and re-derivations.

### Earning a green

A pass is a claim about a counterfactual, so test the counterfactual: break what
a check watches and confirm it reddens. From 2026-09 to 2026-11-24 that was
mechanical (`cargo glyph prove` and its declared mutations, retired: § The
tool); now it is done by hand, for the check you are adding or changing:
make the edit that should break it, run the gate, read that it went red for
the reason you meant, and put the edit back. A number in prose that describes
the tree is a number that rots; the tool prints the live one. Three times this repo shipped a check
that could not fail — a gate asserting on float noise, a ceiling constant no test
protected, and a fixture checksum comparing bytes guaranteed identical before the
command ran. Every one was caught by execution; not one by inspection.

And **a break that produced no failure proves nothing until you know it
landed.** "I broke it and nothing failed" and "I failed to break it" print
identically. Assert the edit applied, then read the result. Equally: a source
scan is worth exactly what its match set is worth — "no grep match" is not "does
not exist," which has produced a wrong conclusion here as recently as
2026-09-06. A measurement can be undone before it is read, too: `cargo run -p
glyph` re-serializes `Cargo.lock` before the runner hashes it, so a lockfile
perturbation "proves" nothing that way (2026-10-09) — run `target/release/glyph`.

There is a THIRD outcome, beyond "landed" and "failed to land": **landed in a
region nothing reads.** Measured 2026-09-06 — resolving an out-of-range
codepoint to a real trie block instead of the shared missing block left every
check green but one, because no fixture in the corpus carries an F5–F7 lead
byte; only `fixtures/overflow-leads.txt` reaches that branch. So a break
is judged by the CONSUMER it perturbs, not just the defect it stands for, and
"the gate stayed green" is a claim about the corpus until you have shown the
broken line is on a path the corpus walks.

A cross-form comparison is blind to a fault inside a function both forms
share. Measured 2026-09-06: the wrap rule counting the terminating newline's
own row (`phantom-row`) reddened the oracle-backed fixture comparison and left
the serial-fold-versus-scan comparison green, because both forms call
`rows_for_line`. Only the oracle can see a shared defect.

## Fences — generated, vendored, or immutable

| Path | Status | Why it is fenced |
|---|---|---|
| `assets/atlas/{curves,glyphmap,glyphs,codepoints}.bin` | generated | `tools/export-atlas.mjs` from `tools/vendor/ref` AND `emoji-sheet.bin` (the emoji slots after the web's 4,431); hand-edits are reverted by the next rebuild-and-compare |
| `assets/atlas/emoji-sheet.bin` | generated | `tools/gen_emoji_sheet.py` from the vendored Noto Color Emoji; regenerate it BEFORE the atlas bins, which read it |
| `assets/atlas/cluster-classes.bin` | generated | `tools/gen_cluster_table.py` from the vendored UCD — the class table every cluster-mode implementation reads; regenerate BEFORE the atlas bins, which carry it verbatim |
| `native/fixtures/emoji-corpus-{small,large}.txt` | generated | `tools/gen_emoji_corpus.py` from `codepoints.bin`'s v2 sequence section — the cluster demo corpus; a demo asset, not a golden input |
| `engine/glyph_schema.mjs` | generated | `tools/gen_schema.py` from `schema/glyph-identity.json`; the fixture generators read it, so editing the schema invalidates the corpus |
| `tools/vendor/` | vendored, hash-pinned | `vendor-manifest.py --check`; upstream drift is information, not failure |
| `schema/glyph-identity.json` | vendored verbatim | drift means an upstream refresh, not a local edit |
| `native/src/shaders/*.wgsl`, `crates/*/shaders/*.wgsl` | fenced | the glyph shader's Apple TBDR form is DERIVED from it by anchored substitution (`crates/glyph-field/src/footprint.rs`, C35): an edit to an anchor line panics at pipeline build on Metal and fails the Derived crate's wgsl tests everywhere. The naga tests (`native/tests/wgsl.rs`, and each field-mode crate's own `tests/wgsl.rs`) pin the shader *set* — that it compiles and exists, not what it draws. The only thing that sees a pixel change is the golden-view A/B, whose blind spots are above. That gap is why edits here need their own re-baselined change rather than an ordinary commit. (`glyph_field.wgsl`, the Instanced shader, went with that field on 2026-10-31; its emoji alpha contract moved into `glyph_field_derived.wgsl`'s header, a comment-only edit the goldens prove) |
| `native/fixtures/baseline-view.txt` | IMMUTABLE | it is the input to `text.png`; editing it re-baselines that check silently |
| `native/fixtures/emoji-view.txt` | IMMUTABLE | the input to `emoji.png`, one line per class of bitmap slot the trie carries; same reason |
| `native/fixtures/g-pick-repo/empty.rs` | IMMUTABLE, zero bytes | the only input that reaches the page-extent origin seed; deleting it removes a check's ability to see its subject without removing the check |
| `native/fixtures/chunk-cut.txt` | IMMUTABLE | hyper-oracle's only input built for the intra-line chunk-cut classes (C15): a sequence across each 64 KiB cut target, non-ASCII advances before each cut, a continuation wider than every ASCII row past the first page. Its cut positions are planned against the 64 KiB threshold and the cut rule, so changing either (or the file) can move a target off its sequence and silently weaken the gate — re-check by hand that each cut still lands where hyper-oracle needs it |
| `native/fixtures/highlight-alpha.tsv` | IMMUTABLE | the input to `repo-highlight.png`; DELIBERATELY out of byte order (the `1` span after the string span) — sorting it removes the frame's only witness for `sidecar-runs-unsorted` |
| `native/fixtures/chunk-cut-paint.txt` | IMMUTABLE | built as hyper-oracle's paint-tier input (C17; the tier was retired with the syntax heuristic on 2026-10-11, and the file's own header still says paint-tier): a `return` across every intra-line cut, one pure-ASCII cut line and one not. Still read as an intra-line-cut input by hyper-oracle's layout tiers, `windowed_emission_matches_unwindowed` (several chunks of one item: the witness `windowed-chunk-order-reversed` names); editing it moves its cuts and the gate's quoted volumes |
| `native/fixtures/tab-stops/` | IMMUTABLE | the tab-stop runs' corpus (hyper-oracle at `--tab-width` 4 and 8) and `tests/tab_stops.rs`'s frame (2026-10-11): tabs at a line's start, after non-ASCII and double-width glyphs, back to back, in wrapped rows and around a keycap (the strict run's ASCII-led head), and `long-line.txt`, a long tabbed line (built to put tabs on both sides of the deleted Visible field's segment seeds) |
| `native/fixtures/cubecl-fork/` | IMMUTABLE | named for the retired CubeCL fork check, now read by hyper-oracle (both runs) — the only committed input exercising paginate's m >= 3 / segment >= 3 classes, the cluster classes at wrap/page boundaries, and the empty-item placement class (`clusters.txt` + `empty.txt`). Editing it hollows hyper-oracle's coverage of those classes silently |
| `out/tooling-ab/baseline/<key>/` | tracked pixel oracle, one set per rasterizer; **golden** in build.toml | changes only on purpose, with a note saying why; the runner refuses to regenerate it. A new host adopts its own set by hand (the gate prints how); it never edits another's |

Hand-editing a generated file buys a failure on the next run. Regenerate instead
(`python3 tools/gen_schema.py`,
`node tools/export-atlas.mjs`; `pixi run gen-schema` is the first).

**Which language a thing is written in is a correctness decision, not taste.**
Code that produces or checks an ANSWER stays in its own language, deliberately:
`tools/g_pick_oracle.py` computes a fold independently and adjudicates the Rust
against it, and the vendored JS produces the corpus's expected values. Port
either to Rust and it becomes a second Rust implementation that can share a
fault with the thing it validates — the check would stay green and stop meaning
anything. Machinery that merely RUNS things has no such claim on its language:
the mutation harness edits a file, runs a check and matches a string, so it
moved from Python into `glyph` without argument. Ask which one you are holding
before you rewrite it.

**The JS repo this engine was ported from (glyph3d-js) is read-only history.** It is
the JS oracle this engine was ported from, now retired: `tools/vendor/ref` and
`engine/fixtures/inputs/` are revision-pinned snapshots of it, and the two have
deliberately forked. Edits there are invisible to every check here, so they
cannot be verified and cannot be trusted.

Dependency pins (wgpu 30, winit 0.30, glam 0.33, egui 0.36):
no bump without its own pass. The past bumps were done as multi-part
work and their reports (`out/history/STAGE_H_REPORT.md`, `STAGE_I_REPORT.md`) are worth
reading — but they agree on less than they look like they do, each having
reinvented its own structure, so take the invariant and not the format: **one
dependency per commit, the full battery green before each commit lands** (not
after, in bulk), the resolved version checked against the published manifest
rather than against a plan, a call-site sweep, and the golden views `cmp`'d into a
named scratch dir. Record what moved and why.

## Vocabulary — and which numbers are alive

Three numbering schemes exist in this tree and two of them are dead. This is the
single most common way to misread the repo, so:

- **Lettered stages (A–L)** are **history, not structure.** `out/history/STAGE_*_REPORT.md`
  are records of landed work and keep their names on purpose. There has never
  been a canonical index, and there cannot be one now: some letters have no
  report and survive only as retrospective mentions inside later ones. The
  convention is **retired** — see "Where work lands". Outside `out/`, a stage
  letter is archaeology. When you touch a comment carrying one, prefer the
  substance ("since the layout seam", "since the carrier split") over the letter.
- **`Stage 0`–`4` is ambiguous and binds to two different lists.** The live one is
  the reference port: 0 = fixture parity, 1 = trie, 2 = fold, 3 = scan,
  4 = bake (3 and 4 deleted 2026-10-26) — the `--fixture-*` instruments carry
  those names, and the
  `port: stage N` commits record them. The dead one numbered the layout-seam
  work. Some source comments still reference the dead scheme unqualified.
  Name the thing, not the number.
- **Check numbers (0–9, 1b, 8b)** were positions in one shell script and were
  renumbered twice before the gates got names (2026-09-06). The live
  identifiers are the `[[gate]] name =` strings in `build.toml`
  (manifest … pixel-ab); `cargo glyph gates` lists them. Old reports and
  comments still use the numbers — map by name.

## Where work lands

One logical change per commit, with what you ran in the message. Proof PNGs cited
by a report are committed; scratch renders are not. The battery writes to
`out/tooling-ab/sweep/` (untracked).

**The lettered-stage report convention is retired.** It ran C through L and
stopped on 2026-09-03. What stopped is the `out/history/STAGE_<LETTER>_REPORT.md`
artifact and its template; the word "stage" is still in use for the reference
port's live numbering. Do not start a new letter; `out/history/STAGE_*.md` stays as
history.

The 2026-09 integration notes (`out/history/integration/notes/`; Rerun, egui
and ECS research, and the stage H/K/L handoffs) are history: where one tells
you to file a stage report or calls a stage "PLANNED", that stage executed and
this file supersedes it. (The vendored egui source they studied was removed on
2026-10-10; the egui that compiles always came from crates.io.)

Multi-part work that moves the pixel baseline or a dependency still deserves a
written note in `out/` saying what changed and what you ran; it just is not a
"stage" any more and does not need that template.

## Read next

- `native/AGENTS.md` — Rust crate rules, module contracts, debug env vars.
- `native/src/*.rs` module headers — the real per-module contracts.
- `assets/atlas/FORMAT.md`; `schema/glyph-identity.json` when touching layout.
- `out/history/TOOLING-PLAN.md` — why the tool is shaped the way it is (2026-09; history).

`out/*_REPORT.md` are **records, not current state**, and some state facts that
later stopped being true. Read them for why something was done, not for how
things are.
