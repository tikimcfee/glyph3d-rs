//! Guard tracked text files against private host names, accounts, private keys, and non-generic
//! home paths by delegating to `rmuxai`'s streaming `push-scan` crate.
//!
//! Output and exit codes are a contract tested by `glyph/tests/private_names.rs`:
//!   - Never print matched private strings (only `<rel>:<line> (<kind>)` on stderr).
//!   - Exit `0` when clean or when the optional default `~/.config/push-scan/patterns.txt` is absent.
//!   - Exit `1` on any hit.
//!   - Exit `2` on invalid arguments, missing explicit `--patterns`/`$PUSH_SCAN_PATTERNS`, empty/bad
//!     regex patterns, git error, or 0 tracked files scanned.

use std::path::PathBuf;
use std::process::ExitCode;

use push_scan::{run_scan, ScanConfig, ScanMode, ScanOutcome};

use crate::paths::root as repo_root;

/// Paths excluded from the tracked-tree private-name scan.
const EXCLUDES: [&str; 3] = ["out/", "research/", "pixi.toml"];

/// Filter out raw third-party email matches (`crates/glyph-vt/NOTICE` MIT copyright and
/// `text@field-mode-derived.png` test tags) while keeping private-pattern, private-key, and
/// non-generic home path hits intact. Personal emails live in the private patterns file and
/// still report as `(private pattern)`.
fn filter_tracked_hits(hits: Vec<String>) -> Vec<String> {
    hits.into_iter()
        .filter(|h| !h.ends_with(" (email address)"))
        .collect()
}

pub(crate) fn run_private_names(root: Option<PathBuf>, patterns: Option<PathBuf>) -> ExitCode {
    run_private_names_checked(root, patterns, false)
}

pub(crate) fn run_private_names_checked(
    root: Option<PathBuf>,
    patterns: Option<PathBuf>,
    require_patterns: bool,
) -> ExitCode {
    let cfg = ScanConfig {
        repo: root.unwrap_or_else(repo_root),
        mode: ScanMode::Tracked {
            excludes: EXCLUDES.iter().map(|&s| s.to_owned()).collect(),
        },
        patterns_file: patterns,
        builtin_only: false,
        skip_if_no_patterns: !require_patterns,
        redact: true,
    };

    match run_scan(&cfg) {
        Ok(ScanOutcome::Clean(msg)) => {
            let body = msg.strip_prefix("push-scan: ").unwrap_or(&msg);
            println!("check-private-names: {body}");
            ExitCode::SUCCESS
        }
        Ok(ScanOutcome::Skipped(msg)) => {
            let body = msg.strip_prefix("push-scan: ").unwrap_or(&msg);
            println!("check-private-names: {body}");
            ExitCode::SUCCESS
        }
        Ok(ScanOutcome::Hits(hits)) => {
            let filtered = filter_tracked_hits(hits);
            if filtered.is_empty() {
                println!("check-private-names: clean (tracked files scanned)");
                ExitCode::SUCCESS
            } else {
                for h in &filtered {
                    eprintln!("{h}");
                }
                eprintln!("check-private-names: FAIL ({} hit(s))", filtered.len());
                ExitCode::from(1)
            }
        }
        Err(err) => {
            eprintln!("check-private-names: error: {err}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_bare_email_hits_while_keeping_private_pattern_home_and_key_hits() {
        let hits = vec![
            "crates/glyph-vt/NOTICE:140 (email address)".to_owned(),
            "src/lib.rs:1 (non-generic home path)".to_owned(),
            "src/lib.rs:2 (private pattern)".to_owned(),
            "src/lib.rs:3 (private key)".to_owned(),
        ];
        assert_eq!(
            filter_tracked_hits(hits),
            vec![
                "src/lib.rs:1 (non-generic home path)",
                "src/lib.rs:2 (private pattern)",
                "src/lib.rs:3 (private key)",
            ]
        );
    }
}
