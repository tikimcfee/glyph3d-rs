//! Launch configuration for Glyph3D.
//!
//! Loads startup preferences from a configuration file (e.g. `launch_config.toml`
//! or a path specified via `--launch-config <path>`). Parsed with the `toml`
//! crate; an unknown key is an error naming the key, not a silently ignored
//! line — a mistyped setting otherwise does nothing and says nothing. The
//! same holds for a value: a mode is the CLI's own enum (C27, 2026-10-10).

use std::path::{Path, PathBuf};

use glyph_field::GlyphFieldMode;
use glyph_layout::repo::{RepoLayoutMode, Strategy};
use glyph_text::fold::{ClusterMode, WrapMode};

/// Windowed presentation mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
#[value(rename_all = "lower")]
pub enum PresentMode {
    #[default]
    Fifo,
    Mailbox,
    Immediate,
}

#[cfg(feature = "wgpu")]
impl From<PresentMode> for wgpu::PresentMode {
    fn from(m: PresentMode) -> Self {
        match m {
            PresentMode::Fifo => wgpu::PresentMode::Fifo,
            PresentMode::Mailbox => wgpu::PresentMode::Mailbox,
            PresentMode::Immediate => wgpu::PresentMode::Immediate,
        }
    }
}

impl std::fmt::Display for PresentMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PresentMode::Fifo => write!(f, "fifo"),
            PresentMode::Mailbox => write!(f, "mailbox"),
            PresentMode::Immediate => write!(f, "immediate"),
        }
    }
}

impl std::str::FromStr for PresentMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "fifo" => Ok(PresentMode::Fifo),
            "mailbox" => Ok(PresentMode::Mailbox),
            "immediate" => Ok(PresentMode::Immediate),
            other => Err(format!("unknown present mode {other:?}")),
        }
    }
}

/// The launch options a file can set. A mode is typed as the flag's own
/// `ValueEnum` and spelled as the flag spells it, so a bad value is refused
/// naming it, as an unknown key is. Until C27 (2026-10-10) the modes were
/// strings whose bad values only logged at merge time, and the launcher read
/// the same file through its own looser copy of these keys.
///
/// The launcher writes this struct back out (`to_toml_string`) as the one
/// argument of the renderer it starts, so every choice the launcher offers is
/// a key here (`render_file`, `demo`, `focus_file`, `layout_mode`,
/// and `present_mode` arrived for that).
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchConfig {
    pub file_backgrounds: Option<bool>,
    pub file_bg_color: Option<[f32; 4]>,
    /// "Show glyphs", px per text row (`--show-glyphs-px`). Was `lod_min_px`
    /// until 2026-10-10 (C26); the old key still parses as an alias.
    #[serde(alias = "lod_min_px")]
    pub show_glyphs_px: Option<f32>,
    #[serde(default, with = "value_enum")]
    pub wrap_mode: Option<WrapMode>,
    pub z_wrap_spacing: Option<f64>,
    #[serde(default, with = "value_enum")]
    pub cluster_mode: Option<ClusterMode>,
    /// `color_mode`, RETIRED 2026-10-11 with the syntax heuristic (colour
    /// arrives as byte spans; every load paints flat). A file that still
    /// says `color_mode = "flat"` parses — it asks for the one behaviour
    /// left, and a config file outlives the command line that dropped
    /// `--color-mode` — but the key is read into nothing and never written
    /// back; `"syntax"` is refused, naming the retirement.
    #[serde(
        default,
        rename = "color_mode",
        skip_serializing,
        deserialize_with = "retired_color_mode"
    )]
    pub retired_color_mode: (),
    pub no_cull: Option<bool>,
    pub no_ui: Option<bool>,
    pub greeking: Option<bool>,
    pub greek_pure: Option<bool>,
    pub greek_smooth: Option<bool>,
    /// "Text detail", px per text row (`--text-detail-px`). Was
    /// `greek_onset_px`; the old key still parses as an alias.
    #[serde(alias = "greek_onset_px")]
    pub text_detail_px: Option<f32>,
    pub load_repo: Option<PathBuf>,
    /// `--focus-file`: frame the first repo file whose path contains this.
    pub focus_file: Option<String>,
    #[serde(default, with = "value_enum")]
    pub layout_mode: Option<RepoLayoutMode>,
    #[serde(default, with = "value_enum")]
    pub repo_engine: Option<Strategy>,
    /// `--render-file`: the text scene's file.
    pub render_file: Option<PathBuf>,
    /// `--demo`: the quad-field demo scene.
    pub demo: Option<bool>,
    /// `--wall`: the infinite canvas of live terminals.
    pub wall: Option<bool>,
    /// `--wall-ns`: the termd namespace the wall keeps its terminals in.
    pub wall_ns: Option<String>,
    /// `--wall-extra-ns`: extra termd namespaces the wall also shows (defaults to `["agents"]`;
    /// pass `["none"]` to disable).
    pub wall_extra_ns: Option<Vec<String>>,
    /// `--emoji-sheet`: custom G3ES colour-emoji sheet path (restart required).
    pub emoji_sheet: Option<PathBuf>,
    /// `--deck-window-limit`: Agent Carrel turn/beat deck window limit (restart required).
    pub deck_window_limit: Option<usize>,
    /// `--desk-revision-limit`: Agent Carrel workdesk file revision limit (restart required).
    pub desk_revision_limit: Option<usize>,
    /// `--max-file-stacks`: Agent Carrel maximum workdesk file stacks (restart required).
    pub max_file_stacks: Option<usize>,
    #[serde(default, with = "value_enum")]
    pub field_mode: Option<GlyphFieldMode>,
    #[serde(default, with = "value_enum")]
    pub present_mode: Option<PresentMode>,
    /// rmuxai's `agent`, which lists and reads agent sessions
    /// (`agent_transcript::agent_cli`); unset is `agent` on PATH.
    pub agent_binary: Option<PathBuf>,
    /// The hosts whose agents the wall lists (passed via `--hosts` to `agent manage view` and
    /// `agent events`, always including this host): `"all"` (every host on the bus), `"h1,h2"`,
    /// or `""` for this machine only. Unset is `"all"`.
    pub agent_hosts: Option<String>,
    /// Where rmuxai looks for each harness's sessions: a path is the only
    /// place it looks, `""` turns the harness off, unset is the app's own
    /// default locations that exist. Passed to rmuxai as its app config
    /// (the same keys).
    pub claude_projects_dir: Option<PathBuf>,
    pub agy_brain_dir: Option<PathBuf>,
    pub kimi_sessions_dir: Option<PathBuf>,
    /// The launcher's repo cycle (◄/► on its repo field); the scene never
    /// reads it.
    pub repo_presets: Option<Vec<String>>,
    /// `--agent-session`: a session id (or the start of only one), a
    /// rmuxai agent's name, or a transcript's path.
    pub agent_session: Option<String>,
    pub frames: Option<u32>,
    /// The file's `[section]` tables: runtime overrides for `config::Settings`,
    /// merged over `config/defaults.toml` (validated there, not here).
    #[serde(skip)]
    pub settings: toml::Table,
}

