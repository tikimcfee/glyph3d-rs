//! Deterministic Markdown reference generators and fenced-block sync checker for
//! `docs/stage-guide.md`.
//!
//! Keeps the reference tables in `docs/stage-guide.md` (`stage-cli`, `stage-keybinds`,
//! `stage-settings`) locked to live Rust definitions (`Args::command()`, `KeybindAction::ALL`,
//! and `SETTINGS`) across both Linux and macOS.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::keybinds::KeybindAction;
use crate::live_config::StageLiveConfig;
use crate::settings::table::{Kind, Range, Setting, SETTINGS, WM_MOD_KEY};
use crate::StageModKey;

/// Escape pipe characters and collapse newlines so a string renders cleanly in a Markdown table cell.
#[must_use]
pub fn escape_md_cell(raw: &str) -> String {
    raw.replace('|', r"\|").replace(['\r', '\n'], " ")
}

fn format_compact_f32(v: f32) -> String {
    if !v.is_finite() {
        return "0".to_owned();
    }
    let rounded = (v * 100.0).round() / 100.0;
    if (rounded - rounded.round()).abs() < 1e-3 {
        format!("{}", rounded.round() as i64)
    } else if ((rounded * 10.0) - (rounded * 10.0).round()).abs() < 1e-3 {
        format!("{rounded:.1}")
    } else {
        format!("{rounded:.2}")
    }
}

fn format_float_range(r: Range) -> String {
    let min_prefix = if r.min_exclusive { ">" } else { "" };
    let min_s = format_compact_f32(r.min);
    let max_s = format_compact_f32(r.max);
    let unit = r.unit;
    let same_bounds =
        !r.min_exclusive && (r.min - r.edit_min).abs() < 1e-4 && (r.max - r.edit_max).abs() < 1e-4;
    if same_bounds {
        format!("`{min_s}..={max_s}{unit}`")
    } else {
        let lo = format_compact_f32(r.edit_min);
        let hi = format_compact_f32(r.edit_max);
        format!("`{min_prefix}{min_s}..={max_s}{unit}` (UI `{lo}..={hi}{unit}`)")
    }
}

fn format_setting_default_and_values(s: &Setting, defaults: &StageLiveConfig) -> (String, String) {
    match s.kind {
        Kind::Bool { get, .. } => {
            if s.key == "terminal.copy_on_select" {
                (
                    "`true` (`false` on macOS)".to_owned(),
                    "`true` / `false`".to_owned(),
                )
            } else {
                (
                    format!("`{}`", get(defaults)),
                    "`true` / `false`".to_owned(),
                )
            }
        }
        Kind::Color { get, .. } => (
            format!("`{}`", get(defaults).to_hex()),
            "`#RRGGBB` / `#RRGGBBAA`".to_owned(),
        ),
        Kind::Float { range, get, .. } => (
            format!("`{}{}`", format_compact_f32(get(defaults)), range.unit),
            format_float_range(range),
        ),
        Kind::Enum { choices, get, .. } => {
            if s.key == WM_MOD_KEY {
                // Keep output OS-independent across Linux (`Super`) and macOS (`Cmd`).
                (
                    "`Super`".to_owned(),
                    "`Super` (`Cmd` on macOS) / `Ctrl+Alt`".to_owned(),
                )
            } else {
                let default_label = choices[get(defaults)].label;
                let all_choices = choices
                    .iter()
                    .map(|c| format!("`{}`", escape_md_cell(c.label)))
                    .collect::<Vec<_>>()
                    .join(" / ");
                (format!("`{}`", escape_md_cell(default_label)), all_choices)
            }
        }
    }
}

/// Render the Markdown table for `<!-- BEGIN:stage-keybinds -->` directly from `KeybindAction::ALL`.
#[must_use]
pub fn render_stage_keybinds_table() -> String {
    let mut out = String::new();
    out.push_str("| Group | Action | Default | Alias | ID | Description |\n");
    out.push_str("|---|---|---|---|---|---|\n");
    for action in KeybindAction::ALL {
        let default_str = match action {
            KeybindAction::Copy => "`Ctrl+Shift+C` (`Cmd+C` on macOS)".to_owned(),
            KeybindAction::Paste => "`Ctrl+Shift+V` (`Cmd+V` on macOS)".to_owned(),
            KeybindAction::QuitStage => "— (`Cmd+Q` on macOS)".to_owned(),
            KeybindAction::HideStage => "— (`Cmd+H` on macOS)".to_owned(),
            _ => action
                .default_chord_for_os(StageModKey::Super, false)
                .map_or_else(|| "—".to_owned(), |c| format!("`{}`", c.format_canonical())),
        };
        let alias_str = match action {
            KeybindAction::FocusLeft => "`Super+H` (Linux)".to_owned(),
            _ => {
                let aliases: Vec<String> = action
                    .default_aliases_for_os(StageModKey::Super, false)
                    .into_iter()
                    .flatten()
                    .map(|c| format!("`{}`", c.format_canonical()))
                    .collect();
                if aliases.is_empty() {
                    "—".to_owned()
                } else {
                    aliases.join(", ")
                }
            }
        };
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | `{}` | {} |",
            escape_md_cell(action.group()),
            escape_md_cell(action.label()),
            default_str,
            alias_str,
            escape_md_cell(action.id()),
            escape_md_cell(action.description()),
        );
    }
    out
}

