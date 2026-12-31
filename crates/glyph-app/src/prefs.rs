//! Per-app persistent preferences (`$XDG_CONFIG_HOME/glyph3d/apps/<app_id>.toml`) and XDG path
//! discovery.
//!
//! Each standalone application owns exclusively its own `<app_id>.toml` written atomically via a
//! `0o600` temporary file + rename. Desktop base truth (`stage.json`) is strictly read-only here
//! (owned exclusively by Stage).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};
use glyph_ui::ThemePreference;
use serde::{Deserialize, Serialize};

/// Environment variable overriding the read-only desktop theme config path (`stage.json`).
pub const DESKTOP_THEME_PATH_ENV: &str = "GLYPH_DESKTOP_THEME_PATH";

static SAVE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Per-application persistent settings stored at `$XDG_CONFIG_HOME/glyph3d/apps/<app_id>.toml`.
///
/// Deliberately omits `deny_unknown_fields` for forward compatibility across binary versions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppPrefs {
    /// Per-app theme preference relative to desktop base truth.
    #[serde(alias = "theme_preference")]
    pub theme_pref: ThemePreference,
    /// Whether registered background pollers pause automatically when the window loses focus.
    pub pause_when_unfocused: bool,
    /// Optional per-app font directory override (`~/` expanded).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_dir: Option<String>,
    /// Optional per-app font family override (e.g. `"monaspace-argon"`, `"cousine"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_family: Option<String>,
    /// Optional per-app font optical weight override (`200.0..=800.0`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_weight: Option<f32>,
}

impl Default for AppPrefs {
    fn default() -> Self {
        Self {
            theme_pref: ThemePreference::FollowDesktop,
            pause_when_unfocused: true,
            font_dir: None,
            font_family: None,
            font_weight: None,
        }
    }
}

impl AppPrefs {
    /// Construct defaults seeded with an app's compiled-in [`ThemePreference`] and pause setting.
    #[must_use]
    pub fn default_for(default_theme: ThemePreference, pause_when_unfocused: bool) -> Self {
        Self {
            theme_pref: default_theme,
            pause_when_unfocused,
            font_dir: None,
            font_family: None,
            font_weight: None,
        }
    }

    /// Expand leading `~/` on configured [`Self::font_dir`], if present and non-empty.
    #[must_use]
    pub fn resolved_font_dir(&self) -> Option<PathBuf> {
        let raw = self.font_dir.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        Some(expand_tilde(raw))
    }

    /// Trimmed non-empty [`Self::font_family`] override, if set.
    #[must_use]
    pub fn resolved_font_family(&self) -> Option<&str> {
        self.font_family
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Finite [`Self::font_weight`] override, if set.
    #[must_use]
    pub fn resolved_font_weight(&self) -> Option<f32> {
        self.font_weight.filter(|w| w.is_finite() && *w > 0.0)
    }
}

/// Expand leading `~` or `~/` using `$HOME`.
#[must_use]
pub fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                return PathBuf::from(home).join(rest);
            }
        }
    }
    if raw == "~" {
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                return PathBuf::from(home);
            }
        }
    }
    PathBuf::from(raw)
}

/// Resolve `$XDG_CONFIG_HOME` or `$HOME/.config`.
#[must_use]
pub fn xdg_config_home() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return Some(PathBuf::from(xdg));
        }
    }
    let home = std::env::var("HOME").ok()?;
    if home.trim().is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".config"))
}

/// Resolve `$XDG_DATA_HOME` or `$HOME/.local/share`.
#[must_use]
pub fn xdg_data_home() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.trim().is_empty() {
            return Some(PathBuf::from(xdg));
        }
    }
    let home = std::env::var("HOME").ok()?;
    if home.trim().is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".local").join("share"))
}