/// A `ValueEnum` variant's CLI spelling. No option enum of the renderer
/// skips a variant, so every variant has one.
pub fn value_name<T: clap::ValueEnum>(v: &T) -> String {
    v.to_possible_value()
        .expect("no option enum skips a variant")
        .get_name()
        .to_string()
}

/// Serde for an optional clap `ValueEnum`: written as its CLI name, read
/// case-insensitively; a name that is no variant is an error listing the
/// names that are.
mod value_enum {
    use clap::ValueEnum;
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<T: ValueEnum, S: Serializer>(
        value: &Option<T>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(v) => s.serialize_some(&super::value_name(v)),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, T: ValueEnum, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<T>, D::Error> {
        let Some(name) = Option::<String>::deserialize(d)? else {
            return Ok(None);
        };
        T::from_str(&name, true).map(Some).map_err(|_| {
            let names: Vec<String> = T::value_variants().iter().map(super::value_name).collect();
            D::Error::custom(format!(
                "unknown value '{name}' (expected {})",
                names.join(" | ")
            ))
        })
    }
}

/// The retired `color_mode` key: `"flat"` (any case) parses into nothing,
/// anything else is refused naming the retirement.
fn retired_color_mode<'de, D: serde::Deserializer<'de>>(d: D) -> Result<(), D::Error> {
    use serde::{de::Error, Deserialize};
    let name = String::deserialize(d)?;
    if name.eq_ignore_ascii_case("flat") {
        Ok(())
    } else {
        Err(D::Error::custom(format!(
            "color_mode = '{name}': the syntax heuristic was retired on 2026-10-11 and every load paints flat; \
             drop the key (colour arrives as byte spans, e.g. --highlight)"
        )))
    }
}

impl LaunchConfig {
    /// Load launch config from default locations (`launch_config.toml` or `../launch_config.toml`),
    /// or return default configuration if neither exists. A file that exists but does not
    /// parse is logged as an error and the defaults are used — this is the mid-session
    /// re-read; startup refuses the same file (`cli::args::parse_cli_from`).
    pub fn load_or_default() -> Self {
        load_layered_or_default(None).launch
    }

    /// Fold legacy top-level keys that mirror `[wall]`, `[lod]`, `[agent_cards]`, or
    /// `[glyph_scene]` entries into `self.settings` for THIS single file so higher-precedence
    /// files always win across [`Self::merge_over`] regardless of whether either file used legacy
    /// top-level syntax or `[section]` table syntax. Within one file, a legacy top-level key
    /// still takes precedence over its `[section]` counterpart.
    pub(crate) fn normalize_section_aliases(&mut self) {
        let mut insert_sec = |section: &str, key: &str, value: toml::Value| {
            let entry = self
                .settings
                .entry(section.to_owned())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            if let toml::Value::Table(tbl) = entry {
                tbl.insert(key.to_owned(), value);
            }
        };
        if let Some(ns) = self.wall_ns.take() {
            let trimmed = ns.trim();
            if !trimmed.is_empty() {
                insert_sec("wall", "namespace", toml::Value::String(trimmed.to_owned()));
            }
        }
        if let Some(extra) = self.wall_extra_ns.take() {
            let arr = extra.into_iter().map(toml::Value::String).collect();
            insert_sec("wall", "extra_namespaces", toml::Value::Array(arr));
        }
        if let Some(hosts) = self.agent_hosts.take() {
            insert_sec("wall", "agent_hosts", toml::Value::String(hosts));
        }
        if let Some(sheet) = self.emoji_sheet.take() {
            insert_sec(
                "wall",
                "emoji_sheet",
                toml::Value::String(sheet.to_string_lossy().into_owned()),
            );
        }
        if let Some(n) = self.deck_window_limit.take() {
            insert_sec(
                "agent_cards",
                "deck_window_limit",
                toml::Value::Integer(n as i64),
            );
        }
        if let Some(n) = self.desk_revision_limit.take() {
            insert_sec(
                "agent_cards",
                "desk_revision_limit",
                toml::Value::Integer(n as i64),
            );
        }
        if let Some(n) = self.max_file_stacks.take() {
            insert_sec(
                "agent_cards",
                "max_file_stacks",
                toml::Value::Integer(n as i64),
            );
        }
        // Keep `show_glyphs_px`, `text_detail_px`, and `file_bg_color` populated on `self` when
        // explicitly set top-level in the winning file (for 3D scene `Cli` option propagation),
        // while also mirroring them into `[lod]` / `[glyph_scene]` so layered precedence works
        // cleanly against `[lod]` / `[glyph_scene]` tables in a higher-precedence file.
        if let Some(px) = self.show_glyphs_px {
            insert_sec("lod", "show_glyphs_px", toml::Value::Float(f64::from(px)));
        }
        if let Some(px) = self.text_detail_px {
            insert_sec("lod", "text_detail_px", toml::Value::Float(f64::from(px)));
        }
        if let Some(bg) = self.file_bg_color {
            let arr = bg
                .into_iter()
                .map(|c| toml::Value::Float(f64::from(c)))
                .collect();
            insert_sec("glyph_scene", "file_bg_color", toml::Value::Array(arr));
        }
    }

