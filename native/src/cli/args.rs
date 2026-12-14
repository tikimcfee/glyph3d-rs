use super::ops::build_ops;
use super::parsers::*;
use crate::launch_config::PresentMode;
use clap::{ArgAction, CommandFactory, FromArgMatches, Parser};
use glyph_engine::ops::Op;
use glyph_scene_data::{parse_verb, Verb};
use std::path::{Path, PathBuf};

/// Long-form help tail: the mode summary + verb reference + windowed keys from
/// the hand-rolled parser's --help (nothing user-facing was dropped).
const AFTER_LONG_HELP: &str = "\
MODES:
  no args / --wall       the wall: the infinite canvas of live terminals
                         (default namespace: rs-wall)
  --launcher             the terminal launcher: pick the wall or a scene and
                         its options, Enter starts this binary on them
  --demo                 windowed: Stage A quad-field demo
  --render-file PATH     windowed: one text file
  --load-repo DIR        windowed: a repository as a field of code pages
  --screenshot PATH      offscreen: render N frames, write PNG, print timing,
                         exit 0. Deterministic (fixed virtual clock).

VERBS (--verb \"V [ARGS]\", repeatable; applies to the most recent pick):
  recolor-glyph [rrggbb] | recolor-line [rrggbb]
  nudge-glyph dx dy [dz] | scale-glyph f
  move-group dx dy dz | scale-group s
  tint-group rrggbb | tint-cycle | hide-group | show-group | toggle-hidden
  set-glyph-background rrggbb[aa] | set-glyph-transform tx ty tz [s] | reset-glyph-group
  (in --field-mode derived, nudge is x-only and scale-glyph is not
  representable)

WINDOWED MODE:
  fly camera — WASD move, E|R up, Q|F down, RIGHT-drag look, scroll = speed,
  Esc releases | interact: LEFT click = pick glyph, h highlight line,
  g grab file (mouse drags, scroll scales), t tint, x hide |
  F1 toggle Debug panel, F2 save screenshot (out/windowed-shot-*.png;
  GLYPH_POSE_PRINT=1 also prints the frame's --cam-pose), F8 toggle the field HUD |
  --screenshot-frame N --screenshot-out PATH: scripted capture, keeps running";

const HEADING_MODES: &str = "Modes & Scene Inputs";
const HEADING_WALL_SETTINGS: &str =
    "Wall & Agent Settings (config defaults; CLI overrides one run)";
const HEADING_SCENE_SETTINGS: &str =
    "Scene & Visual Settings (config defaults; CLI overrides one run)";
const HEADING_DEV_SWITCHES: &str = "Dev, Verification & Scripting Switches";

/// Stage H: clap-derive CLI. Semantics (flags, defaults, op-stream order) are
/// preserved from the hand-rolled parser it replaced — parity is pinned by the
/// tests at the bottom of this file. `args_override_self` keeps the old
/// last-wins behavior for repeated scalar flags.
#[derive(Parser)]
#[command(
    name = "glyph3d-native",
    about = "native GPU port of the glyph3d-js code-visualization system (dev/verification CLI)",
    after_long_help = AFTER_LONG_HELP,
    args_override_self = true,
)]
pub struct Cli {
    // ── Modes & Scene Inputs ───────────────────────────────────────────────────
    /// Open the wall: the infinite canvas of terminals (the default when no
    /// scene, offscreen render or check flag is given; with --wall-test-pattern,
    /// the fixed test screen instead of live ones)
    #[arg(long, help_heading = HEADING_MODES)]
    pub wall: bool,
    /// Open the 3D-by-default window manager & compositor (`glyph-host` / `--stage`)
    #[arg(long, help_heading = HEADING_MODES)]
    pub stage: bool,
    /// `g3d-termd` namespace used by `--stage` (defaults to isolated `rs-stage` so it never
    /// touches a live `rs-wall` session unless explicitly opted in)
    #[arg(long, value_name = "NAME", default_value = "rs-stage", help_heading = HEADING_MODES)]
    pub stage_ns: String,
    /// Repository directory to open as a live 3D `glyph-engine` Repo window inside `--stage`
    #[arg(long, value_name = "DIR", help_heading = HEADING_MODES)]
    pub stage_repo: Option<PathBuf>,
    /// Optional Unix socket path for `--stage`'s ControlPort JSON server
    #[arg(long, value_name = "PATH", help_heading = HEADING_MODES)]
    pub stage_socket: Option<PathBuf>,
    /// Optional Unix socket path for `--stage`'s out-of-process SHM SurfacePort (`FrameRing`) server
    #[arg(long, value_name = "PATH", help_heading = HEADING_MODES)]
    pub stage_surface_socket: Option<PathBuf>,
    /// Nested Linux Wayland display socket name for `--stage` (`none` disables)
    #[arg(long, value_name = "NAME", help_heading = HEADING_MODES)]
    pub stage_wayland: Option<String>,
    /// Launch a Wayland GUI app command inside `--stage`'s nested compositor (repeatable)
    #[arg(long, value_name = "CMD", action = ArgAction::Append, help_heading = HEADING_MODES)]
    pub stage_app: Vec<String>,
    /// Primary WM modifier key for `--stage`: `super` (default) or `ctrl-alt` (KDE-safe)
    #[arg(long, value_name = "MOD", help_heading = HEADING_MODES)]
    pub stage_mod: Option<String>,
    /// Optional JSON file path to persist and restore `--stage` workspaces and terminal bindings
    #[arg(long, value_name = "PATH", help_heading = HEADING_MODES)]
    pub stage_state: Option<PathBuf>,
    /// Optional directory containing live-reloaded Stage WGSL shaders (`GLYPH_STAGE_SHADER_DIR`)
    #[arg(long, value_name = "DIR", help_heading = HEADING_MODES)]
    pub stage_shader_dir: Option<PathBuf>,
    /// Optional JSON live-configuration file watched by `--stage` (`GLYPH_STAGE_CONFIG`)
    #[arg(long, value_name = "PATH", help_heading = HEADING_MODES)]
    pub stage_config: Option<PathBuf>,
    /// Persistent plain-text session log path for `--stage` (`GLYPH_STAGE_LOG=none|<PATH>`)
    #[arg(long, value_name = "PATH", help_heading = HEADING_MODES)]
    pub stage_log: Option<PathBuf>,
    /// Enable dev-only Tier-2 `cdylib` UI hot-reload in `--stage` (`GLYPH_STAGE_DEV_PLUGINS=1`)
    #[arg(long, help_heading = HEADING_MODES)]
    pub stage_dev_plugins: bool,
    /// Allowlisted directory for Tier-2 dev `cdylib` plugins (`GLYPH_STAGE_PLUGIN_DIR`)
    #[arg(long, value_name = "DIR", help_heading = HEADING_MODES)]
    pub stage_plugin_dir: Option<PathBuf>,
    /// Optional initial/watched Tier-2 UI chrome `cdylib` path (`GLYPH_STAGE_UI_PLUGIN`)
    #[arg(long, value_name = "PATH", help_heading = HEADING_MODES)]
    pub stage_ui_plugin: Option<PathBuf>,
    /// Start `--stage` in 3D perspective camera mode instead of orthographic WM mode
    #[arg(long, help_heading = HEADING_MODES)]
    pub stage_perspective: bool,
    /// Open the terminal launcher: pick the wall or a scene and its options,
    /// Enter starts the renderer on them and the menu returns when the window
    /// closes. With --launch-config, the launcher starts from that file.
    #[arg(long, help_heading = HEADING_MODES)]
    pub launcher: bool,
    /// Stage A quad-field demo instead of the text field
    #[arg(long, help_heading = HEADING_MODES)]
    pub demo: bool,
    /// Text file to stage (UTF-8); default: this crate's main.rs
    #[arg(long, value_name = "PATH", help_heading = HEADING_MODES)]
    pub render_file: Option<PathBuf>,
    /// Stage E2: load a whole repository as a field of code pages
    #[arg(long, value_name = "DIR", help_heading = HEADING_MODES)]
    pub load_repo: Option<PathBuf>,
    /// Load an agent session into an Agent Carrel: a session id (or the start of only one), an rmuxai
    /// agent's name, or a transcript's path (Claude Code, Antigravity or Kimi Code), read through
    /// rmuxai's `agent transcript` (`agent sessions` lists them)
    #[arg(long, value_name = "SESSION", help_heading = HEADING_MODES)]
    pub agent_session: Option<String>,

