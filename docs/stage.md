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
tools/stage-install.sh   # build and install glyph3d-stage, stagectl, g3d-stage
tools/stage-install.sh --uninstall
```

The installer writes to `~/.local` (`G3D_PREFIX` overrides) and swaps each file in atomically,
so a running Stage keeps its binary. It builds the `dist` profile (`Cargo.toml`: one codegen
unit a crate and thin LTO, about a minute after an edit), the build for a Stage that runs all
day; `--fast` builds the edit loop's `release` profile instead, in seconds, for a Stage that is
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
glyph-wm ──> glyph-port ──┐     │            fleet-client <───────┘
glyph-ui ─────────────────┼──> glyph-compose      │
                          │         │             │
                          └──> glyph-host <───────┘   (binary: glyph3d-stage)
glyph-plugin-abi, glyph-wayland ──> glyph-host
glyph-ui ──> glyph-live-api ──> glyph-host
```

An arrow means "is used by". Each line ends with what the crate must not depend on.

- `term-cells`: plain-data `Screen`, `Cell`, `Cursor`, `Modes`. No dependencies at all.
- `glyph-vt`: a VT emulator: terminal bytes in, a `Screen` out. `term-cells` only.
- `termd-client`: the socket client for `g3d-termd`, local or through the bus's `stream.sock`.
  No emulator, window, GPU or async runtime.
- `term-session`: live terminals; `TerminalDirectory` owns every termd connection of an app.
  No window or GPU.
- `local-sock`: hardened Unix sockets, private directories, atomic writes, file watches.
  `libc` only: no domain types, serialization or async runtime.
- `fleet-client`: the one client of the bus's `control.sock`; `Fleet` keeps the fleet model.
  No terminal, window, GPU or `egui`.
- `glyph-wm`: the window manager as pure data (`WmState`: outputs, workspaces, strips, slabs).
  `glam` and serde only.
- `glyph-port`: the protocols between Stage and the outside (`SurfacePort`, `ControlPort`,
  `FrameRing`, the remote pixel stream) and the `stagectl` binary. No GPU, window or agents.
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
| Fleet (agents, tasks) | the rmuxai bus | `fleet_client::Fleet` snapshot (read-only) |

- A group is one `g3d-termd` and its terminals. Stage starts in group `default` (`--stage-ns`).
  A window is named by (host or local, group, terminal id) everywhere, the saved layout
  included. A hidden terminal is one in the list with no window. `stagectl --json tree`
  reports the list as the dock shows it, as `groups`: each group's state (its terminal count,
  `connecting`, `not running` or `not reachable`) and its terminals, each with `open`; a
  folded group lists only those with a window.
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
   (`cells.rs`) or, on a `raw` subscription, feeds bytes to `glyph-vt`. `coalesce.rs` decides
   when a screen is handed over (§ One screen for each one shown). The result is an
   `Arc<Screen>`.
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

### One screen for each one shown

No rate is set anywhere between the program and the glass. What paces a terminal's screens is
the display that shows them:

- A session hands its host a screen only when the host has room for one. It has room at the
  start, a changed screen takes it, and the host gives it back when it has used that screen:
  by presenting a frame that drew it (`TerminalSession::frame_presented`, for a hub made with
  `PublishPace::Frames`), or simply by taking it (`PublishPace::Taken`, for a consumer with no
  frame loop: a test, a tool). Output that arrives meanwhile is merged into the session's own
  copy and goes over as one screen. After a quiet spell there is room, so the echo of a key
  waits for nothing.
- What is not screen content (a bell, the title, a mode, the terminal's state, a clipboard
  write, the end of the program) is never held, and takes no room.
- The same rule crosses the socket (`mode: cells`, protocol 1.14): `g3d-termd` sends a
  subscriber its next screen frame only when the subscriber has granted it one (`CREDIT`). The
  session grants when everything it was sent has been shown, so the daemon reads the terminal
  as late as it can, and a terminal nobody draws costs nothing on either side: one that is not
  shown grants nothing. A frame the session holds back although there is room for it (after a
  resize, or a screen kept back for its redraw) is granted at once, because the hold has to
  see what follows to end. A daemon older than 1.14 is refused with an upgrade error unless
  `raw` mode is requested explicitly.
- A synchronized update (DEC 2026) is held by the daemon, for a second at most, so the session
  is sent whole updates. What the session still keeps back is a screen such a program has
  just emptied, until the redraw arrives: the daemon says on the first frame after an update
  that the program opened one (`USES_SYNC`), and a kept-back screen that times out ends the
  belief until the next.
