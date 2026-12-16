# Stage

Stage is the 3D window host (`glyph3d-stage`, `glyph_host::run_stage`): a
`winit` + `wgpu` window that lays out terminals, 3D repo scenes, nested Wayland
apps and pixel streams as windows in a 3D strip WM. This page is the canonical
description of its crates, invariants, control plane, surface providers and known
boundaries. Crate contracts in `AGENTS.md` § Layout point here.

## Crates

```
glyph-wm ──────────┐
glyph-port ────────┼──> glyph-compose ──┐
  (+ stagectl)     │                    │
glyph-ui ──────────┘                    ├──> glyph-host (glyph3d-stage)
  ^ (opt-in dev cdylib: glyph-ui-live)  │
glyph-plugin-abi ───────────────────────┤
glyph-wayland ──────────────────────────┤
local-sock ──> fleet-client ────────────┤
term-session / termd-client ────────────┘
```

| Crate | Owns | Must not depend on |
|---|---|---|
| `glyph-wm` | `WmState`: outputs, workspaces, strips, 3D slabs, `ClipBox`, layer surfaces, ray hits. `glam` + serde only. | GPU, window, egui, sockets, terminals, agents |
| `glyph-port` | `SurfacePort` (`SurfaceProvider`, `SurfaceMessage`, `CompositorMessage`), the JSON-lines `ControlPort` (`ControlRequest`/`ControlResponse`/`WmEvent`), the SHM `FrameRing`, GPU handle descriptors, the `remote` pixel-stream codec and client, and the `stagectl` binary. Deps: `glyph-wm`, `local-sock`, `term-cells`, `memmap2`, serde, `serde_json`, `libc`. | GPU, window, egui, agents |
| `glyph-ui` | Zero-egui UI toolkit: box/flex layout, theme tokens, SDF/Slug draw IR, chrome builders, `plugin_wire` validation, and zero-dep declarative `UiTemplate` + step-bounded `ProbeExpr`/`ProbeRule` engine. | GPU, winit, egui |
| `glyph-plugin-abi` | Zero-dep C-ABI (`PluginDescriptor`, `HostWriteFn`, `PluginInvokeFn`) and unified `ByteSlicePlugin` `(op, &[u8]) -> Result<Vec<u8>, PluginCallError>` trait shared by Tier-2 `cdylib` and future Tier-3 WASM plugins. | GPU, window, egui, serde, external crates |
| `glyph-ui-live` | Opt-in dev-only leaf `cdylib` wrapping `glyph-ui` chrome builders behind `glyph-plugin-abi` (outside `glyph3d-stage`'s dep tree; built with `--profile hotreload`). | GPU, winit, egui, agents |
| `glyph-compose` | Multi-output `wgpu` compositor: ortho/perspective camera, Slug cells, quads, HUD pass, GPU handle import, WGSL pipeline cache. | `glyph-engine`, winit, egui, termd, agents |
| `glyph-wayland` | Pure-Rust nested Wayland server and XKB keymap generator (Linux; stub elsewhere). Sits behind `glyph-port` in `glyph-host`. | libwayland, libxkbcommon, agents |
| `local-sock` | Hardened local Unix-socket and `inotify`/`kqueue` filesystem watch primitives (`fs_watch`): peer-UID checks, private-directory checks, locks, guarded bind/unlink, self-pipes, EMFILE-safe accept loops. `libc` only. | domain types, serialization, async |
| `fleet-client` | The one client of the local bus's `<bus_dir>/control.sock` (`ControlClient`, `ControlNote`); `fake_bus` under `test-support`. | terminal/VT, window, GPU, egui |
| `glyph-host` | The Stage app: event loop, `ScreenSet`, providers, `ControlServer`, launcher, live config, state store, palette, `fleet_bridge`. | egui |

## Invariants

- **Zero `egui`** anywhere in Stage's dependency tree (`glyph-host` and all transitive dependencies).
- **Agent-agnostic core:** `glyph-wm`, `glyph-port`, `glyph-ui`, `glyph-compose` and
  `glyph-wayland` have no direct dependency on `rmuxai`, `fleet-client`, or the bus
  (`glyph-compose` pulls `agent-scene` only transitively through `glyph-engine`).
  Live agent facts enter only through `glyph-host/src/fleet_bridge.rs`, as an adapter
  (`QueryAdapter { name: "fleet" }`) and titlebar pills.
- **Local handles stay local; hosts meet over `stream.sock`:** DMA-BUF/IOSurface
  handles, SHM `FrameRing`s and Wayland fds never cross a host. Remote terminals go
  through the local bus's `stream.sock`. The `remote` pixel stream accepts loopback
  TCP and Unix sockets only.
- **Events, not timers:** waits block on sockets, condvars or kernel file watches
  (`local_sock::fs_watch`): no polling loops, sleeps or grace periods in new code.
- **One owner per fact:** the bus owns agent facts, `g3d-termd` owns terminal state,
  `glyph-host` owns the Stage layout (`WmState`, persisted by `state_store`).

## Control plane

- **`ControlPort`** (`glyph-port/src/control.rs`): newline-delimited JSON over a
  Unix socket served by `glyph-host/src/control_server.rs` (both `--stage-socket`
  and `--stage-surface-socket` require a private `0700` parent directory owned by
  the current user — bare relative socket paths check CWD under the same rule;
  `stagectl` verifies the parent directory and peer UID before sending).
  `--stage-config` and `--stage-state` saves require a private non-group/world-writable
  leaf directory (not `/tmp`), while `stagectl shot` accepts `/tmp` and `0775`
  user-private-group directories. Commands cover WM
  dispatch and snapshots, spawning terminals, repo scenes, apps, remote terminals
  and remote streams, introspection (`Inspect`, `SurfaceTree`, `DumpScene`,
  `SampleFrames`, `CaptureOutput`), adapters (`QueryAdapter`), live reload
  (`ReloadShader`, `GetConfig`, `PatchConfig`, `SetDebugOverlay`), Tier-2 dev
  plugins (`PluginStatus`, `ReloadPlugin`, `ResetPlugin`), live Tier-3a HUD
  templates & telemetry probes (`UpsertTemplate`, `RemoveTemplate`,
  `ListTemplates`, `UpsertProbe`, `RemoveProbe`, `ListProbes`), and an event
  subscription (`SubscribeEvents` → `WmEvent`s).
- **`stagectl`** (`glyph-port/src/bin/stagectl.rs`): a zero-GUI client for that
  socket (`--socket` or `GLYPH_STAGE_SOCKET`), including `plugin`, `template`,
  and `probe` verbs.
- **Live reload (Tiers 1–3a):**
  - *Tier 1 (shaders & config):* `live_config.rs` watches `--stage-shader-dir` and
    `--stage-config` with `PathWatcher`; WGSL passes `naga` validation and the
    stage ABI check (`glyph-compose/src/renderer/reload.rs`) before it reaches the
    GPU, so a bad edit leaves the live pipelines as they were. A key stage.json
    doesn't know is skipped and named by its path (log, notice, `GetConfig`); a
    file that can't be read or parsed is rejected. Only an explicit save (Settings,
    `PatchConfig --persist`) writes stage.json, and only over a file that is missing
    or still holds what Stage last read. The dock lives in the state file; a
    stage.json `dock` starts Stage only when the state file has none.
  - *Tier 2 (opt-in dev `cdylib`):* `plugin.rs` (`UiPluginHost`, disabled by default;
    opt in with `--stage-dev-plugins` + `--stage-plugin-dir` / `--stage-ui-plugin`;
    no environment variable turns it on, so apps Stage launches cannot inherit it) verifies allowlisted directory ownership (with
    private-group checks on `g+w` and pre-canonicalization symlink validation) and
    `O_NOFOLLOW` regular-file metadata, copies bytes from the open fd into a private
    `0700` per-PID staging dir with a post-copy `fstat` race check, bounds-checks the
    ELF64/Mach-O 64 image before `dlopen`, opens with `RTLD_NOW | RTLD_LOCAL`
    (unlinking the staged file after map and intentionally never calling `dlclose`),
    runs a 3-op smoke test + `validate_draw_list` before swapping, and auto-rolls
    back to the previous plugin or compiled-in `glyph-ui` on any runtime error/panic.
    Auto-watching `--stage-ui-plugin` reloads only on `(dev, ino)` identity changes
    (atomic publication). Use either `--stage-plugin-dir` + `tools/stage-live-watch.sh`
    (push reload) OR `--stage-ui-plugin` (auto-watch) — not both on the same path, to
    avoid mapping two generations per edit.
  - *Tier 3a (declarative live HUD & probes):* `glyph-ui::template` renders
    `<1 ms` JSON `UiTemplate` overlay cards (`Box`/`Text`/`Bar`/`Spacer`,
    `$theme.*` / hex / conditional colors, `{{expr}}` interpolation) and evaluates
    step-bounded `ProbeRule` alert predicates over live `Inspect` snapshots with
    `WmEvent::ProbeTriggered` transitions and status-bar / `PerfHud` pills.