    // ── Wall & Agent Settings (config defaults; CLI overrides one run) ─────────
    /// The termd namespace the wall keeps its terminals in (config: `[wall] namespace`; restart)
    #[arg(long, value_name = "NAME", default_value = "rs-wall", help_heading = HEADING_WALL_SETTINGS)]
    pub wall_ns: String,
    /// Extra termd namespaces whose terminals the wall also shows (Role::Attach + Flow::Lossy,
    /// detached on close; config: `[wall] extra_namespaces`, live; defaults to `agents`;
    /// repeatable or comma-separated; pass `none` to disable)
    #[arg(
        long,
        value_name = "NAME",
        value_delimiter = ',',
        action = ArgAction::Append,
        help_heading = HEADING_WALL_SETTINGS
    )]
    pub wall_extra_ns: Vec<String>,
    /// The colour-emoji sheet every glyph scene loads (config: `[wall] emoji_sheet`, restart;
    /// default: assets/atlas/emoji-sheet.bin). Point at another G3ES file to swap without a rebuild.
    #[arg(long, value_name = "PATH", help_heading = HEADING_WALL_SETTINGS)]
    pub emoji_sheet: Option<PathBuf>,
    /// Path to launch configuration file (layered over user config.toml; default: launch_config.toml if present)
    #[arg(long, value_name = "PATH", help_heading = HEADING_WALL_SETTINGS)]
    pub launch_config: Option<PathBuf>,

    // ── Scene & Visual Settings (config defaults; CLI overrides one run) ───────
    /// Windowed only: how frames reach the display. `fifo` (the default) is
    /// vsync, so the FPS line reads the monitor's refresh; `mailbox` and
    /// `immediate` uncap it where the surface supports them (else fifo, and
    /// the log says so). Offscreen renders never present and ignore this.
    #[arg(long, value_name = "MODE", default_value = "fifo", help_heading = HEADING_SCENE_SETTINGS)]
    pub present_mode: PresentMode,
    /// How a wrap is spent on a repo load: `back` (the default, and what the
    /// `repo-wide`/`repo-zoom` byte-equal screenshot baselines are taken
    /// under; `repo-down` covers the other) keeps the row and steps the
    /// segment back in depth instead — one row per source line however long
    /// it is. `down` advances the visual row per wrap.
    #[arg(long, value_name = "MODE", default_value = "back", help_heading = HEADING_SCENE_SETTINGS)]
    pub wrap_mode: glyph_text::fold::WrapMode,
    /// The wrap staircase's pitch: z step per intra-line wrap segment, as a
    /// multiple of the em cell height (`RepoParams::z_wrap_spacing` — the
    /// web's `zWrapSpacing`). 0 restores the flat layout exactly
    /// (repo.rs). The default is what the repo screenshot baselines are
    /// taken under — same standing as --wrap-mode.
    // allow_negative_numbers so a negative REACHES the parser and is refused
    // with the flag named — otherwise clap eats "-0.1" as an unknown flag.
    #[arg(long, value_name = "F", default_value_t = 0.15, allow_negative_numbers = true, value_parser = parse_z_wrap_spacing, help_heading = HEADING_SCENE_SETTINGS)]
    pub z_wrap_spacing: f64,
    /// Whether the sequence pass resolves codepoint clusters to single glyphs
    /// on a repo load (and on --render-file): `cluster` (the default, since
    /// 2026-09-22) resolves the font's sequences (ZWJ families, RI flags, skin
    /// tones, keycaps) to single slots with trailing leaders zeroed; `leader`
    /// is one glyph per UTF-8 leader. The emoji baselines pin `leader`
    /// explicitly.
    #[arg(long, value_name = "MODE", default_value = "cluster", help_heading = HEADING_SCENE_SETTINGS)]
    pub cluster_mode: glyph_text::fold::ClusterMode,
    /// Tab stops on a repo load, `--render-file` (a one-item repo load) and
    /// `--hyper-oracle-check`'s directory and text inputs: a tab advances to
    /// the next multiple of N display cells, counted from the start of its
    /// line (a double-width emoji counts two; a wrap does not restart the
    /// count). 1 is a tab of one ordinary cell, the layout before tab stops.
    /// Default: the config's layout.tab_width_cells (1), or for
    /// `--render-file` layout.render_file_tab_width_cells (4).
    #[arg(long, value_name = "N", value_parser = parse_tab_width, help_heading = HEADING_SCENE_SETTINGS)]
    pub tab_width: Option<glyph_text::fold::TabWidth>,
    /// Spatial arrangement mode for the repository files across the canvas:
    /// `shelf` (default: height-classed shelves across the whole repo),
    /// `carrel` (hierarchical directory-based neighborhood carrels) or
    /// `library` (every file a book fitted onto a uniform page, directories
    /// as pageable volumes; dials in `[library]`, see `native/src/library.rs`).
    #[arg(long, value_name = "MODE", default_value = "shelf", help_heading = HEADING_SCENE_SETTINGS)]
    pub layout_mode: glyph_layout::repo::RepoLayoutMode,
    /// Stage E2: frame the first file whose path contains SUBSTR
    #[arg(long, value_name = "SUBSTR", help_heading = HEADING_SCENE_SETTINGS)]
    pub focus_file: Option<String>,
    /// Ground/sky environment behind the glyph scene: `off` or `ground`
    /// (default: `[environment] mode` in config, itself `off`). Windowed:
    /// the B key toggles it live.
    #[arg(long, value_name = "MODE", help_heading = HEADING_SCENE_SETTINGS)]
    pub environment: Option<glyph_config::EnvironmentMode>,
    /// Explicit ground plane height (world y) for `--environment ground`;
    /// default: the scene's lowest point minus `[environment] ground_gap`.
    #[arg(long, value_name = "Y", allow_negative_numbers = true, help_heading = HEADING_SCENE_SETTINGS)]
    pub ground_y: Option<f32>,
    /// Render file background cards behind glyph fields
    #[arg(long, help_heading = HEADING_SCENE_SETTINGS)]
    pub file_backgrounds: bool,
    /// File background card RGBA color (e.g. "0.10,0.10,0.13,0.85")
    #[arg(long, value_name = "R,G,B,A", value_parser = parse_rgba, help_heading = HEADING_SCENE_SETTINGS)]
    pub file_bg_color: Option<[f32; 4]>,
    /// Disable Greeking subpixel glyphs into stable horizontal ink bars
    #[arg(long, help_heading = HEADING_SCENE_SETTINGS)]
    pub no_greeking: bool,
    /// Force gradual blend for Greeking (default is pure fast bypass)
    #[arg(long, help_heading = HEADING_SCENE_SETTINGS)]
    pub greek_smooth: bool,
    /// Enable pure/hard Greeking bypass (active by default)
    #[arg(long, help_heading = HEADING_SCENE_SETTINGS)]
    pub greek_pure: bool,
    /// "Text detail": px per text row at or above which glyphs render with
    /// full curve detail; below it they fuzz progressively (greeking).
    /// Default: the config's lod.text_detail_px (10.0). Was --greek-onset-px, still accepted
    #[arg(long, alias = "greek-onset-px", value_name = "F", help_heading = HEADING_SCENE_SETTINGS)]
    pub text_detail_px: Option<f32>,
    /// "Show glyphs": px per text row at or above which a file is drawn as
    /// glyphs; below it, a backdrop rectangle.
    /// Default: the config's lod.show_glyphs_px (1.0). Was --lod-min-px, still accepted
    #[arg(long, alias = "lod-min-px", value_name = "F", help_heading = HEADING_SCENE_SETTINGS)]
    pub show_glyphs_px: Option<f32>,
    /// Sliding window limit for Agent Carrel turn/beat deck (config: `[agent_cards] deck_window_limit`; default 20)
    #[arg(long, value_name = "N", default_value_t = 20, help_heading = HEADING_SCENE_SETTINGS)]
    pub deck_window_limit: usize,
    /// Sliding window limit for Agent Carrel workdesk file revisions (config: `[agent_cards] desk_revision_limit`; default 20)
    #[arg(long, value_name = "N", default_value_t = 20, help_heading = HEADING_SCENE_SETTINGS)]
    pub desk_revision_limit: usize,
    /// Maximum number of file stacks placed on the Agent Carrel workdesk (config: `[agent_cards] max_file_stacks`; default 20)
    #[arg(long, value_name = "N", default_value_t = 20, help_heading = HEADING_SCENE_SETTINGS)]
    pub max_file_stacks: usize,

    // ── Dev, Verification & Scripting Switches ─────────────────────────────────
    /// Offscreen: render to PATH (PNG), print timing, exit 0
    #[arg(long, value_name = "PATH", help_heading = HEADING_DEV_SWITCHES)]
    pub screenshot: Option<PathBuf>,
    /// Frames to render before exiting (offscreen and windowed)
    #[arg(long, value_name = "N", help_heading = HEADING_DEV_SWITCHES)]
    pub frames: Option<u32>,
    /// Render the terminal wall test pattern (with --screenshot PATH)
    #[arg(long, help_heading = HEADING_DEV_SWITCHES)]
    pub wall_test_pattern: bool,
    /// Render the terminal wall chrome showcase pattern (with --screenshot PATH)
    #[arg(long, help_heading = HEADING_DEV_SWITCHES)]
    pub wall_chrome_pattern: bool,
    /// Render a deterministic terminal wall golden layout scene (`split`, `tile`, `fullscreen`, `mixed`; with --screenshot PATH)
    #[arg(long, value_name = "SCENE", help_heading = HEADING_DEV_SWITCHES)]
    pub wall_golden: Option<String>,
    /// Replay a recorded terminal byte stream through crates/glyph-vt (with --screenshot PATH)
    #[arg(long, value_name = "PATH", help_heading = HEADING_DEV_SWITCHES)]
    pub wall_replay: Option<PathBuf>,
    /// Terminal grid dimensions for --wall-replay as COLSxROWS (default 80x24)
    #[arg(long, value_name = "COLSxROWS", value_parser = parse_wall_size, help_heading = HEADING_DEV_SWITCHES)]
    pub wall_size: Option<(u16, u16)>,
    /// Sliding window time scroll offset backward for Agent Carrel deck (default 0)
    #[arg(long, value_name = "N", default_value_t = 0, help_heading = HEADING_DEV_SWITCHES)]
    pub deck_scroll_offset: usize,
    /// Tile the file N times (stress)
    #[arg(long, value_name = "N", default_value_t = 1, help_heading = HEADING_DEV_SWITCHES)]
    pub copies: u32,
    /// Camera magnification for offscreen
    #[arg(
        long,
        value_name = "F",
        default_value_t = 1.0,
        allow_negative_numbers = true,
        help_heading = HEADING_DEV_SWITCHES
    )]
    pub zoom: f32,
    /// Fixture parity: lay each .pipe.bin with the CPU reference fold and diff
    /// BIT-EXACT against the oracle's own expected lanes, then exit.
    #[arg(long, value_name = "PATH", num_args = 1.., help_heading = HEADING_DEV_SWITCHES)]
    pub fixture_reference: Vec<PathBuf>,
    /// Trie rebuild: rebuild each .pipe.bin's trie from its own bytes with the
    /// ported GlyphTrie and diff against the trie the oracle stored, then exit.
    #[arg(long, value_name = "PATH", num_args = 1.., help_heading = HEADING_DEV_SWITCHES)]
    pub fixture_trie: Vec<PathBuf>,
    /// Full fold: run the ported serial fold over each .pipe.bin and compare
    /// EVERY lane of EVERY byte plus boxes and the batch union, then exit.
    #[arg(long, value_name = "PATH", num_args = 1.., help_heading = HEADING_DEV_SWITCHES)]
    pub fixture_fold: Vec<PathBuf>,
    /// HyperLayout against the oracle-backed fold: lay each input out with the
    /// production engine and with `fold.rs` (held to the JS oracle by
    /// `--fixture-fold`), diff records, instances and placements bit-exact,
    /// then exit. Inputs: `.pipe.bin` fixtures (their bytes and item params),
    /// directories (walked as `--load-repo` walks them, in `--cluster-mode`),
    /// or single text files.
    #[arg(long, value_name = "PATH", num_args = 1.., help_heading = HEADING_DEV_SWITCHES)]
    pub hyper_oracle_check: Vec<PathBuf>,
    /// Which layout engine a repo load uses. `hyper` (the DEFAULT) is the
    /// parallel CPU HyperLayout, writing render instances straight into the
    /// arena with its inputs prefetched in the background. `direct`,
    /// `batch` and `naive` run the same HyperLayout without the prefetch.
    #[arg(long, value_name = "MODE", default_value = "hyper", help_heading = HEADING_DEV_SWITCHES)]
    pub repo_engine: glyph_layout::repo::Strategy,
    /// Stage E2: walk + engine + stage + stats, then exit (no GPU)
    #[arg(long, help_heading = HEADING_DEV_SWITCHES)]
    pub repo_scan_only: bool,
    /// Stage F: disable the cull/LOD pass (legacy per-chunk draws; debug/A-B)
    #[arg(long, help_heading = HEADING_DEV_SWITCHES)]
    pub no_cull: bool,
    /// Glyph field render mode: `derived`, the one mode since 2026-10-31
    /// (compact 20 B record per glyph, x stored, Y/Z derived in the vertex
    /// stage from the item table; `instanced`, one full 32 B placement record
    /// per glyph, was retired that day and is refused). A file past the
    /// Derived slot lanes is
    /// laid out empty and named; the rest of the load is unaffected.
    #[arg(long, value_name = "MODE", default_value = "derived", help_heading = HEADING_DEV_SWITCHES)]
    pub field_mode: glyph_field::GlyphFieldMode,
    /// Stage K: windowed without the egui UI overlay (exact pre-K behavior)
    #[arg(long, help_heading = HEADING_DEV_SWITCHES)]
    pub no_ui: bool,
    /// Stage K (K6): windowed only — capture the frame after N frames have
    /// rendered (requires --screenshot-out; the app KEEPS RUNNING afterward —
    /// unlike --screenshot it never exits)
    #[arg(
        long,
        value_name = "N",
        requires = "screenshot_out",
        conflicts_with = "screenshot",
        help_heading = HEADING_DEV_SWITCHES
    )]
    pub screenshot_frame: Option<u64>,
    /// Stage K (K6): windowed only — PNG path for --screenshot-frame
    #[arg(
        long,
        value_name = "PATH",
        requires = "screenshot_frame",
        conflicts_with = "screenshot",
        help_heading = HEADING_DEV_SWITCHES
    )]
    pub screenshot_out: Option<PathBuf>,
    /// Generate shell completions for SHELL and exit
    #[arg(long, value_name = "SHELL", help_heading = HEADING_DEV_SWITCHES)]
    pub generate: Option<clap_complete::Shell>,
    /// Print the golden-set key for the adapter wgpu picks (`backend-vendor`,
    /// e.g. `vulkan-nvidia`) and exit. The build tool asks this to choose
    /// which baseline directory the pixel gate compares against.
    #[arg(long, help_heading = HEADING_DEV_SWITCHES)]
    pub gpu_key: bool,
    /// Print the full hardware profile the renderer resolved and exit — the
    /// provenance record committed beside a golden set as ADAPTER.txt.
    #[arg(long, help_heading = HEADING_DEV_SWITCHES)]
    pub gpu_profile: bool,
    /// Stage G op-stream flags, captured per-flag by clap and re-interleaved
    /// into `ops` by build_ops().
    #[command(flatten)]
    pub raw_ops: RawOps,
    /// Stage G: the interleaved pick/verb script, in CLI order. Verbs apply
    /// to the most recent pick.
    #[arg(skip)]
    pub ops: Vec<Op>,
    /// How to run rmuxai's `agent` (the launch config's `agent_binary` and
    /// session dirs; else `agent` on PATH).
    #[arg(skip)]
    pub agent: agent_scene::agent_transcript::AgentCli,
    /// Resolved wall runtime configuration built from the layered config files (`t120`).
    #[arg(skip)]
    pub wall_runtime: wall_core::live_config::WallRuntimeConfig,
    /// Which wall user settings were explicitly overridden via CLI flags for this one run.
    #[arg(skip)]
    pub wall_cli_overrides: wall_core::live_config::WallCliOverrides,
    /// Config paths watched for live wall reloads (low-to-high precedence).
    #[arg(skip)]
    pub wall_watch_paths: Vec<PathBuf>,
    /// Whether `wall_extra_ns` was explicitly specified by config or CLI (distinguishes
    /// explicit `[]` / `none` from unset default `["agents"]`).
    #[arg(skip)]
    pub wall_extra_ns_explicit: bool,
    /// Layered config inputs captured for live reload (`user_path`, `launch_path`, `require_launch`).
    #[arg(skip)]
    pub wall_reload_source: Option<(Option<PathBuf>, Option<PathBuf>, bool)>,
}

