//! Shared wall runtime configuration model, path discovery, key normalization,
//! and pure live-reload diffing (`t120`).
//!
//! Kept in `wall-core` (with zero window, renderer, TOML, or socket dependencies)
//! so both the wgpu wall (`wall-app`) and the Makepad host (`t103`) share the exact
//! same precedence rules, knob normalization, extra-namespace resolution, and
//! live-vs-restart classification.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::{check_config, WallConfig, WALL_CONFIG_KEYS};
use crate::settings::{KnobInput, KnobValue};

/// Default primary `g3d-termd` namespace for the wall (`[wall] namespace`).
pub const DEFAULT_WALL_NAMESPACE: &str = "rs-wall";

/// Default extra `g3d-termd` namespace attached alongside [`DEFAULT_WALL_NAMESPACE`]
/// (`[wall] extra_namespaces`).
pub const DEFAULT_EXTRA_NAMESPACE: &str = "agents";

/// Standard per-user wall configuration file path (`config.toml`).
///
/// Mirrors [`crate::store::default_store_dir`]:
/// - When `$G3D_TERMD_DIR` is set and non-empty (tests and smoke probes), resolves
///   to `$G3D_TERMD_DIR/config.toml` so isolated runs never read a person's real
///   user configuration.
/// - On macOS: `$XDG_CONFIG_HOME/glyph3d/config.toml` when set and non-empty, else
///   `~/.config/glyph3d/config.toml` if that file already exists, else
///   `~/Library/Application Support/glyph3d/config.toml`.
/// - On Linux / other Unix: `${XDG_CONFIG_HOME:-~/.config}/glyph3d/config.toml`.
pub fn default_user_config_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("G3D_TERMD_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir).join("config.toml");
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(xdg).join("glyph3d/config.toml");
    }
    if cfg!(target_os = "macos") {
        let xdg_fallback = home.join(".config/glyph3d/config.toml");
        if xdg_fallback.is_file() {
            return xdg_fallback;
        }
        home.join("Library/Application Support/glyph3d/config.toml")
    } else {
        home.join(".config/glyph3d/config.toml")
    }
}

/// Default extra namespaces when none were explicitly configured: `["agents"]`,
/// unless the primary namespace is already `"agents"`.
pub fn default_extra_namespaces(primary_ns: &str) -> Vec<String> {
    if primary_ns == DEFAULT_EXTRA_NAMESPACE {
        Vec::new()
    } else {
        vec![DEFAULT_EXTRA_NAMESPACE.to_owned()]
    }
}

/// Normalize an explicit list of extra namespaces against `primary_ns`:
/// trims whitespace (including around `role=namespace`), collapses `role=role` onto `role`,
/// drops empty entries and `"none"` (case-insensitive), omits any entry targeting `primary_ns`
/// itself, and deduplicates while preserving order.
pub fn normalize_extra_namespaces(raw: &[String], primary_ns: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            continue;
        }
        let (role_name, target_ns) = match trimmed.split_once('=') {
            Some((role, ns)) if !role.trim().is_empty() && !ns.trim().is_empty() => {
                (role.trim(), ns.trim())
            }
            _ => (trimmed, trimmed),
        };
        if target_ns == primary_ns {
            continue;
        }
        let canonical = if role_name == target_ns {
            role_name.to_owned()
        } else {
            format!("{role_name}={target_ns}")
        };
        if !seen.insert(canonical.clone()) {
            continue;
        }
        out.push(canonical);
    }
    out
}

/// Resolve an optional extra-namespace override (`None` = use [`default_extra_namespaces`];
/// `Some(&[])` or `Some(&["none"])` = explicitly disabled).
pub fn resolve_extra_namespaces(raw: Option<&[String]>, primary_ns: &str) -> Vec<String> {
    match raw {
        None => default_extra_namespaces(primary_ns),
        Some(list) => normalize_extra_namespaces(list, primary_ns),
    }
}