    /// Overlay higher-precedence `over` onto `self`: any `Some` scalar field in `over` replaces
    /// `self`'s field, and `[section]` tables deep-merge key by key.
    pub fn merge_over(&mut self, over: Self) {
        macro_rules! take_if_some {
            ($field:ident) => {
                if over.$field.is_some() {
                    self.$field = over.$field;
                }
            };
        }
        let over_has = |sec: &str, key: &str| {
            over.settings
                .get(sec)
                .and_then(|v| v.as_table())
                .is_some_and(|t| t.contains_key(key))
        };
        if over.file_bg_color.is_none() && over_has("glyph_scene", "file_bg_color") {
            self.file_bg_color = None;
        }
        if over.show_glyphs_px.is_none() && over_has("lod", "show_glyphs_px") {
            self.show_glyphs_px = None;
        }
        if over.text_detail_px.is_none() && over_has("lod", "text_detail_px") {
            self.text_detail_px = None;
        }
        take_if_some!(file_backgrounds);
        take_if_some!(file_bg_color);
        take_if_some!(show_glyphs_px);
        take_if_some!(wrap_mode);
        take_if_some!(z_wrap_spacing);
        take_if_some!(cluster_mode);
        take_if_some!(no_cull);
        take_if_some!(no_ui);
        take_if_some!(greeking);
        take_if_some!(greek_pure);
        take_if_some!(greek_smooth);
        take_if_some!(text_detail_px);
        take_if_some!(load_repo);
        take_if_some!(focus_file);
        take_if_some!(layout_mode);
        take_if_some!(repo_engine);
        take_if_some!(render_file);
        take_if_some!(demo);
        take_if_some!(wall);
        take_if_some!(wall_ns);
        take_if_some!(wall_extra_ns);
        take_if_some!(emoji_sheet);
        take_if_some!(deck_window_limit);
        take_if_some!(desk_revision_limit);
        take_if_some!(max_file_stacks);
        take_if_some!(field_mode);
        take_if_some!(present_mode);
        take_if_some!(agent_binary);
        take_if_some!(agent_hosts);
        take_if_some!(claude_projects_dir);
        take_if_some!(agy_brain_dir);
        take_if_some!(kimi_sessions_dir);
        take_if_some!(repo_presets);
        take_if_some!(agent_session);
        take_if_some!(frames);
        merge_toml_tables(&mut self.settings, over.settings);
    }

    /// Load from a file path. Returns Err with a message if reading or parsing fails.
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read launch config '{}': {e}", path.display()))?;
        Self::from_toml_str(&content)
            .map_err(|e| format!("invalid launch config '{}': {e}", path.display()))
    }

    /// Parse a TOML string into LaunchConfig. Top-level keys are launch
    /// options; `[section]` tables are settings overrides, split off whole.
    pub fn from_toml_str(s: &str) -> Result<Self, String> {
        let mut table: toml::Table = toml::from_str(s).map_err(|e| e.to_string())?;
        let sections: Vec<String> = table
            .iter()
            .filter(|(_, v)| v.is_table())
            .map(|(k, _)| k.clone())
            .collect();
        let mut settings = toml::Table::new();
        for key in sections {
            if let Some(v) = table.remove(&key) {
                settings.insert(key, v);
            }
        }
        let mut cfg: Self = serde::Deserialize::deserialize(toml::Value::Table(table))
            .map_err(|e: toml::de::Error| e.to_string())?;
        cfg.settings = settings;
        Ok(cfg)
    }

    /// The config as a file `from_toml_str` reads back to an equal value:
    /// the set keys, then the `[section]` overrides. Comments are not kept;
    /// this writes the launcher's per-launch file, never the user's own.
    pub fn to_toml_string(&self) -> String {
        let mut table = toml::Table::try_from(self).expect("a launch config serializes");
        for (k, v) in &self.settings {
            table.insert(k.clone(), v.clone());
        }
        toml::to_string(&table).expect("a toml table serializes")
    }
}

fn merge_toml_tables(base: &mut toml::Table, over: toml::Table) {
    for (key, value) in over {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge_toml_tables(b, o),
            (_, v) => {
                base.insert(key, v);
            }
        }
    }
}