/// The op-stream flags exactly as clap captures them (per-flag vectors).
/// `build_ops` restores the true CLI interleaving via occurrence indices.
#[derive(clap::Args, Default)]
pub struct RawOps {
    /// Stage G: pick the first file whose path contains SUBSTR
    #[arg(long, value_name = "SUBSTR", action = ArgAction::Append, help_heading = HEADING_DEV_SWITCHES)]
    pub pick_file: Vec<String>,
    /// With --pick-file: deterministic glyph pick (folded row)
    #[arg(long, value_name = "N", action = ArgAction::Append, help_heading = HEADING_DEV_SWITCHES)]
    pub pick_row: Vec<u32>,
    /// With --pick-file: deterministic glyph pick (folded col)
    #[arg(long, value_name = "M", action = ArgAction::Append, help_heading = HEADING_DEV_SWITCHES)]
    pub pick_col: Vec<u32>,
    /// Ray pick through physical pixel (X,Y) of the viewport
    #[arg(long, value_names = ["X", "Y"], num_args = 2, action = ArgAction::Append, allow_negative_numbers = true, help_heading = HEADING_DEV_SWITCHES)]
    pub pick_px: Vec<f32>,
    /// Scripted Fly-camera pose: eye + yaw/pitch in DEGREES (interleaves with
    /// picks/verbs like --pick-px)
    #[arg(long, value_names = ["X", "Y", "Z", "YAW", "PITCH"], num_args = 5, action = ArgAction::Append, allow_negative_numbers = true, help_heading = HEADING_DEV_SWITCHES)]
    pub cam_pose: Vec<f32>,
    /// Manipulation verb on the most recent pick (repeatable — see VERBS below)
    #[arg(long, value_name = "V [ARGS]", action = ArgAction::Append, value_parser = parse_verb, help_heading = HEADING_DEV_SWITCHES)]
    pub verb: Vec<Verb>,
    /// S3 spike (`experiments/zedspike`): apply a Zed-pipeline highlight
    /// sidecar — `rel_path<TAB>start<TAB>end<TAB>rrggbb` runs, byte offsets
    /// into each file — to per-glyph instance colors, interleaved with
    /// picks/verbs before the first frame. Repo scenes; without the flag,
    /// rendering is byte-identical.
    #[arg(long, value_name = "PATH", action = ArgAction::Append, help_heading = HEADING_DEV_SWITCHES)]
    pub highlight: Vec<PathBuf>,
}