- **`PerfHud`**: the on-screen frame-phase HUD (`metrics.rs`, drawn with
  `glyph-ui`), toggled by `F1` or `SetDebugOverlay`'s `perf_hud`.
- **`tools/stage-perf.sh`**: runs an isolated Stage under `/tmp` and measures
  `Inspect` latency, shader reload, config patching, capture and idle wake rate.

## Surface providers (`glyph-host/src/providers/`)

| Provider | Source |
|---|---|
| `terminal.rs` `TerminalProvider`, `terminal_plan.rs` | Every termd connection belongs to one `term_session::TerminalDirectory` (`app/terminals.rs` `StageTerminals`); nothing dials, lists, attaches or spawns on the window thread. A terminal window is one terminal (`Target`, id) for life: it opens at once and waits, saying why, until its spawn or attach finishes; while its namespace is down it keeps its last screen and says why, and it reattaches in place when the namespace returns. It closes when the user closes it, or when its namespace is live and the terminal is gone. `terminal_plan.rs` decides these steps from the directory snapshot (pure, tested). At boot, saved terminals reopen as waiting windows and the local namespace's first answer decides: live, adopt what `select_boot_terminals` picks; down, spawn the initial shell, which starts termd. A `stage-<n>` terminal that `agent stage` makes after boot opens a window; others stay under HIDDEN, read from the snapshot. One Stage runs per namespace (a lock beside the namespace's state file; a second one exits naming `--stage-ns`). Remote terminals: `SpawnRemoteTty { host }` takes `<host>`, `<host>/<ns>` or `<host>/<ns>/<terminal_id>` (bare host: namespace `default`), reached through the bus's `stream.sock` (`Target::BusStream`): `GLYPH_BUS_STREAM_SOCK`, else what the bus's `hello` names, else beside `control.sock`. No `ssh` fallback. Remote terminals report no local `termd_id`, so they neither restore nor badge local agents. |
| `repo_scene.rs` | A `glyph-engine` 3D repo scene. |
| `wayland.rs` | Nested Wayland clients (`glyph-wayland`), with SHM and DMA-BUF buffers; terminals spawned from Stage get its `WAYLAND_DISPLAY`. |
| `frame_ring.rs` | Local producers writing an SHM `FrameRing` (`glyph-port`), or handing GPU handles. |
| `remote.rs` `RemoteStreamProvider` | A `glyph_port::remote` pixel stream (loopback TCP or Unix socket); codec, address rules and RLE4 decoding are `glyph_port::remote`'s alone. |

