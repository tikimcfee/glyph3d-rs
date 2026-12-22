//! Guard tracked text files against private host names, accounts, and non-generic home paths.
//!
//! Lives in `glyph` so that `glyph3d-rs` stays standalone (no `agent` dependency). Its output and
//! exit codes are a contract, tested by `glyph/tests/private_names.rs`:
//!   - Never print matched private strings (only `<rel>:<line> (<kind>)` on stderr).
//!   - Exit `0` when clean or when the optional default `~/.config/push-scan/patterns.txt` is absent.
//!   - Exit `1` on any hit.
//!   - Exit `2` on invalid arguments, missing explicit `--patterns`/`$PUSH_SCAN_PATTERNS`, empty/bad
//!     regex patterns, git error, or 0 tracked files scanned.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use regex::{Regex, RegexBuilder, RegexSet, RegexSetBuilder};

use crate::paths::root as repo_root;

enum PatternSource {
    Active(PathBuf),
    SkipDefault(PathBuf),
}

fn resolve_pattern_source(explicit: Option<&Path>) -> Result<PatternSource, String> {
    if let Some(path) = explicit {
        if !path.is_file() {
            return Err(format!(
                "check-private-names: error: patterns file not found: {}",
                path.display()
            ));
        }
        return Ok(PatternSource::Active(path.to_path_buf()));
    }
    if let Some(env_val) = std::env::var_os("PUSH_SCAN_PATTERNS").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(env_val);
        if !path.is_file() {
            return Err(format!(
                "check-private-names: error: PUSH_SCAN_PATTERNS file not found: {}",
                path.display()
            ));
        }
        return Ok(PatternSource::Active(path));
    }
    let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) else {
        return Ok(PatternSource::SkipDefault(PathBuf::from(
            "~/.config/push-scan/patterns.txt",
        )));
    };
    let default_path = PathBuf::from(home).join(".config/push-scan/patterns.txt");
    if !default_path.is_file() {
        return Ok(PatternSource::SkipDefault(default_path));
    }
    Ok(PatternSource::Active(default_path))
}

fn load_patterns(path: &Path) -> Result<RegexSet, String> {
    let raw = fs::read_to_string(path).map_err(|e| {
        format!(
            "check-private-names: error: cannot read {}: {e}",
            path.display()
        )
    })?;
    let mut patterns = Vec::new();
    for line in raw.lines() {
        let trimmed_end = line.trim_end_matches(|c: char| c.is_whitespace());
        let trimmed = trimmed_end.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        patterns.push(trimmed_end.to_string());
    }
    if patterns.is_empty() {
        return Err(format!(
            "check-private-names: error: no active patterns in {}",
            path.display()
        ));
    }
    match RegexSetBuilder::new(&patterns)
        .case_insensitive(true)
        .build()
    {
        Ok(set) => Ok(set),
        Err(err) => {
            // Report the failing line number without echoing raw private pattern text.
            let mut bad_line = None;
            for (idx, line) in raw.lines().enumerate() {
                let trimmed_end = line.trim_end_matches(|c: char| c.is_whitespace());
                let trimmed = trimmed_end.trim_start();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if RegexBuilder::new(trimmed_end)
                    .case_insensitive(true)
                    .build()
                    .is_err()
                {
                    bad_line = Some(idx + 1);
                    break;
                }
            }
            match bad_line {
                Some(line_no) => Err(format!(
                    "check-private-names: error: invalid regex at line {line_no} of {}",
                    path.display()
                )),
                None => Err(format!(
                    "check-private-names: error: invalid regex set in {} ({})",
                    path.display(),
                    match err {
                        regex::Error::CompiledTooBig(_) => "compiled regex too large",
                        _ => "syntax error",
                    }
                )),
            }
        }
    }
}

fn is_excluded_rel(rel: &str) -> bool {
    rel.starts_with("out/") || rel.starts_with("research/") || rel == "pixi.toml"
}

enum TrackedEntry {
    File(String),
    Symlink(String),
}

fn tracked_files(root: &Path) -> Result<Vec<TrackedEntry>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .map_err(|e| format!("check-private-names: error: git ls-files failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "check-private-names: error: git ls-files failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let mut files = Vec::new();
    for raw in out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let rel = String::from_utf8_lossy(raw).into_owned();
        if is_excluded_rel(&rel) {
            continue;
        }
        match fs::symlink_metadata(root.join(&rel)) {
            Ok(meta) if meta.file_type().is_symlink() => files.push(TrackedEntry::Symlink(rel)),
            Ok(meta) if meta.file_type().is_file() => files.push(TrackedEntry::File(rel)),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "check-private-names: error: cannot stat {rel}: {e}"
                ));
            }
        }
    }
    Ok(files)
}