/// Whether this run looks for a personal `launch_config.toml` on its own.
/// Only an interactive run does. Screenshot runs never do, and neither does
/// any run that checks or measures (`--repo-scan-only`, the
/// `--fixture-*` and `--hyper-oracle-check` instruments,
/// `--gpu-key` / `--gpu-profile`, `--generate`): every gate launches the
/// binary as one of these, and a personal override (a color, a wrap mode, a
/// field mode) must not reach what a gate compares. Until 2026-10-10 only
/// `--screenshot` was excluded, and a launcher-saved field mode in the
/// checkout's `launch_config.toml` turned a gate red.
pub(crate) fn discovers_launch_config(cli: &Cli) -> bool {
    let checks = cli.repo_scan_only
        || cli.gpu_key
        || cli.gpu_profile
        || cli.generate.is_some()
        || !cli.fixture_reference.is_empty()
        || !cli.fixture_trie.is_empty()
        || !cli.fixture_fold.is_empty()
        || !cli.hyper_oracle_check.is_empty();
    cli.screenshot.is_none() && !checks
}

/// Build the `Cli` from clap matches, merging the layered configuration
/// (`default_user_config_path()` underneath `launch_config.toml` or `--launch-config`)
/// underneath the command line. An unreadable or invalid config file is an `Err`.
pub fn parse_cli_from(matches: clap::ArgMatches) -> Result<Cli, String> {
    parse_cli_from_with_user_config(matches, None)
}

