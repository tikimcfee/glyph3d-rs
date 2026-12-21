# Live Stage

A live Stage is Stage run from source under makepad's `relax` JIT. Its source is then the
running program, and it acts as a **Portable Resident-Program OS Runtime**: sandboxed Rust
programs live in-process inside Stage's shared runtime, inspect Stage, `g3d-termd`, and `fleet`
through explicit capability syscalls (`Host<LiveCtx>`), communicate via 0-frame in-memory IPC,
and hot-swap or pause without losing state. Where each piece lives in the code: `docs/stage.md`
§ Stage as a live session.

## Three ways in

Smallest change first: **a resident program**, **a patch**, **a save**.

| | A resident program | A patch | A save |
|---|---|---|---|
| Changes | new OS chrome, HUDs, 3D layouts, worlds, IPC services, one-shot REPL evals | one of Stage's own source files, in memory | one of Stage's own source files, on disk |
| How | `stagectl live load\|stream\|call\|enable\|disable\|send\|eval\|unload` | `stagectl live patch`, `live revert` | save the file |
| Contained by | 4 GiB SFI sandbox, lent `Host<LiveCtx>`, budgets, smoke test | the compiler: it lands whole or not at all | the compiler, the same way |
| Lasts | until unloaded or a restart, unless kept (`live/*.rs` + `live/state.json`) | until reverted or a restart, unless kept | it is the tree |
| Takes | 15 to 100 ms (`enable`/`disable`: <10 ms, 0 recompile) | 60 to 160 ms | 0.2 s from save to screen |

Every command answers with a **verdict**. A **refused** text comes back with the compiler's
own lines, and what ran keeps running. Exit code: 0 taken, 1 refused or failed, 2 usage.
`stagectl --json live …` prints the whole reply, `{"id":1,"ok":true,"result":{…}}`; `result`
is the verdict.

## Start one

`relax` is built in a makepad checkout beside this repository
(`cargo build --release -p relax-runner --bin relax` there), or named by `GLYPH_RELAX`.

```sh
cargo build -p glyph-port --bin stagectl     # the control client, as usual
cargo glyph live --ns play                   # an isolated live Stage, in the foreground

# in a second terminal:
live() { target/debug/stagectl --group play live "$@"; }
live list                                    # live: yes (isolated)
```

Foreground `cargo glyph live` automatically enables `--stage-isolated` whenever `--ns` is not
`default` (pass `--shared-config` to opt out), sets a private per-namespace/per-PID `RELAX_LIVE_LOG`
under `$XDG_RUNTIME_DIR/glyph-stage/` so `live patch` works out of the box, and unsets any
inherited `GLYPH_STAGE_SOCKET`.

### Running alongside another Stage (`--stage-isolated`)

Multiple Stage instances on distinct `g3d-termd` namespaces (for example, your daily `default`
Stage and an experimental `play` live Stage) can run side by side without leaking settings, kept
programs, or terminal ownership:

- **Config isolation (`--stage-isolated`):** Resolves watched config to
  `<config_dir>/instances/<ns>/stage.json` (unless `--stage-config` is passed explicitly). On
  first boot, if that file does not exist yet and the base `<config_dir>/stage.json` exists, Stage
  atomically seeds it once (`0600` in a `0700` directory) so the isolated Stage inherits your tuned
  font, theme, and keybinds without sharing dock toggles (`Super+B`), Settings saves, or file
  watches back to `default`.
- **Live-store isolation (`--stage-live-dir` / `--stage-isolated`):** Resolves kept resident
  programs (`*.rs`) and `live/state.json` to `<config_dir>/instances/<ns>/live/` (or an explicit
  `--stage-live-dir <DIR>` / `GLYPH_STAGE_LIVE_DIR`). `stagectl inspect` and `stagectl live list`
  surface `isolated`, `config_path`, and `live_dir`.
