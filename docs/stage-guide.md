# Stage User Guide & Reference

Stage (`glyph3d-stage`) is a native GPU window host that arranges live terminals, 3D repository scenes, nested Wayland apps, and local pixel streams along a 3D scrolling strip.

## Overview & Groups

Stage is a pure display and window-management front end built directly on `wgpu` and Slug analytic text rendering:

- **Terminals & screens** are owned by `g3d-termd` (one daemon per group). Stage subscribes to screen snapshots and forwards input; closing or restarting Stage never stops your running shells or agents.
- **Groups (namespaces)** correspond to individual `g3d-termd` instances. Stage boots in the `default` group (override with `--stage-ns NAME`) and displays every local group plus every reachable peer-host group (`group@host`) live in the dock sidebar.
- **One Stage per group**: Stage acquires a lock beside the group's default state file (even when `--stage-state` overrides the layout path), so launching a second Stage against the same group exits with status `1` instead of conflicting.
- **Fleet awareness**: When the `rmuxai` bus is reachable, Stage reads agent status and peer-host groups through `fleet_client` without coupling the compositor or UI crates to agent internals.
- **Architecture & contributor internals**: See `docs/stage.md` for crate boundaries, rendering pipelines, and developer verification commands.

## Getting Started & Files

### Running and Installing

```sh
# Build and atomically install glyph3d-stage, stagectl, g3d-stage, assets, and this guide
cargo glyph install

# Launch the installed Stage (detached by default)
g3d-stage

# Run in the foreground or inspect what is installed
g3d-stage --fg
g3d-stage --installed

# Run directly from a source checkout
cargo run --release -p glyph-host --bin glyph3d-stage

# Uninstall installed binaries and shared assets (leaves saved state and daemons untouched)
cargo glyph install --uninstall
```

- On **Linux**, `cargo glyph install` installs under `--prefix` (default `~/.local`): binaries in `bin/`, atlas, fonts, `BUILD`, and `stage-guide.md` in `share/glyph3d/`, and a desktop entry in `share/applications/`.
- On **macOS**, `cargo glyph install` builds and atomically installs a self-contained `~/Applications/Glyph3D Stage.app` bundle (override the directory with `--app-dir`) containing `glyph3d-stage`, `stagectl`, `g3d-stage`, bundled `g3d-termd` (and sibling `g3d` if present), atlas, fonts, icon, and this guide, registers it with LaunchServices, and links `g3d-stage` and `stagectl` into `<prefix>/bin` (default `~/.local/bin`). To build a portable Apple Silicon `.dmg` for distribution, run `cargo glyph bundle --portable --dmg` (pass `--notarize <keychain-profile>` to notarize and staple both `.app` and `.dmg`).
- Stage terminals require `g3d-termd` (bundled inside `Glyph3D Stage.app` on macOS, or on `PATH` / `G3D_TERMD_BIN` on Linux).
- **Primary modifier (`Mod`)**: Defaults to `Super` on Linux and `Cmd` on macOS. Pass `--stage-mod ctrl-alt` (or switch **Primary Modifier** in Settings) on desktop environments that intercept `Super` shortcuts.

### Runtime Files & Environment

Stage creates its runtime, state, and config files inside private user directories (`0700` directories, `0600` files), never in shared world-readable `/tmp` (when `XDG_RUNTIME_DIR` is unset—such as on macOS—runtime sockets fall back to a private `0700` directory at `/tmp/glyph-stage-uid-<uid>/`).

Directory roots used below: `<state_dir>` is `$XDG_STATE_HOME/glyph-stage` (Linux default `~/.local/state/glyph-stage`; macOS `~/Library/Application Support/glyph-stage`), `<cache_dir>` is `$XDG_CACHE_HOME` (Linux default `~/.cache`; macOS `~/Library/Caches`), and `<runtime_dir>` is `$XDG_RUNTIME_DIR` (or private `0700` `/tmp/glyph-stage-uid-<uid>`).

| Purpose | Override Flag / Env | Default Location |
|---|---|---|
| Live config (`stage.json`) | `--stage-config`, `GLYPH_STAGE_CONFIG` | `$XDG_CONFIG_HOME/glyph3d/stage.json` (`~/.config/glyph3d/stage.json` on Linux; `~/Library/Application Support/glyph3d/stage.json` on macOS) |
| Layout & fold state | `--stage-state` | `<state_dir>/state-<ns>.json` |
| Session log | `--stage-log`, `GLYPH_STAGE_LOG` (`none` disables) | `<state_dir>/stage-<ns>.log` (rotates `>5 MiB` to `.log.1`; crashes write `last-crash-<ns>.log`) |
| `ControlPort` socket (`stagectl`) | `--stage-socket` (`none` disables) | `<runtime_dir>/glyph-stage/control-<ns>.sock` (bound automatically; exported as `GLYPH_STAGE_SOCKET` to Stage-spawned terminals and apps for `stagectl`) |
| `FrameRing` surface socket | `--stage-surface-socket` (`none` disables) | `<runtime_dir>/glyph-stage-<ns>-surface.sock` (bound automatically; exported as `GLYPH_STAGE_SURFACE_SOCKET` to Stage-spawned terminals and apps) |
| App launcher cache, logs & profiles | — | `<cache_dir>/glyph-stage/apps-v1.json`, per-app logs in `<state_dir>/apps/<app>-<stage_pid>-<seq>.log`, and isolated profiles in `<state_dir>/profiles/` |
| GPU pipeline cache | — | `<cache_dir>/glyph3d/stage-<adapter-key>` |
| Live WGSL shader dir | `--stage-shader-dir`, `GLYPH_STAGE_SHADER_DIR` | Built-in shaders (`stage_shapes.wgsl`, `stage_quad.wgsl`, `stage_cells.wgsl`) |

Additional environment variables:

- `GLYPH_NO_FLEET=1` — disable the `rmuxai` fleet bridge (useful for isolated or offline sessions).
- `G3D_TERMD_DIR` — override the `g3d-termd` socket directory.
- `GLYPH_PROFILE=1` — enable opt-in GPU pass timestamps (`wgpu-profiler`); `stagectl frames` already records 7-phase CPU frame timings without setting any environment variable.
- `GLYPH_TRACE` / `RUST_LOG` — filter tracing verbosity written to the session log.

## Windows, Splits & Apps

### Growing 2D Grid, Columns & Splits

Each output hosts a growing 2D grid of viewports (rows `1`..`9` via `Mod+1`..`9`, with `Shift+Mod+3` for Workspace 3 since `Mod+3` toggles 3D Perspective, plus a trailing `+1` empty viewport to the right of every populated row and below the last populated row). Every viewport fills 100% of its usable area cleanly, automatically reflowing tiled panes when panes open, close, or the dock sidebar resizes:

- **Focus & growing-grid navigation**: `Mod+Arrow` (or `Mod+H` / `Mod+J` / `Mod+L`) moves keyboard focus across panes and smoothly steps onto the `+1` empty viewport to the right or below; `Shift+Mod+Arrow` moves the focused window or column across panes and viewports.
- **Pivot-rotate**: `Mod+[` and `Mod+]` pivot the focused tiled window between side-by-side columns and vertically stacked panes (`[A | B]` ↔ `[A / B]` ↔ `[B | A]`, stepping across adjacent viewports at the outer edge).
- **Coupled resizing & equalize**: Drag any vertical column seam or horizontal stack seam with the mouse (double-click any divider to equalize), or press `Mod+Ctrl+Arrow` / `Mod+Ctrl+H/J/K/L` (`Ctrl+Mod+=` resets all columns and stacked panes to equal shares). `Mod+R` / `Shift+Mod+R` cycles width presets; `Mod+F` toggles full viewport width.
- **Live content zoom**: Press `Mod+=` (or `Shift+Mod+=` / `Mod+Numpad+`) to zoom in, `Mod+-` (or `Shift+Mod+-` / `Mod+Numpad-`) to zoom out, and `Mod+0` (or `Mod+Numpad0`) to reset the focused pane back to its Settings default (`terminal.cell_height` for terminals, `viewer.text_scale` for the File Viewer & User Guide). Zoom sizes are saved per pane across Hide/Reattach and restarts, keep tiled terminal frames fixed while reflowing `cols × rows`, never affect background panes while a modal or search input is open, and pass straight through to focused nested Wayland apps. Scriptable via `stagectl zoom <in|out|reset|get|set <PX>>`.
- **Presentation**: `Mod+E` switches a stacked column to tabbed mode; `Shift+Mod+F` toggles floating; `Mod+Enter` toggles Stage fullscreen plus OS fullscreen for that output (leaving restores OS fullscreen only if `Mod+Enter` entered it, and on `desk://` streams also enters input capture when `desk.auto_capture_on_fullscreen` is on). `Mod+F` stays windowed full viewport width inside Stage.

