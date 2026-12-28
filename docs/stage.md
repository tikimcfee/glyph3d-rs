# Stage

Stage (`glyph3d-stage`) is a desktop window that shows terminals, 3D repo scenes, nested
Wayland apps and pixel streams as windows on a 3D scrolling strip. It holds no terminal
state of its own: `g3d-termd` owns the terminals and the rmuxai bus owns the fleet; Stage
shows them.

This is the contributor architecture guide to Stage; each file's `//!` header holds its details. For the user guide and CLI/keybindings/settings reference, see `docs/stage-guide.md`.

## Run and install

```sh
cargo run --release -p glyph-host --bin glyph3d-stage            # open Stage (-- --help)
cargo run --release -p glyph-port --bin stagectl -- ping          # talk to it (--socket S / --group G)
cargo glyph install      # build and install glyph3d-stage, stagectl, g3d-stage
cargo glyph install --uninstall
```

The installer writes to `~/.local` (`--prefix` overrides) and swaps each file in atomically,
so a running Stage keeps its binary. It builds the `dist` profile (`Cargo.toml`: one codegen
unit a crate and thin LTO, about a minute after an edit) through `cargo glyph dist`, the build
for a Stage that runs all day and the one a release ships: no path into the build machine is
compiled in, and the installed `BUILD` stamp's `tree` line is how that Stage finds its checkout
(`glyph_text::checkout_root`); `--fast` builds the edit loop's `release` profile instead, in seconds, for a Stage that is
only being tried. `g3d-stage` launches the installed Stage; `--fg` runs it
in the foreground, `--installed` prints what is installed, its profile included. `g3d-termd` and `g3d` come from
their own repository and must be on `PATH`.

Main flags: `--stage-ns` (the group Stage starts in), `--stage-socket` (the ControlPort socket
for `stagectl`), `--stage-config` (stage.json), `--stage-state` (the layout file),
`--stage-wayland NAME|none`, `--stage-mod super|ctrl-alt`, `--stage-perspective`.
The socket's parent directory must be private (`0700`, yours). Files Stage writes live in a
private `0700` user directory, never shared `/tmp` (when `XDG_RUNTIME_DIR` is unset, runtime
sockets fall back to a private `0700` `/tmp/glyph-stage-uid-<uid>` directory).

## Crates

```
term-cells ──> glyph-vt ──> term-session <── termd-client <── local-sock
                                │                                 │
glyph-wm ──> glyph-port ──┬─────┼───────────────────> glyph-media ├──> glyph-desk (binary: g3d-desk)
glyph-ui ─────────────────┼──> glyph-compose      │               │
                          │         │             │               │
                          └──> glyph-host <───────┴── fleet-client┘   (binary: glyph3d-stage)
glyph-plugin-abi, glyph-wayland ──> glyph-host
glyph-ui ──> glyph-live-api ──> glyph-host
```

An arrow means "is used by". Each line ends with what the crate must not depend on.

- `term-cells`: plain-data `Screen`, `Cell`, `Cursor`, `Modes`. No dependencies at all.
- `glyph-vt`: thin passive-viewer adapter over upstream `g3d-vt` and `glyph-unicode` (pinned from
  `g3d-termd` alongside `g3d-wire`): terminal bytes in, a `Screen` out. `term-cells`, `g3d-vt`,
  and `glyph-unicode` only. (`glyph-font` and `glyph-ui` consume the same upstream `glyph-unicode`
  UCD 15.1.0 display-width, grapheme-cluster, and truncation tables.)
- `termd-client`: the socket client for `g3d-termd`, local or through the bus's `stream.sock`.
  No emulator, window, GPU or async runtime.
- `term-session`: live terminals; `TerminalDirectory` owns every termd connection of an app.
  No window or GPU.
- `local-sock`: thin re-export facade over `rmux-ipc` (hardened Unix sockets, private directories,
  atomic writes, file watches, `SCM_RIGHTS` FD passing) plus `ProcessExit` / `Locked` helpers.
  `libc` and `rmux-ipc` only: no serialization crates or async runtime.
- `glyph-media` & `glyph-desk` wire: share `agent-dp-wire` (from `rmuxai`) for the 5-op binary
  `data_fd` framing codec, `<bus_dir>/data.sock` / `stream.sock` handshakes, and path telemetry.
- `fleet-client`: the one client of the bus's `control.sock`; `Fleet` keeps the fleet model.
  No terminal, window, GPU or `egui`.
- `glyph-motion`: zero-dependency closed-form analytical springs, motion tokens, easing curves
  with exact first derivatives, and measured spline timelines. No external dependencies, no GPU
  or window.
- `glyph-verify`: zero-dependency formal verification & deterministic testing crate (BFS/symmetry
  model checking, Tarjan SCC fairness liveness, Wing–Gong linearizability, DPOR, SUT refinement,
  Antithesis reachability/swarm, ShortLex tape shrinking, fail-first mutation gates; optional `sim`
  feature bridges `Tape` onto `glyph-sim::ChoiceSource`). No external dependencies, no GPU or
  window.
- `glyph-sim`: zero-dependency `#![forbid(unsafe_code)]` deterministic simulation harness
  (`ChoiceSource`, `SimTape`, `SimClock`, `SimEnv`, crash-consistent `SimFs` with intra-512 B
  subsector tears and cut sweeps, and partitionable virtual `SimNet`/`SimPoll`). No external
  dependencies, no real OS I/O, no GPU or window.
- `glyph-wm`: the window manager as pure data (`WmState`: outputs, workspaces, strips, slabs).
  `glam` and serde only.
- `glyph-port`: the protocols between Stage and the outside (`SurfacePort`, `ControlPort`,
  `FrameRing`, the remote pixel stream) and the `stagectl` binary. No GPU, window or agents.