## Fleet bridge

`fleet_bridge.rs` holds `fleet_client::ControlClient` (client name `stage`) and one
worker thread that is the single writer of an `agent_manager_core::Model` wanting
`Slice::Agents`:

- On `hello` it subscribes to events; the bus's `connected` event makes the model
  read `rpc view` (`only: [agents]`, every host). Reconnects ride the client's
  `SocketWatcher`; the client replays the subscription.
- Pushed events go to `Model::on_bus_at` with their `(bus_instance, host_ver)`;
  the follow-up reads the model asks for are sent as `rpc view`. Ordering between
  reads and events is the model's alone.
- After each change the worker publishes live agents (`FleetAgent`, reachable peers
  plus the local host), the local host, the bus's `stream.sock`, `connected` and
  `last_error`, and wakes the window. While `connected == false`, titlebar pills
  and palette jumps suppress live badges so disconnected snapshots never show stale
  `RUN`/`WAIT` status.
- Events queued past `MAX_QUEUED_EVENTS` are dropped and replaced by one fresh read.
- `GLYPH_NO_FLEET=1` / `GLYPH_STAGE_NO_FLEET=1`, or no bus installation, makes it a
  zero-thread no-op. `GLYPH_BUS_CONTROL_SOCKET` names the socket explicitly.

## Boundaries and tracked deferrals

- **macOS IOSurface by global id (M3-L2):** IOSurfaces are looked up by global id
  (`glyph-port/src/gpu_handle.rs`, `glyph-compose/src/gpu_import.rs`); a Mach-port
  transport is not built.
- **`SurfaceInput::Key` is one variant** with `pressed: bool`
  (`glyph-port/src/surface.rs`), not separate press and release events.
- **A slow event subscriber is dropped without a closing frame**
  (`glyph-host/src/control_server.rs`).
- **Cross-host pixel streams are not built.** `stream.sock` is window-bound (a
  fixed 256 KiB per round trip: about 6 fps of raw 1080p at 5 ms RTT, by
  arithmetic). Nothing streams pixels over the bus until a real producer exists and
  the Stage 1.5 load test (throughput, plus terminal latency beside a bulk stream)
  has run.
- **Remote dials and open RPCs are synchronous:** `SpawnRemoteTty` runs `stream.sock`
  dial (`15 s` handshake timeout per read) and remote `spawn`/`attach` (`10 s`
  request timeout) on the window thread; moving remote open off the window thread
  is deferred.
