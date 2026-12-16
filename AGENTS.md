# AGENTS.md — glyph3d-native (root)

Orientation for anyone, human or agent, working in this tree. The renderer's
output is the contract: **every refactor must be provably output-neutral**,
proven by running the checks, not by argument.

**Keep this file under 24,000 bytes** (`wc -c AGENTS.md`). Some agents read only
the first ~24 KB of a rules file and drop the rest without saying so (measured
2026-12-05). What a builder needs comes first. Reference material lives in
`docs/agents/` (§ Reference, at the end), opened when the work touches it. Add
detail there, not here.

**This file and `docs/agents/` are canonical for anything repo-wide**: what the
checks do, what is fenced, what the vocabulary means. `native/AGENTS.md` is
canonical for the Rust crate (style, module contracts, the wall's seams), and the
module headers in `native/src` for pipeline internals. When they disagree about a
repo-wide fact, this side wins and the other is stale. Say so in your commit rather
than patching a correction on top of the stale text, which is how this file rotted
twice. `cargo glyph gates` is the live list of checks; `build.toml` declares them.

## Working in this tree: the essentials

**A worktree of your own.** Every check reads the WORKING TREE, not HEAD, so
another thread's uncommitted edits fail your checks and tell you nothing about your
change. Work in `.claude/worktrees/<name>` on a branch of your own
(`git worktree add .claude/worktrees/<name> -b <branch> main`). Each worktree builds
into its own `<worktree>/target`; don't set `CARGO_TARGET_DIR`. `cargo glyph`
tests `<checkout>/target` (renderer, stamps, scratch) and refuses to run when
`CARGO_TARGET_DIR` names anything else, and one shared by concurrent worktrees
has produced false failures (E0460 on `glyph-font`). Seed a new worktree's
`target/` from a warm one with a copy-on-write clone (`cp -c -R` on macOS,
`cp --reflink` on Linux), then `touch` the worktree's tracked files: a unit
cargo finds fresh keeps the paths it was built with (`env!("CARGO_MANIFEST_DIR")`
and friends), so a test would read the other checkout's files.

**Seeded worktrees (several builders on one host).** `tools/wt-start.sh NAME`
(NAME: 4 of `[a-z0-9]`) makes `../<repo>-NAME` on branch `wt/NAME` with a warm
`target/` cloned from the seed checkout `../<repo>-seed`, which it refreshes first
whenever the seed lags `origin/main`. It handles every trap above; `tools/wt-clean.sh
NAME` removes it. Run GPU-using suites through `tools/gpu-run.sh` (one at a time).
Details: `docs/agents/build-and-tools.md` § Seeded worktrees.

**Exploring is cheap; landing is the gate.** Your branch, your worktree and a
live wall you point at your tree are yours to change freely: iterate however
suits the work, show early cuts, throw them away. Nothing reaches `main` or the
people using it except through landing, and that is where the bar is:

- **The landing check** is `glyph3d-rs-check`: fmt, clippy `-D warnings`,
  `cargo nextest run --workspace`, `cargo test --workspace --doc`, and a clean tree
  afterwards. The lead runs it once per batch landing, on the integration branch's tip,
  after the batch's one review (`agent run --task <id> --dir <checkout> glyph3d-rs-check`).
  After landing, the landing lead runs `cargo glyph floor --raise` once on main and commits
  the raised `test_floor`. Live walls relaunch once per landed batch, not per task.
- **What that check can't see**, so it's worth running yourself before you call
  work done: `cargo glyph gate cargo-doc` (rustdoc warnings) and
  `cargo glyph gate cargo-check-no-ui` (the `--no-default-features` builds);
  and for anything that can move a pixel (layout, shaders, the atlas, fonts the
  renderer draws, the wall's canvas: `chrome.rs`, `describe.rs`, `WallRenderer`,
  `wall_*.wgsl`) `cargo glyph test render`, which holds the golden views. egui
  panels reach no golden view; the wall smokes (`tools/wall-smoke*.sh`) are their
  live check. Work outside the wall lands on a full `cargo glyph test`. A golden
  baseline changes only on purpose, with a note (`docs/agents/checks.md`, pixel-ab).
- `build.toml [settings] test_floor` is a ratchet the `cargo-test` gate holds
  (nextest can't count against it). It is main's: leave it alone on a branch (two branches
  raising it conflicted on every pair of landings); the landing lead raises it after landing.
- Targeted runs while iterating: `cargo nextest run -p <crate> <filter>` (debug,
  so debug assertions fire as they will in the landing check).
- A performance change comes with a before/after number; a worry without one is
  a note, not a reason to restructure.

**What reviews here have most often found**, as a reference rather than a
checklist: byte offsets that aren't char or grapheme boundaries; state left behind
by a blur, close, retry or reopen; subprocess waits without a timeout, process
groups and signals, pipes that fill or close; what crosses a trust boundary (other
hosts, users, agents; environment leaking into a child); tests that pass whatever
the code does, or that race on time (§ Earning a green).

**OS and subprocess work starts with a probe.** Before building on an OS API
(process groups, `proc_*` on macOS, signals, ptys), write a five-line probe on
the target OS and read what it really returns. A misread `proc_listpgrppids`
cost several review rounds.

**Terminals and the live wall.**
- Tests and smoke scripts that spawn, resize or kill terminals run their own
  daemon in a short private `G3D_TERMD_DIR` under `/tmp`. Unix socket paths cap
  at ~100 bytes on macOS, so `$TMPDIR` overflows. Stop the exact PIDs you
  started, never `pkill` by command line.
- Reading or driving the live wall and its namespaces (`wallctl …`,
  `g3d --ns rs-wall capture …`) is allowed. Ending terminals or namespaces that
  someone is using is not yours to do without asking.
- `tools/wall-mode.sh live|compiled|finish [--ns NAME]` switches a wall between
  live editing under makepad's relax JIT and a compiled build. Under `live`,
  edits saved in that tree patch into the running wall; an edit relax can't patch
  (a changed closure or signature, startup code) is "held for a restart". The
  new wall takes the namespace over with its terminals and layout once it has
  booted (`GLYPH_WALL_TAKEOVER=1`, set by the script). `GLYPH_WALL_SHADER_DIR`
  reloads the wall's WGSL live; every wall variable is in
  `docs/agents/native-env-vars.md`.
- `g3d-termd` and `g3d` come from their own repository, g3d-termd, not from this
  tree or glyph3d-js; `tools/wall-install.sh` installs the wall, not termd.

**Commits.** One logical change per commit, with what you ran in the message
(§ Where work lands). No machine host names or home-directory paths in tracked
files: use neutral names in fixtures, docs and commits.

**The tool** (`cargo glyph`, `docs/agents/build-and-tools.md`): `cargo glyph
build`, `test` (everything), `test --inner` (all but the merge tier), `test rust
| render | corpus` (a scope), `test --frozen` (assert currency instead of
building), `run [args]` (a bare run opens the wall). Use it rather than the
pieces for the battery: the ordering between them is what it holds. It works in
nested worktrees; keep the alias in `.cargo/config.toml` an array.

**Reading and editing code**, in order of preference: rust-analyzer (the LSP;
about 30 s to index cold), `pixi run outline <file.rs>`, ast-grep for syntactic
sweeps (it doesn't see inside macros), `rg` for prose, TOML and WGSL, `naga` for a
quick shader check. Details: `docs/agents/build-and-tools.md` § Tools.

## Layout

The full map, with each crate's history and contracts, is
`docs/agents/layout.md`. In short:

- `native/`: the renderer and layout engine binary, `glyph3d-native`
  (`HyperLayout`, the Slug renderer). Features: `wgpu` (renderer), `windowed`
  (winit), `egui-ui`, `launcher`, all default. `--no-default-features` is the
  engine's host side alone (no wgpu, winit or egui). A bare run, or `--wall`,
  opens **the terminal wall** (`native/src/wall/`); `--launcher` opens the TUI
  launcher. The wall's seams are in `native/AGENTS.md`.
- `glyph/`: the build and verify tool behind `cargo glyph` (the gate runner).
- `crates/`, with what each must NOT depend on (these lines are contracts):
  - `glyph-field` (the mode-neutral field contract) and `glyph-field-derived`
    (the Derived mode, the one mode since 2026-10-31).
  - `glyph-scene-graph`: the transform tree.
  - `glyph-text`: fold, trie, atlas, float tables, text metrics, asset paths.
    No scene, layout, window or egui; wgpu only behind its `wgpu` feature.
  - `glyph-config`: the settings schema, `config/defaults.toml` and
    `settings()`. `glyph-text` only (wgpu behind a feature).
  - `glyph-gpu`: `GpuContext`, the memory budget, `create_depth`, the test
    device. No scene, layout, window or egui; bare without its `wgpu` feature.
  - `glyph-scene-data`: the engine's plain records (`GlyphInstance`, `GroupRow`,
    `FrameUniform`, `Params`, `BlockCull`/`SegCull`, `SegTintAccum`,
    `MeshInstance`/`FaceSpec`/`face_instance`, pick records, `Verb`/`parse_verb`,
    `FrameData`, `layout_types`, `views`, `seam`). `glyph-text`, `glyph-config`,
    `glyph-field` and `glyph-scene-graph` only: no wgpu, winit, egui, clap,
    scene, layout engine, repo, library or agents.
  - `glyph-layout`: `HyperLayout` (`layout_hyper`), `LayoutEngine` dispatch,
    `repo` walk/params/cull-blocks/rederive/prefetch/tiling, `hyper_oracle`,
    and `fixture`. No wgpu, winit, egui, scene, library, `layout_stack` or
    agents; `clap` behind its optional `clap` feature.
  - `glyph-library`: the 3D library layout scheme (`book`, `plan`, `runtime`,
    `seated_rows`). `glyph-scene-data`, `glyph-config` (bare) and
    `glyph-scene-graph` only: no wgpu, winit, egui, clap, bevy, scene, layout
    engine, repo, spatial_scene or agents.
  - `agent-scene`: Agent Carrel & 3D spatial scene (`revision`, `spatial_scene`, `agent_transcript` events/types and `AgentCli`); no wgpu, winit, egui, clap, layout, library, scene, cli or wall.
  - `glyph-engine`: the glyph engine (`glyph_scene`, `scene`, `layout_stack`, `repo`, `relayout`, `text_scene`, `staging`, `ops`, `build_scene*`, `offscreen` under `wgpu`); no cli, launch_config, winit, egui or wall.
  - `definition-engine`: the definition engine's UI-free core and its `defn` CLI.
  - `term-cells`: plain-data `Screen`, `Cell`, `Cursor`, `Modes`. Zero
    dependencies: no emulator, socket, window or GPU.
  - `termd-client`: the Unix-socket client for `g3d-termd` (`g3d-wire`,
    `local-sock`, serde): no emulator, window, GPU or async runtime.
  - `glyph-vt`: the passive terminal viewer (vendored from Makepad's port of
    Ghostty's VT core; `crates/glyph-vt/NOTICE`). `term-cells` only.
  - `glyph-font`: font loading, Slug curves, cell sprites, clusters, the emoji
    index, `FontAtlas`. No wgpu, no window.
  - `wall-core`: the wall's pure model and rules (`Wall`, groups, splits,
    `CommandRouter` with the `wall.*` and `terminal.*` verbs, `WallConfig`,
    graph, bundling, clips, teams, the store, and `views`: the shell as UI-kit
    views). `term-cells`, `ui-kit` and serde only: no window, GPU or socket.
  - `wall-control`: the control socket and `wallctl`. No window, GPU, emulator
    or `termd-client`.
  - `wall-history`: the wall's in-memory layout history (undo, redo). Depends
    on `wall-core` alone.
  - `term-session`: per-terminal `Vt` worker threads, `CELLS` consumer,
    app-agnostic connection state (`conn`), and coalescer (`local-sock`,
    `termd-client`, `glyph-vt`, `term-cells`). No winit, wgpu, or `wall-*`.
  - `wall-render`: the wall's render set (`camera`, `cell`, `chrome`,
    `describe`, `glyph_assets`, `glyphs`, `golden`, `labels`, `locate`,
    `metrics`, `paper`, `replay`, `shapes`, `startup`, `style`,
    `test_pattern`, `renderer/`) and `wall_{cells,paper,shapes}.wgsl`. No winit, egui, engine,
    agents or panels; wgpu only behind its `wgpu` feature.
  - `wall-agents`: the wall's rmuxai integration, a plain client of the bus's
    `control.sock` and `stream.sock` (`WallAgents`, its feed worker, fleet
    projections, verbs, focus and transcript follow; `fake_bus` for tests).
    rmuxai's `agent-wire` and `agent-manager-core`, `fleet-client`, `wall-core`,
    `term-session`, `termd-client`: no window, GPU, egui, engine, async runtime
    or `agent` subprocess. Its egui panel bridge is `wall-app`'s; the
    launch-config options stay in `native/src/wall/agents/`.
  - `ui-kit`: the wall's UI as plain data (theme tokens from `[wall.theme]`;
    list, detail, activity-bar, status-bar, toast and modal primitives whose
    clicks are wall verbs), drawn by a backend (`wall-ui`'s `kit`). serde only.
  - `wall-ui`: the wall's egui layer (`ui`: `WallUi`, the `F1` HUD and the
    composite pass with `wall_ui_composite.wgsl`; `panels/`; `mount`). Built
    only under native's `egui-ui`. No shell (`app`, `window`, `script`, keys,
    sessions), no engine, no `wall-agents`.
  - `wall-app`: the wall's shell (`app/`: `App` and the winit event loop;
    `window/`, `script/`, `keys`, `session`, `perf`, `latency`, `run_mode`,
    `wake`; `agents_panel` under its `egui-ui` feature).
    Built under native's `windowed`, with `wall-ui` and egui only under
    `egui-ui`. No engine and no launch config: `main.rs` hands it the agent
    options' builder (`WallOptions::agent_options`).
  - `glyph-wm`: pure-data 3D-by-default window manager (`WmState`, `StripLayout`,
    outputs, workspaces, 3D slabs + `ClipBox`, layer surfaces, ray-hit). `glam`
    and serde only: no GPU, window, egui, sockets, terminals or agents.
  - `glyph-port`: versioned `SurfacePort` and JSON-lines `ControlPort` protocol
    contracts, SHM `FrameRing`, the `remote` stream codec and the `stagectl`
    binary (`glyph-wm`, `local-sock`, `term-cells`, `glam`, `memmap2`, serde,
    `serde_json`, `libc` only). No GPU/window/egui/agents.
  - `glyph-ui`: native zero-`egui` GPU UI toolkit (box/flex layout, deep-merge
    theme tokens, SDF/Slug draw IR, chrome builders, `plugin_wire` validation,
    declarative `UiTemplate` + `ProbeRule`). `glam`, `serde`, `serde_json` only;
    no GPU, winit, `ui-kit`, or egui.
  - `glyph-plugin-abi`: zero-dep C-ABI + unified `ByteSlicePlugin` contract
    shared by Tier-2 `cdylib` and future Tier-3 WASM plugins.
  - `glyph-ui-live`: opt-in dev-only leaf `cdylib` wrapping `glyph-ui` chrome
    builders behind `glyph-plugin-abi` (outside `glyph3d-native`'s dep tree).
  - `glyph-compose`: multi-output 3D `wgpu` compositor (ortho/perspective camera,
    oriented `ClipBox`, Slug cells, `expect_px` quads, depth-isolated HUD pass;
    `wgpu` behind its `wgpu` feature). No winit, egui, termd or agents.
  - `glyph-wayland`: pure-Rust nested Linux Wayland compositor server and XKB v1
    keymap generator (`WaylandHost`, zero `libwayland`/`libxkbcommon`, std only;
    non-Linux stub). Sits strictly behind `glyph-port` in `glyph-host`.
  - `glyph-host`: thin cross-platform `winit` + `wgpu` display host (`glyph3d-stage`,
    `ScreenSet`, live `g3d-termd` terminal, `glyph-engine` 3D Repo, nested
    Wayland, SHM `FrameRing` and remote providers, Unix-socket `ControlServer`,
    native `glyph-ui` command palette). Under `windowed`; zero egui. The Stage
    crates, invariants, control plane and deferrals: `docs/stage.md`.
  - `local-sock`: hardened local Unix-socket and OS filesystem watch primitives
    (peer UID, private dirs, locks, guarded bind/unlink, self-pipes, EMFILE-safe
    accept, and `inotify`/`kqueue` `fs_watch`). `libc` only: no domain types,
    serialization or async runtime.
  - `fleet-client`: the one client of the bus's `control.sock` (`ControlClient`,
    `fake_bus` under `test-support`), shared by `wall-agents` and `glyph-host`.
    `agent-wire`, `local-sock`: no terminal/VT, window, GPU or egui deps.