/// Render the Markdown table for `<!-- BEGIN:stage-settings -->` directly from `SETTINGS`.
#[must_use]
pub fn render_stage_settings_table() -> String {
    let defaults = StageLiveConfig::default();
    let mut out = String::new();
    out.push_str("| Tab | Key | Label | Default | Values / Range | Description |\n");
    out.push_str("|---|---|---|---|---|---|\n");
    for setting in SETTINGS {
        let (default_str, values_str) = format_setting_default_and_values(setting, &defaults);
        let _ = writeln!(
            out,
            "| {} | `{}` | {} | {} | {} | {} |",
            escape_md_cell(setting.tab.label()),
            escape_md_cell(setting.key),
            escape_md_cell(setting.label),
            default_str,
            values_str,
            escape_md_cell(setting.description),
        );
    }
    out
}

fn find_unique_marker(haystack: &str, marker: &str) -> Result<usize, String> {
    let mut matches = haystack.match_indices(marker);
    let Some((first, _)) = matches.next() else {
        return Err(format!("missing marker `{marker}`"));
    };
    if matches.next().is_some() {
        return Err(format!("duplicate marker `{marker}`"));
    }
    Ok(first)
}

fn locate_block(content: &str, marker: &str) -> Result<(usize, usize, String, String), String> {
    let begin = format!("<!-- BEGIN:{marker} -->");
    let end = format!("<!-- END:{marker} -->");
    let begin_idx = find_unique_marker(content, &begin)?;
    let end_idx = find_unique_marker(content, &end)?;
    if end_idx < begin_idx + begin.len() {
        return Err(format!("marker `{end}` appears before `{begin}`"));
    }
    Ok((begin_idx, end_idx + end.len(), begin, end))
}

fn first_diff_summary(actual: &str, expected: &str) -> String {
    let actual_lines: Vec<&str> = actual.lines().collect();
    let expected_lines: Vec<&str> = expected.lines().collect();
    let max_len = actual_lines.len().max(expected_lines.len());
    for i in 0..max_len {
        let a = actual_lines.get(i).copied();
        let e = expected_lines.get(i).copied();
        if a != e {
            return format!(
                "first difference at block line {}:\n  actual:   {:?}\n  expected: {:?}",
                i + 1,
                a.unwrap_or("<EOF>"),
                e.unwrap_or("<EOF>"),
            );
        }
    }
    "trailing whitespace difference".to_owned()
}

/// Check that the fenced `<!-- BEGIN:{marker} --> ... <!-- END:{marker} -->` block inside
/// `guide_path` matches `generated` verbatim.
///
/// When `UPDATE_STAGE_GUIDE=1` is set in the environment, updates the fenced block in place under
/// an exclusive file lock (safe for concurrent test binaries) instead of failing.
pub fn sync_guide_block(guide_path: &Path, marker: &str, generated: &str) -> Result<(), String> {
    let content = fs::read_to_string(guide_path)
        .map_err(|e| format!("failed to read {}: {e}", guide_path.display()))?;
    let (start, end_after, begin, end) =
        locate_block(&content, marker).map_err(|e| format!("{}: {e}", guide_path.display()))?;
    let expected = format!("{begin}\n{}\n{end}", generated.trim_end());
    let actual = &content[start..end_after];
    if actual == expected {
        return Ok(());
    }

    if std::env::var_os("UPDATE_STAGE_GUIDE").is_some_and(|v| v == "1") {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(guide_path)
            .map_err(|e| format!("failed to open {} for update: {e}", guide_path.display()))?;
        file.lock()
            .map_err(|e| format!("failed to lock {}: {e}", guide_path.display()))?;
        let mut latest = String::new();
        file.read_to_string(&mut latest)
            .map_err(|e| format!("failed to re-read {}: {e}", guide_path.display()))?;
        let (start, end_after, begin, end) =
            locate_block(&latest, marker).map_err(|e| format!("{}: {e}", guide_path.display()))?;
        let expected = format!("{begin}\n{}\n{end}", generated.trim_end());
        let mut updated = String::with_capacity(latest.len() + expected.len());
        updated.push_str(&latest[..start]);
        updated.push_str(&expected);
        updated.push_str(&latest[end_after..]);
        file.seek(SeekFrom::Start(0))
            .map_err(|e| format!("failed to seek {}: {e}", guide_path.display()))?;
        file.set_len(0)
            .map_err(|e| format!("failed to truncate {}: {e}", guide_path.display()))?;
        file.write_all(updated.as_bytes())
            .map_err(|e| format!("failed to write {}: {e}", guide_path.display()))?;
        file.flush()
            .map_err(|e| format!("failed to flush {}: {e}", guide_path.display()))?;
        return Ok(());
    }

    Err(format!(
        "{} block `<!-- BEGIN:{marker} -->` is out of sync with Rust definitions.\n{}\nRun: UPDATE_STAGE_GUIDE=1 cargo test -p glyph-host",
        guide_path.display(),
        first_diff_summary(actual, &expected),
    ))
}
