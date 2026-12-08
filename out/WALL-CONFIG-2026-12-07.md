# Wall & Agent Configuration: Config-First Settings and Live Reload (2026-12-07)

Design and flag audit for `t120`: move persistent user settings out of
CLI flags and into layered configuration files (`config.toml` / `launch_config.toml`),
keep CLI flags as one-run overrides, live-apply everything that can change without a
restart via kernel file events (`inotify` on Linux, `kqueue` on macOS — zero timers,
zero polling), and apply the same lens to `rmuxai`'s `agent` CLI flags.

---

## 1. Configuration Layering, Precedence, and Live Reload

### File locations
Per-user defaults live at `wall_core::live_config::default_user_config_path()`:
- **Linux:** `${XDG_CONFIG_HOME:-~/.config}/glyph3d/config.toml`
- **macOS:** `$XDG_CONFIG_HOME/glyph3d/config.toml` if set, else `~/.config/glyph3d/config.toml` if that file already exists, else `~/Library/Application Support/glyph3d/config.toml`
- **Isolated tests / smoke probes (`$G3D_TERMD_DIR` set):** `$G3D_TERMD_DIR/config.toml` (so test runs never read a person's live user config)

Per-checkout / per-launch overrides live at `launch_config.toml` (or `../launch_config.toml`, or `--launch-config <path>`).

### Precedence (lowest to highest)
1. Compiled defaults (`config/defaults.toml`)
2. Per-user `config.toml`
3. Project / explicit `launch_config.toml` (`--launch-config <path>`)
4. Per-namespace `WallStore` (`wall-<ns>.json`) at boot — runtime dials set via `wallctl wall.config` or the Settings panel; an explicit live edit to `config.toml` supersedes any older stored dial for the edited key so saving the file takes visible effect immediately
5. CLI flags (one-run override; pinned via `WallCliOverrides` so live reloads never clobber them)

Offscreen screenshots, fixture checks, oracle checks, GPU probes, and shell completion generation (`discovers_launch_config == false`) never read user `config.toml` or `launch_config.toml`, preserving byte-exact golden neutrality.

### Live-applied vs restart-required wall settings

Domain model and diffing live in `crates/wall-core/src/live_config.rs` (zero window, GPU, TOML, or socket dependencies) so both `wall-app` and alternative hosts share identical rules.

| Setting | Config key(s) | Reload | Notes |
|---|---|---|---|
| Extra `g3d-termd` namespaces | `[wall] extra_namespaces` (`wall_extra_ns`) | **Live** | Dynamically attaches new namespaces off-thread (`SocketWatcher`) and detaches removed namespaces without killing PTYs; `"agents"` applies the saved-only boot filter so live-attaching never floods the canvas |
| Fleet host filter | `[wall] agent_hosts` (`agent_hosts`) | **Live** | Updates `WallAgents::set_host_filter` (`"all"`, `"host-a,host-b"`, or `""` for local only) |
| Agent teams | `[wall] agent_teams` / `agentTeams`, `[wall.knobs]` | **Live** | Re-runs `form_teams()` immediately |
| Group nest depth | `[wall] group_nest_depth` / `groupNestDepth`, `[wall.knobs]` | **Live** | `1..=8`; triggers team re-formation when `agent_teams` is enabled |
| Wall colours & renderer style | `[wall]` (`clear_color`, `border_*`, `cursor_*`, `underline_y`, `strike_y`, `line_thickness`), `[lod]` (`show_glyphs_px`, `backdrop_gain`) | **Live** | Applied to both logical `base_style` and physical `renderer.style` preserving HiDPI scaling and `panel_padding` |
| Drafting paper & text knobs | `[wall]` (`panel_opacity`, `cursor_blink_ms`, `greek_px`, `line_thickness_scale`, `underline_raise`, `curly_amplitude`, `dim_alpha`, `paper_*`) | **Live** | Mapped onto canonical `WallConfig` knobs when explicitly present in the user/launch TOML |
| Any `WallConfig` knob | `[wall.knobs]` (camelCase or snake_case, e.g. `snap`, `background`, `font_family`, `font_size`, `terminal_inset`, `close_hold_ms`, `focus_publish`, `focus_for_bot`, `bold_is_bright`, `option_as_alt`) | **Live** | Validated against `wall_core::config::check_config`; unknown or out-of-range keys reject the reload cleanly without disturbing the running wall |
| Primary namespace | `[wall] namespace` (`wall_ns`) | **Restart required** | Logged and surfaced in wall notice on config edit |
| Emoji sheet | `[wall] emoji_sheet` (`emoji_sheet`) | **Restart required** | Logged and surfaced in wall notice on config edit |
| `agent` binary & harness dirs | `agent_binary`, `claude_projects_dir`, `agy_brain_dir`, `kimi_sessions_dir` | **Restart required** | Logged and surfaced in wall notice on config edit |
| Present mode | `present_mode` | **Restart required** | Logged and surfaced in wall notice on config edit |

### Event-driven watcher (`crates/wall-app/src/config_watch.rs`)
- **Linux:** `inotify_init1(IN_NONBLOCK | IN_CLOEXEC)` + `poll()` alongside a self-pipe for instant shutdown. Watches both parent directories (handling atomic-rename saves, creation, and deletion) and existing target files (handling in-place edits and symlinks), plus nearest existing ancestors when a user config directory does not yet exist.
- **macOS / BSD:** `kqueue` + `EVFILT_VNODE` (`O_EVTONLY`) alongside a self-pipe `EVFILT_READ`.
- **Content deduplication:** Snapshots watched files (`<= 1 MiB`) and only wakes the wall when bytes or existence actually changed, ignoring unrelated sibling files and swap files.
- **Error safety:** Malformed TOML or invalid knob values log a warning, show a wall notice, and keep the previous active configuration untouched until a valid save arrives.

---

## 2. Classification of All `glyph3d-native` CLI Flags

Every flag in `native/src/cli/args.rs` is grouped into one of four categories (reflected directly in `--help` via clap `help_heading`):

### A. Modes & Scene Inputs (6 flags — stay CLI flags)
| Flag | Role |
|---|---|
| `--wall` | Open the terminal wall (also the bare default) |
| `--launcher` | Open the interactive TUI launcher |
| `--demo` | Open the Stage A quad-field demo |
| `--render-file <PATH>` | Open one text file scene |
| `--load-repo <DIR>` | Open a repository scene |
| `--agent-session <SESSION>` | Open an Agent Carrel transcript scene |

### B. Wall & Agent User Settings (4 CLI flags — config defaults; CLI overrides one run)
| Flag | Config home | Reload |
|---|---|---|
| `--wall-ns <NAME>` | `[wall] namespace` (legacy top-level `wall_ns`) | Restart required |
| `--wall-extra-ns <NAME>` | `[wall] extra_namespaces` (legacy top-level `wall_extra_ns`) | **Live** |
| `--emoji-sheet <PATH>` | `[wall] emoji_sheet` (or top-level `emoji_sheet`) | Restart required |
| `--launch-config <PATH>` | Explicit config file layered over user `config.toml` | Watched live |

*(Additional wall/agent settings — `agent_hosts`, `agent_teams`, `group_nest_depth`, `[wall]` colours/style, `[wall.knobs]`, `agent_binary`, `claude_projects_dir`, `agy_brain_dir`, `kimi_sessions_dir` — live exclusively in config with no CLI flags.)*

### C. Scene & Visual User Settings (19 CLI flags + 2 legacy aliases — config defaults; CLI overrides one run)
| Flag | Config home | Notes |
|---|---|---|
| `--present-mode <MODE>` | `present_mode` | `fifo` / `mailbox` / `immediate` |
| `--wrap-mode <MODE>` | `wrap_mode` | `back` / `down` |
| `--z-wrap-spacing <F>` | `z_wrap_spacing` | Intra-line wrap depth pitch |
| `--cluster-mode <MODE>` | `cluster_mode` | `cluster` / `leader` |
| `--tab-width <N>` | `[layout] tab_width_cells` / `render_file_tab_width_cells` | Tab stop cells |
| `--layout-mode <MODE>` | `layout_mode` | `shelf` / `carrel` / `library` |
| `--focus-file <SUBSTR>` | `focus_file` | Initial focused file in repo scene |
| `--environment <MODE>` | `[environment] mode` | `off` / `ground` (`B` toggles live) |
| `--ground-y <Y>` | `[environment] ground_gap` (offset) | Explicit ground plane height override |
| `--file-backgrounds` | `file_backgrounds` | Draw file background cards |
| `--file-bg-color <R,G,B,A>` | `file_bg_color` / `[glyph_scene] file_bg_color` | Card colour |
| `--no-greeking` | `greeking = false` | Disable subpixel greeking |
| `--greek-smooth` | `greek_smooth` | Gradual greeking blend |
| `--greek-pure` | `greek_pure` | Hard greeking bypass |
| `--text-detail-px <F>` (alias `--greek-onset-px`) | `text_detail_px` / `[lod] text_detail_px` | Full-curve LOD threshold |
| `--show-glyphs-px <F>` (alias `--lod-min-px`) | `show_glyphs_px` / `[lod] show_glyphs_px` | Glyph vs backdrop threshold (**live on wall**) |
| `--deck-window-limit <N>` | `[agent_cards] deck_window_limit` (or `deck_window_limit`) | Agent Carrel deck window limit |
| `--desk-revision-limit <N>` | `[agent_cards] desk_revision_limit` (or `desk_revision_limit`) | Agent Carrel workdesk revision limit |
| `--max-file-stacks <N>` | `[agent_cards] max_file_stacks` (or `max_file_stacks`) | Agent Carrel max workdesk stacks |

### D. Dev, Verification & Scripting Switches (32 flags — stay CLI flags)
| Group | Flags |
|---|---|
| Offscreen & scripted capture | `--screenshot`, `--frames`, `--copies`, `--zoom`, `--screenshot-frame`, `--screenshot-out` |
| Wall test/golden/replay harnesses | `--wall-test-pattern`, `--wall-chrome-pattern`, `--wall-golden`, `--wall-replay`, `--wall-size` |
| Carrel debug scroll | `--deck-scroll-offset` |
| Engine/render verification switches | `--repo-engine`, `--repo-scan-only`, `--no-cull`, `--field-mode`, `--no-ui` |
| Oracle & fixture parity gates | `--fixture-reference`, `--fixture-trie`, `--fixture-fold`, `--hyper-oracle-check` |
| Hardware & completion utilities | `--gpu-key`, `--gpu-profile`, `--generate` |
| Scripted scene op-stream | `--pick-file`, `--pick-row`, `--pick-col`, `--pick-px`, `--cam-pose`, `--verb`, `--highlight` |

*(Legacy `LaunchConfig` keys `no_cull`, `no_ui`, `repo_engine`, `field_mode`, and `frames` remain parsed for backward compatibility with existing launcher configs and tests.)*

---

## 3. Same Lens on `rmuxai` `agent` CLI Flags

Audit of `rmuxai`'s `agent` CLI flags against what already persists in config (`bus/settings.json` for bus listen/remote_ops/task_store/non_agent_namespaces; `.rmuxai/config.json` for `backend`, `termd_namespace`, `display_namespace`, harness session dirs, `tasks.{floors,checks}`, `default_scrollback`, `startup_delay`, `submit_wait`; `dream config` for `dream.renames` / `dream.remote_cues`).

### Flags that should move to config (keep flag as one-run override)
1. **`agent run` resource limits** (`--memory-high`, `--memory-max`, `--memory-swap-max`, `--no-protect`, `--no-limit-ok`) — host-level memory-policy defaults belong in `.rmuxai/config.json` (under e.g. `run`) rather than repeated on every wrapper script; flags override a single job.
2. **`agent manage` operator defaults** (`--stale-days`, `--history`, `--hosts`, `--usage-budget`, `manage backup --keep`) — recurring dashboard/maintenance preferences belong in config (with `--hosts` also keeping a clean shared default across `manage` and `events`).
3. **`agent spawn` defaults** (`--effort`, per-backend default `--model`, `--trust-workspace`) — users routinely pick one preferred model/effort per backend (whereas `--skip-permissions` should stay explicit or gated behind a clearly documented opt-in).
4. **Global output quietness** (`-q` / `--quiet`) — suppressing stderr hints on every invocation is a persistent user preference, overridable per command.
5. **`agent watch --interval`** — default watch cadence belongs in config (override per run with `--interval`).
6. **`agent focus --for-bot` / `--client`** — default voice-bot target and client tag for focus publishing belong in config so callers do not repeat the same bot identifier.

### Flags that should stay per-invocation CLI flags
- **Output / streaming / safety modifiers:** `--json`, `--follow`, `--dry-run`, `--force`, `--all`, `--only`, `--older-than`, `--departed`, `--fresh`.
- **Target / routing selectors:** `--host`, `--socket`, `--mux`, `--ns`, `--id`, `--cwd`, `--backend-config`.
- **Per-action payloads and lifecycle verbs:** `--brief`, `--handoff`, `--task`, `--task-id`, `--continue`, `--resume`, `--attach`, `--pick`, `--from-store`, `--promote`, `--show`, `--list`, `--clear`, `--read-only`, `--force-take`, `--for`, `--next`, `--any`, `--timeout`, `--now`, `--expect`, `--lines`, `--talk`.