/// Like [`parse_cli_from`], allowing unit tests to supply an explicit per-user `config.toml`
/// path without touching the host's real user configuration.
pub(crate) fn parse_cli_from_with_user_config(
    matches: clap::ArgMatches,
    explicit_user_config: Option<&Path>,
) -> Result<Cli, String> {
    let mut cli = Cli::from_arg_matches(&matches).expect("clap derive round-trip");
    let typed = |id: &str| matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine);

    cli.wall_cli_overrides = wall_core::live_config::WallCliOverrides {
        namespace: typed("wall_ns"),
        extra_namespaces: typed("wall_extra_ns"),
        emoji_sheet: typed("emoji_sheet"),
        show_glyphs_px: typed("show_glyphs_px"),
    };
    cli.wall_extra_ns_explicit = cli.wall_cli_overrides.extra_namespaces;

    let interactive_discover = !cfg!(test) && discovers_launch_config(&cli);
    let user_path = if let Some(p) = explicit_user_config {
        Some(p.to_path_buf())
    } else if interactive_discover {
        Some(wall_core::live_config::default_user_config_path())
    } else {
        None
    };

    let launch_path = if let Some(path) = &cli.launch_config {
        Some(path.clone())
    } else if interactive_discover {
        crate::launch_config::discover_cwd_launch_config()
    } else {
        None
    };
    let require_launch = cli.launch_config.is_some();

    if user_path.is_some() || launch_path.is_some() {
        let loaded = crate::launch_config::load_layered_from_paths(
            user_path.as_deref(),
            launch_path.as_deref(),
            require_launch,
        )?;
        if !loaded.launch.settings.is_empty() && !cfg!(test) {
            let label = launch_path
                .as_deref()
                .or(user_path.as_deref())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "config".to_owned());
            glyph_config::install(loaded.launch.settings.clone())
                .map_err(|e| format!("launch config '{label}': {e}"))?;
        }
        cli.agent = crate::agent_transcript::agent_cli_from_launch_config(&loaded.launch)?;
        cli.wall_runtime = loaded.runtime.clone();
        cli.wall_watch_paths = loaded.watch_paths.clone();
        cli.wall_extra_ns_explicit |= loaded.extra_namespaces_explicit;
        cli.wall_reload_source = Some((user_path, launch_path, require_launch));
        merge_launch_config(&mut cli, &matches, &loaded);
    }
    if cli.wall_cli_overrides.show_glyphs_px {
        if let Some(px) = cli.show_glyphs_px {
            cli.wall_runtime.style.show_glyphs_px = px;
        }
    }

    // After the launch config: building an op can read a setting (a recolor
    // verb's default colour), and config::install refuses once anything has.
    cli.ops = build_ops(&matches, &cli.raw_ops);

    // A path typed with `~` (or written so in a config) names the home dir.
    if let Some(session) = &cli.agent_session {
        cli.agent_session = Some(
            crate::launch_config::expand_home(Path::new(session))
                .to_string_lossy()
                .into_owned(),
        );
    }

    Ok(cli)
}