- **Terminal & focus ownership isolation:** Unowned terminals (`Role::Attach`) passively request
  vacant-only durable ownership (`if_vacant: true, transient: false`) on layout configures so they
  resize cleanly with the layout and never revert on blur, without stealing terminals actively owned
  by another client. Under `--stage-isolated`, terminals outside the instance's own home namespace
  (`--stage-ns`) stay strictly vacant-only even on explicit focus, and resident `SpawnTerminal`
  syscalls are restricted to the instance's own home namespace so an isolated Stage never steals
  ownership from or pops windows into another Stage's strip.

The first start compiles Stage from source: about 20 s on a fast workstation (crates already
downloaded). Later starts take about 6 s.
`cargo glyph live --run PROGRAM` runs a program against a private live Stage and stops it, with
`--hidden` on a virtual display (Linux). The demonstration below is such a program.

## A resident program (`Host<LiveCtx>`)

A resident program is one safe `.rs` file written against one pure-Rust capability crate,
`glyph-live-api` (zero GPU, windowing, or `makepad` dependencies — the same source runs in a
Relax sandbox and compiles natively under `rustc`). Save this as `hello.rs`:

```rust
use glyph_live_api::{
    canvas_button, canvas_card, canvas_rect, canvas_text, event_kind, event_payload, reply,
    viewport, window_count, Host, LiveCtx, EVENT_COMMAND, EVENT_HIT,
};

pub struct Hello {
    waves: u32,
}

pub fn init() -> Box<Hello> {
    Box::new(Hello { waves: 0 })
}

pub fn hud(st: &mut Hello, h: Host<LiveCtx>) {
    let (w, ht) = (280.0, 92.0);
    let cyan = [0.22, 0.82, 0.96, 1.0];
    canvas_card(h, (viewport(h)[0] - w - 24.0).max(16.0), 20.0, w, ht);
    canvas_rect(h, 0.0, 0.0, w, ht, [0.06, 0.08, 0.14, 0.94], cyan, 2.0, 10.0);
    canvas_text(h, 14.0, 12.0, "hello from a resident program", 15.0, cyan);
    let line = format!("{} windows, {} waves", window_count(h), st.waves);
    canvas_text(h, 14.0, 36.0, &line, 12.5, [0.88, 0.92, 0.98, 1.0]);
    canvas_button(h, "wave", 14.0, 58.0, 90.0, 24.0, "wave", [0.14, 0.2, 0.34, 1.0], [1.0; 4]);
}

pub fn on_event(st: &mut Hello, h: Host<LiveCtx>) {
    let kind = event_kind(h);
    if kind != EVENT_HIT && kind != EVENT_COMMAND {
        return;
    }
    let payload = event_payload(h);
    if payload.as_str() == "wave" {
        st.waves += 1;
        reply(h, &format!("waves={}", st.waves));
    }
}
```

Then, with typical output:

```sh
live load hello hello.rs          # loaded hello (gen 1; hooks: on_event, hud) in 45 ms
live call hello wave              # hello: waves=1
                                  # ... edit the title in hello.rs ...
live load hello hello.rs          # patched hello (gen 2; hooks: on_event, hud) in 35 ms
live call hello wave              # hello: waves=2     (Inst state survived the edit)

live disable hello                # disabled hello (0-frame teardown; Inst preserved)
live enable hello                 # enabled hello (gen 2; 0 recompile, waves=2 intact)
live disable hello --hook hud     # muted only hud; on_event still answers calls
live enable hello --hook hud      # unmuted hud

live send hello ping "hi"         # 0-frame in-memory IPC (EVENT_IPC, topic="ping")
live eval 'live::reply(h, &format!("programs={}", live::program_count(h)));'
                                  # one-shot sandboxed Rust REPL (~25-50 ms)

live load oops bad.rs             # exit 1, and nothing changed:
                                  #   refused oops (nothing is loaded under that name):
                                  #   oops.rs:4:19: E0308: mismatched types: expected `u32`, found `&str`

some-model | live stream hello    # streams function-by-function as closing braces arrive
live unload hello
```

