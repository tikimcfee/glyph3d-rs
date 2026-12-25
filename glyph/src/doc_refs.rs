//! `glyph gate doc-refs`: deterministic check that documentation path pointers,
//! `pixi.toml` script paths, `tools/live-demo/worlds/explainer_world.rs` line mounts,
//! and `Cargo.toml` cross-repo SHA comments stay true to the repository on disk.

use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};

/// Prefixes recognized as repo-relative paths inside backticks.
const REPO_PREFIXES: &[&str] = &[
    "crates/",
    "native/",
    "glyph/",
    "tools/",
    "docs/",
    "config/",
    "assets/",
    "engine/",
    "build.toml",
    "Cargo.toml",
    "pixi.toml",
    "README.md",
    "AGENTS.md",
];

/// Generated or untracked output directories excluded from existence checks.
const GENERATED_PREFIXES: &[&str] = &["target/", "out/", "tmp/", ".pixi/"];

/// Run the `doc-refs` gate against `repo_root`, returning `Ok(checked_count)` or a list of
/// concrete violations (`file:line: reason`).
pub(crate) fn check_doc_refs(repo_root: &Path) -> Result<usize, Vec<String>> {
    let mut errors = Vec::new();
    let mut checked = 0usize;

    // 1. Markdown docs + pixi.toml backticked repo paths.
    let mut doc_files: Vec<PathBuf> = Vec::new();
    for top in ["README.md", "AGENTS.md", "pixi.toml"] {
        let p = repo_root.join(top);
        if p.is_file() {
            doc_files.push(p);
        }
    }
    collect_markdown_files(&repo_root.join("docs"), &mut doc_files);
    doc_files.sort();

    let backtick_re = Regex::new(r"`([^`\n]+)`").expect("valid regex");
    for path in &doc_files {
        let rel = path
            .strip_prefix(repo_root)
            .unwrap_or(path)
            .display()
            .to_string();
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                errors.push(format!("{rel}: could not read: {e}"));
                continue;
            }
        };
        let mut in_fence = false;
        for (idx, line) in text.lines().enumerate() {
            let lineno = idx + 1;
            if line.trim_start().starts_with("```") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }
            for cap in backtick_re.captures_iter(line) {
                let full = cap.get(0).expect("match 0");
                let raw = cap.get(1).expect("match 1").as_str().trim();
                // Skip references explicitly scoped to another repository (e.g. "rmuxai's `docs/EVENTS.md`").
                let before = &line[..full.start()];
                if is_external_repo_qualifier(before) {
                    continue;
                }
                for candidate in extract_repo_paths(raw) {
                    checked += 1;
                    if !repo_root.join(&candidate).exists() {
                        errors.push(format!(
                            "{rel}:{lineno}: broken path reference `{raw}` (missing `{candidate}`)"
                        ));
                    }
                }
            }
        }
    }

    // 2. Non-backticked tool/source paths in `pixi.toml` commands & comments.
    let pixi = repo_root.join("pixi.toml");
    if pixi.is_file() {
        if let Ok(text) = fs::read_to_string(&pixi) {
            let tool_re = Regex::new(
                r"\b((?:tools|native/src|crates|glyph)/[A-Za-z0-9_./-]+\.[A-Za-z0-9]+)\b",
            )
            .expect("valid regex");
            for (idx, line) in text.lines().enumerate() {
                for cap in tool_re.captures_iter(line) {
                    let p = cap.get(1).expect("match 1").as_str();
                    if GENERATED_PREFIXES.iter().any(|g| p.starts_with(g)) {
                        continue;
                    }
                    checked += 1;
                    if !repo_root.join(p).exists() {
                        errors.push(format!(
                            "pixi.toml:{}: referenced path `{p}` does not exist",
                            idx + 1
                        ));
                    }
                }
            }
        }
    }

    // 3. `tools/live-demo/worlds/explainer_world.rs` source-file line mounts.
    let explainer = repo_root.join("tools/live-demo/worlds/explainer_world.rs");
    if explainer.is_file() {
        check_explainer_world(repo_root, &explainer, &mut checked, &mut errors);
    }

    // 4. `Cargo.toml` cross-repo SHA comment consistency.
    let cargo_toml = repo_root.join("Cargo.toml");
    if cargo_toml.is_file() {
        check_cargo_sha_comments(&cargo_toml, &mut checked, &mut errors);
    }

    if errors.is_empty() {
        Ok(checked)
    } else {
        Err(errors)
    }
}