fn scan_file(
    rel: &str,
    bytes: &[u8],
    home_rx: &Regex,
    priv_rx: &RegexSet,
    hits: &mut BTreeSet<String>,
) {
    // Match `grep -I` binary file skipping.
    if bytes.contains(&0) {
        return;
    }
    let trimmed_bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    for (idx, raw_line) in trimmed_bytes.split(|&b| b == b'\n').enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let text = String::from_utf8_lossy(line);
        for m in home_rx.find_iter(&text) {
            if !m.as_str().eq_ignore_ascii_case("/home/user") {
                hits.insert(format!("{rel}:{line_no} (non-generic home path)"));
            }
        }
        if priv_rx.is_match(&text) {
            hits.insert(format!("{rel}:{line_no} (private pattern)"));
        }
    }
}

pub(crate) fn run_private_names(root: Option<PathBuf>, patterns: Option<PathBuf>) -> ExitCode {
    run_private_names_checked(root, patterns, false)
}

pub(crate) fn run_private_names_checked(
    root: Option<PathBuf>,
    patterns: Option<PathBuf>,
    require_patterns: bool,
) -> ExitCode {
    let root = root.unwrap_or_else(repo_root);
    let patterns_path = match resolve_pattern_source(patterns.as_deref()) {
        Ok(PatternSource::Active(p)) => p,
        Ok(PatternSource::SkipDefault(p)) if require_patterns => {
            eprintln!(
                "check-private-names: error: required patterns file not found at {}; set PUSH_SCAN_PATTERNS",
                p.display()
            );
            return ExitCode::from(2);
        }
        Ok(PatternSource::SkipDefault(p)) => {
            println!(
                "check-private-names: skipped (no patterns file at {}; set PUSH_SCAN_PATTERNS to enable)",
                p.display()
            );
            return ExitCode::SUCCESS;
        }
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };

    let priv_rx = match load_patterns(&patterns_path) {
        Ok(rx) => rx,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    let home_rx = match RegexBuilder::new(concat!("/(home|", "users)/[A-Za-z0-9._-]+"))
        .case_insensitive(true)
        .build()
    {
        Ok(rx) => rx,
        Err(e) => {
            eprintln!("check-private-names: error: built-in regex failed: {e}");
            return ExitCode::from(2);
        }
    };

    let files = match tracked_files(&root) {
        Ok(f) => f,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    if files.is_empty() {
        eprintln!(
            "check-private-names: error: scanned 0 tracked files under {}",
            root.display()
        );
        return ExitCode::from(2);
    }

    let mut hits = BTreeSet::new();
    for entry in &files {
        match entry {
            TrackedEntry::File(rel) => {
                let bytes = match fs::read(root.join(rel)) {
                    Ok(b) => b,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        eprintln!("check-private-names: error: cannot read {rel}: {e}");
                        return ExitCode::from(2);
                    }
                };
                scan_file(rel, &bytes, &home_rx, &priv_rx, &mut hits);
            }
            TrackedEntry::Symlink(rel) => {
                let target = match fs::read_link(root.join(rel)) {
                    Ok(t) => t,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        eprintln!("check-private-names: error: cannot readlink {rel}: {e}");
                        return ExitCode::from(2);
                    }
                };
                let target_bytes = target.to_string_lossy();
                scan_file(rel, target_bytes.as_bytes(), &home_rx, &priv_rx, &mut hits);
            }
        }
    }

    if hits.is_empty() {
        println!(
            "check-private-names: clean ({} tracked files scanned)",
            files.len()
        );
        ExitCode::SUCCESS
    } else {
        for h in &hits {
            eprintln!("{h}");
        }
        eprintln!(
            "check-private-names: FAIL ({} hit(s) in {} tracked files)",
            hits.len(),
            files.len()
        );
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_generic_home_and_skips_binary_never_echoing_matches() {
        let home_rx = RegexBuilder::new(concat!("/(home|", "users)/[A-Za-z0-9._-]+"))
            .case_insensitive(true)
            .build()
            .unwrap();
        let priv_rx = RegexSetBuilder::new(["secret-host-42"])
            .case_insensitive(true)
            .build()
            .unwrap();

        let mut hits = BTreeSet::new();
        let line1 = concat!("ok /home/user/dev but bad /", "Users", "/alice/dev");
        let line2 = "secret-host-42\n";
        let content = format!("{line1}\n{line2}");
        scan_file(
            "src/lib.rs",
            content.as_bytes(),
            &home_rx,
            &priv_rx,
            &mut hits,
        );
        assert_eq!(
            hits.into_iter().collect::<Vec<_>>(),
            vec![
                "src/lib.rs:1 (non-generic home path)".to_string(),
                "src/lib.rs:2 (private pattern)".to_string(),
            ]
        );

        let mut bin_hits = BTreeSet::new();
        scan_file(
            "assets/bin.dat",
            b"\0secret-host-42",
            &home_rx,
            &priv_rx,
            &mut bin_hits,
        );
        assert!(bin_hits.is_empty());
    }
}