`stream` sends the whole text so far each time more arrives, and each finished item goes live
when its closing brace does. A click on a card's button reaches `on_event` with `EVENT_HIT`;
`live call` invokes `on_command` if exported (or falls back to `on_event` with `EVENT_COMMAND`);
`live send` and `send_message(...)` invoke `on_event` with `EVENT_IPC`, carrying `event_sender`,
`event_topic`, and `event_payload`.

### Unified `HookKind` table and ownership

Stage discovers a program's hooks from a single static `HOOK_SPECS` table. Every hook shares one
uniform signature: `fn(&mut State, Host<LiveCtx>)` (or `&State`) when `init() -> Box<State>` is
exported, or stateless `fn(Host<LiveCtx>)`. Non-visual background/service/command programs are
first-class residents — no render hook is required.

| Export | `HookKind` | Phase | Ownership | Purpose |
|---|---|---|---|---|
| `init() -> Box<State>` | — | Load | Per-program | Allocates persistent `Inst` state kept across patches and `disable`/`enable` |
| `priority() -> i32` | — | Load | Per-program | Optional tie-breaker for exclusive `arrange` / `world` ownership (default `0`) |
| `on_event` | `Event` | Phase 1 / 2 | Additive | Button clicks (`EVENT_HIT`), 0-frame IPC (`EVENT_IPC`), or `live call` fallback |
| `on_tick` | `Tick` | Phase 1 | Additive | Per-frame logic tick (opt in with `request_tick(h)`) |
| `on_command` | `Command` | Phase 1 | Additive | Direct `stagectl live call <name> <payload>` handler |
| `arrange` | `Arrange` | Phase 3a | **Exclusive owner** | 3D spatial window pose overrides (`pose_set_window`) |
| `world` | `World` | Phase 3b | **Exclusive owner** | Native Vulkan 3D Glyph Field world (`world_block`, `world_camera`, `world_cube`, …) |
| `hud` | `Hud` | Phase 3c | Additive | Screen-space SDF cards, Slug text, and buttons (`canvas_*`) |

Exclusive hooks (`Arrange`, `World`) resolve deterministically to the single highest-priority
enabled, unmuted, non-faulted program (tie-broken by most recently enabled/loaded), so resident
programs never silently stomp each other. `stagectl live list` prints `owners:` (`world` and
`arrange`), and programs read `ProgramSummary::{is_world_owner, is_arrange_owner}` directly.

Stage draws on demand, not on a timer. Any program that animates opts in with `request_tick(h)`.

## The 4-phase intra-frame pipeline

Stage executes resident programs in an ordered 4-phase pipeline that delivers **0-frame
intra-frame immediacy** while keeping presentation declarative with **automatic teardown**:

1. **Phase 0 (Ingest):** Input, ControlPort commands, `g3d-termd` directory updates, and `fleet`
   snapshots arrive.
2. **Phase 1 (Logic):** `on_event`, `on_tick`, and `on_command` execute against an immutable
   `HostSnapshot` and emit capability-gated `LiveEffect`s.
3. **Phase 2 (Immediate Reconcile — bounded micro-drain):** `StageApp::reconcile_live_effects`
   applies effects immediately within the same tick/frame (WM focus, 2D/3D projection, dock
   toggle, `SetProgramEnabled`, `SetHookMuted`, `SpawnTerminal`, `SetTerminalLabel`,
   `FocusTerminal`, `SpawnAgent`, notices) and delivers `SendMessage` (`EVENT_IPC`) to peer
   programs in-memory. Before each IPC pass it re-snapshots host state once so recipients
   observe post-effect truth on the same frame. The micro-drain is strictly bounded (cap = 3
   passes, 128 total effects) to prevent IPC cycles or amplification.
4. **Phase 3 (Presentation Forward Pass + Automatic Teardown):** Re-snapshots once, then runs
   `arrange` -> `world` -> `hud` in order. Whenever a program is disabled, hook-muted, unloaded,
   or faulted, its owned outputs withdraw automatically on that frame (`world_field.clear_active()`,
   HUD card removed, window poses reverted to `WmState` — zero sticky state). Any effect emitted
   during a Phase 3 render hook queues safely for Phase 2 of the next tick.

