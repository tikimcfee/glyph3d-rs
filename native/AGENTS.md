# AGENTS.md — house rules for the `native/` crate

**Read the root `AGENTS.md` first.** It is canonical for everything repo-wide:
how to work in a worktree, which checks to run and which one a change lands
through, what is fenced and why, and the vocabulary (with `docs/agents/`).

This file is the Rust crate: the determinism chain, the terminal wall's seams,
and style discipline. The layout seam, the hardware profile and the debug env
vars are in `docs/agents/` (§ Reference below); the module headers in
`native/src` carry the module contracts.


## The determinism chain (why the checks can be this strict)

Offscreen renders use a fixed virtual clock (1/60 s per frame), CPU-side
culling/picking (no GPU-dependent traversal order), and a fixed atlas. So a
given commit + given input ⇒ byte-identical PNG. That property is what makes the
pixel comparison meaningful, and it is a fact about this crate's
offscreen path.

The chain also needs every fragment's colour to be a function of that
fragment's own inputs, and a hardware derivative is not one on every GPU.
`fwidth`, and the implicit gradients of `textureSample`, are differences
across a 2x2 quad. On Apple's TBDR GPUs, in the glyph pass (blended, writes
depth, may discard), whether a quad-mate lane hidden behind a nearer glyph
was depth-rejected before or after shading varies with GPU timing, so the
winner's footprint did too. `repo-back-oblique` flickered at delta 1 on a
still camera, and frame 0 sat in a different state from the frames after it
(C35, 2026-10-24). On Apple TBDR the glyph shaders therefore take no
hardware derivative (`glyph_field::Footprint`, next section). A new
derivative in a blended, depth-writing pipeline needs the same thought:
today the glyph shaders are the only one. Environment writes `frag_depth`,
regions do not write depth, and meshes and backdrops take no derivative.

Everything that could break it is fenced, and **the fence table lives in
`docs/agents/fences-and-vocabulary.md`** — it used to be restated here with different reasons and a stale
claim (`engine/` as READ-ONLY, which it has not been since engine work moved
into this tree). One invariant worth carrying: any layout or rendering change
must leave every golden pixel baseline byte-equal. If a change moves a PNG,
the change is wrong.

## Reference

Moved to `docs/agents/` on 2026-12-05 (t37) so this file fits the ~24 KB some
agents read; open them when the work touches them:

- `docs/agents/native-layout-seam.md`: § The layout seam.
- `docs/agents/native-hardware.md`: § The hardware profile and § Apple Silicon
  vs. Desktop x86_64 & Discrete GPU Specifics.
- `docs/agents/native-env-vars.md`: § Debug env vars, the terminal wall's
  included.

## The terminal wall (`native/src/wall/`, 2026-11-26)

A bare `glyph3d-native` run (or `--wall`) opens the terminal wall rather than a
3D `GlyphScene`. Four seams meet in `crates/wall-app/src/app/` (`mod.rs` holds `App`
and dispatches winit's events to the files beside it, one job each: `pointer`,
`keyboard`, `clipboard`, `lifecycle`, `effects`, `control`, `pump`, `frame`,
`scripted`), and none of them imports the others' internals:

- **`term_cells::{Screen, Cell, Cursor, Modes}`**: the passive screen contract
  between `glyph-vt` and `WallRenderer`. `Cell` carries resolved final sRGB
  RGBA8 colours (inverse, conceal, and `boldIsBright` already applied by the
  emulator; a renderer never consults a terminal palette), `CLUSTER_BASE`
  indices into `Screen::clusters` for multi-codepoint grapheme/emoji clusters,
  and per-row `row_gen` stamps against `Screen::generation` so
  `WallRenderer` uploads only rows whose generation advanced since the last
  frame.
- **`wall_core::wall::Wall` in, `WallEffect`s and `WallFrame` out**: `app/`
  (`pointer.rs`, `keyboard.rs`; the effects in `effects.rs`) converts winit
  pointer, wheel (sign-flipped to W3C delta convention), pinch, and keyboard
  events in logical pixels into `Wall` calls, drains
  `Wall::drain_effects` (bounded to eight rounds per event) into `Sessions`,
  clipboard (`arboard`, or `WallUi`'s Wayland clipboard on Linux), cursor icon,
  and redraw requests, and never copies `Screen`s into `Wall` — gestures and
  verbs that inspect terminal text borrow screens through `ScreenLookup`.
- **`term_session::{Sessions, News}`**: owns the `g3d-termd` protocol 1.6
  connection and one background `Vt` worker thread per terminal (16 ms / 16 KiB
  leading-edge coalescer, DECSET 2026 synchronized-output hold, and 16 ms
  outbound resize coalescing). `Sessions::pump()` swaps dirty screens into
  window-owned `front_screen` buffers without locking the emulator and yields
  `News` (`Filled`, `Resized`, `Title`, `Modes`, `Ended`, `Disconnected`),
  waking the event loop through `EventLoopProxy<Wake>`. `WallAgents`
  (`crates/wall-agents`, re-exported by `native/src/wall/agents/`; its worker
  thread in `worker.rs`, `reads.rs`, `feed.rs` and `slices.rs`) drives `agent-manager-core`'s `Model` + `Follower` (through
  `agent-feed`'s `AgentCli` and projections, plus `LineFollower` for open
  transcripts) into `wall_core::bus` and `wall_core::agent_views::AgentViews`
  on a `Condvar`-parked worker thread (zero subprocesses when no agent
  terminal, Agent View, sidebar, or palette is active; `Slice::Sessions`
  requested only while an Agent View is open) using the same coalesced `Wake`
  gate.