/// Normalize a knob key from either camelCase (`"agentTeams"`) or snake_case
/// (`"agent_teams"`) onto the canonical key in [`WALL_CONFIG_KEYS`].
pub fn canonical_knob_key(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    if let Some(&exact) = WALL_CONFIG_KEYS.iter().find(|&&k| k == trimmed) {
        return Some(exact);
    }
    let lowered: String = trimmed
        .chars()
        .filter(|&c| c != '_' && c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    WALL_CONFIG_KEYS.iter().copied().find(|&k| {
        k.len() == lowered.len()
            && k.bytes()
                .zip(lowered.bytes())
                .all(|(a, b)| a.to_ascii_lowercase() == b)
    })
}

/// Convert an sRGB `[r, g, b, _a]` float tuple (`0.0..=1.0`) from `config/defaults.toml`
/// into a canonical lowercase `"#rrggbb"` colour string for [`WallConfig`].
pub fn rgba_f32_to_hex(rgba: [f32; 4]) -> String {
    let byte = |v: f32| -> u8 { (v.clamp(0.0, 1.0) * 255.0).round() as u8 };
    format!(
        "#{:02x}{:02x}{:02x}",
        byte(rgba[0]),
        byte(rgba[1]),
        byte(rgba[2])
    )
}

/// Validate one `(key, json_value)` entry from a config file against [`check_config`],
/// accepting either camelCase or snake_case key spellings.
pub fn parse_config_knob(
    raw_key: &str,
    value: &serde_json::Value,
) -> Result<(&'static str, KnobValue), String> {
    let key = canonical_knob_key(raw_key).ok_or_else(|| {
        format!(
            "unknown wall knob '{raw_key}' (expected a key from WallConfig such as agentTeams, groupNestDepth, background, ...)"
        )
    })?;
    let input = json_value_to_knob_input(value)?;
    let checked = check_config(key, input)?;
    Ok((key, checked))
}

fn json_value_to_knob_input(value: &serde_json::Value) -> Result<KnobInput, String> {
    match value {
        serde_json::Value::Bool(b) => Ok(KnobInput::Bool(*b)),
        serde_json::Value::Number(n) => n
            .as_f64()
            .map(KnobInput::Number)
            .ok_or_else(|| format!("numeric value '{n}' is not representable as f64")),
        serde_json::Value::String(s) => Ok(KnobInput::Text(s.clone())),
        other => Err(format!("expected bool, number, or string, got {other}")),
    }
}

/// Apply a set of validated config-file knob overrides onto `base` (building the wall's
/// `born_config` before per-namespace `WallStore` overrides are layered on top).
pub fn apply_knobs_to_wall_config(base: &mut WallConfig, knobs: &BTreeMap<String, KnobValue>) {
    for (key, val) in knobs {
        let _ = base.set(key, knob_value_to_input(val));
    }
}

/// Convert a validated [`KnobValue`] back into a [`KnobInput`] for [`WallConfig::set`].
pub fn knob_value_to_input(val: &KnobValue) -> KnobInput {
    match val {
        KnobValue::Bool(b) => KnobInput::Bool(*b),
        KnobValue::Number(n) => KnobInput::Number(*n),
        KnobValue::Text(s) => KnobInput::Text(s.clone()),
    }
}

/// Renderer visual style fields from `[wall]` and `[lod]` in `config/defaults.toml`
/// that live outside [`WallConfig`] and can hot-apply to any renderer (`wall-render`
/// or Makepad) without a restart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WallStyleConfig {
    pub clear_color: [f32; 4],
    pub border_width_px: f32,
    pub border_focused_scale: f32,
    pub border_focused_color: [f32; 4],
    pub border_unfocused_color: [f32; 4],
    pub cursor_color: [f32; 4],
    pub cursor_fill_opacity: f32,
    pub cursor_border_px: f32,
    pub underline_y: f32,
    pub strike_y: f32,
    pub line_thickness: f32,
    pub show_glyphs_px: f32,
    pub far_backdrop_gain: f32,
}