## Host capabilities (`Host<LiveCtx>`)

All read-only snapshots crossing the sandbox boundary are plain `Copy` structs carrying inline
fixed-capacity UTF-8 buffers (`Text64`, `Text128`, `Text512` — call `.as_str()` inside the
program), so no host-heap pointer ever crosses the 4 GiB SFI arena. Phase-specific mutations
(`canvas_*`, `pose_*`, `world_*`, `reply`) cleanly no-op outside their phase.

- **Always readable:** `phase`, `self_program`, `viewport`, `time_s`, `dt_s`, `fps`, `frame_ms`,
  `is_perspective`, `dock_collapsed`, `window_count`, `window_info`, `focused_window`.
- **Process table:** `program_count`, `program_info(i) -> ProgramSummary` (name, gen, enabled,
  faulted, has_state, priority, hooks/muted bitmasks, `is_world_owner`, `is_arrange_owner`,
  fuel, alloc bytes, call count, last error).
- **`g3d-termd` directory:** `local_terminal_group`, `terminal_group_count`,
  `terminal_group_name`, `terminal_count`, `terminal_info(i) -> TerminalSummary` (group,
  termd_id, label, title, cwd, window_id, open, focused, local).
- **`fleet` bridge:** `fleet_enabled`, `fleet_connected`, `fleet_local_host`, `fleet_agent_count`,
  `fleet_agent_info(i) -> FleetAgentSummary` (name, host, status, backend, session, local).
- **Unified `LiveEffect` syscalls:**
  - UI & WM: `notice`, `reply`, `redraw`, `focus_window`, `toggle_perspective`, `focus_world`,
    `toggle_dock`.
  - Process & IPC: `set_program_enabled`, `set_hook_muted`, `send_message`.
  - Host OS adapters: `spawn_terminal`, `set_terminal_label`, `focus_terminal`, `spawn_agent`
    (agent names are strictly validated against `[a-z0-9-]{1,48}`; non-blocking; degrades cleanly
    to a notice when `GLYPH_NO_FLEET=1` or the fleet binary is unavailable).

### One-shot REPL (`stagectl live eval`)

`live eval <CODE|FILE|->` (or `--file <PATH|->`) wraps an inline Rust body into a transient
sandboxed `pub fn eval(h: Host<LiveCtx>)` module (with `glyph_live_api as live`, `HookKind`,
`Host`, `LiveCtx`, and `LiveEffect` already in scope), compiles and runs it once under full
sandbox budgets (~25–50 ms), drains its `LiveEffect`s immediately through Phase 2 (including
0-frame IPC to resident programs), returns a structured verdict (`reply`, `applied_effects`,
`ipc_delivered`, `fuel`, `alloc_bytes`, `compile_ms`, `run_ms`), and unloads cleanly.

## Native Sidebar `Apps` tab & de-chromed workflow

Stage manages resident programs natively inside its own calm, borderless sidebar rather than
forcing floating process bars or inspector overlays onto the canvas:

- **Segmented sidebar strip:** Switch between **`Workspace`** (workspaces, controls, open
  surfaces, terminal groups) and **`Apps`** (`Apps N` badge when resident programs are loaded),
  either by clicking the tab strip or via `stagectl dock-tab <workspace|apps>`.
- **Zero-frame process controls:** Each row shows a slim 2px left status indicator (`RUNNING`
  emerald, `PAUSED` amber, `FAULTED` coral), exported hooks and exclusive owner tags (`[ARR]` /
  `[WLD]`), fuel usage, and inline controls:
  - **Pause / Play** (`On` / `Off` chip or clicking the row): calls `set_enabled` immediately
    with **0-frame teardown** and full `Inst` state preservation (zero recompile, zero per-frame
    snapshot work when suspended).
  - **Keep / Drop** (`Keep` / `Kept`): writes or removes `live/<name>.rs` and persists
    non-default lifecycle state in `live/state.json`.
  - **Unload (`×`)**: unloads the program immediately and withdraws its owned outputs.
