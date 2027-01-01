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
canonical for the Rust crate (style, module contracts), and the module headers
in `native/src` for pipeline internals. When they disagree about a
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

**Seeded worktrees (several builders on one host).** `cargo glyph wt start NAME`
(NAME: 4 of `[a-z0-9]`) makes `../<repo>-NAME` on branch `wt/NAME` with a warm
`target/` cloned from the seed checkout `../<repo>-seed`, which it refreshes first
whenever the seed lags `origin/main` or `rustc` drifted via `cargo glyph wt seed-refresh`
(auto-cleans on `rustc` drift via `.seed-rustc` or over `--max-gib`, default 32 GiB,
strips `incremental/` unless `--keep-incremental`, serializes against clones via
`.git/glyph-seed.lock`; `--clean` forces a wipe). It handles every
trap above; `cargo glyph wt clean NAME` removes it. Run GPU-using suites through
`cargo glyph gpu-run CMD` (one at a time).
Details: `docs/agents/build-and-tools.md` § Seeded worktrees.

**Exploring is cheap; landing is the gate.** Your branch and your worktree are
yours to change freely: iterate however suits the work, show early cuts, throw
them away. Nothing reaches `main` or the people using it except through landing,
and that is where the bar is:

- **The landing check** is `glyph3d-rs-check`: fmt, clippy `-D warnings`,
  `cargo nextest run --workspace`, `cargo test --workspace --doc`, and a clean tree
  afterwards. The lead runs it once per batch landing, on the integration branch's tip,
  after the batch's one review (`agent run --task <id> --dir <checkout> glyph3d-rs-check`).
  After landing, the landing lead runs `cargo glyph floor --raise` once on main and commits
  the raised `test_floor`.
- **What that check can't see**, so it's worth running yourself before you call
  work done: `cargo glyph gate cargo-doc` (rustdoc warnings) and
  `cargo glyph gate cargo-check-no-ui` (the `--no-default-features` builds);
  and for anything that can move a pixel (layout, shaders, the atlas, fonts the
  renderer draws) `cargo glyph test render`, which holds the golden views. egui
  panels reach no golden view. A golden baseline changes only on purpose, with a
  note (`docs/agents/checks.md`, pixel-ab).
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

**Terminals.**
- Tests and smoke scripts that spawn, resize or kill terminals run their own
  daemon in a short private `G3D_TERMD_DIR` under `/tmp`. Unix socket paths cap
  at ~100 bytes on macOS, so `$TMPDIR` overflows. Stop the exact PIDs you
  started, never `pkill` by command line.
- Reading live namespaces (`g3d --ns NAME capture …`) is allowed. Ending
  terminals or namespaces that someone is using is not yours to do without asking.
- `g3d-termd` and `g3d` come from their own repository, g3d-termd, not from this
  tree or glyph3d-js.
- **Upstream pins per batch:** pin `rmuxai` and `g3d-termd` (`g3d-wire`,
  `agent-wire`, `agent-manager-core`) once per upstream batch tip in
  `Cargo.toml`. While an upstream batch is open, use a path patch in untracked
  `.cargo/host.toml` instead of re-pinning per piece.

**Commits.** One logical change per commit, with what you ran in the message
(§ Where work lands). No machine host names or home-directory paths in tracked
files: use neutral names in fixtures, docs and commits.

**The tool** (`cargo glyph`, `docs/agents/build-and-tools.md`): `cargo glyph
build`, `check` (unified Rust verification: `fmt`, `clippy`, `doc-refs`,
`nextest` + `doctest` vs `test_floor`, `cargo-doc`, `cargo-check-no-ui`,
`orphans`, `clean-tree`), `test` (everything), `test --inner` (all but the merge
tier), `test rust | render | corpus` (a scope), `test --frozen` (assert currency
instead of building), `floor --raise` / `floor --set <N> --reason ...`, `run
[args]` (name a scene; a bare run prints help). Use it rather than the pieces
for the battery: the ordering between them is what it holds. It works in nested
worktrees; keep the alias in `.cargo/config.toml` an array.