- `glyph-media`: UI-free media wire (`MediaGopSender`/`MediaGopReceiver`, `PairedControlMsg`,
  `DeskRtDatagram`), `MediaEncoder`/`MediaDecoder` traits, macOS VideoToolbox + Linux `dlopen`
  NVENC codecs, 2.5 ms low-latency Opus + lock-free SPSC playout ring, and OS audio output
  (`CoreAudio` / `PipeWire`). No `wgpu`, `winit`, `glyph-compose`, `glyph-wm` or `egui`.
- `glyph-desk`: zero-idle-VRAM host desktop KVM supervisor and ephemeral `--worker` binary
  (`g3d-desk`), serving `stage.desk.screen/v1`, `stage.desk.virtual/v1`, `stage.desk.rt/v1`,
  and `stage.desk.snapshot/v1` over `<bus_dir>/data.sock`, plus `shot` and `audio-test` CLIs.
  Built and packaged by `cargo glyph dist`/`install`/`bundle`/`release` alongside Stage (with a
  persistent Linux user unit `g3d-desk.service` under `graphical-session.target` and macOS
  `.app` bundling). No `wgpu`, `winit`, `glyph-compose`, `glyph-wm` or `egui`.
- `glyph-ui`: draw lists for chrome, dock, palette, settings, templates. No GPU or window.
- `glyph-compose`: the `wgpu` compositor: cameras, slabs, Slug text cells, HUD layers.
  No window, termd or agents.
- `glyph-wayland`: a pure-Rust nested Wayland server (Linux; a stub elsewhere). No
  `libwayland`, `libxkbcommon` or agents.
- `glyph-plugin-abi`, `glyph-ui-live`: the C ABI for hot-reloaded UI plugins, and one plugin.
  The ABI has no dependencies; the plugin is outside `glyph3d-stage`'s dependency tree.
- `glyph-live-api`: what a live guest module is written against: lent canvases and the free
  functions over them (§ Stage as a live session). `glyph-ui` only: no GPU, window or makepad,
  and nothing of `std::relax` in what a guest sees.
- `glyph-host`: the Stage app. Event loop, providers, control server, dock, settings.

No crate here depends on `egui`. `glyph-wm`, `glyph-port`, `glyph-ui`, `glyph-compose` and
`glyph-wayland` know nothing of agents or the bus. Fleet facts enter Stage only through
`glyph-host/src/fleet_bridge.rs`.

## Who owns what

| State | Owner | Stage's copy |
|---|---|---|
| Terminals and their screens | `g3d-termd`, one daemon per group | `TerminalDirectory` snapshot (read-only) |
| Terminal labels (1.13) | `g3d-termd` (`set_label`, `labeled` events) | the snapshot's `TermInfo.label`, shown on title bars and dock rows |
| Groups (namespaces) | each `g3d-termd`; the bus for which hosts serve which groups | the same snapshot |
| Windows and layout | `glyph-host` (`WmState`), saved by `state_store.rs` | the state file |
| Dock | `glyph-host/src/dock.rs`, saved in stage.json (group folds in the state file) | none |
| Settings | `glyph-host/src/live_config.rs`, saved in stage.json | none |
| Fleet (agents, rosters, spawn) | the rmuxai bus | `fleet_client::Fleet` snapshot (`Slice::Agents`, `Slice::Roster`, `OP_SPAWN`) |

- A group is one `g3d-termd` and its terminals. Stage starts in group `default` (`--stage-ns`).
  A window is named by (host or local, group, terminal id) everywhere, the saved layout
  included. A hidden terminal is one in the list with no window. `stagectl --json tree`
  reports the list as the dock shows it, as `groups`: each group's state (its terminal count,
  `connecting`, `not running` or `not reachable`) and its visible terminals, each with `open`; a
  folded group keeps its count and omits its terminals, while unfolding a hidden-only group peeks
  at its hidden terminals for the session (until folded or the global `Hidden` toggle changes) even
  when `Hidden` is off.
- The dock lists every group, local and on linked machines, live, with its terminals; a group's header folds it, and
  its kill button stops the whole group (`stagectl stop-group GROUP`: the first call arms it
  for 3 s, a second stops it). A terminal made outside Stage in Stage's group opens a window
  without focus and carries a `new` mark until focused.
- One Stage runs per group: a lock beside the group's default state file, also when
  `--stage-state` names another; a second Stage exits.
- The state file is `<state dir>/glyph-stage/state-<group>.json` (`state_store::default_state_path`).
  It holds the layout and the groups folded in the dock. `stage.json`
  (`$XDG_CONFIG_HOME/glyph3d/stage.json` by default) is the sole owner of settings and dock
  geometry/visibility: it reloads live (including `dock`), writes in full when a person saves
  Settings or on `stagectl config patch --persist`, and updates only its `"dock"` section when
  toggled or after a dock drag finishes.
- A stage.json key Stage does not know is skipped and named in a notice; every other setting
  loads. A file that cannot be read or parsed blocks saving.
- SIGTERM, SIGINT and SIGHUP end Stage through its normal exit, so the layout is saved
  (`glyph-host/src/signals.rs`).
- `fleet_client::Fleet` is the one fleet model for Stage and tinytab (another repository). Stage reads it in `fleet_bridge.rs`.
- Kills and group stops name their group as well as the terminal. A window being killed keeps
  its last screen and says "Closing." until termd lists the terminal closed; if termd refuses,
  the window is as it was and a notice says why.
- Waits are on sockets, channels and file watches. Nothing polls.

- Groups on other hosts are in the same list, as `group@host`: on each fleet change, every
  reachable peer host's `termd_namespaces` goes to `TerminalDirectory::set_remote_groups`
  (`fleet_bridge::host_group_changes`, `app/frame.rs`). A host that leaves the fleet takes its
  groups with it, except a group with an open window: it stays as "not reachable", the window
  keeps its last screen and says why, and it attaches again by itself when the host returns.

Not done yet: remote windows are not restored after a restart (the state file keeps local
terminal windows only).

## How a terminal reaches the screen

1. `g3d-termd` runs the program and parses its output into cells.
2. `termd-client` (`crates/termd-client/src/lib.rs`) holds the socket and reads frames on its
   own thread.