- The host is woken (`wake`) for the first news it has not taken, not for each publication,
  so it must `pump` every session it holds when woken.

Stage is a `PublishPace::Frames` host (`StageTerminals::new`). It says a terminal's screen was
used in three places and nowhere else:

- after `present()`, for the terminals drawn in that output's frame
  (`finish_presented_output`, `grant_presented_terminals`: the `prepared` set, so not a
  terminal on another output, in a workspace that is not shown, or in a tab behind another);
- after a capture (`stagectl shot`), for the terminals it drew;
- at the end of a loop turn, for a shown terminal whose screen was taken and for whose output
  no frame is coming (`grant_shown_terminals_without_present`: a screen that changed back to
  what is drawn, a window that shows "Closing." or a reconnect notice while frames arrive).

A terminal that is not shown, or whose output is occluded or has no size, is told nothing: it
keeps the one screen it handed over and its daemon sends no more until it is drawn again. The
first frame after it is revealed may show that last screen; the fresh one follows.

So is a terminal on an output whose surface could not be acquired. An acquire that times out
(the GPU or the compositor did not come back within a second) is simply tried again: the
output stays due, nothing is granted meanwhile, and the wait itself paces the attempts. A
surface that is lost or outdated beyond `MAX_ACQUIRE_RECONFIGURE_RETRIES` reconfigurations, a
validation error, or a swapchain that says it is occluded puts the output on hold
(`OutputDrawState::acquire_hold`; logged, and shown by `stagectl tree` as `acquire_held` with
its cause): nothing asks it to redraw, and nothing is granted for it. It is tried once more
on an event that can have changed things: a resize or a scale change, an un-occlude, a key,
click, wheel or focus on that window, a redraw the OS asks for. A frame that presents ends
the hold.
`stagectl tree` shows a terminal's `publishes`, `cells_frames`, `room_waits` and `grants`.

`crates/term-session/src/coalesce.rs` and `session/worker.rs` (`settle_credit`) hold the rule,
`tests/frame_pace.rs` states it case by case; the host's side is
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
  `tools/stage-live-watch.sh`. Off unless Stage gets `--stage-dev-plugins` with
  `--stage-plugin-dir` or `--stage-ui-plugin`; no environment variable turns it on.
- **Templates and probes.** JSON cards drawn over Stage (`UiTemplate`) and alert rules over live
  `Inspect` data (`ProbeRule`), both in `crates/glyph-ui/src/template.rs`. App side:
  `app/templates.rs`. Driven with `stagectl template ...` and `stagectl probe ...`.
- **The remote pixel stream.** A window that shows frames from another process: codec, RLE4 and
  address rules in `crates/glyph-port/src/remote.rs`; window in `providers/remote.rs`; opened by
  the `ConnectRemoteStream` command (`app/remote_stream.rs`). Loopback TCP and Unix sockets
  only. No producer ships in this repo.

Shaders and stage.json also reload live (`live_config.rs`): a WGSL edit is validated before it
reaches the GPU, so a bad edit leaves the running pipelines alone.

## Stage as a live session

`tools/stage-relax.sh` runs Stage under makepad's `relax` JIT instead of as a rustc binary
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
compiler: check it with `tools/stage-relax.sh --check`.

`tools/stage-relax.sh --hidden SCRIPT` runs a script against a live Stage on a hidden display
(the recipe under § Test, with the boot, the wait and the cleanup done); `--export REV` runs an
export of a commit instead of the working tree, where every save by anyone is a live edit.
`tools/live-demo/` is a scripted demonstration of all three ways, and `docs/stage-live.md` is
the short guide to using them: a sample run, the guest contract, the limits.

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
tools/stage-perf.sh                                  # a private Stage, timed through stagectl
```

- Tests that start `g3d-termd` use a private `G3D_TERMD_DIR` under `/tmp` and stop it by PID.
- Bus tests use `fleet_client::fake_bus::FakeBus` (feature `test-support`), never the live bus.
- `term-session` decides from data; `terminal_plan.rs`, `app/input/route.rs` and
  `settings/table.rs` are pure and table-tested. Test there first.

**On a hidden display.** Run Stage inside a virtual KWin session so nothing shows on screen,
with every path private, then read pixels with `stagectl shot`:

```sh
timeout 150 dbus-run-session kwin_wayland --virtual --width 1600 --height 1000 \
  --no-lockscreen --socket hidden-1 --exit-with-session ./my-scenario.sh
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
- Pixels do not cross hosts. `stream.sock` carries terminals only; the remote pixel stream is
  local-only.