**Reading and editing code**, in order of preference: rust-analyzer (the LSP;
about 30 s to index cold), `agent code outline <file.rs>` (from `rmuxai`),
ast-grep for syntactic sweeps (it doesn't see inside macros), `rg` for prose,
TOML and WGSL, `naga` for a quick shader check. Details:
`docs/agents/build-and-tools.md` § Tools.

## Layout

The full map, with each crate's history and contracts, is
`docs/agents/layout.md`. In short:

- `native/`: the renderer and layout engine binary, `glyph3d-native`
  (`HyperLayout`, the Slug renderer). Features: `wgpu` (renderer), `windowed`
  (winit), `egui-ui`, `launcher`, all default. `--no-default-features` is the
  engine's host side alone (no wgpu, winit or egui). A run names a scene
  (`--load-repo`, `--render-file`, `--agent-session`, `--demo`); `--launcher`
  opens the TUI launcher; a bare run prints help and exits 2. Terminals live in
  Stage (`glyph3d-stage`, `crates/glyph-host`, `docs/stage.md`).
- `glyph/`: the build and verify tool behind `cargo glyph` (the gate runner).
- `crates/`, with what each must NOT depend on (these lines are contracts):
  - `glyph-field` (the mode-neutral field contract) and `glyph-field-derived`
    (the Derived mode, the one field mode).
  - `glyph-scene-graph`: the transform tree.
  - `glyph-text`: fold, trie, atlas, float tables, text metrics, PNG I/O, asset paths.
    No wgpu, scene, layout, window or egui.
  - `glyph-config`: the settings schema, `config/defaults.toml` and
    `settings()`. `glyph-text` only (no wgpu).
  - `glyph-gpu`: `GpuContext`, the memory budget, `create_depth`, the test
    device, and shared wgpu field/atlas owners (`SlotStorage`, `FieldLayouts`,
    `SharedGlyphAtlas`, `SparseEmojiTexture`). No scene, layout, window or egui;
    bare without its `wgpu` feature.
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
  - `agent-scene`: Agent Carrel & 3D spatial scene (`revision`, `spatial_scene`, `agent_transcript` events/types and `AgentCli`); no wgpu, winit, egui, clap, layout, library, scene or cli.
  - `glyph-engine`: the glyph engine (`glyph_scene`, `scene`, `layout_stack`, `repo`, `relayout`, `text_scene`, `staging`, `ops`, `build_scene*`, `offscreen` under `wgpu`); no cli, launch_config, winit or egui.
  - `definition-engine`: the definition engine's UI-free core and its `defn` CLI.
  - `glyph-font`: font loading, Slug curves, cell sprites, clusters, the emoji
    index, `FontAtlas`. No wgpu, no window.
  - `glyph-shaper`: pure-Rust OpenType shaping (`harfrust` + `skrifa`), UAX #9
    BiDi, multi-font fallback, Zalgo mark stacking, em-space cache & layout
    helpers. No wgpu, no window, no `glyph-ui`.
  - Stage and its terminals: `term-cells`, `glyph-vt`, `termd-client`,
    `term-session`, `local-sock`, `fleet-client`, `glyph-motion`, `glyph-verify`,
    `glyph-sim`, `glyph-wm`, `glyph-port`, `glyph-media`, `glyph-desk` (`g3d-desk`),
    `glyph-ui`, `glyph-compose`, `glyph-wayland`, `glyph-guest-linuxd`,
    `glyph-appbox-ctl`, `glyph-vz-bridge`, `glyph-appboxd`, `glyph-plugin-abi`,
    `glyph-ui-live` and `glyph-host` (`glyph3d-stage`).
    `docs/stage.md` is their one guide: what each owns, the arrows between
    them, and what each must not depend on. None of them depends on `egui`.
- `tools/`: check scripts and generators (Python and JS; tools of our own are Rust, not
  shell). Stage's installer is `cargo glyph install`.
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
- `pixi.toml`: optional host dev tools (ast-grep, difftastic, nextest, samply;
  `pixi run setup` for the cargo-only tools; no gate requires pixi or Python).
  Rust and rust-analyzer are per host.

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
- **A checker shares no code with what it checks.** The expected answer is worked
  out in the test, in Rust, from the standard library or the definition
  (`crates/glyph-engine/tests/picks.rs`), or read from recorded data.
- **glyph3d-js is read-only history**, the JS oracle this engine was ported
  from. Edits there are invisible to every check here.
- **Nothing that ships names the machine that built it.** Runtime code asks
  `glyph_text::checkout_root()` for the checkout; `env!("CARGO_MANIFEST_DIR")` is for
  tests. `cargo glyph dist` is how a dist build is made, and it fails a Stage that still
  holds the home directory or the checkout (`docs/agents/build-and-tools.md` § Build). A
  tracked image is read by no check: look at a capture before committing it.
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
  history and contracts, and the scratch daemons.
- `docs/agents/build-and-tools.md`: § Build (performance figures, build
  profiles, `build.toml`), § The tool (scopes, parallel gates, kept evidence,
  process bounds, tiers, `--frozen`, retired mutation testing),
  § Tools (pixi, the LSP, ast-grep, ssr, naga, difft).
- `docs/agents/checks.md`: § What the checks actually do, every gate with
  what it compares and **what it cannot see**; what the whole battery cannot
  see; § Earning a green in full.
- `docs/agents/fences-and-vocabulary.md`: the fence table, the language rule,
  dependency pins, the three numbering schemes.
- `native/AGENTS.md`: the Rust crate's rules and the determinism chain. Its
  reference parts: `docs/agents/native-layout-seam.md`,
  `native-hardware.md`, `native-env-vars.md`.
- `native/src/*.rs` module headers: the real per-module contracts.
- `assets/atlas/FORMAT.md`; `schema/glyph-identity.json` when touching layout.
- `out/history/TOOLING-PLAN.md`: why the tool is shaped the way it is (history).

`out/*_REPORT.md` are **records, not current state**, and some state facts that
later stopped being true. Read them for why something was done, not for how
things are.