3. `term-session`: `directory.rs` keeps one `SessionHub` (`hub.rs`) per group and follows its
   terminal list. Each terminal has a worker in `session.rs`, which applies `CELLS` frames
   (`cells.rs`) or, on a `raw` subscription, feeds bytes to `glyph-vt`. `coalesce.rs` publishes
   the latest screen into a latest-wins mailbox while `AckQueue` replenishes the daemon's IO
   sliding window on a dedicated non-blocking thread (§ Decoupled streaming, VSync, and
   visibility). The result is an `Arc<Screen>`.
4. `glyph-host/src/terminal_plan.rs` decides, from the directory snapshot, which windows open,
   wait, reattach or close. `app/terminals.rs` applies those steps.
5. `providers/terminal.rs` (`TerminalProvider`) is the terminal window; `cell_screen()` hands
   its latest `Screen` to the frame.
6. `app/render.rs` (`prepare_output_windows`) collects window screens; `glyph-compose`'s
   `batch.rs` turns them into cell instances, and `renderer.rs` draws them with
   `stage_cells.wgsl`.

Keys go the other way: `app/input/route.rs` decides who gets a key; a terminal's key is
encoded in `providers/terminal.rs` and written to termd. Remote terminals take the same path
through the bus's `stream.sock` (`Target::BusStream`); there is no `ssh` fallback.

### Decoupled streaming, VSync, and visibility

Terminal ingestion and GPU presentation run on independent clocks so a busy pane or a slow
swapchain never starves the other:

- **Latest-wins mailbox (`term-session`):** `Coalescer` (`crates/term-session/src/coalesce.rs`)
  publishes the latest resolved `Arc<Screen>` directly into `PublishedSlot` whenever unheld,
  without waiting for `frame_presented()`. The only holds are visual flicker guards: a brief
  `resize_redraw_quiet` after an unrequested resize (skipped immediately on `applied.fill.resized`
  for live resize/drag reflow, and skipped immediately when a DEC 2026 synchronized update
  finishes) and a bounded hold when a DEC 2026 program empties its screen before redrawing.
  Metadata (bell, title, mode, state, clipboard write, close) is never held.
- **Protocol 1.15 token-bucket pacing & IO sliding window (`termd-client`, `term-session`):**
  `g3d-termd` (`>= [1, 15]`, refused with an upgrade error if older) paces `mode: cells`
  output with a per-handle token bucket (`Subscribe.pace_hz` / `Op::SetPace`, `1..=1000` Hz,
  burst `3.0`) and caps in-flight wire bytes with a small IO sliding window (`W = 3`, replenished
  by `FRAME_ACK(handle, count)`). `SessionWorker` unconditionally counts every non-`VIEW` `CELLS`
  frame (including gap-wait or inbox-overflow drops, never `VIEW` frames) into an accumulating
  per-handle `AckQueue` on its own `term-session-ack` thread (never sharing `AsyncCmdQueue`),
  keeping the pipe full without touching the GPU loop.
- **Per-output `pace_hz` (`glyph-host`):** `StageApp` computes each output's target Hz from its
  cached refresh interval (`pace_hz_for_interval`), passes it on initial spawn/attach, and
  idempotently reconciles `Op::SetPace` (`sync_terminal_pace_hz`) whenever a terminal moves
  across outputs or an output's refresh rate changes (including `CADisplayLink` `duration`
  updates and `WindowEvent::Moved`).
- **Visibility gating (`Op::Suspend`, `glyph-host`):** `StageApp::sync_terminal_visibility()`
  computes `shown_output_of_surface(sid).is_some_and(|out| screens.is_output_renderable(out))`
  and idempotently dispatches `CompositorMessage::Visibility` -> `TerminalSession::set_visible`
  -> `Op::Suspend` on every visibility transition (workspace/tab switch, window open/close/move,
  overview/perspective, `WindowEvent::Occluded`, `0x0` resize, acquire-hold enter/leave, output
  open/close). Hidden or non-renderable terminals suspend at 0 Hz on the daemon without
  releasing durable ownership or resizing the PTY; revealing them unsuspends and receives an
  authoritative `EVENT state` + forced `CELLS FULL`.
- **Unified per-output `OutputSync` & render-time animation (`glyph-host`):** Every output
  schedules presentation through its native `OutputSync` (`CADisplayLink` on macOS,
  `WaylandFrame` on Wayland, `TimerPaced` fallback elsewhere), stepping per-output animations
  right before `render_output(output_id)` using real VSync-to-VSync `dt`.
- **Acquire failure & hold (`glyph-host`):** An acquire `Timeout` keeps the output due and
  retries at wgpu's 1 s acquire wait without entering hold. Persistent `Lost`/`Outdated` beyond
  `MAX_ACQUIRE_RECONFIGURE_RETRIES`, `Validation`, or swapchain `Occluded` enter
  `OutputDrawState::acquire_hold` (logged and surfaced by `stagectl tree` as `acquire_held`
  with `acquire_hold_cause`), suspending hosted terminals at 0 Hz until a single recovery retry
  is triggered by resize, scale change, un-occlude, discrete window input, or an OS redraw.
- `stagectl tree` reports a terminal's `publishes`, `cells_frames`, `window_acks`, and `pace_hz`.

`crates/term-session/src/coalesce.rs`, `session.rs` (`AckQueue`), and `session/worker.rs` hold
the session contract (`crates/term-session/tests/frame_pace.rs`); the host's side is
`crates/glyph-host/src/app/frame_pace_tests.rs`.

## The glyph atlas

Every glyph a window draws comes from one atlas (`glyph_text::SharedGlyphAtlas`): a slot
number per glyph, and two textures the slots point into. A slot is made the first time a
glyph or a cluster (a letter under combining marks, an emoji sequence) is drawn, and kept.

- The atlas has a budget: `glyph_compose::ATLAS_MAX_ROWS` rows of curves, or the device's
  largest texture if that is less. The slots that do not fit stay out of the textures and
  draw nothing, and the atlas is full (`is_full`). The device is not asked for a texture
  taller than it allows, which it would refuse with an error that ends all text.
