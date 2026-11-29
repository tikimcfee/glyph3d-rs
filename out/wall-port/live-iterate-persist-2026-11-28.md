# Wall Live-JIT Loop: Iterate, Restart, Finish & Persist (2026-11-28)

How edits flow from a live `relax` JIT session on the running terminal wall all the way to the installed app (`~/Applications/Glyph3D Wall.app` on macOS, `~/.local/bin/glyph3d-native` on Linux) and back into `git`.

---

## 1. Why Switches and Crashes Don't Lose Your Workspace

The wall process is strictly a **view and input client**. Durable state lives outside it:

| State | Owner | Survives live patch? | Survives `restart` / `finish` / crash? |
| :--- | :--- | :--- | :--- |
| Live shells, agent PTYs, `cols × rows`, scrollback | `g3d-termd` (`termd-<ns>.sock`) | Yes | Yes |
| Canvas positions, groups, splits, names, hidden flags, panel placement, config knobs | `WallStore` (`~/Library/Application Support/glyph3d/wall/wall-<ns>.json` or `~/.local/state/glyph3d/wall/wall-<ns>.json`) | Yes | Yes |
| Control socket (single-owner lock for a namespace) | `wall-<ns>.sock` | Kept open | Handed off via `GLYPH_WALL_TAKEOVER=1` |
| The wall's own stdout/stderr & `relax` diagnostics | A terminal in the separate `wall-host` termd namespace | Live | Kept open (1 hr on failure) |