### Terminals, Selection & Splits

- `Mod+T` spawns a new terminal in Stage's active group (`Mod+N` or `Mod+Shift+O` opens a new Stage window).
- `Mod+D` splits right (vertical split, side-by-side) and inherits the focused terminal's working directory.
- `Shift+Mod+D` splits down (horizontal split, stacked in the same column) and inherits the focused terminal's working directory.
- Terminals created outside Stage inside Stage's active group open automatically without stealing focus and display a `new` badge until focused.
- **Text selection & clipboard**:
  - Drag across terminal cells to select text (double-click selects a word, triple-click selects a logical line across soft wraps, fourth click resets to cell mode). `Shift+Click` extends an active selection, and `Cmd/Super+Alt+Drag` selects a rectangular column block.
  - Hold `Shift` while clicking or dragging inside mouse-tracking TUIs (`vim`, `tmux`, `htop`) to bypass TUI mouse reporting and select terminal text directly. Clicking an unfocused mouse-tracking terminal focuses it without sending a stray click into the TUI.
  - Press `Cmd+C` / `Cmd+V` on macOS or `Ctrl+Shift+C` / `Ctrl+Shift+V` on Linux to copy (which automatically clears the selection) and paste. On Linux, selecting text writes to `PRIMARY` (`terminal.copy_on_select`, on by default on Linux and off on macOS) and middle-click pastes from `PRIMARY`.
  - Terminal `OSC 52` clipboard writes (for example from remote `tmux` or `nvim`) are forwarded when `terminal.osc52_clipboard` is enabled (on by default; read queries `?` are always blocked).
- **macOS keyboard editing**: `terminal.macos_option_as_alt` defaults to `"both"` so `Option` acts as `Alt`/Meta in terminals while automatically disabling for Option-composed characters inside Stage UI inputs (Command Palette, Settings, Guide, and File Viewer search). In legacy shells (`kitty_keyboard == 0`), `Option+Left`/`Option+Right` jump words, `Cmd+Backspace` deletes to line start, and unbound `Cmd+<char>` chords are suppressed. Stage UI text inputs also support `Cmd`/`Ctrl`+`C`/`V`/`X` and `Cmd+Backspace` / `Ctrl+U`.

### Mouse Interactions

- **Drag title bar**: Reorder a tiled window onto another column/edge, or drag a floating window across the viewport.
- **Drag split divider (tiled panes)**: Hover any vertical column seam or horizontal stack seam to get a resize cursor (`ColResize` / `RowResize`), drag to resize both neighboring panes smoothly in lockstep while keeping the viewport filled 100%, or double-click any divider to equalize all splits in the viewport (`Ctrl+Mod+=` / `stagectl wm equalize`).
- **Drag border / corner (floating windows)**: Resize floating windows directly by dragging any edge or corner. `Mod+Left-drag` moves a floating window and `Mod+Right-drag` resizes it. Tiled splits also adjust via `Mod+Ctrl+Arrow` / `Mod+Ctrl+H/J/K/L`, `Mod+R` / `Shift+Mod+R` / `Mod+F`, or `stagectl wm resize|seam|pivot|equalize|width|full-width`.
- **Clickable terminal & guide links (`Ctrl+Click` / `Cmd+Click`)**: Hold `Ctrl` or `Cmd`/`Super` over any `OSC 8` hyperlink, URL (`http(s)://`, `mailto:`), or file path (`src/main.rs:42`, `docs/stage.md#L10-L20`, `file://...`) inside a terminal to underline it and preview its target in the dock notice banner. Click to open web URLs in your default browser (or show an actionable loopback notice for remote OAuth callbacks unless `links.remote_oauth_ssh_forward` is enabled in Settings → Behavior & Dock) and open local Markdown/text files in Stage's floating File Viewer modal (or launch it directly via `stagectl viewer open <PATH> [--line N] | close`). Links inside the User Guide and File Viewer are directly clickable, with `< Back` history navigation for relative file links.
- **Right-click menu**: Right-click a window's title bar, a terminal's body, or a terminal or window row in the dock for its menu: `Copy` (with a selection) and `Paste`, `Rename…`, `Split Right` / `Split Down`, `Open` (a hidden terminal) or `Focus`, `Hide Window` (`Close Window` for apps), and `Kill Terminal`, which takes two clicks within 3 s like `Mod+X`. A program that asked for mouse reports (`vim`, `tmux`, `htop`) keeps right-clicks in its body; hold `Shift` or use the title bar for Stage's menu. The arrows, `Enter` and `Esc` work the open menu; a click outside closes it.
- **Renaming terminals**: `Rename…` (menu) or `Rename Terminal…` (palette, for the focused terminal) opens a one-line prompt holding the terminal's label: `Enter` sets it, an empty name clears it (the window shows the program's own title again), `Esc` cancels. The label lives in `g3d-termd` (protocol 1.13), so TinyTab, `g3d rename` and every Stage show it at once; `stagectl rename <LABEL> [--window ID | --target GROUP/ID] [--clear]` does the same from scripts.
- **Cancel active drag**: Press `Esc` while dragging to revert a dock drag or pre-drop tiled reorder; pressing `Esc` during a floating window move or resize ends the drag in place.

### Input Capture (Streamed Desktops)

When working inside a streamed remote desktop (`desk://`), input capture forwards every key, modifier, wheel, and mouse button — including simultaneous multi-button chords — directly to the remote desktop while keeping one local escape hatch:

- **Enter & release**: Press `Mod+Enter` on a `desk://` pane to enter Stage + OS fullscreen with input capture (`desk.auto_capture_on_fullscreen`, default `true`), or press `Ctrl+Alt+Super+Backspace` (`Ctrl+Opt+Cmd+Delete` on macOS) or run `Toggle Input Capture` in the Command Palette to toggle capture without changing layout. Releasing capture drops capture and relative mouse lock while leaving Stage + OS fullscreen intact so outer shortcuts work right away. If `toggle_input_capture` is unbound in `stage.json`, the built-in default chord remains active as the local release escape hatch while capture is in effect.
- **Visual cue & fullscreen chrome**: While capture is active, Stage draws a persistent 2 px accent perimeter around the captured pane (or viewport) and a non-clickable entry/resume banner (`y = 40` px) that dismisses on the first discrete forwarded input (key press, click, or scroll). While fullscreen-captured, the outer dock and minimap hide so edge clicks reach the remote desktop cleanly.
- **Pause, resume & exit**: OS blur (such as `Cmd+Tab` or a macOS Space transition) and Stage modals pause capture — releasing remote keys and unlocking the local cursor — and resume automatically when focus returns. Focusing another Stage window or closing the stream ends capture permanently.
- **Relative mouse**: When the remote desktop hides its cursor while captured (`desk.auto_relative_mouse`, default `true`), or when toggled manually via `Toggle Relative Mouse` in the Command Palette, Stage locks and hides the local pointer (`CursorGrabMode::Locked`) and streams raw `DeviceEvent::MouseMotion` deltas. Blur, modals, release chord, window close, lock errors, and exit all unconditionally unlock and restore the local pointer.
- **macOS shortcuts & opt-in system-key tap**: Stage strips winit's default `NSMenu` key equivalents (`Cmd+Q`, `Cmd+H`, `Cmd+Opt+H`) once at startup so `Cmd+Q` (`QuitStage`) and `Cmd+H` (`HideStage`, replacing `FocusLeft`'s `Mod+H` alias on macOS) act on outer Stage when uncaptured and pass through to the remote desktop when captured. Because `Cmd+Opt+H` is also stripped, `Cmd+Opt+H` no longer hides other apps from Stage via the keyboard (the macOS application menu's *Hide Others* item still does) and passes through when captured; `CapsLock` toggles are forwarded via a zero-permission local `FlagsChanged` monitor. To also forward shortcuts macOS itself intercepts before Stage sees them (`Ctrl+Arrows`, `Ctrl+1..9`, `Cmd+Space`, `Ctrl+Space`, `Cmd+Shift+3/4/5`, `Cmd+` `` ` ``, system F-keys), enable `desk.macos_event_tap` in Settings → Behavior & Dock (off by default; requires macOS Accessibility permission, prompted once when enabled and never at startup or on capture). `Cmd+Tab` always stays with macOS; the tap exists only while capture is in effect, handles the release chord directly in its callback, and ends capture with a notice if macOS disables it for slowness.
- **Introspection**: `stagectl inspect` and `stagectl tree` report `input_capture_window`, `input_capture_active`, and `input_capture_relative_mouse`.

### Command Palette, 3D Repos & Wayland Apps

- **Command Palette** (`Mod+K` or `Mod+Space`): Omnibus command launcher with interactive scope tabs (**All**, **Recent**, **@ Fleet**, **Layout**, **# View**, **/ Repos**, **> Run**). Press `Tab`/`Shift+Tab` to cycle scopes, `Alt+1`–`Alt+7` (or `Ctrl+1`–`Ctrl+7`) to jump directly to a scope, click any scope chip, or type a prefix (`@`, `#`, `/`, `>`) to filter live across open terminals & content panes (local/remote terminals, agent chats, 3D repos, Wayland windows, streams, tabs, floats), detached live `g3d-termd` terminals (`attach`), workspaces, local fleet agents, built-in Stage actions, cached desktop apps (`App: ...`), running child processes (`Kill: ...`), and group stops (`Stop group: ...`).
- **Freeform palette commands**:
  - `run <command>` or `> <command>` launches an arbitrary command.
  - `repo <path>` opens a live 3D repository scene at `<path>` (`~` expands to `$HOME`).
- **3D Repo scene**: `Shift+Mod+B` opens the repository detected from `--stage-repo` or the current working directory (if none is found, Stage opens the palette prefilled with `repo `).
- **Nested Wayland apps (Linux)**: Stage hosts an embedded Wayland display (`--stage-wayland NAME`, or `--stage-wayland none` to disable) and launches desktop apps directly as native strip windows. Use `Refresh App Cache` in the palette or `stagectl apps --refresh` after installing new desktop applications.

## Camera & Views

- **2D Orthographic vs 3D Perspective**: Stage starts in crisp 2D orthographic mode by default (`--stage-perspective` starts directly in 3D). Press `Mod+3` (or `Mod+P`) to toggle between orthographic and 3D perspective views.
- **Orbit & zoom in 3D**:
  - `Alt+Left-drag` orbits camera yaw and pitch around the strip (automatically switching into 3D perspective when dragged from ortho).
  - `Alt+Wheel` zooms perspective camera distance smoothly.
  - `Shift+Mod+0` resets camera orbit, pan, and zoom back to the default framing.
- **Overview modes**:
  - `Mod+O` toggles workspace overview for the active workspace.
  - `Mod+G` toggles Fit-All overview, pulling the camera back to frame all open windows across workspaces.
- **Navigation mode**: Switch between **Camera Pan** (default, camera glides across fixed columns) and **Row Slide** (active workspace row slides horizontally) via Settings (`wm.navigation_mode`) or `Toggle Navigation Mode` in the Command Palette.
- **Multiple outputs**: Press `Shift+Mod+O` to open an additional OS window sharing the same Stage session, workspaces, and dock.

## Hide vs Permanent Kill

Because `g3d-termd` owns every terminal process independently of Stage, hiding a window and permanently killing a terminal are distinct actions:

- **Hide window (`Mod+W` or open-window `×`)**:
  - Closes only the Stage window. The underlying terminal keeps running in `g3d-termd` and remains listed in the dock under its group so you can click it to reattach at any time.
  - For nested Wayland apps, `Mod+W` sends a graceful close request so applications can prompt to save unsaved work.
- **Permanent kill (`Mod+X` twice within 3 s)**:
  - Pressing `Mod+X` once arms permanent termination for 3 seconds, shows hazard stripes on the armed window, and displays an orange `KILL:` countdown notice in the dock notice banner (`Esc` cancels immediately).
  - Pressing `Mod+X` a second time before the countdown expires permanently kills the focused terminal in `g3d-termd` or terminates the focused app.
- **Stopping hidden terminals & groups**:
  - Clicking `×` on a hidden terminal in the dock or on a group header uses the same two-step 3-second confirmation (`Esc` or clicking another control disarms).
  - From the shell, `stagectl stop-group <GROUP>` also requires two invocations within 3 seconds.
- **Closing state**: While `g3d-termd` completes a kill, the window preserves its last frame with a `Closing.` indicator until confirmed closed; if `g3d-termd` refuses, the window stays intact and reports why.

## Dock, Minimap & Settings

### Dock Sidebar (`Mod+B` or `Mod+\`)

- Lists all live groups (local and `group@host`), open windows, and hidden terminals.
- Click a group header to fold or unfold it (fold states save to `state-<ns>.json`).
- Click an open surface to focus and raise it; click a hidden terminal to reattach it as a window.
- Drag the dock's inner border to resize its width, or drag the dock header to snap it between the Left and Right edges.
- Collapsing the dock (`Mod+B`) shrinks it to a compact edge pull-tab. Dock edge, width, collapsed state, and minimap visibility persist in `stage.json` and reload live when edited externally.

### Workspace Minimap (`Mod+M`)

- Floating overview card displaying workspaces, active viewport bounds, and window rectangles with focus and urgency highlights.
- Click any workspace or column in the minimap to jump directly there.

### Native Settings Window (`Mod+,`)

- Floating, draggable two-pane configuration window covering **Keybindings**, **Colors & Theme**, **Fonts & Text**, **Layout & 3D**, and **Behavior & Dock**.
- **Search**: Type immediately (or press `/` / `Ctrl+F`) to fuzzy-filter across all keybindings and settings; `Ctrl+U` clears the query; `Esc` clears the query first, then closes Settings.
- **Live Keybinding Recorder**: Click any shortcut badge to start recording. Held modifiers (`Ctrl`, `Alt`, `Shift`, `Super`/`Cmd`) highlight live as you hold them; press a trigger key and release to commit automatically (`Esc` cancels). Conflicting bindings are flagged immediately.
- **Live Property Controls & Atomic Save**: Toggles, enum cyclers, numeric steppers, and inline hex/float text fields apply live immediately. Use per-row `Rst`, `Reset Tab`, or `Reset All` to revert, and click **Save** to write `stage.json` atomically. If `stage.json` was edited externally on disk since Stage last read it, Save refuses to overwrite your external edits and reports why.

### Perf HUD & In-App User Guide

- **Perf HUD** (`Mod+F1`): Floating card displaying FPS, frame timings, draw counts, and live diagnostics.
- **In-App User Guide**: Open **Open User Guide** from the Command Palette (`Mod+K`) or run `stagectl guide open [SECTION]` to browse this document natively inside Stage with section tabs, search filtering (press `/` or `Ctrl+F`, or click the search box; `Ctrl+U` clears), mouse-wheel scrolling, and keyboard navigation (`Up`/`Down`, `PgUp`/`PgDn`, `Home`/`End`, `Tab`/`Shift+Tab`, `Esc`).

## CLI, Agents & Tour

### Controlling Stage with `stagectl`

Stage automatically binds its per-group Unix `ControlPort` socket (`control-<ns>.sock`) and exports `GLYPH_STAGE_SOCKET` into every Stage-spawned terminal and app, so `stagectl` works out of the box inside Stage terminals with zero flags. From outside Stage, target a specific instance via `--socket PATH` or `--group NAME` (mutually exclusive; resolution order: `--socket` or `--group` > `GLYPH_STAGE_SOCKET` > `default`). Add `--json` to print raw `ControlResponse` JSON for scripting:

```sh
# Health check, active sockets/ports, telemetry summary, and window geometry tree
stagectl ping
stagectl ports
stagectl --json inspect
stagectl --json tree

# Drive focus, splits, workspaces, overview, 3D camera, and overlays
stagectl wm focus right
stagectl wm overview
stagectl wm projection 3d
stagectl wm reset-camera
stagectl spawn term --split v --cwd .
stagectl attach <ID>
stagectl rename "build worker"            # the focused terminal; --target dev/t3, --window 7
stagectl rename --clear --target dev/t3
stagectl guide open keybindings
stagectl settings open colors
stagectl save

# Toggle individual debug overlays without disturbing other flags
stagectl debug --perf-hud on
stagectl debug --off

# Capture an offscreen GPU PNG screenshot of the active output
stagectl shot ./stage-frame.png

# Apply a live configuration patch (add --persist to write stage.json)
stagectl config patch '{"wm":{"gap":16}}'
stagectl config patch '{"theme_preset":"high_contrast"}' --persist

# Live-reload a custom WGSL shader and revert to built-in
stagectl shader reload shapes ./stage_shapes.wgsl
stagectl shader reset shapes

# Watch live WmEvent NDJSON events
stagectl watch

# What is on screen that a pointer can act on: layer, id, rect in output pixels, label
stagectl elements
stagectl --json elements --output 1

# Synthetic input (only on a Stage started with --stage-allow-input-injection)
stagectl input click --id dock:toggle_settings  # move onto the element, press, release
stagectl input click 640 420 --button right
stagectl input move --id palette:query
stagectl input scroll 0 -3 --id palette:scroll_area
stagectl input key Mod+K                        # Mod is this Stage's WM modifier
stagectl input key Shift --press; stagectl input click 300 200; stagectl input key Shift --release
stagectl input text "spawn agent"               # committed text, as an input method commits it
stagectl input text -- -n --json                # text that starts with a dash goes after --
```

- **Interactive Tour (`stagectl tour`)**: Run `stagectl tour` (or `stagectl tour --step N`) to display a live, non-destructive HUD walkthrough card anchored in the top-right corner (`[Try It]`, `[Back]`, `[Next]`/`[Finish]`, `[Close]`). The tour reacts live as you try actions and removes its overlay cleanly on `[Close]`, `[Finish]`, or `Ctrl+C`.
- **Templates & probes**: Attach custom declarative JSON HUD cards with `stagectl template set <FILE|->` (clicks on custom hit boxes emit `WmEvent::TemplateClicked`) and live telemetry alert rules with `stagectl probe set ...` (evaluating expressions over `inspect` fields).
- **Live shaders & config safety**: Both `stage.json` and WGSL shaders are validated before taking effect; an invalid edit reports an error notice in the dock notice banner while leaving the running compositor intact.
- **Synthetic input (`stagectl input`, `stagectl elements`)**: `input` makes the window events a hand would make (pointer motion, button down and up, the wheel, key down and up with the modifier keys and their reports around it, committed text) and hands them to the same entry real window events arrive at, so what they reach is decided by Stage's own routing: the palette, a modal, the dock, a title bar, or the focused terminal. **It is off unless Stage was started with `--stage-allow-input-injection`** (a flag only: no environment variable or `stage.json` key turns it on), because a synthetic key reaches a focused terminal exactly as a typed one does; without the flag every `input` is refused with an error naming it, and `stagectl ports` reports `input_injection`. It is meant for UI tests on a private Stage (the `ui_drive` example, `docs/stage.md` § Test). A pointer event names a point in the output's logical pixels or the `--id` of an element; Stage resolves the id when it runs the event, against tables it rebuilds from its state at that moment (it draws its own chrome for them and runs no frame), picks a point of the element that is not under something else, and refuses with what covers it when there is none. The reply says what was delivered, where, and which element was under the pointer (`layer`, `id`, `rect`, `label`). That `hit`, and the "covered by" refusal, are read from the tables in the order button routing offers a left press to its receivers (the palette, the context menu, the spawn modal, the File Viewer, the Guide, Settings, a template card's hit boxes, the perf HUD's card, the dock, the empty viewport's buttons, the minimap, then title bars and windows by the camera's ray). They are not a run of routing, so they do not know what routing decides from state outside the tables: a capture in progress (a drag or dock resize, whose release goes to the capturer), a right press, held modifiers (`Alt` orbit, the WM chord's move and resize, a `Ctrl` click on a link), the resize border around a window, and a dock or floating window declining a press inside its rect. `elements` lists every hit box of every layer drawn (the dock, the minimap, the palette, Settings, the Guide, the File Viewer, the spawn modal, the context menu, cards) and of every title bar, topmost first, with its rect in output pixels and the text drawn in it. It needs no flag because it only reads: the table is what the last frame drew, nothing is rebuilt or redrawn for it, and `frame_pending` on an output says a newer frame is still to come (ask again after it; at rest that is one refresh, and through an animation it stays true from frame to frame while frames are drawn at the display's rate); `stagectl --json tree` carries the same `abs_rect` and `label` on each layer's `hit_boxes` and `title_bar_hit_boxes` on each window. Text that starts with a dash (`-n`, `--json`) is taken for an option unless it follows `--`. What an event holds down stays down: `key --press` and `input down` hold the key, the modifiers and the button until the matching `--release` or `input up`; nothing lets go of them when the client disconnects or a later command fails, and there is no "release all" (Stage's window losing focus clears held modifiers, as for a real keyboard). A synthetic chord with modifiers also ends with the window system's report of the modifiers still held (none, after a tap), which clears modifiers a person is really holding at that moment; on a Stage someone is typing at, expect that. On the wire one request is one line, for example `{"id":1,"command":{"type":"input","event":{"kind":"click","id":"dock:toggle_settings"}}}`; the events are `pointer_move`, `pointer_down`, `pointer_up`, `click`, `scroll`, `key` and `text` (`crates/glyph-port/src/input.rs`), with the names `glyph_ui::inspect::UiEvent` uses; a field an event does not have is an error.
- **Scripting & agent notes**: Global `--group` before a subcommand selects which Stage socket to connect to, while `--group` after `attach` selects which terminal group to search (for example `stagectl --group work attach <ID> --group sidecar`). In `stagectl --json tree`, unfolded groups list their visible terminals while groups folded in the dock keep their count and omit their terminals.

### Fleet & Multi-Host Terminals

- When connected to the `rmuxai` bus, Stage shows live status badges on terminals matched to local agents and adds local agent jump targets to the Command Palette.
- Peer-host groups appear in the dock as `group@host` and stream terminal screens through the bus's `stream.sock` (no separate SSH setup required).
- If a peer host leaves the fleet while a remote terminal window is open, Stage keeps the window's last rendered screen with a `not reachable` notice and automatically reattaches when the host returns.

### Automated Verification & Benchmarking

- Run `cargo test -p glyph-host --test stage_perf -- --ignored --nocapture` to boot an isolated Stage (it opens a window) and print its frame timings.
- For headless visual verification on Linux, run Stage inside a virtual Wayland session (`kwin_wayland --virtual ...`) with private `0700` `HOME`, `XDG_*`, `G3D_TERMD_DIR`, and `GLYPH_NO_FLEET=1`, then drive checks with `stagectl shot`, `stagectl --json tree`, and `stagectl --json inspect`. The `ui_drive` example does all of it for a JSON script of input, expectations and screenshots (`docs/stage.md` § Test).

## Companion: TinyTab

TinyTab is a lightweight companion terminal-tab and fleet client maintained in its own repository. Stage and TinyTab share the exact same underlying infrastructure:

- **Shared terminal daemons**: Both attach to the same `g3d-termd` groups. Terminals opened in TinyTab or via the `g3d` CLI appear live in Stage's dock, and terminals opened in Stage appear in TinyTab. A terminal's label (set from either, or `g3d rename`) shows in both at once.
- **Shared fleet model**: Both read the same `rmuxai` bus state via `fleet_client::Fleet`, keeping agent statuses and peer-host groups consistent across both interfaces.
- **Independent lifecycle**: Because neither client owns PTY processes, you can switch freely between Stage and TinyTab—or run both side by side—without interrupting active shells or agent tasks.

## CLI Flags Reference

`glyph3d-stage` accepts the following command-line flags (`g3d-stage` forwards all of these flags, plus `--fg` and `--installed`). When both a CLI flag and its corresponding environment variable are set, the CLI flag wins.

<!-- BEGIN:stage-cli -->
| Flag | Value | Default | Description |
|---|---|---|---|
| `--stage-ns` | `NAME` | `default` | `g3d-termd` namespace for Stage's terminals |
| `--stage-repo` | `DIR` | — | Repository directory to open as a live 3D Repo window |
| `--stage-socket` | `PATH` | — | Unix socket path for the ControlPort JSON server (`stagectl`; defaults to per-group socket, `none` disables) |
| `--stage-surface-socket` | `PATH` | — | Unix socket path for the out-of-process SurfacePort (`FrameRing`) server (defaults to per-group socket, `none` disables) |
| `--stage-wayland` | `NAME` | — | Nested Linux Wayland display socket name (`none` disables) |
| `--stage-app` | `CMD` (repeatable) | — | Wayland app command to launch at start (repeatable) |
| `--stage-mod` | `MOD` | — | Primary WM modifier key: `super` (default) or `ctrl-alt` (KDE-safe) |
| `--stage-state` | `PATH` | — | JSON file that saves and restores workspaces and terminal bindings |
| `--stage-shader-dir` | `DIR` | — | Directory of live-reloaded Stage WGSL shaders (`GLYPH_STAGE_SHADER_DIR`) |
| `--stage-config` | `PATH` | — | JSON live-configuration file to watch (`GLYPH_STAGE_CONFIG`) |
| `--stage-isolated` | — | `false` | Isolate config under `<config_dir>/instances/<ns>/` (seeds `stage.json` once from base config if absent) |
| `--stage-log` | `PATH` | — | Session log path, or `none` (`GLYPH_STAGE_LOG`) |
| `--stage-dev-plugins` | — | `false` | Enable dev-only `cdylib` UI hot-reload |
| `--stage-plugin-dir` | `DIR` | — | Allowlisted directory for dev `cdylib` plugins |
| `--stage-ui-plugin` | `PATH` | — | Initial, watched UI chrome `cdylib` |
| `--stage-perspective` | — | `false` | Start in the 3D perspective camera instead of the orthographic one |
| `--stage-allow-input-injection` | — | `false` | Take synthetic pointer, key and text input over the control socket (`stagectl input`; for UI tests on a private Stage) |
<!-- END:stage-cli -->

## Keybindings Reference

Default chords below use `Super` (`Cmd` on macOS, or `Ctrl+Alt` when `--stage-mod ctrl-alt` or `keybinds.wm_mod: "ctrl-alt"` is active). Overrides are stored sparsely under `keybinds.overrides` in `stage.json` keyed by **ID**, and can be recorded live in Settings (`Mod+,`).

<!-- BEGIN:stage-keybinds -->
| Group | Action | Default | Alias | ID | Description |
|---|---|---|---|---|---|
| Navigation | Focus Left | `Super+Left` | `Super+H` (Linux) | `focus_left` | Move keyboard focus to the neighbor on the left |
| Navigation | Focus Right | `Super+Right` | `Super+L` | `focus_right` | Move keyboard focus to the neighbor on the right |
| Navigation | Focus Up | `Super+Up` | — | `focus_up` | Move keyboard focus to the window or workspace above |
| Navigation | Focus Down | `Super+Down` | `Super+J` | `focus_down` | Move keyboard focus to the window or workspace below |
| Navigation | Focus Next Output | — | — | `focus_next_output` | Switch keyboard focus to the next Stage output window |
| Window | Move Window Left | `Shift+Super+Left` | — | `move_left` | Move the focused window or column left |
| Window | Move Window Right | `Shift+Super+Right` | — | `move_right` | Move the focused window or column right |
| Window | Move Window Up | `Shift+Super+Up` | — | `move_up` | Move the focused window up |
| Window | Move Window Down | `Shift+Super+Down` | — | `move_down` | Move the focused window down |
| Window | Move Window to Next Output | `Shift+Super+M` | — | `move_window_to_next_output` | Move the focused window to the next Stage output window |
| Window | Pivot Window Left | `Super+[` | — | `pivot_left` | Stack focused window into left neighbor or pivot stacked window left |
| Window | Pivot Window Right | `Super+]` | — | `pivot_right` | Stack focused window into right neighbor or pivot stacked window right |
| Window | Resize Split Left | `Ctrl+Super+Left` | `Ctrl+Super+H` | `resize_left` | Move the focused column's adjacent vertical split seam left |
| Window | Resize Split Right | `Ctrl+Super+Right` | `Ctrl+Super+L` | `resize_right` | Move the focused column's adjacent vertical split seam right |
| Window | Resize Split Up | `Ctrl+Super+Up` | `Ctrl+Super+K` | `resize_up` | Move the focused pane's adjacent horizontal stack seam up |
| Window | Resize Split Down | `Ctrl+Super+Down` | `Ctrl+Super+J` | `resize_down` | Move the focused pane's adjacent horizontal stack seam down |
| Window | Equalize Split Sizes | `Ctrl+Super+=` | — | `equalize_splits` | Reset all tiled columns and stacked panes in the viewport to equal shares |
| Window | Consume / Expel Left | — | — | `consume_or_expel_left` | Pull neighbor into column or expel window left |
| Window | Consume / Expel Right | — | — | `consume_or_expel_right` | Pull neighbor into column or expel window right |
| Window | Cycle Column Width (Next) | `Super+R` | — | `cycle_width_forward` | Advance focused column to the next width preset |
| Window | Cycle Column Width (Prev) | `Shift+Super+R` | — | `cycle_width_backward` | Step focused column to the previous width preset |
| Window | Toggle Full Width | `Super+F` | — | `toggle_full_width` | Toggle full viewport width on the focused column |
| Window | Toggle Floating | `Shift+Super+F` | — | `toggle_floating` | Switch focused window between tiled and floating |
| Window | Toggle Tabbed Column | `Super+E` | — | `toggle_tabbed` | Switch focused column between stacked and tabbed mode |
| Window | Cycle Pane Z-Stack (Next) | `Super+Z` | — | `cycle_z_stack_next` | Cycle to the next layer in the focused pane's Z-stack (opens Agent Chat on fleet terminals) |
| Window | Cycle Pane Z-Stack (Prev) | `Shift+Super+Z` | — | `cycle_z_stack_prev` | Cycle to the previous layer in the focused pane's Z-stack |
| Window | Pop Out / Re-Stack Pane Layer | `Alt+Super+Z` | — | `toggle_z_stack_pop_out` | Pop a Z-stack companion layer out side-by-side or tuck a popped-out pane back into its stack |
| Window | Reorder Pane Z-Stack Layer | `Ctrl+Super+Z` | — | `swap_z_stack_layer` | Swap the active layer one step deeper inside the focused pane's Z-stack |
| Window | Toggle Fullscreen | `Super+Enter` | — | `toggle_fullscreen` | Toggle Stage and OS fullscreen for the focused window (captures desk:// streams) |
| Stage | Toggle Input Capture | `Ctrl+Alt+Super+Backspace` | — | `toggle_input_capture` | Capture or release all keyboard and mouse input on the focused desktop stream |
| Window | Close Focused Window | `Super+W` | — | `close_focused` | Hide focused terminal (keeps PTY running) or close window |
| Window | Kill Focused (Permanent) | `Super+X` | — | `kill_focused` | Press twice within 3s to permanently kill focused terminal or app |
| Stage | Quit Stage | — (`Cmd+Q` on macOS) | — | `quit_stage` | Quit Stage cleanly (saves layout state) |
| Stage | Hide Stage | — (`Cmd+H` on macOS) | — | `hide_stage` | Hide Stage application window (macOS) |
| Clipboard | Copy Selection | `Ctrl+Shift+C` (`Cmd+C` on macOS) | — | `copy` | Copy selected terminal or input text to clipboard (clears selection) |
| Clipboard | Paste Clipboard | `Ctrl+Shift+V` (`Cmd+V` on macOS) | — | `paste` | Paste clipboard text into focused terminal or text field |
| Stage | Toggle Command Palette | `Super+K` | `Super+Space` | `toggle_palette` | Open or close the live command palette overlay |
| Stage | Toggle Settings Window | `Super+,` | — | `toggle_settings` | Open or close this floating Stage Settings window |
| Stage | Toggle Dock Sidebar | `Super+B` | `Super+\` | `toggle_dock` | Collapse or expand the Stage dock sidebar |
| Stage | Toggle Minimap | `Super+M` | — | `toggle_minimap` | Show or hide the Stage workspace minimap overlay |
| Stage | Toggle Perf HUD | `Super+F1` | — | `toggle_perf_hud` | Show or hide the performance & telemetry HUD card |
| Stage | Toggle 3D Perspective | `Super+3` | `Super+P` | `toggle_projection` | Toggle between Ortho 2D and 3D Perspective Stage |
| Stage | Toggle Overview | `Super+O` | — | `toggle_overview` | Toggle zoomed-out workspace overview mode |
| Stage | Fit-All Overview | `Super+G` | — | `toggle_fit_all_overview` | Pull camera back to fit all (or most) open windows across workspaces |
| Stage | Reset Camera | `Shift+Super+0` | — | `reset_camera` | Reset 3D camera orbit, pan, and zoom to defaults |
| Stage | Zoom In Content | `Super+=` | `Shift+Super+=`, `Super+NumpadAdd` | `content_zoom_in` | Increase font size of the focused terminal, file viewer, or guide |
| Stage | Zoom Out Content | `Super+-` | `Shift+Super+-`, `Super+NumpadSubtract` | `content_zoom_out` | Decrease font size of the focused terminal, file viewer, or guide |
| Stage | Reset Content Zoom | `Super+0` | `Super+Numpad0` | `content_zoom_reset` | Reset focused terminal, file viewer, or guide font size to default |
| Stage | New Stage Window | `Super+N` | `Shift+Super+O` | `add_output_window` | Open an additional Stage OS output window |
| Stage | New Terminal | `Super+T` | — | `spawn_terminal` | Spawn a new live terminal window |
| Stage | Split Terminal Right (Vertical) | `Super+D` | — | `split_terminal_vertical` | Open a new terminal side-by-side right of the focused pane (inherits CWD) |
| Stage | Split Terminal Down (Horizontal) | `Shift+Super+D` | — | `split_terminal_horizontal` | Open a new terminal stacked below the focused pane in its column (inherits CWD) |
| Stage | Open 3D Repo | `Shift+Super+B` | — | `spawn_repo_scene` | Open a new 3D Repo scene window |
| Stage | Save Layout State | — | — | `save_state` | Write current WM layout & session bindings to disk |
| Workspace | Switch to Workspace 1 | `Super+1` | — | `workspace_1` | Activate workspace 1 on the active output |
| Workspace | Switch to Workspace 2 | `Super+2` | — | `workspace_2` | Activate workspace 2 on the active output |
| Workspace | Switch to Workspace 3 | `Shift+Super+3` | — | `workspace_3` | Activate workspace 3 on the active output |
| Workspace | Switch to Workspace 4 | `Super+4` | — | `workspace_4` | Activate workspace 4 on the active output |
| Workspace | Switch to Workspace 5 | `Super+5` | — | `workspace_5` | Activate workspace 5 on the active output |
| Workspace | Switch to Workspace 6 | `Super+6` | — | `workspace_6` | Activate workspace 6 on the active output |
| Workspace | Switch to Workspace 7 | `Super+7` | — | `workspace_7` | Activate workspace 7 on the active output |
| Workspace | Switch to Workspace 8 | `Super+8` | — | `workspace_8` | Activate workspace 8 on the active output |
| Workspace | Switch to Workspace 9 | `Super+9` | — | `workspace_9` | Activate workspace 9 on the active output |
<!-- END:stage-keybinds -->

## Settings Reference

Every configurable property in `stage.json` and the native Settings window (`Mod+,`), grouped by Settings tab. The table shows Settings UI display labels; when editing `stage.json` or calling `stagectl config patch`, use the serialized JSON enum tokens—`theme_preset` (`"dark"`, `"high_contrast"`, `"warm"`), `keybinds.wm_mod` (`"super"`, `"ctrl-alt"`), `dock.side` (`"left"`, `"right"`), `wm.navigation_mode` (`"camera_pan"`, `"row_slide"`), and PascalCase `wm.centering` (`"Never"`, `"OnOverflow"`, `"Always"`)—or inspect live JSON with `stagectl config get`.

<!-- BEGIN:stage-settings -->
| Tab | Key | Label | Default | Values / Range | Description |
|---|---|---|---|---|---|
| Colors & Theme | `theme_preset` | Theme Preset | `Dark` | `Dark` / `High Contrast` / `Warm` / `Catppuccin Mocha` / `Tokyo Night` / `Gruvbox Dark` / `Nord` / `Dracula` / `Solarized Dark` / `Kanagawa` / `One Dark` / `Rose Pine` | Built-in base color palette applied according to Theme Apply Scope |
| Colors & Theme | `theme_apply_scope` | Theme Apply Scope | `All` | `All` / `UI & Chrome` / `Borders & Accent` / `Terminal Colors` | Which color group changes when cycling Theme Preset |
| Colors & Theme | `compose.clear_color` | Canvas Clear Color | `#0d0f17` | `#RRGGBB` / `#RRGGBBAA` | Background color cleared behind the 3D Stage |
| Colors & Theme | `compose.floor_grid_color` | 3D Floor Grid Color | `#47526680` | `#RRGGBB` / `#RRGGBBAA` | Grid line color drawn on the floor in 3D Perspective mode |
| Colors & Theme | `theme.accent` | Accent Color | `#75b3f2` | `#RRGGBB` / `#RRGGBBAA` | Primary accent highlight for active UI elements |
| Colors & Theme | `theme.bg_bar` | Bar Background | `#13161df2` | `#RRGGBB` / `#RRGGBBAA` | Background fill for sidebar, rail, and footer chrome |
| Colors & Theme | `theme.bg_panel` | Panel Background | `#1b1e28f5` | `#RRGGBB` / `#RRGGBBAA` | Base fill for floating cards, menus, and window panels |
| Colors & Theme | `theme.bg_raised` | Raised Control Fill | `#252a37f5` | `#RRGGBB` / `#RRGGBBAA` | Surface fill for buttons, pills, and input boxes |
| Colors & Theme | `theme.bg_selected` | Selected Fill | `#2e405eeb` | `#RRGGBB` / `#RRGGBBAA` | Highlight fill for active tabs, rows, and toggles |
| Colors & Theme | `theme.bg_scrim` | Modal Scrim Tint | `#05080d9e` | `#RRGGBB` / `#RRGGBBAA` | Translucent dimming layer behind modal overlays |
| Colors & Theme | `theme.border_subtle` | Subtle Border | `#4752665c` | `#RRGGBB` / `#RRGGBBAA` | Default hairline border and panel divider color |
| Colors & Theme | `theme.border_focused` | Focused Border | `#6ba6ebe0` | `#RRGGBB` / `#RRGGBBAA` | Outline color highlighting the focused window or box |
| Colors & Theme | `theme.border_urgent` | Urgent Border | `#f57057f2` | `#RRGGBB` / `#RRGGBBAA` | Alert border for urgent badges, warnings, and errors |
| Colors & Theme | `theme.text_primary` | Primary Text | `#e8edf7` | `#RRGGBB` / `#RRGGBBAA` | Main foreground color for labels and titles |
| Colors & Theme | `theme.text_muted` | Muted Text | `#94a1b8` | `#RRGGBB` / `#RRGGBBAA` | Secondary foreground color for hints and descriptions |
| Colors & Theme | `terminal.override_colors` | Override Terminal Colors | `false` | `true` / `false` | Use custom Stage terminal colors instead of daemon defaults |
| Colors & Theme | `terminal.bg_color` | Terminal Background | `#0a0d12` | `#RRGGBB` / `#RRGGBBAA` | Terminal slab and default cell background color |
| Colors & Theme | `terminal.fg_color` | Terminal Foreground | `#e8edf7` | `#RRGGBB` / `#RRGGBBAA` | Default terminal text color (leaves explicit ANSI colors intact) |
| Colors & Theme | `terminal.cursor_color` | Terminal Cursor | `#75b3f2` | `#RRGGBB` / `#RRGGBBAA` | Color of the active terminal cursor |
| Colors & Theme | `terminal.selection_bg` | Selection Background | `#2e405eeb` | `#RRGGBB` / `#RRGGBBAA` | Highlight fill behind selected terminal text |
| Colors & Theme | `terminal.selection_fg` | Selection Foreground | `#e8edf7` | `#RRGGBB` / `#RRGGBBAA` | Text color inside active terminal selection |
| Fonts & Text | `terminal.cell_height` | Terminal Font Size | `20px` | `12..=48px` | Default terminal cell height in logical pixels (aspect-locked width; default 20px) |
| Fonts & Text | `viewer.text_scale` | Viewer Text Scale | `1x` | `0.6..=3x` | Default content text scale multiplier for File Viewer and Guide (default 1x) |
| Fonts & Text | `theme.font_px` | UI Font Size | `13px` | `>0..=1000px` (UI `8..=36px`) | Base font size for HUD bars, titlebars, and panels |
| Fonts & Text | `compose.font_family` | Font Family | `Monaspace Neon` | `Monaspace Neon` / `Monaspace Argon` / `Cousine` | Bundled monospace font family for terminals and UI |
| Fonts & Text | `compose.font_weight` | Text Optical Weight | `520` | `200..=800` | Monaspace Neon variable-font weight axis (200..800; default 520) |
| Fonts & Text | `compose.text_gamma` | Text Perceptual Gamma | `0.75` | `0.5..=2.5` | Luminance-aware coverage gamma (1.0 = pure linear; default 0.75) |
| Fonts & Text | `compose.text_softness` | Text AA Softness | `1.6x` | `0.8..=2x` | Slug reconstruction filter width scale (1.0 = crisp 1px; default 1.6x) |
| Layout & 3D | `wm.gap` | Column & Pane Gap | `8px` | `0..=100000px` (UI `0..=200px`) | Spacing between neighboring columns and stacked panes |
| Layout & 3D | `wm.pad` | Workspace Outer Padding | `8px` | `0..=100000px` (UI `0..=200px`) | Outer margin around the workspace tiled strip |
| Layout & 3D | `theme.titlebar_height` | Titlebar Height | `24px` | `>0..=10000px` (UI `16..=56px`) | Height of each window's native Stage titlebar |
| Layout & 3D | `theme.spacing` | UI Spacing | `8px` | `0..=10000px` (UI `0..=32px`) | Standard interior spacing between native UI elements |
| Layout & 3D | `theme.radius_sm` | Small Corner Radius | `5px` | `0..=10000px` (UI `0..=24px`) | Corner rounding radius for pills, badges, and buttons |
| Layout & 3D | `theme.radius_md` | Medium Corner Radius | `8px` | `0..=10000px` (UI `0..=32px`) | Corner rounding radius for floating panels and cards |
| Layout & 3D | `theme.border_width` | Chrome Border Width | `1px` | `0..=10000px` (UI `0..=16px`) | Stroke thickness for window and panel borders |
| Layout & 3D | `theme.focus_border_width` | Focused Border Width | `1.5px` | `0..=64px` (UI `0..=16px`) | Outer border thickness around the focused window pane (0 disables) |
| Layout & 3D | `theme.focus_glow_width` | Focused Glow Width | `2.75px` | `0..=128px` (UI `0..=32px`) | Soft outer halo width around the focused window pane (0 disables) |
| Layout & 3D | `theme.focus_glow_alpha` | Focused Glow Opacity | `0.22` | `0..=1` | Opacity multiplier (0..1) for the focused window outer halo |
| Layout & 3D | `compose.unfocused_dim` | Unfocused Pane Dim | `0` | `0..=1` (UI `0..=0.95`) | Dark dimming scrim opacity over unfocused panes (0 disables) |
| Layout & 3D | `compose.unfocused_blur` | Unfocused Pane Blur | `0px` | `0..=64px` (UI `0..=24px`) | Soft Kawase blur radius over unfocused tiled panes (0 disables, zero GPU cost) |
| Layout & 3D | `compose.unfocused_desaturate` | Unfocused Pane Desaturate | `0` | `0..=1` | Color desaturation strength (0..1) over unfocused tiled panes (0 disables) |
| Layout & 3D | `compose.cursor_trail` | Cursor Trail Shader | `Comet` | `Off` / `Comet` | Animate a luminous comet smear when the terminal cursor jumps across panes or lines |
| Layout & 3D | `compose.cursor_trail_duration` | Cursor Trail Duration | `0.18s` | `0.02..=2s` (UI `0.06..=0.6s`) | Approximate settle time (seconds) for the cursor comet trail |
| Layout & 3D | `compose.floating_shadow` | Floating Window Shadow | `true` | `true` / `false` | Render a soft elevated drop shadow beneath floating window slabs |
| Layout & 3D | `palette.width` | Command Palette Width | `580px` | `320..=960px` | Width of the Command Palette card in logical pixels (default 580px) |
| Layout & 3D | `palette.height` | Command Palette Height | `520px` | `240..=900px` | Maximum height of the Command Palette card in logical pixels (default 520px) |
| Layout & 3D | `wm.workspace_x_spacing` | Workspace X Spacing | `120px` | `0..=100000px` (UI `0..=2000px`) | Horizontal gap between adjacent growing-grid viewports |
| Layout & 3D | `wm.workspace_y_spacing` | Workspace Y Spacing | `120px` | `0..=100000px` (UI `0..=2000px`) | Vertical gap between stacked workspaces in 3D/overview |
| Layout & 3D | `wm.workspace_z_spacing` | Workspace Z Depth Step | `0u` | `0..=100000u` (UI `0..=2000u`) | Depth offset stepping back each workspace row in 3D |
| Layout & 3D | `wm.fullscreen_z_lift` | Fullscreen Z Lift | `4u` | `0..=100000u` (UI `0..=500u`) | Forward Z lift applied to presented fullscreen slabs |
| Layout & 3D | `wm.floating_z_lift` | Floating Base Z Lift | `8u` | `0..=100000u` (UI `0..=500u`) | Base forward Z lift for floating windows over the strip |
| Layout & 3D | `wm.floating_z_step` | Floating Stack Z Step | `1u` | `0..=100000u` (UI `0..=100u`) | Z separation between each stacked floating window |
| Layout & 3D | `wm.z_stack_step` | Pane Z-Stack Depth Step | `72u` | `16..=400u` (UI `24..=200u`) | Z separation between companion layers behind a pane in 3D mode |
| Layout & 3D | `compose.floor_grid` | 3D Floor Grid | `true` | `true` / `false` | Render the procedural reference floor grid in 3D mode |
| Layout & 3D | `compose.perspective_yaw_deg` | 3D Landing Yaw | `16deg` | `-75..=75deg` | Horizontal angle (deg) on 3D jump; positive shifts eye right, looking left |
| Layout & 3D | `compose.perspective_pitch_deg` | 3D Landing Pitch | `-19.5deg` | `-75..=75deg` | Vertical tilt (deg) on 3D jump; negative lifts eye above, looking down |
| Layout & 3D | `compose.perspective_rows` | 3D Landing Rows | `3.2rows` | `1..=8rows` | Workspace rows framed by default when jumping to 3D Perspective |
| Layout & 3D | `compose.overview_zoom` | 2D Overview Zoom | `0.55x` | `0.15..=1x` | Zoom level for standard 2D Overview (Mod+O) |
| Layout & 3D | `compose.fit_all_min_zoom` | Fit-All Min Zoom | `0.18x` | `0.08..=0.8x` | Minimum readability zoom floor for Fit-All / Fit-Most Overview (Mod+G) |
| Behavior & Dock | `dock.side` | Dock Sidebar Edge | `Left` | `Left` / `Right` | Screen edge where the Stage dock sidebar attaches |
| Behavior & Dock | `dock.width` | Dock Sidebar Width | `240px` | `180..=480px` | Expanded width of the Stage dock sidebar in logical pixels |
| Behavior & Dock | `dock.collapsed` | Collapse Dock Sidebar | `false` | `true` / `false` | Collapse the dock sidebar to its compact edge pull-tab |
| Behavior & Dock | `dock.minimap_visible` | Show Workspace Minimap | `true` | `true` / `false` | Show or hide the Stage workspace minimap overlay |
| Behavior & Dock | `dock.show_hidden_terminals` | Show Hidden Terminals | `false` | `true` / `false` | Reveal unmounted background terminals in the dock Groups list |
| Behavior & Dock | `dock.group_sort` | Dock Group Sort | `Host` | `Host` / `Active` / `Name` | Order of machines, groups, and terminals in the dock Groups list |
| Behavior & Dock | `dock.row_style` | Dock Row Style | `Cards` | `Cards` / `2-line` / `Adapt` / `Compact` / `Classic` | Visual layout and density of rows in the dock sidebar lists |
| Behavior & Dock | `fleet.auto_attach_chat` | Auto-Attach Agent Chat Layer | `false` | `true` / `false` | Automatically mount a live Agent Chat Z-stack layer behind fleet agent terminals (off = lazy on Mod+Z or CHAT chip) |
| Behavior & Dock | `fleet.chat_enter_to_send` | Chat Enter to Send | `false` | `true` / `false` | Send Agent Chat messages on Enter (off = editor-style: Enter inserts newline, Cmd/Ctrl+Enter sends) |
| Behavior & Dock | `desk.auto_capture_on_fullscreen` | Capture Input on Fullscreen | `true` | `true` / `false` | Automatically capture keyboard and mouse input when full-screening a desk:// stream (Mod+Enter) |
| Behavior & Dock | `desk.auto_relative_mouse` | Auto Relative Mouse Lock | `true` | `true` / `false` | Automatically lock and hide the local pointer for relative motion while captured and the remote hides its cursor |
| Behavior & Dock | `desk.macos_event_tap` | macOS System-Key Tap | `false` | `true` / `false` | Capture macOS system shortcuts (Ctrl+Arrows, Cmd+Space, Cmd+Shift+3/4/5, system F-keys) while captured; Cmd+Tab stays local (requires macOS Accessibility permission) |
| Behavior & Dock | `keybinds.wm_mod` | Primary Modifier | `Super` | `Super` (`Cmd` on macOS) / `Ctrl+Alt` | Primary modifier key for Stage shortcuts and drag |
| Behavior & Dock | `terminal.macos_option_as_alt` | macOS Option as Alt | `Both` | `Both` / `Left` / `Right` / `None` | Which macOS Option key sends Alt/Meta (ESC) in focused terminals |
| Behavior & Dock | `terminal.selection_clear_on_typing` | Clear Selection on Typing | `true` | `true` / `false` | Automatically clear active terminal text selection when typing |
| Behavior & Dock | `terminal.copy_on_select` | Copy on Select | `true` (`false` on macOS) | `true` / `false` | Copy completed terminal selections automatically (PRIMARY on Linux, clipboard on macOS) |
| Behavior & Dock | `terminal.osc52_clipboard` | Allow OSC 52 Clipboard Writes | `true` | `true` / `false` | Allow terminal programs to write to the host clipboard via OSC 52 (reads stay blocked) |
| Behavior & Dock | `terminal.unfocused_hollow_cursor` | Unfocused Hollow Cursor | `true` | `true` / `false` | Show an outlined hollow box cursor inside unfocused terminal panes |
| Behavior & Dock | `links.remote_oauth_ssh_forward` | Remote OAuth SSH Forward | `false` | `true` / `false` | Opt-in SSH loopback forwarding when clicking remote OAuth callbacks |
| Behavior & Dock | `wm.navigation_mode` | Navigation Mode | `Camera Pan` | `Camera Pan` / `Row Slide` | Pan camera across fixed columns, or slide each row |
| Behavior & Dock | `wm.centering` | Strip Centering Mode | `On Overflow` | `Never` / `On Overflow` / `Always` | When the horizontal strip scrolls to center focus |
| Behavior & Dock | `anim.enabled` | Smooth Animations | `true` | `true` / `false` | Enable smooth easing for moves, fades, and camera motion |
| Behavior & Dock | `anim.curve` | Window Motion Curve | `Spring` | `Spring` / `Exponential` | Closed-form analytical spring (velocity-preserving) or classic exponential ease |
| Behavior & Dock | `anim.pane_transition` | Pane Open / Close Effect | `Scale & Fade` | `Off` / `Scale & Fade` / `Unfurl` / `3D Pop` | Visual transition when content panes open or close (Off, Scale & Fade, Unfurl, or 3D Pop) |
| Behavior & Dock | `anim.spring_duration` | Spring Duration | `0.28s` | `0.01..=10s` (UI `0.05..=1.5s`) | Approximate settle time (seconds) for closed-form window springs |
| Behavior & Dock | `anim.spring_bounce` | Spring Bounce | `0` | `-0.95..=0.95` (UI `-0.5..=0.6`) | Spring damping (-0.95 overdamped, 0.0 critically damped, >0 underdamped bounce) |
| Behavior & Dock | `wm.view_ease_rate` | Strip Scroll Ease Rate | `14/s` | `>0..=10000/s` (UI `1..=100/s`) | Exponential rate (1/s) for workspace strip scrolling |
| Behavior & Dock | `wm.view_snap` | Strip Scroll Snap Threshold | `0.5px` | `>0..=10000px` (UI `0.05..=20px`) | Distance (px) at which strip scroll snaps to target |
| Behavior & Dock | `anim.pose_ease_rate` | Window Move Ease Rate | `18/s` | `>0..=10000/s` (UI `1..=100/s`) | Exponential rate (1/s) for window pose/size transitions |
| Behavior & Dock | `anim.opacity_ease_rate` | Window Fade Ease Rate | `16/s` | `>0..=10000/s` (UI `1..=100/s`) | Exponential rate (1/s) for window opacity fades |
| Behavior & Dock | `anim.camera_lerp_rate` | Camera Smooth Rate | `14/s` | `>0..=10000/s` (UI `1..=100/s`) | Exponential rate (1/s) for 3D camera smoothing |
| Behavior & Dock | `anim.geom_snap_px` | Window Snap Threshold | `0.5px` | `>0..=100000px` (UI `0.05..=20px`) | Snap distance (px) ending window pose animations |
| Behavior & Dock | `anim.spawn_z_offset` | Window Spawn Z Offset | `-18u` | `-100000..=100000u` (UI `-200..=200u`) | Starting Z offset for newly opened window fly-in |
| Behavior & Dock | `anim.spawn_y_offset` | Window Spawn Y Offset | `-12px` | `-100000..=100000px` (UI `-200..=200px`) | Starting Y offset for newly opened window fly-in |
| Behavior & Dock | `anim.tab_reveal_opacity` | Tab Reveal Start Opacity | `0.55` | `0..=1` | Initial opacity (0..1) when switching to a hidden tab |
| Behavior & Dock | `compose.frame_latency` | Swapchain Frame Latency | `2` | `1..=3` | Maximum frames queued in the GPU swapchain (1 = lowest latency, 2 = default, 3 = max headroom) |
<!-- END:stage-settings -->

## stagectl Reference

Usage: `stagectl [--socket PATH | --group NAME] [--json] <command> [args...]` (`--socket` and `--group` are mutually exclusive; resolution order: `--socket` or `--group` > `GLYPH_STAGE_SOCKET` > `default`; exit codes: `0` ok, `1` server or I/O error, `2` CLI usage error).

<!-- BEGIN:stagectl-verbs -->
| Command | Purpose |
| --- | --- |
| `stagectl ping` | Health check |
| `stagectl ports` | List active ControlPort, SurfacePort, Wayland, and provider counts |
| `stagectl snapshot` | Dump raw WM state snapshot JSON |
| `stagectl inspect` | Runtime metrics & telemetry summary |
| `stagectl frames [--reset] [--raw]` | 7-phase per-frame timing breakdown |
| `stagectl tree` | Output/workspace/window/HUD geometry & terminal group tree |
| `stagectl scene [--output ID]` | CPU render-plan & draw-slot summary |
| `stagectl shot <PATH> [--output ID]` | Offscreen GPU PNG capture of one output |
| `stagectl wm <focus\|move\|close\|overview\|fit-all\|projection\|fullscreen\|float\|tabbed\|width\|height\|full-width\|pivot\|resize\|seam\|equalize\|consume\|expel\|ws\|reset-camera> [args...]` | Drive window focus, splits, resizing, layout, workspaces, overview, and 3D camera |
| `stagectl dispatch <JSON>` | Send a raw WmAction JSON object directly to the WM |
| `stagectl spawn <term [--split v\|h] [--cwd DIR] \| repo [PATH] \| app <CMD...> \| remote <HOST> \| stream <ADDR>>` | Open a terminal, 3D repo, Wayland app, remote TTY, or pixel stream |
| `stagectl attach <ID> [--group GROUP] [--host HOST]` | Focus an open terminal or re-open a hidden terminal from a live group |
| `stagectl rename <LABEL> [--window ID \| --target GROUP/ID] [--clear]` | Set (or clear) a terminal's shared label; the focused terminal by default |
| `stagectl save` | Persist the current Stage layout and window bindings immediately |
| `stagectl palette [PREFIX]` | Toggle the Command Palette, or open it prefilled with PREFIX |
| `stagectl config <get \| patch <JSON> [--persist]>` | Fetch or live-patch Stage configuration (dock, theme, wm, keybinds) |
| `stagectl shader <reload <shapes\|quad\|cells> <FILE\|-> [--inline] \| reset <shapes\|quad\|cells>>` | Live-reload or reset a Stage WGSL shader |
| `stagectl debug [--perf-hud on\|off] [--wireframe on\|off] [--clip-boxes on\|off] [--hit-boxes on\|off] [--overdraw on\|off] [--gpu-timestamps on\|off] [--off]` | Partially update (or clear with --off) compositor debug overlays |
| `stagectl apps [--refresh]` | List cached/running apps (or refresh the launcher cache) |
| `stagectl kill <PID>` | Terminate one tracked launched child PID |
| `stagectl stop-group <GROUP>` | Stop every terminal in a group (run twice within 3 s) |
| `stagectl adapter <NAME>` | Query a named host adapter (e.g. fleet) |
| `stagectl plugin <status \| reload [PATH] \| reset>` | Inspect, reload, or reset dev UI plugins |
| `stagectl template <set <FILE\|-> \| remove <ID> \| list>` | Manage declarative Tier-3a HUD overlay cards |
| `stagectl probe <set <FILE\|-> \| set --id ID --expr EXPR --label LABEL [...] \| remove <ID> \| list>` | Manage live telemetry alert probes |
| `stagectl settings <open [TAB] \| close>` | Open or close Stage Settings (keybindings\|colors\|fonts\|geometry\|behavior) |
| `stagectl guide <open [SECTION] \| close>` | Open or close the floating in-app Stage User Guide |
| `stagectl viewer <open <PATH> [--line N] \| close>` | Open a local Markdown or text file in the floating viewer modal, or close it |
| `stagectl zoom <in\|out\|reset\|get\|set <PX>> [--window ID \| --target GROUP/ID \| --viewer \| --guide]` | Query or adjust per-pane content font size (terminal, viewer, or guide) |
| `stagectl elements [--output ID]` | Flat table of the UI elements on screen, topmost first: layer, id, rect, label |
| `stagectl input <move <X Y \| --id ID> \| down\|up [X Y \| --id ID] [--button left\|right\|middle] \| click [X Y \| --id ID] [--button B] [--count N] \| scroll <DX> <DY> [--at X Y \| --id ID] [--pixels] \| key <CHORD> [--press \| --release] \| text <STRING>> [--output ID]` | Synthetic pointer, wheel, key and text input, by point or element id (Stage must run with --stage-allow-input-injection) |
| `stagectl tour [--step N]` | Run the interactive live HUD walkthrough (steps 1-6) |
| `stagectl watch` | Stream WmEvent NDJSON lines until EOF |
<!-- END:stagectl-verbs -->