- **Uncluttered canvas:** Layouts (`arrange`) and background services (`on_event` / `on_tick` /
  `on_command`) need zero HUD chrome of their own, and interactive tools (`hud`) stay parked in
  `PAUSED` until toggled on demand from the **`Apps`** tab.

### Resident OS apps (`tools/live-demo/`)

Stage ships three clean, de-chromed reference resident programs:

- **`tools/live-demo/modules/arc_stage.rs` (Zero-Chrome 3D Arc Layout):** pure spatial layout
  (`init`, `arrange`, `on_event` — zero floating HUD boxes covering the canvas). Curves live
  terminals into a 3D amphitheater, pauses to an immediate flat canvas from the Sidebar `Apps`
  tab, and resumes at its preserved angle (`arc_deg`) and edit count.
- **`tools/live-demo/os/ipc_ledger.rs` (Zero-Chrome Headless IPC Service):** pure non-visual
  resident service (`init`, `on_event` only). Receives 0-frame in-memory `EVENT_IPC` messages
  from peer programs, `stagectl live send`, and `stagectl live eval`, keeps a bounded audit
  ring, and answers `stagectl live call ipc_ledger status|log`.
- **`tools/live-demo/os/os_launcher.rs` (On-Demand Terminal & Agent Studio):** pure sandboxed
  Rust (zero `std::fs`, zero `std::process`), styled in Stage's calm borderless `ui-soft`
  palette and toggled ON/OFF on demand from the Sidebar `Apps` tab. Reads live `g3d-termd`
  terminals and `fleet` agents (sorting live agents ahead of ended ones) via `Host<LiveCtx>`,
  spawns and labels real terminals (`spawn_terminal` + `set_terminal_label`), focuses terminals
  (`focus_terminal`), requests fleet spawns (`spawn_agent`), and fires 0-frame `send_message`
  IPC to `ipc_ledger`.

Run the complete proof, in a window or with `--hidden` on Linux (all migrated demo modules
+ 3D worlds, 7/7 adversarial containment, uncluttered 3D workspace, native Sidebar `Apps` tab hit boxes & visual states,
`disable`/`enable` 0-frame teardown & `32 deg` `Inst` state preservation, on-demand
`os_launcher` terminal spawn/label + 0-frame IPC to headless `ipc_ledger`, `live eval`, and
`live/state.json` persistence across reboot):

```sh
cargo build -p glyph-host --example live_demo
cargo glyph live --export HEAD --run target/debug/examples/live_demo -- os
```

`full` in place of `os` streams a program in, arranges in 3D and patches Stage's own source. Both
leave their screenshots in `target/live-demo/`.

## A patch, and a save

```sh
# PATH is relative to the tree. edited.rs is the file's whole new text, not a diff.
live patch crates/glyph-ui/src/dock/sections.rs edited.rs          # exit 0: Stage runs it
live revert crates/glyph-ui/src/dock/sections.rs                   # the file's own text again
live patch crates/glyph-ui/src/dock/sections.rs edited.rs --keep   # and the tree is the edit
```

- The file is untouched until `--keep`. Only a `.rs` file of the tree is taken.
- A patch that does not compile exits 1: `not applied`, then, about a second later in the same
  call, the compiler's line (`…/sections.rs:131:22: E0308: mismatched types: …`).
- A patch that needs a fresh process, such as a struct gaining a field, lands only with
  `--keep`: Stage restarts into it with its layout. Without `--keep` it is dropped.

**A save** is the same transaction with the text coming from disk: edit a Stage source file
while a live Stage runs from that tree. `live list` shows the tree's last verdicts.

## Keeping

- **A resident program:** `live keep NAME` writes `live/NAME.rs` beside `stage.json`
  (`$XDG_CONFIG_HOME/glyph3d/live/`), and `live load NAME FILE --keep` does both at once.
  Non-default lifecycle state (`enabled`, `muted_hooks`, `priority`) for kept programs is saved
  in `live/state.json` beside the `.rs` files, keeping each source file pure Rust.
  `live drop NAME` removes the file and its state entry; a loaded program runs on until unloaded.