- **`wall_core::wall::WallFrame` → `describe.rs` → `chrome.rs` → `WallRenderer`
  + `WallUi` / `mount`**: `Wall::frame()` produces a device-free description;
  `describe::describe_frame_chrome_with_scrollback` delegates every canvas
  chrome element (title bars, group backdrops and headers, selection outlines,
  Shift-drag lasso, tile/pane drop preview, zoomed-out map labels and leader
  lines, disjoint fullscreen veil cutouts, notice banner, scrollback bar) to
  `chrome.rs`, building `PaperStyle` (`wall_paper.wgsl`), `Shape`s
  (`wall_shapes.wgsl`), and `Label`s drawn alongside `TerminalDraw`s
  (`wall_cells.wgsl`). Under `egui-ui`, `WallUi` (`crates/wall-ui`'s `ui`)
  and `Panels` (its `mount` and `panels/`) then paint flat overlay chrome (`topbar`, hovered
  `bar_buttons`, `palette`, `sidebar`, docked/floating `settings`, `status`,
  `help`, `context_menu`, `agent_view`, and `F1` HUD) into the same encoder
  and return verb strings executed through `Wall::run_with_screens`.
- **World-unit scale and DPI**: `WORLD_CELL_HEIGHT = 2.4` and `PANEL_PAD = 0.3`
  match the JS wall's world space (`y` up), with `cell_scale =
  (WORLD_CELL_HEIGHT * (font_size / 14.0)) / base_cell_height` so world
  coordinates, group gaps, snap steps, and imported browser `WallStore` layouts
  stay invariant across fonts and HiDPI scale factors. `Wall` and `ChromeStyle`
  speak logical CSS pixels (`viewport = physical / scale_factor`, `camera.zoom`
  = logical px per world unit); `app/` multiplies by `window.scale_factor()`
  at the `WallRenderer` boundary. In `Gfx`, `WallUi` and `wgpu::Surface` sit
  before `Arc<Window>` in struct field order and drop in
  `ApplicationHandler::exiting` while the Wayland display is still alive.
- **On-demand draw loop**: `about_to_wait` parks on `ControlFlow::Wait` (zero
  idle redraws). It wakes only on winit events, `EventLoopProxy<Wake>` from
  `Sessions` or `wall_control::Server` (`wallctl`), `ControlFlow::WaitUntil` at
  16 ms while `Wall::tick` / `WallFrame::animating` reports an active camera
  ease, wheel glide, or fullscreen settle (falling back to surface-free
  `draw(false)` when occluded so `app.shot` and animations still complete), and
  bounded `WaitUntil` deadlines for cursor blink (`next_cursor_blink`), egui
  `repaint_after` (such as the hold-to-close ring), and `GLYPH_WALL_SHADER_DIR`
  hot-reload polling.

## Style discipline

- **Zero warnings** from `cargo build` and `cargo clippy`, always. Fix lints
  properly; suppress only when the lint is genuinely wrong for the code, as
  `#[expect(lint, reason = "...")]` (root `Cargo.toml` `[workspace.lints]`
  makes a bare `#[allow]` and a missing reason warnings, and an expectation
  that stops being met is one too).
- **Fail-loud panics**: this is a binary, not a library. `expect("...")` /
  `assert!` with a diagnostic message is the documented convention — do NOT
  convert to error-returning style. Bare `unwrap()` only in `#[cfg(test)]`.
- **Every wait on the device is bounded** (2026-11-01): block on the GPU
  only through `glyph_field::wait_for` / `glyph_field::map_read`, with
  `crate::config::settings().gpu.wait_limit()` (`[gpu] wait_timeout_secs`,
  60). Past it the wait panics naming what it waited for. Never
  `PollType::Wait { timeout: None }` (or `wait_indefinitely()`): on
  workstation a GPU test that never finished held the check battery 353 s
  until killed by hand.
- **A unit test takes its device from `crate::gpu::test_device::context()`**
  (2026-11-01), never `gpu::init` (which refuses a test thread that does
  not hold the lock): one lock, held from before the device is made until
  after it drops, so the lib binary's GPU tests make and tear down their
  devices one at a time. Bind it before anything made on it. Concurrent
  teardown hung on workstation's NVIDIA driver (one test in
  `vkDestroyDevice`, the rest on the Vulkan loader's mutex; 17 of 100 runs
  of the GPU tests alone at `--test-threads=8`, none of 400 with the lock).
- **`cargo fmt`**: the tree is fmt-clean and stays so: `cargo fmt --all --check`
  is part of the landing check (`glyph3d-rs-check`, root `AGENTS.md`). This
  said the opposite until 2026-12-05.
- Comments explain WHY (empirical findings, bug history, invariants), not
  what the code does. Existing `// Stage F: ...` tags are archaeology; do not
  add new stage letters (`docs/agents/fences-and-vocabulary.md` § Vocabulary) — name the substance
  and date it (`C28, 2026-10-10`).

## Commit cadence

One logical change per commit, landed through the check root `AGENTS.md`
names for its kind of work, with what you ran in the message. Untracked scratch (`out/tooling-ab/sweep/`,
proof PNGs) is fine to regenerate; tracked artifacts change only on purpose.

The `out/history/STAGE_<X>_REPORT.md` convention is **retired** — see root `AGENTS.md`
§ "Where work lands". Do not open a new letter. Multi-part work still deserves a
written note in `out/`; it just does not need that template.

## Read next

Module headers in `src/*.rs` carry the real contracts (cull/LOD, pick, the
32 B record / slot formats, CLI op-stream ordering) — they are the most
reliable documentation in this crate, because they sit next to the code they
describe.

`out/` reports are design **history**, not current state; read one to learn why
a decision was made.