/// Sanitize `app_id` into a safe single filename stem (preventing path traversal).
#[must_use]
pub fn sanitize_app_id(app_id: &str) -> String {
    let mut out = String::with_capacity(app_id.len());
    for ch in app_id.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('.');
    if trimmed.is_empty() {
        "glyph-app".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Per-app config file path: `$XDG_CONFIG_HOME/glyph3d/apps/<app_id>.toml`.
#[must_use]
pub fn app_prefs_path(app_id: &str) -> Option<PathBuf> {
    let cfg = xdg_config_home()?;
    let stem = sanitize_app_id(app_id);
    Some(
        cfg.join("glyph3d")
            .join("apps")
            .join(format!("{stem}.toml")),
    )
}

/// Read-only path to the desktop base truth (`$XDG_CONFIG_HOME/glyph3d/stage.json`), overridable
/// via [`DESKTOP_THEME_PATH_ENV`] (`GLYPH_DESKTOP_THEME_PATH`).
#[must_use]
pub fn desktop_stage_config_path() -> Option<PathBuf> {
    if let Ok(override_path) = std::env::var(DESKTOP_THEME_PATH_ENV) {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            return Some(expand_tilde(trimmed));
        }
    }
    Some(xdg_config_home()?.join("glyph3d").join("stage.json"))
}

/// Load per-app preferences from `$XDG_CONFIG_HOME/glyph3d/apps/<app_id>.toml`, falling back to
/// defaults seeded with `default_theme` when missing or unreadable.
///
/// When an existing file fails to parse as valid TOML, logs a warning and preserves a one-time
/// `.toml.bak` backup copy before returning defaults so a later save never silently destroys the
/// unreadable file.
#[must_use]
pub fn load_app_prefs(app_id: &str, default_theme: ThemePreference) -> AppPrefs {
    let fallback = AppPrefs::default_for(default_theme, true);
    let Some(path) = app_prefs_path(app_id) else {
        return fallback;
    };
    load_app_prefs_or_backup(&path, fallback)
}

fn load_app_prefs_or_backup(path: &Path, fallback: AppPrefs) -> AppPrefs {
    if !path.exists() {
        return fallback;
    }
    match load_app_prefs_from(path) {
        Ok(prefs) => prefs,
        Err(err) => {
            let bak = backup_path_for(path);
            let backed_up = if !bak.exists() {
                std::fs::copy(path, &bak).is_ok()
            } else {
                false
            };
            if backed_up {
                log::warn!(
                    "glyph-app: failed to parse {} ({err}); backed up to {} and using defaults",
                    path.display(),
                    bak.display()
                );
                eprintln!(
                    "glyph-app: failed to parse {} ({err}); backed up to {} and using defaults",
                    path.display(),
                    bak.display()
                );
            } else {
                log::warn!(
                    "glyph-app: failed to parse {} ({err}); using defaults",
                    path.display()
                );
                eprintln!(
                    "glyph-app: failed to parse {} ({err}); using defaults",
                    path.display()
                );
            }
            fallback
        }
    }
}

fn backup_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".bak");
    PathBuf::from(os)
}

/// Load [`AppPrefs`] from an explicit TOML path.
///
/// # Errors
/// Returns an error if reading or parsing TOML fails.
pub fn load_app_prefs_from(path: &Path) -> Result<AppPrefs> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read app prefs from {}", path.display()))?;
    let prefs: AppPrefs = toml::from_str(&raw)
        .with_context(|| format!("failed to parse app prefs TOML at {}", path.display()))?;
    Ok(prefs)
}

/// Persist [`AppPrefs`] atomically (`0o600` tmp + rename) to
/// `$XDG_CONFIG_HOME/glyph3d/apps/<app_id>.toml`.
///
/// # Errors
/// Returns an error if the XDG config directory cannot be resolved or disk write/rename fails.
pub fn save_app_prefs(app_id: &str, prefs: &AppPrefs) -> Result<()> {
    let Some(path) = app_prefs_path(app_id) else {
        bail!("cannot resolve XDG_CONFIG_HOME or HOME for glyph-app prefs");
    };
    save_app_prefs_to(&path, prefs)
}