- **A patch:** `--keep` writes the file.
- **A restart** reloads kept programs from their `init`, restores saved `enabled`/`muted_hooks`/
  `priority` overrides from `live/state.json`, and loads the tree as it is on disk. Everything
  else is gone. A kept program that no longer compiles is skipped and named in `live list`.

## How a resident program is contained

- **Lent handles:** A `Host<LiveCtx>` is valid for the one call it is passed to. A program can
  only invoke `glyph-live-api` functions against it; out-of-phase mutations cleanly no-op.
- **Memory and std:** Every load and store is confined to the program's own 4 GiB SFI window.
  `unsafe`, raw pointers, and `std`'s files, network, processes, threads, environment, clocks,
  `std::io`, `std::sync`, and `std::relax` are refused at load (including inside `live eval`).
  Time comes from `time_s(h)` and `dt_s(h)`.
- **Budgets, per call:** 500,000 instructions of fuel (2,000,000 for `init`), 16 MiB of
  allocation, 50 ms of wall clock; at most 32 loaded programs; at most 32 `LiveEffect`s per hook
  call; Phase 2 IPC micro-drain capped at 3 passes / 128 effects.
- **Input validation:** `SpawnTerminal` validates group names and existing `cwd` directories;
  `SpawnAgent` enforces `[a-z0-9-]{1,48}` names with strict backend/model/cwd validation and
  never blocks the UI thread.
- **Smoke test before swap:** A new source's `init`, `arrange`, `world`, and `hud` hooks run
  once under those budgets before replacing the running generation.
- **Faults later:** A loaded program whose call fails is marked **faulted**; its last-good HUD
  stays visible until fixed or unloaded, and exclusive hooks (`arrange`/`world`) tear down
  immediately so a faulted program cannot freeze the 3D scene.

## An agent's loop

Resident programs are cheap to get wrong, so a small fast model can write and iterate on them.
Changing Stage itself deserves a stronger one.

```
write a program ─► live load / stream / eval ─► verdict ─► stagectl shot ─► look ─► edit ─► live keep
                           │ refused: compiler line in 10–100 ms, nothing changed
                           └─────────────► fix that line and send again
```

- **Resident programs:** The worst one can do is draw an ugly card or pose windows badly, and
  `live disable NAME` or `live unload NAME` immediately tears it down on the same frame.
- **A patch:** Type- and borrow-checked and atomic, but unsandboxed (runs with Stage's rights).
  Try it in memory, look, then `revert` or `--keep`.
- **A new capability:** When a program needs something `glyph-live-api` does not offer, add a
  validated function and `LiveEffect` variant there: a reviewed change to the tree.

## Limits

- **Only under relax:** A Stage built by `rustc` answers `live list` (`live: no`) and refuses
  the rest. A live Stage uses about 2.5 GB of memory and a ~6 GB warm cache.
- **Poses move pixels only:** Picking and `stagectl tree` still use the unposed WM layout.
- **Compiles block the event loop:** 15 to 120 ms per load, eval, stream part, or patch; up to
  a second for the first core patch after a start.
- **Host `&'static str` helpers inside Relax:** Because a guest's loads are confined to its 4 GiB
  SFI arena, always read host text via the `Copy` inline buffers (`Text64`/`Text128`/`Text512`
  `.as_str()`, e.g. `HookKind::name_text().as_str()`) rather than calling host-only `&'static str`
  methods inside a sandboxed guest.
- **A program can be a nuisance:** Its HUD card receives clicks over its rect and may cover the
  screen; an `arrange` owner may pose windows off-screen. Use `live list`, then
  `live disable NAME` or `live unload NAME`.
- **Two patches for one file, close together:** The second is queued and lands a moment later;
  two callers patching one file at once cannot tell their verdicts apart. A failing patch sent
  twice gets its compiler lines only the first time.
- **Relax's pixels are not always rustc's:** Compare captures against a baseline taken just
  before in the same process.
- **Long sessions grow:** Relax never frees replaced code. A restart starts clean.