fn collect_markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_markdown_files(&p, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(p);
        }
    }
}

fn is_external_repo_qualifier(before: &str) -> bool {
    let tail = before.trim_end();
    [
        "rmuxai's",
        "rmuxai’s",
        "g3d-termd's",
        "g3d-termd’s",
        "Ghostty's",
        "Ghostty’s",
    ]
    .iter()
    .any(|q| tail.ends_with(q))
}

/// Extract zero, one, or more repo-relative paths from a backticked token (expanding a single
/// `{a,b}` brace group and stripping `:line`, `:start-end`, `#anchor`, and `::item` suffixes).
fn extract_repo_paths(raw: &str) -> Vec<String> {
    if raw.is_empty()
        || raw.contains(' ')
        || raw.starts_with("http://")
        || raw.starts_with("https://")
        || raw.contains('*')
        || raw.contains('?')
        || raw.contains('<')
        || raw.contains('>')
        || raw.contains('[')
        || raw.contains(']')
        || raw.contains('$')
    {
        return Vec::new();
    }
    let without_item = raw.split("::").next().unwrap_or(raw);
    let without_anchor = without_item.split('#').next().unwrap_or(without_item);
    let trimmed = strip_line_range(without_anchor).trim_end_matches(['/', ',', '.', ';', ':', ')']);
    if !REPO_PREFIXES
        .iter()
        .any(|pre| trimmed == *pre || trimmed.starts_with(pre))
    {
        return Vec::new();
    }
    if GENERATED_PREFIXES.iter().any(|g| trimmed.starts_with(g)) {
        return Vec::new();
    }
    expand_single_brace(trimmed)
}

fn strip_line_range(s: &str) -> &str {
    let Some(colon) = s.rfind(':') else {
        return s;
    };
    let tail = &s[colon + 1..];
    if !tail.is_empty()
        && tail
            .chars()
            .all(|c| c.is_ascii_digit() || c == '-' || c == 'L')
    {
        &s[..colon]
    } else {
        s
    }
}

fn expand_single_brace(path: &str) -> Vec<String> {
    let (Some(open), Some(close)) = (path.find('{'), path.find('}')) else {
        return vec![path.to_owned()];
    };
    if close <= open {
        return vec![path.to_owned()];
    }
    let prefix = &path[..open];
    let suffix = &path[close + 1..];
    path[open + 1..close]
        .split(',')
        .map(|part| format!("{prefix}{}{suffix}", part.trim()))
        .collect()
}

fn check_explainer_world(
    repo_root: &Path,
    explainer: &Path,
    checked: &mut usize,
    errors: &mut Vec<String>,
) {
    let Ok(text) = fs::read_to_string(explainer) else {
        return;
    };
    // Match tuple entries like `("crates/glyph-host/src/app/world.rs", 282, CODE_LINES, CYAN)`.
    let tuple_re =
        Regex::new(r#"\(\s*"((?:crates|native|glyph|tools)/[^"]+\.rs)"\s*,\s*(\d+)\s*,"#)
            .expect("valid regex");
    for cap in tuple_re.captures_iter(&text) {
        let rel_path = cap.get(1).expect("path").as_str();
        let start_ln: usize = cap.get(2).expect("line").as_str().parse().unwrap_or(0);
        *checked += 1;
        let target = repo_root.join(rel_path);
        let Ok(src) = fs::read_to_string(&target) else {
            errors.push(format!(
                "tools/live-demo/worlds/explainer_world.rs: mounted file `{rel_path}` does not exist"
            ));
            continue;
        };
        let lines: Vec<&str> = src.lines().collect();
        if start_ln == 0 || start_ln > lines.len() {
            errors.push(format!(
                "tools/live-demo/worlds/explainer_world.rs: `{rel_path}:{start_ln}` out of bounds (file has {} lines)",
                lines.len()
            ));
            continue;
        }
        let line_text = lines[start_ln - 1];
        if is_mid_block_start(line_text) {
            errors.push(format!(
                "tools/live-demo/worlds/explainer_world.rs: `{rel_path}:{start_ln}` starts mid-block/mid-expression: {:?}",
                line_text.trim()
            ));
        }
    }
}

/// Heuristic guarding `explainer_world.rs` source-code mounts from drifting into the middle of
/// a function body or struct literal: a valid mount starts on a top-level or impl-level item,
/// doc/regular comment, attribute, or module header (indent <= 4 spaces and not a continuation).
fn is_mid_block_start(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return true;
    }
    let indent = line.len() - trimmed.len();
    if indent >= 8 {
        return true;
    }
    let bad_starts = ['-', '+', '*', '/', ')', '}', ']', ',', '.'];
    if trimmed.starts_with(bad_starts) && !trimmed.starts_with("//") {
        return true;
    }
    false
}