- `tools/`: check scripts, generators, neutral Stage installer
  (`stage-install.sh`), and the legacy wall scripts (`wall-smoke*.sh`,
  `wall-relax.sh`, `wall-mode.sh`, `wall-perf.sh`, `wall-latency.sh`,
  `vt-diff.sh`, `wall-bundle.sh`, `wall-install.sh`).
- `engine/`: the conformance corpus recorded from the JS oracle.
- `assets/atlas/`: prebaked glyph geometry (`FORMAT.md`). `schema/`: the layout
  source of truth (vendored, hash-pinned). `config/defaults.toml`: every named,
  tunable value, compiled in.
- `.agents/`: house rules (`rules/rust-engineering.md`) and skills (the testing
  skill, the definition engine's). `.claude/skills/` links into them.
- `out/`: the live board, design records still cited by code, plans, proof PNGs,
  and `tooling-ab/baseline/` (the pixel oracle). `out/history/`: dated reports,
  records, not current state.
- `research/`: surveys. `experiments/`: its own workspace, outside every gate.
- `pixi.toml`: the one tool declaration (fontTools, ast-grep, difftastic,
  nextest, samply; `pixi run setup` for the cargo-only tools). Rust and
  rust-analyzer are per host.

## Rules that hold everywhere

- **Fences.** Generated files (`assets/atlas/*.bin`, `engine/glyph_schema.mjs`,
  the emoji corpora) are regenerated, never hand-edited. Vendored files
  (`tools/vendor/`, `schema/glyph-identity.json`) don't take local edits. The
  WGSL shaders are fenced: the Apple form is derived from them by anchored
  substitution, and only the golden A/B sees what they draw. Several fixtures
  are IMMUTABLE, being the only input to a check, and the pixel baselines in
  `out/tooling-ab/baseline/` change only on purpose. The table, with why each
  fence exists: `docs/agents/fences-and-vocabulary.md`.
- **Dependency pins** (wgpu 30, winit 0.30, glam 0.33, egui 0.36): no bump
  without its own pass, one dependency per commit, the full battery green before
  each lands.
- **A checker stays in its own language.** Code that produces or checks an
  answer (the Python pick oracle, the vendored JS corpus) is not ported to Rust,
  or it can share a fault with what it checks.
- **glyph3d-js is read-only history**, the JS oracle this engine was ported
  from. Edits there are invisible to every check here.
- **Names, not numbers.** Lettered stages (A–L) and numbered checks are history;
  `Stage 0`–`4` binds to two lists. Name the thing, and date it
  (`C28, 2026-10-10`). `docs/agents/fences-and-vocabulary.md` § Vocabulary.

## Earning a green

A pass is a claim about a counterfactual, so test the counterfactual: make the
edit that should break what a check watches, run it, read that it went red for the
reason you meant, and put the edit back. Three times this repo shipped a check that
could not fail; every one was caught by execution, not inspection.

- A break that produced no failure proves nothing until you know it landed:
  "I broke it and nothing failed" and "I failed to break it" print identically.
- It can land in a region nothing reads: a branch no fixture reaches stays
  green. Judge a break by the consumer it perturbs.
- A comparison between two forms is blind to a fault in a function both share;
  only an independent oracle sees it.
- "No grep match" is not "does not exist". A search is worth exactly its match
  set.
- A count that quietly drops is how a check goes vacuous without going red:
  quote the volumes, and make a check refuse to pass having compared nothing.

The full section, with each check's blind spots and the union of them:
`docs/agents/checks.md`.

## Where work lands

One logical change per commit, with what you ran in the message. Proof PNGs cited
by a report are committed; scratch renders are not. The battery writes to
`out/tooling-ab/sweep/` (untracked).

Multi-part work that moves the pixel baseline or a dependency deserves a written
note in `out/` saying what changed and what you ran. Lettered stage reports and
the 2026-09 integration notes are history (`out/history/`): don't start a new
letter, and where one calls a stage "PLANNED", it executed.

## Reference

Open these when the work touches them. Section names cited around the tree
(§ Layout, § Build, § The tool, § Tools, § What the checks actually do,
§ Earning a green, § Fences, § Vocabulary) are in them.

- `docs/agents/layout.md`: § Layout in full, every crate and directory with its
  history and contracts, the control socket and scratch daemons, the wall tools.
- `docs/agents/build-and-tools.md`: § Build (performance figures, build
  profiles, `build.toml`), § The tool (scopes, parallel gates, kept evidence,
  process bounds, tiers, `--frozen`, `--relax`, retired mutation testing),
  § Tools (pixi, the LSP, ast-grep, ssr, naga, difft).
- `docs/agents/checks.md`: § What the checks actually do, every gate with
  what it compares and **what it cannot see**; what the whole battery cannot
  see (the wall's golden views among it); § Earning a green in full.
- `docs/agents/fences-and-vocabulary.md`: the fence table, the language rule,
  dependency pins, the three numbering schemes.
- `native/AGENTS.md`: the Rust crate's rules, the determinism chain, the wall's
  seams. Its reference parts: `docs/agents/native-layout-seam.md`,
  `native-hardware.md`, `native-env-vars.md`.
- `native/src/*.rs` module headers: the real per-module contracts.
- `assets/atlas/FORMAT.md`; `schema/glyph-identity.json` when touching layout.
- `out/history/TOOLING-PLAN.md`: why the tool is shaped the way it is (history).

`out/*_REPORT.md` are **records, not current state**, and some state facts that
later stopped being true. Read them for why something was done, not for how
things are.