/// Persist [`AppPrefs`] atomically (`0o600` tmp + rename) to `path`.
///
/// # Errors
/// Returns an error if parent creation, TOML encoding, `0o600` temp file write, or atomic rename
/// fails.
pub fn save_app_prefs_to(path: &Path, prefs: &AppPrefs) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create prefs directory {}", parent.display()))?;

    let text = toml::to_string_pretty(prefs).context("failed to serialize app prefs as TOML")?;
    let seq = SAVE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let stem = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("app.toml");
    let tmp = parent.join(format!(".{stem}.tmp.{}.{seq}", std::process::id()));

    let write_res = write_private_tmp_file(&tmp, text.as_bytes());
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }

    std::fs::rename(&tmp, path).with_context(|| {
        let _ = std::fs::remove_file(&tmp);
        format!("failed to rename temp prefs into {}", path.display())
    })?;
    Ok(())
}

fn write_private_tmp_file(tmp: &Path, bytes: &[u8]) -> Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts
        .open(tmp)
        .with_context(|| format!("failed to create temp prefs file {}", tmp.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to set 0600 permissions on {}", tmp.display()))?;
    }

    file.write_all(bytes)
        .with_context(|| format!("failed to write temp prefs file {}", tmp.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to fsync temp prefs file {}", tmp.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use glyph_ui::{Color, ThemePatch};

    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let seq = SAVE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "glyph_app_prefs_{tag}_{}_{seq}",
            std::process::id()
        ))
    }

    #[test]
    fn sanitize_app_id_strips_traversal() {
        assert_eq!(sanitize_app_id("hello-app"), "hello-app");
        assert_eq!(sanitize_app_id("org.glyph.tool_1"), "org.glyph.tool_1");
        assert_eq!(sanitize_app_id("../evil/path"), "_evil_path");
        assert_eq!(sanitize_app_id("..."), "glyph-app");
        assert_eq!(sanitize_app_id("   "), "glyph-app");
    }

    #[test]
    fn atomic_save_roundtrips_and_sets_0600_mode() {
        let dir = temp_test_dir("roundtrip");
        let path = dir.join("hello-app.toml");
        let prefs = AppPrefs {
            theme_pref: ThemePreference::FollowWithPatch {
                patch: ThemePatch::accent(Color::rgb_hex(0x34d399, 1.0)),
            },
            pause_when_unfocused: false,
            font_dir: Some("~/fonts".to_owned()),
            font_family: Some("monaspace-argon".to_owned()),
            font_weight: Some(480.0),
        };

        save_app_prefs_to(&path, &prefs).expect("atomic save succeeds");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "prefs file must be private 0600");
        }

        let loaded = load_app_prefs_from(&path).expect("load back saved prefs");
        assert_eq!(loaded, prefs);

        // Forward-compatible unknown fields & integer font_weight + theme_preference alias.
        let legacy_toml = r#"
pause_when_unfocused = true
font_weight = 400
future_unknown_key = "ignored"

[theme_preference]
mode = "preset"
name = "tokyo_night"
"#;
        std::fs::write(&path, legacy_toml).unwrap();
        let parsed = load_app_prefs_from(&path).expect("parse forward-compatible TOML");
        assert_eq!(
            parsed.theme_pref,
            ThemePreference::Preset {
                name: "tokyo_night".to_owned(),
                patch: None,
            }
        );
        assert_eq!(parsed.font_weight, Some(400.0));
        assert!(parsed.pause_when_unfocused);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_toml_creates_one_time_backup_before_returning_defaults() {
        let dir = temp_test_dir("corrupt_bak");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("broken.toml");
        let bak = backup_path_for(&path);
        std::fs::write(&path, "theme_pref = [not valid toml").unwrap();

        let fallback = AppPrefs::default_for(ThemePreference::FollowDesktop, true);
        let loaded = load_app_prefs_or_backup(&path, fallback.clone());
        assert_eq!(loaded, fallback);
        assert!(
            bak.exists(),
            "corrupt config must be backed up to .toml.bak"
        );
        assert_eq!(
            std::fs::read_to_string(&bak).unwrap(),
            "theme_pref = [not valid toml"
        );

        // Subsequent parse errors must NOT clobber the original .toml.bak.
        std::fs::write(&path, "different broken content = {{").unwrap();
        let _ = load_app_prefs_or_backup(&path, fallback);
        assert_eq!(
            std::fs::read_to_string(&bak).unwrap(),
            "theme_pref = [not valid toml"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