/// The launch config under the command line: a key applies unless its flag
/// was typed. The scene keys (`demo`, `agent_session`, `load_repo`,
/// `render_file`) go as one: a scene typed on the command line is the scene.
/// Until C27 (2026-10-10) they merged one by one, so a file's `load_repo`
/// outranked a typed `--render-file` (the scene precedence is demo > session
/// > repo > file, `Cli::action`).
fn merge_launch_config(
    cli: &mut Cli,
    matches: &clap::ArgMatches,
    loaded: &crate::launch_config::LoadedLaunchConfig,
) {
    let cfg = &loaded.launch;
    let typed = |id: &str| matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine);
    // `under!(key)`: the file's value where the flag of the same name was not
    // typed; `Some` for a field the CLI holds as an Option.
    macro_rules! under {
        ($key:ident) => {
            if !typed(stringify!($key)) {
                if let Some(v) = cfg.$key.clone() {
                    cli.$key = v;
                }
            }
        };
        (Some $key:ident) => {
            if !typed(stringify!($key)) {
                if let Some(v) = cfg.$key.clone() {
                    cli.$key = Some(v);
                }
            }
        };
    }
    under!(file_backgrounds);
    under!(Some file_bg_color);
    under!(Some show_glyphs_px);
    under!(wrap_mode);
    under!(z_wrap_spacing);
    under!(cluster_mode);
    under!(no_cull);
    under!(no_ui);
    if !typed("no_greeking") {
        if let Some(greek) = cfg.greeking {
            cli.no_greeking = !greek;
        }
    }
    under!(greek_pure);
    under!(greek_smooth);
    under!(Some text_detail_px);
    under!(Some focus_file);
    under!(layout_mode);
    under!(repo_engine);
    under!(field_mode);
    under!(present_mode);
    under!(Some frames);

    // Wall & Agent settings (`[wall]` / `LaunchConfig`, overridden by one-run CLI flags).
    if !typed("wall_ns") {
        cli.wall_ns = loaded.runtime.namespace.clone();
    }
    if !typed("wall_extra_ns") && loaded.extra_namespaces_explicit {
        cli.wall_extra_ns = loaded.runtime.extra_namespaces.clone();
    }
    if !typed("emoji_sheet") {
        if let Some(sheet) = &loaded.runtime.emoji_sheet {
            cli.emoji_sheet = Some(PathBuf::from(sheet));
        }
    }

    // Agent Carrel limits (`[agent_cards]` / `LaunchConfig`, overridden by one-run CLI flags).
    if !typed("deck_window_limit") {
        cli.deck_window_limit = cfg
            .deck_window_limit
            .unwrap_or(loaded.settings.agent_cards.deck_window_limit);
    }
    if !typed("desk_revision_limit") {
        cli.desk_revision_limit = cfg
            .desk_revision_limit
            .unwrap_or(loaded.settings.agent_cards.desk_revision_limit);
    }
    if !typed("max_file_stacks") {
        cli.max_file_stacks = cfg
            .max_file_stacks
            .unwrap_or(loaded.settings.agent_cards.max_file_stacks);
    }

    let scene_typed = [
        "demo",
        "wall",
        "wall_test_pattern",
        "wall_chrome_pattern",
        "wall_replay",
        "agent_session",
        "load_repo",
        "render_file",
    ]
    .into_iter()
    .any(typed);
    if !scene_typed {
        under!(wall);
        under!(demo);
        under!(Some agent_session);
        under!(Some load_repo);
        under!(Some render_file);
    }
}

pub fn parse_cli() -> Cli {
    parse_cli_from(Cli::command().get_matches()).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(1);
    })
}

pub fn default_text_file() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs")
}