fn check_cargo_sha_comments(cargo_toml: &Path, checked: &mut usize, errors: &mut Vec<String>) {
    let Ok(text) = fs::read_to_string(cargo_toml) else {
        return;
    };
    let comment_re = Regex::new(r"\b([A-Za-z0-9_-]+)\s+main\s+([0-9a-f]{7,40})\b").expect("valid");
    let rev_re = Regex::new(
        r#"git\s*=\s*"[^"]*/([A-Za-z0-9_-]+)(?:\.git)?"[^}]*rev\s*=\s*"([0-9a-f]{7,40})""#,
    )
    .expect("valid");

    // Collect actual pinned revs per upstream repo.
    let mut revs: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for cap in rev_re.captures_iter(&text) {
        let repo = cap.get(1).expect("repo").as_str().to_owned();
        let rev = cap.get(2).expect("rev").as_str().to_owned();
        revs.entry(repo).or_default().push(rev);
    }

    for (idx, line) in text.lines().enumerate() {
        if !line.trim_start().starts_with('#') {
            continue;
        }
        for cap in comment_re.captures_iter(line) {
            let repo = cap.get(1).expect("repo").as_str();
            let cited = cap.get(2).expect("sha").as_str();
            if let Some(pinned) = revs.get(repo) {
                *checked += 1;
                if !pinned.iter().any(|r| r.starts_with(cited)) {
                    errors.push(format!(
                        "Cargo.toml:{}: comment cites `{repo} main {cited}` but Cargo.toml pins {:?}",
                        idx + 1,
                        pinned
                    ));
                }
            }
        }
    }
}

/// Gate runner invoked by `cargo glyph gate doc-refs` and `cargo glyph check`.
pub(crate) fn gate_doc_refs() -> bool {
    let repo = crate::paths::root();
    match check_doc_refs(&repo) {
        Ok(n) => {
            println!("PASS  doc-refs — {n} path/line/pin references verified");
            true
        }
        Err(errs) => {
            for e in &errs {
                println!("      {e}");
            }
            println!("FAIL  doc-refs — {} broken reference(s)", errs.len());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_repo(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("glyph-doc-refs-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn live_repo_passes_doc_refs_cleanly() {
        let repo = crate::paths::root();
        let res = check_doc_refs(&repo);
        assert!(
            res.is_ok(),
            "live repo doc-refs failed:\n{}",
            res.unwrap_err().join("\n")
        );
        assert!(res.unwrap() >= 20, "expected at least 20 verified doc refs");
    }

    #[test]
    fn missing_markdown_path_and_stale_cargo_comment_fail_loud() {
        let dir = temp_repo("broken");
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::write(
            dir.join("README.md"),
            "See `crates/does-not-exist/src/lib.rs`.\n",
        )
        .unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "# Canonical g3d-termd crates (g3d-termd main 57ccdad):\ng3d-vt = { git = \"https://github.com/tikimcfee/g3d-termd\", rev = \"519eba8031fb6a2c53446db5fa4e8200ea1007e0\" }\n",
        )
        .unwrap();
        let errs = check_doc_refs(&dir).unwrap_err();
        assert!(
            errs.iter().any(
                |e| e.contains("README.md:1") && e.contains("crates/does-not-exist/src/lib.rs")
            ),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("Cargo.toml:1") && e.contains("57ccdad")),
            "{errs:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn explainer_world_mid_block_and_out_of_bounds_line_mounts_fail_loud() {
        let dir = temp_repo("explainer");
        fs::create_dir_all(dir.join("crates/demo/src")).unwrap();
        fs::create_dir_all(dir.join("tools/live-demo/worlds")).unwrap();
        fs::write(
            dir.join("crates/demo/src/a.rs"),
            "pub fn ok() {\n        - broken_expr\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("tools/live-demo/worlds/explainer_world.rs"),
            r#"
let engine_pages = [
    ("crates/demo/src/a.rs", 2, 10, CYAN),
    ("crates/demo/src/a.rs", 99, 10, CYAN),
];
"#,
        )
        .unwrap();
        let errs = check_doc_refs(&dir).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("crates/demo/src/a.rs:2") && e.contains("mid-block")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("crates/demo/src/a.rs:99") && e.contains("out of bounds")),
            "{errs:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