impl Default for WallStyleConfig {
    fn default() -> Self {
        Self {
            clear_color: [0.055, 0.063, 0.086, 1.0],
            border_width_px: 1.5,
            border_focused_scale: 1.6,
            border_focused_color: [0.431, 0.906, 0.627, 1.0],
            border_unfocused_color: [0.24, 0.28, 0.36, 0.85],
            cursor_color: [0.431, 0.906, 0.627, 1.0],
            cursor_fill_opacity: 1.0,
            cursor_border_px: 1.5,
            underline_y: 0.12,
            strike_y: 0.42,
            line_thickness: 0.05,
            show_glyphs_px: 1.0,
            far_backdrop_gain: 0.7,
        }
    }
}

/// Unified, format-agnostic runtime configuration snapshot for a running wall.
///
/// Built from `config/defaults.toml` + user `config.toml` + `launch_config.toml`
/// (in that precedence order), before one-run CLI overrides.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WallRuntimeConfig {
    /// Primary `g3d-termd` namespace (restart required).
    pub namespace: String,
    /// Extra `g3d-termd` namespaces attached alongside `namespace` (live-applied).
    pub extra_namespaces: Vec<String>,
    /// Fleet host filter string: `None` / `Some("all")` = all hosts, `Some("")` = local
    /// host only, `Some("h1,h2")` = named peers + local host (live-applied).
    pub agent_hosts: Option<String>,
    /// Optional custom colour-emoji sheet path (restart required).
    pub emoji_sheet: Option<String>,
    /// Optional `agent` binary override (restart required).
    pub agent_binary: Option<String>,
    /// Optional harness transcript directory overrides (restart required).
    pub claude_projects_dir: Option<String>,
    pub agy_brain_dir: Option<String>,
    pub kimi_sessions_dir: Option<String>,
    /// Optional windowed presentation mode override (restart required).
    pub present_mode: Option<String>,
    /// Explicitly configured [`WallConfig`] knob overrides (canonical camelCase keys,
    /// already validated; live-applied).
    pub knobs: BTreeMap<String, KnobValue>,
    /// Renderer visual style fields (colours, borders, cursor, LOD; live-applied).
    pub style: WallStyleConfig,
}

impl Default for WallRuntimeConfig {
    fn default() -> Self {
        Self {
            namespace: DEFAULT_WALL_NAMESPACE.to_owned(),
            extra_namespaces: default_extra_namespaces(DEFAULT_WALL_NAMESPACE),
            agent_hosts: None,
            emoji_sheet: None,
            agent_binary: None,
            claude_projects_dir: None,
            agy_brain_dir: None,
            kimi_sessions_dir: None,
            present_mode: None,
            knobs: BTreeMap::new(),
            style: WallStyleConfig::default(),
        }
    }
}

/// Records which user settings were explicitly overridden via CLI flags for this one run,
/// so live config-file reloads never clobber a one-run CLI override.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WallCliOverrides {
    pub namespace: bool,
    pub extra_namespaces: bool,
    pub emoji_sheet: bool,
    pub show_glyphs_px: bool,
}

/// Pure diff between two [`WallRuntimeConfig`] snapshots, split into live-applicable
/// runtime actions and restart-required setting names.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WallConfigDelta {
    /// `WallConfig` knobs added or changed by the config edit (apply immediately).
    pub knobs_set: Vec<(String, KnobValue)>,
    /// `WallConfig` knobs removed from the config file (revert base default).
    pub knobs_removed: Vec<String>,
    /// Extra namespaces newly added (attach at runtime).
    pub extra_namespaces_attach: Vec<String>,
    /// Extra namespaces removed (detach at runtime without killing their PTYs).
    pub extra_namespaces_detach: Vec<String>,
    /// New `agent_hosts` filter value when changed.
    pub agent_hosts_changed: Option<Option<String>>,
    /// `true` when any [`WallStyleConfig`] field (colours, borders, cursor, LOD) changed.
    pub style_changed: bool,
    /// Setting names that changed on disk but require a restart to take effect.
    pub restart_required: Vec<&'static str>,
}