Because the wall process itself runs inside a terminal of the **`wall-host`** `g3d-termd` namespace (never the wall's own `rs-wall` namespace), closing terminals on the canvas can never kill the wall, and the wall's live JIT log is always inspectable via:

```sh
wallctl --ns rs-wall wall.mode              # prints mode, tree, build stamp, and log command
g3d --ns wall-host capture wall-rs-wall-live
```

---

## 2. The End-to-End Lifecycle

```text
  ┌──────────────────────────┐    click `edit live`         ┌──────────────────────────────────┐
  │   Installed / Compiled   │ ──── (wall.mode live) ─────► │      Live JIT under `relax`      │
  │  Glyph3D Wall.app / bin  │                              │   watching <tree> (e.g. wall-live)│
  └──────────────────────────┘                              └───────────┬──────────────┬───────┘
               ▲                                                        │              │
               │                                           function/UI  │              │ struct/enum
               │                                           or WGSL edit │              │ layout edit
               │                                                        ▼              ▼
               │                                               Live hot-patch     Held by relax;
               │                                                (~1–4s Rust,       click `restart`
               │                                                ~0.6s WGSL)      (wall.mode restart)
               │                                                                       │
               │                    click `live · finish`                              │
               │                    (wall.mode finish)                                 │
               └───────────── tools/wall-install.sh + takeover ◄───────────────────────┘
                                  (build → bundle → atomic install → launch compiled)
```

### Topbar Controls & Equivalent `wallctl` Verbs

| State | Topbar button(s) | Verb | What runs (`tools/wall-mode.sh`) |
| :--- | :--- | :--- | :--- |
| **Compiled** | `edit live`, `restart` | `wall.mode live [tree]` | Boots `tree` under `tools/wall-relax.sh --ns <ns>` in `wall-host`. |
| **Live** | `live · finish` (amber), `restart` | `wall.mode finish [tree]` | Runs `tools/wall-install.sh`, then starts the newly installed binary. |
| **Live** | `restart` | `wall.mode restart` | Boots a fresh `relax` instance on the same `tree` (applies layout changes). |
| **Compiled** | `restart` | `wall.mode restart` | Restarts the installed binary cleanly. |
| **Either** | *(CLI only)* | `wall.mode compiled` | Switches back to the existing installed binary **without** rebuilding. |
| **Either** | *(CLI only)* | `wall.mode` | Reports `mode`, `tree`, `build`, `log`, and any in-flight switch progress. |

*(Every switch uses the tree stored in `RunModeInfo::tree`: `GLYPH_WALL_TREE` while live, or the `tree <path>` line stamped into `BUILD` by `tools/wall-install.sh` when compiled, or `<tree>` inferred from `<tree>/target/<profile>/glyph3d-native`.)*

---

## 3. Zero-Downtime Takeover & Failure Recovery

When you click `edit live`, `restart`, or `live · finish`:

1. `native/src/wall/run_mode.rs::start_switch` spawns `tools/wall-mode.sh <live|compiled|finish> --ns <ns>` inside a dedicated `wall-host` terminal (`wall-<ns>-live` or `wall-<ns>-compiled`, falling back to `-2` when restarting into the same mode).
2. The script streams progress lines back to the still-running wall via `wallctl wall.mode report <text>` (updating the topbar tooltip to `switching…` / `finishing…`).
3. The successor wall starts with `GLYPH_WALL_TAKEOVER=1`. When it reaches `wall_control::Server::bind` and sees `Error::AlreadyRunning`, it **only then** sends `app.quit` to the old wall and polls up to 30 s (`TAKEOVER_WAIT`) to bind the freed socket.
4. **If anything fails** (compile error during `finish`, missing tree, `relax` boot crash):
   - The old wall is **never asked to quit** — it stays up, receives `wall.mode failed <reason> (log: g3d --ns wall-host capture <id>)`, shows a notice, and restores its mode button.
   - The `wall-host` terminal stays open for an hour (`read -r -t 3600`) so you can inspect the full compiler or runtime output.

---

## 4. What Patches Live vs. What Needs a `restart`

`tools/wall-relax.sh` launches `relax run --allow-c glyph3d-native -- --wall --wall-ns <ns>` with `GLYPH_WALL_SHADER_DIR=<tree>/native/src/shaders`, `GLYPH_WALL_MODE=live`, and `GLYPH_WALL_TREE=<tree>`.

| Kind of edit | Behavior under live `relax` | Typical latency |
| :--- | :--- | :--- |
| **Function bodies, egui panel layout, colors, constants** (in `native/` or cross-crate in `crates/wall-core`, etc.) | **Live-patched in place** — no restart, window stays open. | ~1–4 s |
| **WGSL shaders** (`wall_cells.wgsl`, `wall_paper.wgsl`, `wall_shapes.wgsl`) | **Live hot-reloaded** by `WallRenderer`'s 150 ms mtime watcher (`naga` validates first; broken WGSL keeps the old pipeline and shows an amber notice). | ~0.3–0.6 s |
| **Struct or enum layout changes** reachable from live values or trait-object closures (e.g., adding a field to `App`, `WallFrame`, `BusAgentInput`, `AgentPart`, or a variant to `ScriptCommand`) | **`relax` holds the update** and logs `-- restart the app` in `wall-host`. The running wall keeps working on the old code until you click `restart` (`wall.mode restart`). | Warm restart (~1–15 s) |
| **Startup-boxed command closures** (`wall_core::commands::register_wall_commands`) | Closures boxed once at `Wall::open` keep their startup pointer until `restart` (named helpers they call patch live). | Warm restart |

---

## 5. Iterating With Multiple Agents in Parallel

When two or more agents (or a person + agents) edit the wall concurrently:

- **Watched live tree (`wall-live`):** The running `relax` instance watches one worktree (e.g. `.claude/worktrees/wall-live`). Every file save in that tree triggers an immediate `relax` incremental check/patch.
- **Dev worktrees (`wall-ui-dev`, `wall-sidebar`, …):** Each agent develops and runs `cargo test` in its own sibling worktree branched from `wall-live`, commits clean units of work, and merges/fast-forwards into `wall-live`.
  - Prevents agents from clobbering each other's uncommitted edits.
  - Prevents `relax` from compiling half-written files mid-edit.
  - Keeps merge conflicts scoped to explicit `git merge` commits rather than broken live files.
- **Quick visual tweaks:** Once a feature's struct shapes are in `wall-live` (and restarted if layouts changed), small pure-function tweaks (padding, font sizes, colors, shader math) can be saved and seen in 1–4 seconds.

---

## 6. Persisting: From JIT to Installed Binary & Git

There are **two** persistence boundaries — installing the binary and committing to git:

### A. Persisting to the Installed Binary (`live · finish` / `tools/wall-install.sh`)

Clicking **`live · finish`** (or running `wallctl --ns rs-wall wall.mode finish`, or running `tools/wall-install.sh` directly) compiles and atomically replaces the installed app:

1. **Release build:** `cargo build --release -p glyph3d-native -p wall-control`.
2. **Packaging:**
   - **macOS (`tools/wall-bundle.sh`):** Stages `glyph3d-native`, `wallctl`, `assets/atlas/emoji-sheet.bin`, `assets/fonts/*.ttf`, generated `AppIcon.icns`, and `Info.plist` into `target/bundle/Glyph3D Wall.app`, writes `Contents/Resources/BUILD`, ad-hoc codesigns (`codesign --force --sign -`), copies to `~/Applications/.Glyph3D Wall.app.new`, atomically swaps over `~/Applications/Glyph3D Wall.app`, refreshes LaunchServices, and writes `~/.local/bin/g3d-wall` + symlinks `~/.local/bin/wallctl`.
   - **Linux:** Atomically installs `glyph3d-native` and `wallctl` into `~/.local/bin/`, runtime fonts/emoji sheet/`BUILD` into `~/.local/share/glyph3d-wall/`, icons into `~/.local/share/icons/hicolor/`, and `glyph3d-wall.desktop` into `~/.local/share/applications/`.
3. **The `BUILD` stamp:** `tools/wall-install.sh` writes two lines:
   ```text
   <git-describe --always --dirty> <branch> <YYYY-MM-DD HH:MM>
   tree <absolute path to source tree>
   ```
   - `g3d-wall --installed` prints the installed path and stamp (so you can immediately spot `-dirty` builds).
   - `wall/run_mode.rs` reads the `tree <path>` line so the installed compiled app knows which source tree to boot when you next click `edit live`.
4. **Takeover:** `tools/wall-mode.sh finish` launches the newly installed binary with `GLYPH_WALL_TAKEOVER=1`, replacing the live `relax` window with zero terminal loss.

### B. Persisting to Git

`live · finish` builds whatever is currently in the tree — including uncommitted changes (which stamp as `-dirty`). To persist a round cleanly in the repository:

1. Commit all changes in the worktree (so the `BUILD` stamp is clean and traceable).
2. Run the full verification gate when landing to `main`:
   ```sh
   cargo glyph test          # all gates (or `cargo glyph test --inner` during iteration)
   ```
3. Merge the finished round back to `main` (and re-run `tools/wall-install.sh` or `live · finish` if you want the installed app stamped with the landed commit).

---

## 7. Quick Command Reference

```sh
# Inspect current running wall mode, watched tree, build stamp, and host log command
wallctl --ns rs-wall wall.mode

# Read the live wall's stdout / relax patch & restart diagnostics
g3d --ns wall-host capture wall-rs-wall-live

# Switch modes from the CLI (same as topbar buttons)
wallctl --ns rs-wall wall.mode live
wallctl --ns rs-wall wall.mode restart
wallctl --ns rs-wall wall.mode finish
wallctl --ns rs-wall wall.mode compiled

# Check what binary is installed on disk and which commit/tree built it
g3d-wall --installed

# Manually run the switcher or installer outside the topbar
tools/wall-mode.sh finish --ns rs-wall
tools/wall-install.sh
```