/// Discover a project/checkout `launch_config.toml` in the working directory or its parent.
pub fn discover_cwd_launch_config() -> Option<PathBuf> {
    [
        Path::new("launch_config.toml"),
        Path::new("../launch_config.toml"),
    ]
    .into_iter()
    .find(|p| p.is_file())
    .map(Path::to_path_buf)
}

/// Result of loading the layered configuration (per-user `config.toml` underneath
/// `launch_config.toml` or an explicit `--launch-config` path).
#[derive(Clone, Debug)]
pub struct LoadedLaunchConfig {
    pub launch: LaunchConfig,
    pub settings: glyph_config::Settings,
    pub runtime: wall_core::live_config::WallRuntimeConfig,
    /// Candidate config paths to watch for live edits (low-to-high precedence), including
    /// the user config path even if it does not yet exist on disk.
    pub watch_paths: Vec<PathBuf>,
    /// `true` when `extra_namespaces` / `wall_extra_ns` was explicitly set in a loaded config file
    /// (distinguishes explicit `extra_namespaces = []` from "unset, use default `["agents"]`").
    pub extra_namespaces_explicit: bool,
}

/// Load and merge `user_path` (optional; ignored if missing) underneath `launch_path`
/// (required when `require_launch_exists` is `true`, otherwise ignored if missing).
pub fn load_layered_from_paths(
    user_path: Option<&Path>,
    launch_path: Option<&Path>,
    require_launch_exists: bool,
) -> Result<LoadedLaunchConfig, String> {
    let mut merged = LaunchConfig::default();
    let mut watch_paths: Vec<PathBuf> = Vec::new();

    let same_path = matches!((user_path, launch_path), (Some(u), Some(l)) if u == l);

    if let Some(up) = user_path {
        watch_paths.push(up.to_path_buf());
        if !same_path && up.is_file() {
            let mut user_cfg = LaunchConfig::from_file(up)?;
            user_cfg.normalize_section_aliases();
            merged.merge_over(user_cfg);
        }
    }

    if let Some(lp) = launch_path {
        if !watch_paths.iter().any(|p| p == lp) {
            watch_paths.push(lp.to_path_buf());
        }
        if require_launch_exists || lp.is_file() {
            let mut launch_cfg = LaunchConfig::from_file(lp)?;
            launch_cfg.normalize_section_aliases();
            merged.merge_over(launch_cfg);
        }
    }

    let settings = glyph_config::Settings::with_overrides(merged.settings.clone())?;
    let raw_wall = merged.settings.get("wall").and_then(|v| v.as_table());
    let extra_namespaces_explicit = merged.wall_extra_ns.is_some()
        || raw_wall.is_some_and(|t| t.contains_key("extra_namespaces"));
    let runtime = build_wall_runtime_config(&merged, &settings, raw_wall)?;

    Ok(LoadedLaunchConfig {
        launch: merged,
        settings,
        runtime,
        watch_paths,
        extra_namespaces_explicit,
    })
}

/// Mid-session / fallback layered loader (`default_user_config_path()` underneath
/// `explicit_launch` or discovered `launch_config.toml`). Logs any parse error and falls back
/// to defaults.
pub fn load_layered_or_default(explicit_launch: Option<&Path>) -> LoadedLaunchConfig {
    let user_path = wall_core::live_config::default_user_config_path();
    let launch_path = explicit_launch
        .map(Path::to_path_buf)
        .or_else(discover_cwd_launch_config);
    match load_layered_from_paths(
        Some(&user_path),
        launch_path.as_deref(),
        explicit_launch.is_some(),
    ) {
        Ok(loaded) => loaded,
        Err(e) => {
            log::error!("{e}");
            let settings =
                glyph_config::Settings::defaults().expect("compiled defaults.toml always parses");
            let runtime = build_wall_runtime_config(&LaunchConfig::default(), &settings, None)
                .expect("default wall runtime config is always valid");
            LoadedLaunchConfig {
                launch: LaunchConfig::default(),
                settings,
                runtime,
                watch_paths: vec![user_path],
                extra_namespaces_explicit: false,
            }
        }
    }
}

/// Re-read and validate the layered config files into a fresh [`wall_core::live_config::WallRuntimeConfig`]
/// for live reload (`t120`).
pub fn reload_wall_runtime_config(
    user_path: Option<&Path>,
    launch_path: Option<&Path>,
    require_launch_exists: bool,
) -> Result<wall_core::live_config::WallRuntimeConfig, String> {
    let loaded = load_layered_from_paths(user_path, launch_path, require_launch_exists)?;
    Ok(loaded.runtime)
}

fn toml_value_to_json(raw_key: &str, value: &toml::Value) -> Result<serde_json::Value, String> {
    match value {
        toml::Value::Boolean(b) => Ok(serde_json::Value::Bool(*b)),
        toml::Value::Integer(i) => Ok(serde_json::json!(*i)),
        toml::Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .ok_or_else(|| format!("[wall.knobs] {raw_key}: non-finite float {f}")),
        toml::Value::String(s) => Ok(serde_json::Value::String(s.clone())),
        other => Err(format!(
            "[wall.knobs] {raw_key}: expected bool, number, or string, got {}",
            other.type_str()
        )),
    }
}