impl WallConfigDelta {
    /// `true` if nothing changed (neither live nor restart-required).
    pub fn is_empty(&self) -> bool {
        !self.has_live_changes() && self.restart_required.is_empty()
    }

    /// `true` if any live-applicable setting changed.
    pub fn has_live_changes(&self) -> bool {
        !self.knobs_set.is_empty()
            || !self.knobs_removed.is_empty()
            || !self.extra_namespaces_attach.is_empty()
            || !self.extra_namespaces_detach.is_empty()
            || self.agent_hosts_changed.is_some()
            || self.style_changed
    }

    /// Short human-readable summary suitable for logs and wall status notices.
    pub fn summary(&self) -> String {
        let mut live_parts: Vec<String> = Vec::new();
        if !self.extra_namespaces_attach.is_empty() {
            live_parts.push(format!(
                "attached ns {}",
                self.extra_namespaces_attach.join(", ")
            ));
        }
        if !self.extra_namespaces_detach.is_empty() {
            live_parts.push(format!(
                "detached ns {}",
                self.extra_namespaces_detach.join(", ")
            ));
        }
        if self.agent_hosts_changed.is_some() {
            live_parts.push("agent_hosts".to_owned());
        }
        if !self.knobs_set.is_empty() || !self.knobs_removed.is_empty() {
            let n = self.knobs_set.len() + self.knobs_removed.len();
            live_parts.push(if n == 1 {
                self.knobs_set
                    .first()
                    .map(|(k, _)| k.clone())
                    .or_else(|| self.knobs_removed.first().cloned())
                    .unwrap_or_else(|| "1 knob".to_owned())
            } else {
                format!("{n} knobs")
            });
        }
        if self.style_changed {
            live_parts.push("colours/style".to_owned());
        }

        match (live_parts.is_empty(), self.restart_required.is_empty()) {
            (true, true) => String::new(),
            (false, true) => format!("config reloaded ({})", live_parts.join("; ")),
            (true, false) => format!(
                "config change needs restart: {}",
                self.restart_required.join(", ")
            ),
            (false, false) => format!(
                "config reloaded ({}); restart needed for: {}",
                live_parts.join("; "),
                self.restart_required.join(", ")
            ),
        }
    }
}

/// Normalize `agent_hosts` so `None` and `Some("all")` compare equal (both mean all hosts).
fn normalized_agent_hosts(raw: Option<&str>) -> Option<String> {
    match raw.map(str::trim) {
        None => None,
        Some(s) if s.eq_ignore_ascii_case("all") => None,
        Some(s) => Some(s.to_owned()),
    }
}