- A full atlas is frozen (`FontAtlas::freeze`): what it held draws as before, a cluster new to
  it draws as its first letter, a glyph new to it does not draw.
- It is then rebuilt from what is on screen (`StageCompositor::rebuild_full_atlas`): the font
  is loaded again and every holder of slot numbers resolves again. Not more often than every
  `ATLAS_REBUILD_MIN_INTERVAL` (10 s, whatever the display's rate; the loop sleeps until then).
- Who rebuilds: the compositor itself as a frame begins, for as long as nobody else has taken
  the atlas (`StageCompositor::shared_atlas`). `glyph-host` takes it, for the world field and
  repo scenes, so there `app/render.rs` (`sync_text_render_config`) rebuilds it and tells
  those two, and `app/frame.rs` keeps frames coming until it has.
- A replaced atlas has every open 3D repo scene loaded again
  (`Scene3DProvider::reload_for_shared_atlas`), in the background: the scene and its renderer
  are dropped, the window shows what the scene last drew, and the new scene looks from where
  the old one did. So with a scene open `glyph-host` rebuilds a full atlas at most once a
  minute (`ATLAS_REBUILD_UNDER_SCENE_EVERY`; the loop wakes when a waiting rebuild may go
  ahead). In between the atlas stays full.
- A repo scene resolves all its glyphs as it loads, and a full atlas has none new to give: a
  full atlas is rebuilt at once when a scene is about to open
  (`rebuild_full_atlas_for_new_scene`).

## Where to add things

- **A setting:** one entry in `SETTINGS` (`glyph-host/src/settings/table.rs`) and the field it
  reads, in `StageLiveConfig` (`glyph-host/src/live_config.rs`) or the part of it that owns the
  subject: `WmConfig` (`glyph-wm/src/state.rs`), `ThemeTokens` (`glyph-ui/src/theme.rs`), or
  `glyph-host/src/dock.rs` and `anim.rs`. The Settings window, validation and stage.json all
  read that table.
- **What a group's row says:** `group_entries` in `glyph-host/src/app/terminals.rs`; how it is
  drawn: `glyph-ui/src/dock/lists.rs`.
- **What happens when a terminal ends:** an open window's terminal in
  `glyph-host/src/providers/terminal.rs`, its window in `glyph-host/src/app/frame.rs`; a window
  still waiting for its terminal in `glyph-host/src/terminal_plan.rs`.
- **A control command:** a `ControlCommand` variant (`glyph-port/src/control.rs`), one method
  in `glyph-host/src/app/control.rs`, and a verb in `glyph-port/src/bin/stagectl.rs`.
- **A kind of synthetic input:** an `InputEvent` variant (`glyph-port/src/input.rs`), the window
  events it becomes in `glyph-host/src/app/input/inject.rs`, and its form in
  `glyph-port/src/bin/stagectl/parse_input.rs`.
- **A key:** a `KeybindAction` (`glyph-host/src/keybinds/mod.rs`: add it to `ALL`,
  `to_host_command`, and its `id`, `label`, `description` and `group`). If it needs a new `HostKeyCommand` (`glyph-host/src/input.rs`), handle
  it in `dispatch_host_key_command` (`glyph-host/src/app/input.rs`).
- **A palette entry:** `builtin_commands` in `glyph-host/src/palette.rs`.
- **A context-menu row:** a `MenuAction` and its row in `menu_items`
  (`glyph-host/src/context_menu.rs`, pure and table-tested), and what it does in
  `run_context_action` (`glyph-host/src/app/context.rs`). When a right-click opens the menu
  (title bars; a terminal's body unless its program reports the mouse, or with `Shift`) is
  `opens_context_menu` in `app/input/route.rs`; `glyph-ui/src/context_menu.rs` draws it.

## Three features kept on purpose

- **Hot-reload UI plugins.** A `cdylib` built against `glyph-plugin-abi` replaces Stage's chrome
  drawing while Stage runs, and rolls back on any error. Loader: `glyph-host/src/plugin/`;
  app side: `app/plugins.rs`; the plugin: `crates/glyph-ui-live`; the loop:
  `cargo glyph plugin-watch`. Off unless Stage gets `--stage-dev-plugins` with
  `--stage-plugin-dir` or `--stage-ui-plugin`; no environment variable turns it on.
- **Templates and probes.** JSON cards drawn over Stage (`UiTemplate`) and alert rules over live
  `Inspect` data (`ProbeRule`), both in `crates/glyph-ui/src/template.rs`. App side:
  `app/templates.rs`. Driven with `stagectl template ...` and `stagectl probe ...`.
- **Remote data-plane streams (`DirtyTiles` v2, per-GOP media, desktop KVM + audio, Profile 3A 3D state).**
  Windows and scene bridges fed over another process or over the fleet bus's authenticated
  `<bus_dir>/data.sock`: `DirtyTiles` v2 codec, RLE4/Deflate/SOLID_FILL, and address rules in
  `crates/glyph-port/src/remote.rs` (`providers/remote.rs`); shared media codecs, wire protocol,
  and 2.5 ms Opus audio playout in `crates/glyph-media` with Stage's `RemoteMediaProvider` and
  per-host `DeskAudioClient` in `glyph-host/src/media/`; host desktop KVM daemon (`g3d-desk`) in
  `crates/glyph-desk`; Profile 3A authoritative 3D state (`scene://`) in
  `glyph-host/src/remote_scene.rs`; opened by `ConnectRemoteStream` (`app/remote_stream.rs`,
  handling direct Unix / loopback TCP as well as `data://`, `media://`, `desk://`, and `scene://`
  over `data.sock`) or from the Dock's per-host `[DESK]` / `[VIRT]` controls and Command Palette.
  Direct unauthenticated TCP remains loopback-only.

Shaders and stage.json also reload live (`live_config.rs`): a WGSL edit is validated before it
reaches the GPU, so a bad edit leaves the running pipelines alone.

## Stage as a live session

`cargo glyph live` runs Stage under makepad's `relax` JIT instead of as a rustc binary
(`relax run --allow-c glyph-host`; `relax` is `$GLYPH_RELAX`, else the one built in the makepad
checkout beside this repository). Stage's source is then the running program, and source text
changes it while it runs, three ways:

- **A save.** Relax watches the tree and settles each saved edit as one transaction: installed
  whole, refused with the compiler's diagnostics, or offered as a restart when it cannot land
  in place. `glyph-host/src/live/tree.rs` is Stage's side: it redraws after an install, reads
  Relax's verdicts from its session log (`RELAX_LIVE_LOG`, a watched file) into
  `stagectl live list` and `WmEvent::LiveTreeEdit`, and takes a restart offer itself. Stage
  then leaves through its normal exit, which saves the layout, and `std::relax::restart_now`
  replaces the process; the terminals are termd's and are there when Stage is back.
- **`stagectl live patch PATH [FILE|-] [--keep]`, `live revert PATH`.** The same transaction
  with the text arriving on the control socket: the running Stage changes and the file does
  not, unless `--keep` writes it. A text can be tried in memory and then kept as it runs. A
  text that needs a restart lands only with `--keep`, because a restart reads the files:
  unkept it is dropped and Stage keeps running.
  `live patch` is one call: it exits 0 only when Stage runs the new text, and for a text that
  does not compile it waits for Relax's refusal and prints the compiler's lines. `live list`
  names the files that run a text their file does not hold.
- **`stagectl live load NAME [FILE|-] [--keep]`, `stream`, `call`, `unload`, `keep`, `drop`,
  `list`.**
  A guest: one safe `.rs` file written against `crates/glyph-live-api`, loaded by
  `glyph-host/src/live/runtime.rs` as a sandboxed `std::relax::Module` (its memory confined,
  fuel and allocation budgets per frame, a deadline; a failed call keeps the last good
  output). A guest draws HUD cards, poses windows in 3D and answers hits through the hooks it
  exports; the call sites are in `app/hud.rs`, `app/render.rs` and `app/input/pointer.rs`.
  `stream` takes the text so far and applies each complete item as it arrives. A refused
  `load` is a handled command: exit 1 with the compiler's text, the running generation
  untouched. A kept guest is a file in `live/` beside `stage.json` (`live/store.rs`: the
  directory listing is the record, there is no manifest), and Stage loads that directory at
  boot.

The commands are `glyph-port/src/live.rs`, their dispatch `glyph-host/src/app/live.rs`.
Everything that names `std::relax` sits behind `cfg(relax)`, which only Relax sets. A
rustc-built Stage compiles the rest, answers `live list` (not live, and the kept files it
finds) and says "not live" to every other `live` command. The `cfg(relax)` code has one
compiler: check it with `cargo glyph live --check`.

`cargo glyph live --run PROGRAM` runs a program against a private live Stage, with `--hidden` on
a hidden display (the recipe under § Test, with the boot, the wait and the cleanup done);
`--export REV` runs an export of a commit instead of the working tree, where every save by anyone is a live edit.
`crates/glyph-host/examples/live_demo.rs` demonstrates all three ways, and
`docs/stage-live.md` is the short guide to using them: a sample run, the guest contract, the limits.

Measured 2026-12-17 on a Linux workstation (Vulkan): a warm start answers on the control socket
in about 5 s, about 18 s after source changes; a saved edit to a drawing function is on screen
after 40 to 115 ms of work; a restart for an edit that cannot land in place is back in about
9 s; RSS is about 2.5 GB; compose p50 0.2 ms. Relax's cache is about 6 GB, 5 GB of it the
cargo-built C dependencies. A `live patch` or `live load` is compiled on the event loop: Stage
draws no frame while Relax checks the text (30 to 110 ms for a body edit, about 0.8 s to find
that a text needs a restart).

Under relax the pixels are not always the rustc build's. Seen 2026-12-17: the labels of
unselected dock buttons, which the code draws in `text_muted`, came out green in some captures
and muted in others, changing within one process after a live patch. The cause was not found;
it is the JIT's code, not Stage's. Judge a pixel change of your own against a capture taken
just before it, in the same process.

## Test

```sh
cargo nextest run -p glyph-host -p term-session -p fleet-client
cargo test -p glyph-host --test stage_perf -- --ignored --nocapture   # a private Stage, timed
```

- Tests that start `g3d-termd` use a private `G3D_TERMD_DIR` under `/tmp` and stop it by PID.
- Bus tests use `fleet_client::fake_bus::FakeBus` (feature `test-support`), never the live bus.
- `term-session` decides from data; `terminal_plan.rs`, `app/input/route.rs` and
  `settings/table.rs` are pure and table-tested. Test there first.

**The chrome alone, as pictures.** `glyph_ui::fixtures` (feature `test-support`) holds
deterministic models of a busy day, and `glyph_ui::gallery` places them in scenes (the dock's
two tabs, the palette browsing, searching and renaming, the spawn modal, a context menu, title
bars) where Stage places them, audits them (`audit_draw_list`) and lists every hit box and text
run in viewport pixels. `crates/glyph-ui/src/gallery/tests.rs` holds every scene, for every
preset at three sizes, to a clean default audit and to the strict audit's pinned findings. The
`ui_gallery` example draws the scenes with `glyph-compose` on a headless device: no Stage, no
window, no `g3d-termd`, no bus.

```sh
cargo run -p glyph-host --example ui_gallery -- --list
cargo run -p glyph-host --example ui_gallery -- --no-render --out target/ui-gallery   # no GPU
cargo glyph gpu-run cargo run -p glyph-host --example ui_gallery -- \
  --scene all --theme dark,tokyo_night --scale 1,2 --crop --out target/ui-gallery
```

It writes `<scene>__<theme>__<scale>x[__<label>].png` (with `--crop`, the scene's subject alone
as `…__crop.png`) and one `manifest.json` with each picture's scene, theme, size, scale, font,
audits and element table; a later run into the same directory adds to it. `--label` names a
variant, `--font-family`, `--font-weight` and `--font-px` change the type, `--dock-rows` picks
the dock's row style, and the font flags and `--size`, where they differ from the defaults, go
into the name too (`…__2x__800x600__13px__<label>`), so two looks of the same scene land side
by side and no run writes over another's pictures. The manifest is replaced whole, under a
lock, also when a run fails half way (its line in `runs` then carries the error); a run with
`--no-render` never replaces an entry that has a picture. One picture is at most 128 MiB of
pixels (a 3840x2160 viewport at 2x) unless `--allow-large-pictures` is given: the largest
viewport at 2x is a gibibyte, on a GPU other work shares. The scenes show fixture data: what a
painter draws for it, not what a live Stage's state would make of it.

**The UI driven from outside.** `stagectl input` (`ControlCommand::Input`, `glyph-port/src/input.rs`)
sends a pointer move, a button, the wheel, a key chord or committed text, by point or by the id
of an element of `stagectl elements`. `app/input/inject.rs` makes the `WindowEvent`s winit would
deliver and hands them to `handle_window_event_for_output`, where real ones arrive (a key enters
at `on_key_parts`, which is all `on_key` does with a real `KeyEvent`'s parts, because winit's
`KeyEvent` cannot be built outside winit); `app/elements.rs` is the element table, read off the
frame's draw lists. `elements` and `tree` read what the last frame stored and nothing else; a
pointer event first rebuilds the tables from the state as it is
(`rebuild_frame_tables_without_guests`: Stage's own chrome, no presentation pass, no live guest
hook). A Stage takes input only when started with `--stage-allow-input-injection`.

`elements` says `frame_pending` for each output: the output's `needs_redraw`, true from the
request for a frame until that frame is drawn. On a Stage at rest that is within one refresh,
and nothing is pending and nothing is drawn once it has been. It also stays true from frame
to frame all through an animation, because each animated frame asks for the next: a window
opening, the empty viewport's cue fading in after the last window closes, an armed kill.
Frames are drawn at the display's rate meanwhile, so the table is at most a frame old, but a
poller that waits for `frame_pending` to be false waits for the animation to end. Measured
2026-12-26 on a hidden display (`kwin_wayland --virtual`), sampling every 15 ms: a dock
tab switched by command was in the table, with no frame pending, 2 to 11 ms later and one
frame on; a window opening held `frame_pending` for 0.32 s with 19 frames drawn; the cue's
fade-in after a group was stopped held it for 0.55 s with 32 frames drawn (59 a second); at
rest, twelve looks over half a second found no frame pending and no frame drawn. No redraw
was dropped or held back.
`app/input/tests_inject.rs` drives a headless `StageApp` this way (no GPU, no display), and
replays the scripts below against it.

```sh
cargo build -p glyph-host --example ui_drive
cargo build -p glyph-host --bin glyph3d-stage    # by itself, and last
cargo glyph gpu-run timeout 170 dbus-run-session kwin_wayland --virtual --no-lockscreen \
  --width 1600 --height 1000 --socket ui-drive-1 --exit-with-session \
  "'$PWD/target/debug/examples/ui_drive' --wayland-display ui-drive-1 --script $PWD/tools/ui-drive/palette-tour.json --out $PWD/target/ui-drive/palette-tour"
```

The binary is built by itself because one `cargo build` naming it and the example together, or
a `cargo test` / `cargo nextest` of `glyph-host` (which rebuilds `target/debug/glyph3d-stage`
for the integration tests), unifies the example's dev-dependency features into it
(`glyph-ui`'s `test-support`): not the Stage a person runs.

`ui_drive` starts a Stage only on the display named with `--wayland-display`, which must be a
socket that is there (the one given to `kwin_wayland --virtual --socket`); Stage gets that
`WAYLAND_DISPLAY` and no `DISPLAY`. Without the flag it exits 2 and starts nothing, so run from
a shell that carries a desktop's display it cannot open a window there. Never start it, or
`glyph3d-stage`, outside such a session to try something: `--check` reads a script and starts
nothing, and the argument rules are tested in `app/input/tests_inject.rs`.

It boots a Stage of its own with every path private (the recipe below, plus the surface
socket, the session log and `XDG_DATA_HOME`, in a scratch directory `/tmp/ui-drive-<pid>-<n>`
no later run reuses; a script with `"fleet": true` gets a `fleet_client::fake_bus::FakeBus`
with one host, three agents and a roster instead of `GLYPH_NO_FLEET=1`), runs the script's
steps (`input`, `control`, `wait_still`, `expect` on elements, layers, labels and tree fields,
`shot`), and writes one PNG per shot and `report.json`. KWin's exit status is KWin's: read
`report.json`. `tools/ui-drive/` holds a palette tour and a dock tour.

- **The boot shell.** The shell of the window Stage opens at boot is the user's login shell in
  the user's home, whatever `HOME` Stage was given, and Stage has no way to boot without it. The
  run waits for that terminal, stops it, and only then sends input; if it does not see it
  appear and go, it fails and tears down having sent nothing. `"keep_boot_terminal": true`
  keeps the shell, and then what the script types while no modal has the keyboard is typed
  into it.
- **Waits.** `wait_still` and `expect` read `elements` and `tree`, which are the last frame's:
  still is two equal looks with no frame pending, and an expectation counts once the pending
  frame is drawn. Where a frame stays pending four agreeing looks do, and the step's line in
  the report says `frame_pending`: usually an animation still running (a tour's first wait
  settles during the empty viewport's fade-in, half a second after the boot shell is stopped),
  else an output that is not being drawn. A `shot` waits for two captures that are the same
  picture either way.
- **Teardown.** It stops what it started (Stage by PID, the terminal daemon of its own
  directory, the fake bus) and removes the directory, after a pass, a failure, a panic, the
  deadline or a signal (a signal skips the last readings). If the daemon cannot be stopped the
  directory is left for it, the report says how to clear it, and the run fails. A SIGKILL of
  `ui_drive` cannot be torn down after: the kernel ends Stage with it, and the scratch
  directory, its terminal daemon if one was up, and a fake bus's empty `/tmp/wfb-*` stay
  (`G3D_TERMD_DIR=<dir>/td g3d --ns <name of dir> stop`, then remove the directory).

`--hold SECS` instead of `--script` boots the same private Stage and keeps it up for an outside
client: it writes `<out>/hold.json` (the control socket, this program's PID, Stage's PID, the
scratch directory) once Stage answers, and tears down when the time is up or on SIGINT or
SIGTERM to that PID. `--no-input-injection` starts that Stage without the flag, to see it
refuse; `--fleet` and `--keep-boot-terminal` are a script's `"fleet"` and
`"keep_boot_terminal"`.

```sh
cargo build -p glyph-port --bin stagectl
cargo glyph gpu-run dbus-run-session kwin_wayland --virtual --no-lockscreen --width 1600 \
  --height 1000 --socket ui-hold-1 --exit-with-session \
  "'$PWD/target/debug/examples/ui_drive' --wayland-display ui-hold-1 --hold 600 --out $PWD/target/ui-drive/hold" &
# once target/ui-drive/hold/hold.json is there:
S="target/debug/stagectl --socket $(sed -E 's/.*"socket":"([^"]+)".*/\1/' target/ui-drive/hold/hold.json)"
$S elements
$S input click --id dock:tab:apps
$S input key Mod+K; $S input text term; $S --json tree; $S input key Escape
kill -INT "$(sed -E 's/.*"driver_pid":([0-9]+).*/\1/' target/ui-drive/hold/hold.json)"   # end it
```

Measured 2026-12-26 on a Linux workstation (Vulkan, a 1600x1000
virtual output, debug build): a tour takes 5 to 6 s, Stage reports about 216 MiB of GPU memory
in use (`stagectl inspect`, `vram_usage_bytes`), and the GPU's free memory drops by about 360 MiB
while the session is up, KWin's share included.

**The dock's row styles and the Omnibus palette.** `glyph_ui::DockRowStyle` defaults to `cards`
(raised 48 px cards with a 26×26 state-tinted kind tile, inline status chip, muted meta line,
and hover-revealed `×`), and can be collapsed or switched live to `two-line` (title over
`state · harness · cwd`), `adaptive` (two lines for agents, one for plain terminals), `compact`
(one line with a state dot), or `classic` (boxed one-line rows with status pills). The style is
persisted in `stage.json` under `dock.row_style` and editable in Settings (Behavior & Dock) or via
`stagectl config patch`; the gallery's
`dock-workspace` and `dock-workspace-hover` scenes render each style with `--dock-rows`. When
`anim.enabled` is true, collapsing/expanding the dock (`Mod+B`, `dock:toggle_collapse`) slides the
drawer off/onto its edge via a `glyph-motion` `GLIDE` spring with a continuous pull-tab handoff
(keeping a single Frame-0 workspace relayout), while folding/unfolding `GROUPS` machines/groups,
toggling `Hidden`, and opening/closing individual cards animate via `SETTLE` clipped-drawer reveals
(settling cleanly back to cached 0 Hz idle and snapping immediately when `anim.enabled` is false). The
Command Palette (`Mod+K` / `Mod+Space`) renders as the P1 Omnibus card (580 px dynamic height
with soft SDF drop shadow via `UiShadow` / `SHAPE_MODE_SHADOW`, taller 44 px query row,
interactive scope chips `All / Recent / @ Fleet / Layout / # View / / Repos / > Run` cycled via
`Tab`/`Shift+Tab`, jumped directly with `Alt+1..7` or `Ctrl+1..7`, or auto-scoped by typing
`@`/`#`/`/`/`>`, leading glyph column, and individual per-key outlined keycaps).

**Workspace canvas, camera motion, floating visitors, and minimap.**
- **Spring camera & world-space empty slots (`screens/camera.rs`, `app/frame/animate.rs`,
  `glyph-compose/src/renderer/plan.rs`):** Camera transitions across all four combinable modes
  (`Flat`, `Flat Overview`, `3D`, `3D Overview`) run on persistent `glyph-motion` analytical
  springs (`target`, `zoom`/`distance`, `yaw`, `pitch`), unwind `Perspective <-> Ortho` along a
  continuous 0-pixel-pop trajectory while keeping neighbor workspaces visible and fading the 3D
  floor grid smoothly, and preserve a user's custom 3D orbit distance across Fit-All toggles.
  Empty workspaces draw a border-only luminous world-space landing-rect perimeter glow
  (`SHAPE_MODE_EMPTY_GLOW`, zero interior fill, top-to-bottom border fade) at the exact
  `pad`-inset target geometry in Flat, Overview, and 3D modes (with cell labels, pointer hover,
  and click-to-jump when zoomed out); `EmptyViewportCueModel` omits its redundant 2D border
  when the world slot is drawn and hides its 2D action pills while zoomed out.
- **Omnidirectional move & floating Visitor model (`glyph-wm`, `glyph-ui/src/chrome/title_bar.rs`,
  `glyph-host/src/drag/`):** `MoveDir(Left)` at column 0 and `MoveDir(Up)` at row 0 prepend a
  leading column/row (guarded against empty-origin churn) and emit `WmEffect::WorldOriginShift`
  so stationary panes stay visually planted with zero jump while camera, moved panes, closing
  ghosts, and any active cursor comet trail glide smoothly via `ScreenSet::shift_camera_origin`,
  `WindowAnimator::shift_output_poses`, `ClosingGhostSet::shift_output`, and
  `CursorTrailController::shift_origin`.
  Floating windows default to **Visitor** mode (`float_pinned = false`), traveling across
  viewport switches and participating geometrically in `FocusDir`; clicking a floating pane's
  `FLT`/`PIN` titlebar chip (`titlebar:pin:<id>`) or invoking `ToggleFloatPin` pins it to one
  workspace, dragging a floating pane in Overview/3D moves it across viewports, and
  `ToggleFloating` settles a floating pane back into the active viewport by column insertion.
- **2D spatial minimap, unfocused shaders, cursor comet, & pane open/close transitions
  (`glyph-ui/src/chrome/minimap.rs`, `app/hud/minimap.rs`, `glyph-compose/src/renderer/`,
  `glyph-host/src/{anim,closing_ghost,cursor_trail}.rs`):** The minimap projects `workspace_grid`
  in uniform aspect-preserving 2D coordinates (columns side-by-side, splits stacked, floating
  windows projected on top, inactive tabs omitted) with live hover highlight and click-to-jump
  (`minimap:ws:<id>`, `minimap:win:<id>`). Focused border width (`0..=16` px in Settings),
  unfocused border width (`0` = off), focus glow width/alpha, rounded unfocused dim scrim
  (`compose.unfocused_dim`, up to `0.95`), lazy offscreen Dual-Kawase blur + Rec.709 desaturate
  for unfocused tiled panes (`compose.unfocused_blur`, `compose.unfocused_desaturate` — keeping
  floating windows sharp in front and allocating `0 B` VRAM when both are `0`), and elevated SDF
  drop shadows on floating slabs (`compose.floating_shadow`) are live-configurable in Settings
  and `stage.json`. Unfocused terminals draw an outlined hollow cursor box
  (`terminal.unfocused_hollow_cursor`), and cross-pane focus switches or `>= 2`-cell cursor jumps
  launch a Rex-style GPU comet trail (`SHAPE_MODE_COMET`, `compose.cursor_trail`,
  `compose.cursor_trail_duration`, strict `0 Hz` idle at rest). Opening and closing panes animate
  via `anim.pane_transition` (`off`, `scale_fade`, `unfurl`, `pop_3d`) with visual-only
  `ClosingGhostSet` snapshots keeping `WmState` close and neighbor reflow instant on Frame 0.
- **Pane Z-Stacks & Live Agent Chat / Transcript Layer
  (`glyph-wm/src/strip/`, `fleet-client/src/transcript_{fold,stream}.rs`,
  `glyph-ui/src/chat.rs`, `glyph-host/src/providers/agent_chat.rs`,
  `glyph-host/src/app/terminals/agent_chat.rs`):** Every tiled pane slot owns an ordered depth
  stack (`Pane::back: Vec<WindowId>`) that moves, splits, resizes, and persists as one logical
  unit while staying agent-agnostic in `glyph-wm`, `glyph-compose`, and `glyph-ui`. Flat
  (`Ortho`) mode renders only the front layer with compact clickable titlebar layer pills
  (`zlayer:<id>`, including urgent dots for back layers), a lazy `CHAT` chip (`zchat:<id>`) on
  fleet-matched terminals, and pop-out / linked-home chips (`zpop:<id>`, `zrestack:<id>`); 3D
  (`Perspective`) mode fans back layers smoothly along `-Z` (`wm.z_stack_step`, default `72.0` u)
  drawn back-to-front so back cards are live-visible and directly raycast-clickable. `Mod+Z` /
  `Mod+Shift+Z` cycle the focused pane's Z-stack (lazily mounting & flipping to live `AgentChat`
  on fleet-matched terminals unless `fleet.auto_attach_chat` is enabled), `Mod+Alt+Z` pops a
  companion out side-by-side and tucks it back behind its remembered `z_stack_home`, and
  `Mod+Ctrl+Z` reorders layers inside the stack. `AgentChatProvider` streams live transcripts
  directly over `<bus_dir>/stream.sock` (`transcript/<agent>` / `transcript-session/<id>`,
  event-driven blocking socket reads woken on shutdown + `SocketWatcher` + gapless
  `(from, from_seq, session_token)` resume + `OP_TRANSCRIPT` backward paging) with native Markdown
  blocks, block-anchored smoothly animated collapsible tool groups & `Task`/`Sys` cards clipped by
  3D oriented `ClipBox` (`WindowContent::Ui`), `All` / `Talk` / `Fleet` / `Sys` + tool category
  filter chips, search, chat text selection + one-click `Copy` chips, floating `↓ Jump to latest`
  unread pill, quiet `Waiting` terminal cue, and a resizable multiline inline composer (`OP_SEND`,
  editor-style `Cmd/Ctrl+Enter` send by default or toggleable via `fleet.chat_enter_to_send`).

**On a hidden display.** Run Stage inside a virtual KWin session so nothing shows on screen,
with every path private, then read pixels with `stagectl shot`:

```sh
timeout 150 dbus-run-session kwin_wayland --virtual --width 1600 --height 1000 \
  --no-lockscreen --socket hidden-1 --exit-with-session ./my-program
```

Inside the scenario: make a `0700` scratch directory `D`; set `G3D_TERMD_DIR`, `HOME`,
`XDG_STATE_HOME`, `XDG_CONFIG_HOME` and `XDG_CACHE_HOME` under it and `GLYPH_NO_FLEET=1`;
start `target/debug/glyph3d-stage --stage-ns <unique> --stage-socket $D/c.sock
--stage-wayland none` in the background; wait for `stagectl --socket $D/c.sock ping`; then
`stagectl shot out.png`, `stagectl --json tree` and `stagectl --json inspect`. Stop Stage by
its PID, then `g3d --ns <unique> stop` with the same `G3D_TERMD_DIR`. Judge the PNG, not logs.

## Known limits

- macOS IOSurfaces are found by global id (`glyph-port/src/gpu_handle.rs`); no Mach-port
  transport.
- `SurfaceInput::Key` is one event with `pressed: bool`, not separate press and release.
- A slow event subscriber is dropped without a closing frame (`control_server.rs`).
- `stream.sock` carries terminals and live agent transcripts; cross-host pixel (`data://`),
  media (`media://`), desktop KVM (`desk://`), and 3D state (`scene://`) streams require the
  bus's authenticated `<bus_dir>/data.sock`, while direct unauthenticated TCP remote streams
  remain loopback-only.