/// Build a [`wall_core::live_config::WallRuntimeConfig`] from merged `LaunchConfig`, `Settings`,
/// and the raw overridden `[wall]` table (so only explicitly configured `[wall]` / `[wall.knobs]`
/// entries populate `runtime.knobs`, leaving untouched knobs at `WallConfig::default()`).
pub fn build_wall_runtime_config(
    cfg: &LaunchConfig,
    settings: &glyph_config::Settings,
    raw_wall: Option<&toml::Table>,
) -> Result<wall_core::live_config::WallRuntimeConfig, String> {
    use std::collections::BTreeMap;
    use wall_core::config::check_config;
    use wall_core::live_config::{
        parse_config_knob, resolve_extra_namespaces, rgba_f32_to_hex, WallRuntimeConfig,
        WallStyleConfig,
    };
    use wall_core::settings::KnobInput;

    let w = &settings.wall;
    let has_wall_key = |k: &str| raw_wall.is_some_and(|t| t.contains_key(k));

    // Precedence: top-level LaunchConfig key (backward-compat & TUI launcher) > `[wall]` > defaults.
    let namespace = cfg
        .wall_ns
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| w.namespace.trim().to_owned());

    let extra_namespaces = if let Some(list) = cfg.wall_extra_ns.as_deref() {
        resolve_extra_namespaces(Some(list), &namespace)
    } else if has_wall_key("extra_namespaces") {
        resolve_extra_namespaces(Some(&w.extra_namespaces), &namespace)
    } else {
        resolve_extra_namespaces(None, &namespace)
    };

    let agent_hosts = cfg
        .agent_hosts
        .clone()
        .or_else(|| has_wall_key("agent_hosts").then(|| w.agent_hosts.clone()));

    let emoji_sheet = cfg
        .emoji_sheet
        .as_deref()
        .map(|p| expand_home(p).to_string_lossy().into_owned())
        .or_else(|| {
            let trimmed = w.emoji_sheet.trim();
            (!trimmed.is_empty()).then(|| {
                expand_home(Path::new(trimmed))
                    .to_string_lossy()
                    .into_owned()
            })
        });

    let mut knobs = BTreeMap::new();
    let mut insert_checked = |key: &str, input: KnobInput| -> Result<(), String> {
        let checked = check_config(key, input).map_err(|e| format!("[wall] {e}"))?;
        knobs.insert(key.to_owned(), checked);
        Ok(())
    };

    // Map explicitly overridden `[wall]` fields onto their canonical `WallConfig` knobs.
    if has_wall_key("agent_teams") || has_wall_key("agentTeams") {
        insert_checked("agentTeams", KnobInput::Bool(w.agent_teams))?;
    }
    if has_wall_key("panel_opacity") {
        insert_checked(
            "panelOpacity",
            KnobInput::Number(f64::from(w.panel_opacity)),
        )?;
    }
    if has_wall_key("cursor_blink_ms") {
        insert_checked(
            "cursorBlinkMs",
            KnobInput::Number(f64::from(w.cursor_blink_ms)),
        )?;
    }
    if has_wall_key("greek_px") {
        insert_checked("greekPx", KnobInput::Number(f64::from(w.greek_px)))?;
    }
    if has_wall_key("line_thickness_scale") {
        insert_checked(
            "lineThickness",
            KnobInput::Number(f64::from(w.line_thickness_scale)),
        )?;
    }
    if has_wall_key("underline_raise") {
        insert_checked(
            "underlineRaise",
            KnobInput::Number(f64::from(w.underline_raise)),
        )?;
    }
    if has_wall_key("curly_amplitude") {
        insert_checked(
            "curlyAmplitude",
            KnobInput::Number(f64::from(w.curly_amplitude)),
        )?;
    }
    if has_wall_key("dim_alpha") {
        insert_checked("dimAlpha", KnobInput::Number(f64::from(w.dim_alpha)))?;
    }
    if has_wall_key("paper_show") {
        insert_checked("paper", KnobInput::Bool(w.paper_show))?;
    }
    if has_wall_key("paper_background") {
        insert_checked(
            "background",
            KnobInput::Text(rgba_f32_to_hex(w.paper_background)),
        )?;
    }
    if has_wall_key("paper_minor_color") {
        insert_checked(
            "gridMinor",
            KnobInput::Text(rgba_f32_to_hex(w.paper_minor_color)),
        )?;
    }
    if has_wall_key("paper_major_color") {
        insert_checked(
            "gridMajor",
            KnobInput::Text(rgba_f32_to_hex(w.paper_major_color)),
        )?;
    }
    if has_wall_key("paper_minor_spacing") {
        insert_checked(
            "gridSize",
            KnobInput::Number(f64::from(w.paper_minor_spacing)),
        )?;
    }
    if has_wall_key("paper_major_every") {
        insert_checked(
            "gridMajorEvery",
            KnobInput::Number(f64::from(w.paper_major_every)),
        )?;
    }
    if has_wall_key("paper_line_px") {
        insert_checked("gridLinePx", KnobInput::Number(f64::from(w.paper_line_px)))?;
    }
    if has_wall_key("paper_min_px") {
        insert_checked("gridMinPx", KnobInput::Number(f64::from(w.paper_min_px)))?;
    }

    // Apply explicit `[wall.knobs]` entries (camelCase or snake_case, strictly validated).
    for (raw_key, raw_val) in &w.knobs {
        let json_val = toml_value_to_json(raw_key, raw_val)?;
        let (canonical, checked) =
            parse_config_knob(raw_key, &json_val).map_err(|e| format!("[wall.knobs] {e}"))?;
        knobs.insert(canonical.to_owned(), checked);
    }

    let style = WallStyleConfig {
        clear_color: w.clear_color,
        border_width_px: w.border_width_px,
        border_focused_scale: w.border_focused_scale,
        border_focused_color: w.border_focused_color,
        border_unfocused_color: w.border_unfocused_color,
        cursor_color: w.cursor_color,
        cursor_fill_opacity: w.cursor_fill_opacity,
        cursor_border_px: w.cursor_border_px,
        underline_y: w.underline_y,
        strike_y: w.strike_y,
        line_thickness: w.line_thickness,
        show_glyphs_px: cfg.show_glyphs_px.unwrap_or(settings.lod.show_glyphs_px),
        far_backdrop_gain: settings.lod.backdrop_gain,
    };

    Ok(WallRuntimeConfig {
        namespace,
        extra_namespaces,
        agent_hosts,
        emoji_sheet,
        agent_binary: cfg
            .agent_binary
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        claude_projects_dir: cfg
            .claude_projects_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        agy_brain_dir: cfg
            .agy_brain_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        kimi_sessions_dir: cfg
            .kimi_sessions_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        present_mode: cfg.present_mode.map(|m| m.to_string()),
        knobs,
        style,
    })
}