/// Compute the pure live-reload delta between `prev` and `next`, respecting `cli` one-run
/// overrides and classifying restart-required fields separately from live fields.
pub fn diff_live_config(
    prev: &WallRuntimeConfig,
    next: &WallRuntimeConfig,
    cli: &WallCliOverrides,
) -> WallConfigDelta {
    let mut delta = WallConfigDelta::default();

    // Live: WallConfig knobs.
    for (k, next_v) in &next.knobs {
        if prev.knobs.get(k) != Some(next_v) {
            delta.knobs_set.push((k.clone(), next_v.clone()));
        }
    }
    for k in prev.knobs.keys() {
        if !next.knobs.contains_key(k) {
            delta.knobs_removed.push(k.clone());
        }
    }

    // Live: extra namespaces (skipped if overridden on CLI for this run).
    if !cli.extra_namespaces {
        let prev_set: BTreeSet<&str> = prev.extra_namespaces.iter().map(String::as_str).collect();
        let next_set: BTreeSet<&str> = next.extra_namespaces.iter().map(String::as_str).collect();
        for ns in &next.extra_namespaces {
            if !prev_set.contains(ns.as_str()) {
                delta.extra_namespaces_attach.push(ns.clone());
            }
        }
        for ns in &prev.extra_namespaces {
            if !next_set.contains(ns.as_str()) {
                delta.extra_namespaces_detach.push(ns.clone());
            }
        }
    }

    // Live: agent_hosts filter.
    let prev_hosts = normalized_agent_hosts(prev.agent_hosts.as_deref());
    let next_hosts = normalized_agent_hosts(next.agent_hosts.as_deref());
    if prev_hosts != next_hosts {
        delta.agent_hosts_changed = Some(next_hosts);
    }

    // Live: renderer style (colours, borders, cursor, LOD). Respect `--show-glyphs-px` CLI pin.
    let mut next_style = next.style.clone();
    if cli.show_glyphs_px {
        next_style.show_glyphs_px = prev.style.show_glyphs_px;
    }
    if prev.style != next_style {
        delta.style_changed = true;
    }

    // Restart-required settings.
    if !cli.namespace && prev.namespace != next.namespace {
        delta.restart_required.push("namespace");
    }
    if !cli.emoji_sheet && prev.emoji_sheet != next.emoji_sheet {
        delta.restart_required.push("emoji_sheet");
    }
    if prev.agent_binary != next.agent_binary {
        delta.restart_required.push("agent_binary");
    }
    if prev.claude_projects_dir != next.claude_projects_dir {
        delta.restart_required.push("claude_projects_dir");
    }
    if prev.agy_brain_dir != next.agy_brain_dir {
        delta.restart_required.push("agy_brain_dir");
    }
    if prev.kimi_sessions_dir != next.kimi_sessions_dir {
        delta.restart_required.push("kimi_sessions_dir");
    }
    if prev.present_mode != next.present_mode {
        delta.restart_required.push("present_mode");
    }

    delta
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_knob_key_accepts_every_camel_and_snake_case_name() {
        for &key in WALL_CONFIG_KEYS {
            assert_eq!(canonical_knob_key(key), Some(key));
            let mut snake = String::new();
            for (i, ch) in key.chars().enumerate() {
                if ch.is_ascii_uppercase() && i > 0 {
                    snake.push('_');
                }
                snake.push(ch.to_ascii_lowercase());
            }
            assert_eq!(
                canonical_knob_key(&snake),
                Some(key),
                "snake_case {snake:?} must map to {key:?}"
            );
        }
        assert_eq!(canonical_knob_key("notARealKnob"), None);
    }

    #[test]
    fn resolve_extra_namespaces_handles_default_none_dedup_and_primary() {
        assert_eq!(resolve_extra_namespaces(None, "rs-wall"), vec!["agents"]);
        assert!(resolve_extra_namespaces(None, "agents").is_empty());
        assert!(resolve_extra_namespaces(Some(&["none".to_owned()]), "rs-wall").is_empty());
        assert!(resolve_extra_namespaces(Some(&[]), "rs-wall").is_empty());
        assert_eq!(
            resolve_extra_namespaces(
                Some(&[
                    " agents ".to_owned(),
                    "work".to_owned(),
                    "rs-wall".to_owned(),
                    "agents".to_owned(),
                    "NONE".to_owned(),
                    " agents = agents-dev ".to_owned(),
                    "dup=dup".to_owned(),
                    "other=rs-wall".to_owned(),
                ]),
                "rs-wall",
            ),
            vec!["agents", "work", "agents=agents-dev", "dup"]
        );
    }

    #[test]
    fn rgba_f32_to_hex_matches_defaults_toml_paper_colours() {
        assert_eq!(rgba_f32_to_hex([0.02745, 0.03137, 0.04314, 1.0]), "#07080b");
        assert_eq!(rgba_f32_to_hex([0.05882, 0.07059, 0.09804, 1.0]), "#0f1219");
        assert_eq!(rgba_f32_to_hex([0.09412, 0.10980, 0.14902, 1.0]), "#181c26");
    }

    #[test]
    fn parse_config_knob_validates_and_normalizes() {
        assert_eq!(
            parse_config_knob("agent_teams", &serde_json::json!(false)).unwrap(),
            ("agentTeams", KnobValue::Bool(false))
        );
        assert_eq!(
            parse_config_knob("group_nest_depth", &serde_json::json!(5)).unwrap(),
            ("groupNestDepth", KnobValue::Number(5.0))
        );
        assert_eq!(
            parse_config_knob("background", &serde_json::json!("#112233")).unwrap(),
            ("background", KnobValue::Text("#112233".into()))
        );
        let err = parse_config_knob("groupNestDepth", &serde_json::json!(0)).unwrap_err();
        assert!(err.contains("groupNestDepth"), "{err}");
        let err = parse_config_knob("made_up_knob", &serde_json::json!(1)).unwrap_err();
        assert!(err.contains("made_up_knob"), "{err}");
    }

    #[test]
    fn diff_live_config_splits_live_cli_overrides_and_restart_fields() {
        let mut prev = WallRuntimeConfig::default();
        prev.knobs
            .insert("background".into(), KnobValue::Text("#07080b".into()));

        let mut next = prev.clone();
        next.extra_namespaces = vec!["work".into()]; // detached "agents", attached "work"
        next.agent_hosts = Some("peer-a".into());
        next.knobs.remove("background");
        next.knobs
            .insert("agentTeams".into(), KnobValue::Bool(false));
        next.knobs
            .insert("groupNestDepth".into(), KnobValue::Number(5.0));
        next.style.border_focused_color = [0.2, 0.7, 1.0, 1.0];
        next.namespace = "other-ns".into();
        next.agent_binary = Some("/opt/agent".into());

        // Without CLI overrides: every live change + restart field is surfaced.
        let delta = diff_live_config(&prev, &next, &WallCliOverrides::default());
        assert_eq!(delta.extra_namespaces_attach, vec!["work"]);
        assert_eq!(delta.extra_namespaces_detach, vec!["agents"]);
        assert_eq!(delta.agent_hosts_changed, Some(Some("peer-a".into())));
        assert_eq!(
            delta.knobs_set,
            vec![
                ("agentTeams".into(), KnobValue::Bool(false)),
                ("groupNestDepth".into(), KnobValue::Number(5.0)),
            ]
        );
        assert_eq!(delta.knobs_removed, vec!["background"]);
        assert!(delta.style_changed);
        assert_eq!(delta.restart_required, vec!["namespace", "agent_binary"]);
        assert!(delta
            .summary()
            .contains("restart needed for: namespace, agent_binary"));

        // With CLI overrides on `namespace`, `extra_namespaces`, and `show_glyphs_px`:
        // neither is touched, and a show_glyphs_px-only edit does not trigger style_changed.
        let pinned = diff_live_config(
            &prev,
            &next,
            &WallCliOverrides {
                namespace: true,
                extra_namespaces: true,
                emoji_sheet: false,
                show_glyphs_px: true,
            },
        );
        assert!(pinned.extra_namespaces_attach.is_empty());
        assert!(pinned.extra_namespaces_detach.is_empty());
        assert_eq!(pinned.restart_required, vec!["agent_binary"]);

        let mut lod_only = prev.clone();
        lod_only.style.show_glyphs_px = 4.5;
        let lod_pinned = diff_live_config(
            &prev,
            &lod_only,
            &WallCliOverrides {
                show_glyphs_px: true,
                ..WallCliOverrides::default()
            },
        );
        assert!(lod_pinned.is_empty());
    }

    #[test]
    fn wall_apply_live_config_delta_updates_born_clears_shadowed_store_and_reforms_teams() {
        use crate::bus::{AgentRecord, AgentsSnapshot};
        use crate::model::{MemoryStorage, WallEffect};
        use crate::store::WallStore;
        use crate::wall::{TerminalAppeared, Wall, WallOptions};

        // 1. Boot with config-file defaults in `born_config`, and a stored per-namespace override
        //    on `background` that initially wins at boot.
        let mem = MemoryStorage::new();
        {
            let mut store = WallStore::with_storage(Box::new(mem.clone()), "cfg-test");
            store.set_config("background", serde_json::json!("#111111"));
        }

        let mut initial = WallRuntimeConfig::default();
        initial
            .knobs
            .insert("background".into(), KnobValue::Text("#222222".into()));
        initial
            .knobs
            .insert("agentTeams".into(), KnobValue::Bool(false));
        initial
            .knobs
            .insert("groupNestDepth".into(), KnobValue::Number(2.0));

        let mut born = WallConfig::default();
        apply_knobs_to_wall_config(&mut born, &initial.knobs);

        let mut wall = Wall::new(
            WallStore::with_storage(Box::new(mem), "cfg-test"),
            WallOptions {
                born_config: born,
                ..WallOptions::default()
            },
        );
        // At boot, stored override wins for `background`, while config-file defaults govern the rest.
        assert_eq!(wall.model().config().background, "#111111");
        assert_eq!(wall.model().born_config().background, "#222222");
        assert!(!wall.model().config().agent_teams);
        assert_eq!(wall.model().config().group_nest_depth, 2.0);

        // Mount a parent + child agent so turning `agentTeams` on live forms a team immediately.
        let lead = AgentRecord {
            name: "lead".into(),
            host: Some("h1".into()),
            live: true,
            ..AgentRecord::default()
        };
        let child = AgentRecord {
            name: "lead-w1".into(),
            host: Some("h1".into()),
            parent: "lead".into(),
            live: true,
            ..AgentRecord::default()
        };
        let snap = AgentsSnapshot {
            host: Some("h1".into()),
            agents: vec![lead, child],
            ..AgentsSnapshot::default()
        };
        wall.set_bus_snapshot(Some(snap), "");
        wall.terminal_appeared(TerminalAppeared::new("gx-lead", 80, 24));
        wall.terminal_appeared(TerminalAppeared::new("gx-lead-w1", 80, 24));
        wall.drain_effects();
        assert!(
            wall.model().store().group_of("gx-lead").is_none(),
            "agentTeams=false must not group agents"
        );

        // 2. Live config edit: flip `agentTeams` -> true, `groupNestDepth` -> 4, `background` -> "#334455".
        let mut next = initial.clone();
        next.knobs
            .insert("agentTeams".into(), KnobValue::Bool(true));
        next.knobs
            .insert("groupNestDepth".into(), KnobValue::Number(4.0));
        next.knobs
            .insert("background".into(), KnobValue::Text("#334455".into()));
        let delta = diff_live_config(&initial, &next, &WallCliOverrides::default());
        let changed = wall.apply_live_config_delta(&delta);
        assert_eq!(changed.len(), 3);
        assert_eq!(wall.model().config().background, "#334455");
        assert_eq!(wall.model().born_config().background, "#334455");
        assert!(
            !wall.model().store().config().contains_key("background"),
            "live file edit must clear older stored override for edited key"
        );
        assert!(wall.model().config().agent_teams);
        assert_eq!(wall.model().config().group_nest_depth, 4.0);
        assert!(
            wall.model().store().group_of("gx-lead").is_some(),
            "enabling agentTeams live must form teams immediately"
        );
        assert_eq!(
            wall.model().store().group_of("gx-lead"),
            wall.model().store().group_of("gx-lead-w1")
        );
        let effects = wall.drain_effects();
        assert!(effects.iter().any(|e| matches!(
            e,
            WallEffect::ConfigKnobChanged { key, value }
                if key == "background" && *value == KnobValue::Text("#334455".into())
        )));

        // 3. Dial `background` via `wall.config`, then reset to default -> restores live `born_config` ("#334455").
        assert!(wall
            .run("wall.config background #abcdef")
            .text
            .starts_with("OK"));
        assert_eq!(wall.model().config().background, "#abcdef");
        assert!(wall
            .run("wall.config background default")
            .text
            .starts_with("OK"));
        assert_eq!(wall.model().config().background, "#334455");

        // 4. Remove `background` from config file -> reverts to WallConfig::default().
        let mut removed = next.clone();
        removed.knobs.remove("background");
        let delta_rm = diff_live_config(&next, &removed, &WallCliOverrides::default());
        let changed_rm = wall.apply_live_config_delta(&delta_rm);
        assert_eq!(changed_rm, vec!["background"]);
        assert_eq!(
            wall.model().config().background,
            WallConfig::default().background
        );
    }
}