use agent_scene::agent_transcript::agent_cli::home_dir;

/// Expand a leading `~` or `~/` to the home directory.
pub fn expand_home(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    let Some(home) = home_dir() else {
        return path.to_path_buf();
    };
    if s == "~" {
        return home;
    }
    match s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        Some(rest) => home.join(rest),
        None => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_launch_config_toml() {
        let toml = r#"
            # Glyph3D launch config
            file_backgrounds = true
            file_bg_color = [0.12, 0.13, 0.18, 0.90]
            show_glyphs_px = 1.5
            wrap_mode = "back"
            z_wrap_spacing = 0.20
            cluster_mode = "cluster"
            color_mode = "flat"
            no_cull = false
            no_ui = true
            greeking = true
            greek_pure = true
            text_detail_px = 12.0
            load_repo = "/path/to/repo"
            field_mode = "derived"
            claude_projects_dir = "~/my_claude_projects"
            agy_brain_dir = "~/my_antigravity_brain"
            agent_binary = "/opt/rmuxai/agent"
            kimi_sessions_dir = ""
            repo_presets = [".", "~/src/big-repo"]
            agent_session = "~/sessions/my_session.jsonl"
            frames = 1
        "#;
        let cfg = LaunchConfig::from_toml_str(toml).expect("parse failed");
        assert_eq!(cfg.file_backgrounds, Some(true));
        assert_eq!(cfg.file_bg_color, Some([0.12, 0.13, 0.18, 0.90]));
        assert_eq!(cfg.show_glyphs_px, Some(1.5));
        assert_eq!(cfg.wrap_mode, Some(WrapMode::Back));
        assert_eq!(cfg.z_wrap_spacing, Some(0.20));
        assert_eq!(cfg.cluster_mode, Some(ClusterMode::Cluster));
        assert_eq!(cfg.no_cull, Some(false));
        assert_eq!(cfg.no_ui, Some(true));
        assert_eq!(cfg.greeking, Some(true));
        assert_eq!(cfg.greek_pure, Some(true));
        assert_eq!(cfg.text_detail_px, Some(12.0));
        assert_eq!(cfg.load_repo, Some(PathBuf::from("/path/to/repo")));
        assert_eq!(cfg.field_mode, Some(GlyphFieldMode::Derived));
        assert_eq!(
            cfg.claude_projects_dir,
            Some(PathBuf::from("~/my_claude_projects"))
        );
        assert_eq!(
            cfg.agy_brain_dir,
            Some(PathBuf::from("~/my_antigravity_brain"))
        );
        // An empty value parses as an empty path, which disables that harness.
        assert_eq!(cfg.kimi_sessions_dir, Some(PathBuf::new()));
        assert_eq!(
            cfg.repo_presets,
            Some(vec![".".to_string(), "~/src/big-repo".to_string()])
        );
        assert_eq!(
            cfg.agent_session,
            Some("~/sessions/my_session.jsonl".to_string())
        );

        // The dirs reach rmuxai as its app config, key for key, "" included.
        let agent = crate::agent_transcript::agent_cli_from_launch_config(&cfg)
            .expect("the app config writes");
        assert_eq!(agent.program, PathBuf::from("/opt/rmuxai/agent"));
        let written =
            std::fs::read_to_string(agent.app_config.as_ref().expect("dirs are set")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "claude_projects_dir": "~/my_claude_projects",
                "agy_brain_dir": "~/my_antigravity_brain",
                "kimi_sessions_dir": "",
            })
        );
        assert!(
            agent
                .describe(&["sessions", "--json"])
                .contains("--backend-config"),
            "the app config goes before the subcommand"
        );
        let bare = crate::agent_transcript::agent_cli_from_launch_config(&LaunchConfig::default())
            .unwrap();
        assert_eq!(
            (bare.program, bare.app_config),
            (PathBuf::from("agent"), None)
        );
        assert_eq!(cfg.frames, Some(1));
    }

    #[test]
    fn sections_are_settings_overrides() {
        let cfg = LaunchConfig::from_toml_str(
            "wrap_mode = \"down\"\n[glyph_scene]\nclear_color = [1.0, 0.0, 0.0, 1.0]\n",
        )
        .expect("parse failed");
        assert_eq!(cfg.wrap_mode, Some(WrapMode::Down));
        assert!(cfg.settings.contains_key("glyph_scene"));
        let s = glyph_config::Settings::with_overrides(cfg.settings).expect("merge failed");
        assert_eq!(s.glyph_scene.clear_color, [1.0, 0.0, 0.0, 1.0]);
    }

    /// The committed example is what people copy; it must keep parsing as the
    /// keys change, sections and all.
    #[test]
    fn example_file_parses() {
        let cfg = LaunchConfig::from_toml_str(include_str!("../../launch_config.example.toml"))
            .expect("launch_config.example.toml must parse");
        glyph_config::Settings::with_overrides(cfg.settings)
            .expect("launch_config.example.toml sections must merge");
    }

    #[test]
    fn unknown_key_is_an_error_naming_it() {
        let err = LaunchConfig::from_toml_str("file_backgroundz = true\n").unwrap_err();
        assert!(
            err.contains("file_backgroundz"),
            "error should name the key: {err}"
        );
    }

    /// A mode the CLI does not know is refused at load, naming the value and
    /// the ones it could have been — it used to log a warning at merge time
    /// and run in the default mode.
    #[test]
    fn unknown_mode_value_is_an_error_naming_it() {
        let err = LaunchConfig::from_toml_str("field_mode = \"visable\"\n").unwrap_err();
        assert!(
            err.contains("visable"),
            "error should name the value: {err}"
        );
        assert!(
            err.contains("expected derived"),
            "error should list the modes: {err}"
        );
        // The Instanced field, retired 2026-10-31, is refused like any
        // unknown mode.
        let err = LaunchConfig::from_toml_str("field_mode = \"instanced\"\n").unwrap_err();
        assert!(
            err.contains("instanced") && err.contains("expected derived"),
            "{err}"
        );
        // Case is forgiven, as the launcher always forgave it.
        let cfg =
            LaunchConfig::from_toml_str("repo_engine = \"Hyper\"\n").expect("case-insensitive");
        assert_eq!(cfg.repo_engine, Some(Strategy::Hyper));
    }

    /// What the launcher writes is what the renderer reads: every key, each
    /// mode by its CLI name, and the sections.
    #[test]
    fn to_toml_round_trips() {
        let cfg = LaunchConfig::from_toml_str(
            r#"
            file_backgrounds = true
            file_bg_color = [0.1, 0.2, 0.3, 0.5]
            show_glyphs_px = 1.5
            text_detail_px = 9.0
            wrap_mode = "down"
            z_wrap_spacing = 0.25
            cluster_mode = "leader"
            greeking = false
            load_repo = "/abs/repo"
            focus_file = "alpha"
            layout_mode = "carrel"
            repo_engine = "direct"
            field_mode = "derived"
            present_mode = "mailbox"
            kimi_sessions_dir = ""
            repo_presets = ["."]
            frames = 3
            [glyph_scene]
            clear_color = [1.0, 0.0, 0.0, 1.0]
            "#,
        )
        .expect("parse failed");
        let text = cfg.to_toml_string();
        assert!(
            text.contains("field_mode = \"derived\"")
                && text.contains("present_mode = \"mailbox\""),
            "modes are written by CLI name: {text}"
        );
        assert_eq!(
            LaunchConfig::from_toml_str(&text).expect("re-parse failed"),
            cfg
        );
        let other = LaunchConfig {
            demo: Some(true),
            render_file: Some("/f.rs".into()),
            ..Default::default()
        };
        assert_eq!(
            LaunchConfig::from_toml_str(&other.to_toml_string()).expect("re-parse failed"),
            other
        );
    }

    /// The retired `color_mode` key (2026-10-11): `"flat"` still parses, to
    /// a config equal to one without the key, and is not written back;
    /// `"syntax"` is refused naming the retirement.
    #[test]
    fn retired_color_mode_key_parses_flat_and_refuses_syntax() {
        let cfg = LaunchConfig::from_toml_str("color_mode = \"flat\"\nwrap_mode = \"down\"\n")
            .expect("flat must parse");
        assert_eq!(
            cfg,
            LaunchConfig::from_toml_str("wrap_mode = \"down\"\n").unwrap()
        );
        assert!(
            !cfg.to_toml_string().contains("color_mode"),
            "the retired key is never written back"
        );
        let err = LaunchConfig::from_toml_str("color_mode = \"syntax\"\n").unwrap_err();
        assert!(
            err.contains("retired"),
            "the refusal must name the retirement: {err}"
        );
    }

    #[test]
    fn integer_literal_accepted_for_float_key() {
        let cfg = LaunchConfig::from_toml_str("show_glyphs_px = 2\n").expect("parse failed");
        assert_eq!(cfg.show_glyphs_px, Some(2.0));
    }

    /// C26 (2026-10-10) renamed `lod_min_px` and `greek_onset_px`; a file
    /// written before it still parses, into the new fields.
    #[test]
    fn old_lod_keys_are_aliases() {
        let cfg = LaunchConfig::from_toml_str("lod_min_px = 2\ngreek_onset_px = 12.0\n")
            .expect("parse failed");
        assert_eq!(cfg.show_glyphs_px, Some(2.0));
        assert_eq!(cfg.text_detail_px, Some(12.0));
    }

    #[test]
    fn test_expand_home_logic() {
        let p = Path::new("relative/path/file.txt");
        assert_eq!(expand_home(p), PathBuf::from("relative/path/file.txt"));

        if let Some(home) = home_dir() {
            let tilde_path = Path::new("~/sub/dir");
            assert_eq!(expand_home(tilde_path), home.join("sub/dir"));
            assert_eq!(expand_home(Path::new("~")), home);
        }
    }

    #[test]
    fn layered_wall_config_merges_user_under_launch_and_validates_knobs() {
        use wall_core::settings::KnobValue;

        let dir = std::env::temp_dir().join(format!("g3d-layered-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let user_path = dir.join("user-config.toml");
        let launch_path = dir.join("launch_config.toml");

        std::fs::write(
            &user_path,
            r#"
[wall]
namespace = "user-wall"
extra_namespaces = ["agents", "ops"]
agent_hosts = "peer-a"
agentTeams = false
paper_background = [0.1, 0.2, 0.3, 1.0]
border_focused_color = [0.2, 0.8, 0.5, 1.0]

[wall.knobs]
close_hold_ms = 250
snap = false

[agent_cards]
deck_window_limit = 42
"#,
        )
        .unwrap();

        std::fs::write(
            &launch_path,
            r#"
[wall]
extra_namespaces = ["work"]

[wall.knobs]
snap = true
"#,
        )
        .unwrap();

        let loaded = load_layered_from_paths(Some(&user_path), Some(&launch_path), true).unwrap();
        assert_eq!(loaded.runtime.namespace, "user-wall");
        assert_eq!(loaded.runtime.extra_namespaces, vec!["work"]);
        assert_eq!(loaded.runtime.agent_hosts.as_deref(), Some("peer-a"));
        assert_eq!(
            loaded.runtime.knobs.get("agentTeams"),
            Some(&KnobValue::Bool(false))
        );
        assert_eq!(
            loaded.runtime.knobs.get("closeHoldMs"),
            Some(&KnobValue::Number(250.0))
        );
        assert_eq!(
            loaded.runtime.knobs.get("snap"),
            Some(&KnobValue::Bool(true))
        );
        assert_eq!(
            loaded.runtime.knobs.get("background"),
            Some(&KnobValue::Text("#1a334d".into()))
        );
        assert_eq!(
            loaded.runtime.style.border_focused_color,
            [0.2, 0.8, 0.5, 1.0]
        );
        assert_eq!(loaded.settings.agent_cards.deck_window_limit, 42);
        assert_eq!(
            loaded.watch_paths,
            vec![user_path.clone(), launch_path.clone()]
        );

        // A retired knob in `[wall.knobs]` loads (dropped), not refused.
        let retired_path = dir.join("retired-knob.toml");
        std::fs::write(&retired_path, "[wall.knobs]\ngroupNestDepth = 3\n").unwrap();
        let loaded_retired = load_layered_from_paths(None, Some(&retired_path), true).unwrap();
        assert!(!loaded_retired.runtime.knobs.contains_key("groupNestDepth"));

        // Unknown knob in `[wall.knobs]` is rejected naming the key.
        let bad_path = dir.join("bad-knob.toml");
        std::fs::write(&bad_path, "[wall.knobs]\nbogus_setting = 1\n").unwrap();
        let err = load_layered_from_paths(None, Some(&bad_path), true).unwrap_err();
        assert!(err.contains("bogus_setting"), "{err}");

        // Explicit `extra_namespaces = []` disables the default `"agents"` namespace.
        let empty_extra = dir.join("empty-extra.toml");
        std::fs::write(&empty_extra, "[wall]\nextra_namespaces = []\n").unwrap();
        let loaded_empty = load_layered_from_paths(None, Some(&empty_extra), true).unwrap();
        assert!(loaded_empty.extra_namespaces_explicit);
        assert!(loaded_empty.runtime.extra_namespaces.is_empty());

        // Legacy top-level keys in lower-precedence user `config.toml` MUST NOT beat
        // `[wall]` / `[lod]` / `[agent_cards]` tables in higher-precedence `launch_config.toml`.
        let legacy_user = dir.join("legacy-user.toml");
        let section_launch = dir.join("section-launch.toml");
        std::fs::write(
            &legacy_user,
            r#"
wall_ns = "legacy-ns"
wall_extra_ns = ["ops"]
agent_hosts = "h1"
emoji_sheet = "/legacy/emoji.bin"
show_glyphs_px = 4.0
text_detail_px = 18.0
deck_window_limit = 5
desk_revision_limit = 6
max_file_stacks = 7
"#,
        )
        .unwrap();
        std::fs::write(
            &section_launch,
            r#"
[wall]
namespace = "proj-ns"
extra_namespaces = ["work"]
agent_hosts = "all"
emoji_sheet = "/proj/emoji.bin"

[lod]
show_glyphs_px = 1.5
text_detail_px = 9.0

[agent_cards]
deck_window_limit = 12
desk_revision_limit = 13
max_file_stacks = 14
"#,
        )
        .unwrap();
        let layered =
            load_layered_from_paths(Some(&legacy_user), Some(&section_launch), true).unwrap();
        assert_eq!(layered.runtime.namespace, "proj-ns");
        assert_eq!(layered.runtime.extra_namespaces, vec!["work"]);
        assert_eq!(layered.runtime.agent_hosts.as_deref(), Some("all"));
        assert_eq!(
            layered.runtime.emoji_sheet.as_deref(),
            Some("/proj/emoji.bin")
        );
        assert_eq!(layered.runtime.style.show_glyphs_px, 1.5);
        assert_eq!(layered.settings.lod.show_glyphs_px, 1.5);
        assert_eq!(layered.settings.lod.text_detail_px, 9.0);
        assert_eq!(layered.launch.show_glyphs_px, None);
        assert_eq!(layered.launch.text_detail_px, None);
        assert_eq!(layered.settings.agent_cards.deck_window_limit, 12);
        assert_eq!(layered.settings.agent_cards.desk_revision_limit, 13);
        assert_eq!(layered.settings.agent_cards.max_file_stacks, 14);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
