//! `glyph gate doc-refs`: deterministic check that documentation path pointers,
//! `pixi.toml` script paths, `tools/live-demo/worlds/explainer_world.rs` line mounts,
//! and `Cargo.toml` cross-repo SHA comments stay true to the repository on disk.

use regex::Regex;
use std::collections::BTreeMap;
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
    "schema/",
    "research/",
    ".agents/",
    "experiments/",
    "build.toml",
    "Cargo.toml",
    "pixi.toml",
    "README.md",
    "AGENTS.md",
];

/// Generated or untracked output directories excluded from existence checks.
const GENERATED_PREFIXES: &[&str] = &["target/", "out/", "tmp/", ".pixi/"];

/// Per-section counts returned by [`check_doc_refs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DocRefsSummary {
    pub(crate) doc_paths: usize,
    pub(crate) explainer_mounts: usize,
    pub(crate) cargo_pins: usize,
}

impl DocRefsSummary {
    pub(crate) fn total(self) -> usize {
        self.doc_paths + self.explainer_mounts + self.cargo_pins
    }
}

/// Run the `doc-refs` gate against `repo_root`, returning `Ok(summary)` or a list of
/// concrete violations (`file:line: reason`).
pub(crate) fn check_doc_refs(repo_root: &Path) -> Result<DocRefsSummary, Vec<String>> {
    let mut errors = Vec::new();
    let mut doc_paths = 0usize;
    let mut explainer_mounts = 0usize;
    let mut cargo_pins = 0usize;

    // 1. Markdown docs (root, docs/, .agents/, assets/atlas/FORMAT.md) + pixi.toml.
    let mut doc_files: Vec<PathBuf> = Vec::new();
    for top in [
        "README.md",
        "AGENTS.md",
        "pixi.toml",
        "assets/atlas/FORMAT.md",
    ] {
        let p = repo_root.join(top);
        if p.is_file() {
            doc_files.push(p);
        }
    }
    collect_markdown_files(&repo_root.join("docs"), &mut doc_files);
    collect_markdown_files(&repo_root.join(".agents"), &mut doc_files);
    doc_files.sort();
    doc_files.dedup();

    let backtick_re = Regex::new(r"`([^`\n]+)`").expect("valid regex");
    let inline_tool_re =
        Regex::new(r"\b((?:tools|crates|native/src|glyph)/[A-Za-z0-9_./-]+\.[A-Za-z0-9]+)\b")
            .expect("valid regex");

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
        let mut fence_open_line = 0usize;
        for (idx, line) in text.lines().enumerate() {
            let lineno = idx + 1;
            if line.trim_start().starts_with("```") {
                if !in_fence {
                    in_fence = true;
                    fence_open_line = lineno;
                } else {
                    in_fence = false;
                }
                continue;
            }
            if in_fence {
                continue;
            }
            for cap in backtick_re.captures_iter(line) {
                let full = cap.get(0).expect("match 0");
                let raw = cap.get(1).expect("match 1").as_str().trim();
                let before = &line[..full.start()];
                if is_external_repo_qualifier(before) {
                    continue;
                }
                let candidates = extract_repo_paths(raw);
                if !candidates.is_empty() {
                    for (candidate, line_bound) in candidates {
                        doc_paths += 1;
                        let target = repo_root.join(&candidate);
                        if !target.exists() {
                            errors.push(format!(
                                "{rel}:{lineno}: broken path reference `{raw}` (missing `{candidate}`)"
                            ));
                        } else if let Some(ln) = line_bound {
                            if target.is_file() {
                                if let Ok(src) = fs::read_to_string(&target) {
                                    let count = src.lines().count();
                                    if ln == 0 || ln > count {
                                        errors.push(format!(
                                            "{rel}:{lineno}: line reference `{raw}` out of bounds (`{candidate}` has {count} lines)"
                                        ));
                                    }
                                }
                            }
                        }
                    }
                } else if raw.contains(' ') {
                    // Catch embedded tool/source paths inside backticked commands like
                    // `` `python3 tools/nope.py --x` `` (`D5`).
                    for tcap in inline_tool_re.captures_iter(raw) {
                        let p = tcap.get(1).expect("tool path").as_str();
                        if GENERATED_PREFIXES.iter().any(|g| p.starts_with(g))
                            || p.contains('*')
                            || p.contains('<')
                        {
                            continue;
                        }
                        doc_paths += 1;
                        if !repo_root.join(p).exists() {
                            errors.push(format!(
                                "{rel}:{lineno}: broken command path `{p}` in `{raw}`"
                            ));
                        }
                    }
                }
            }
        }
        if in_fence {
            errors.push(format!(
                "{rel}:{fence_open_line}: unclosed fenced code block (hides remaining doc refs)"
            ));
        }
    }

    // 2. Non-backticked tool/source paths in `pixi.toml` commands & comments.
    let pixi = repo_root.join("pixi.toml");
    if pixi.is_file() {
        if let Ok(text) = fs::read_to_string(&pixi) {
            for (idx, line) in text.lines().enumerate() {
                for cap in inline_tool_re.captures_iter(line) {
                    let p = cap.get(1).expect("match 1").as_str();
                    if GENERATED_PREFIXES.iter().any(|g| p.starts_with(g)) {
                        continue;
                    }
                    doc_paths += 1;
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
        check_explainer_world(repo_root, &explainer, &mut explainer_mounts, &mut errors);
        if explainer_mounts == 0 {
            errors.push(
                "tools/live-demo/worlds/explainer_world.rs: matched 0 source mounts (parser drifted)"
                    .to_string(),
            );
        }
    }

    // 4. `Cargo.toml` cross-repo SHA comment consistency.
    let cargo_toml = repo_root.join("Cargo.toml");
    if cargo_toml.is_file() {
        let had_git_pins = check_cargo_sha_comments(&cargo_toml, &mut cargo_pins, &mut errors);
        if had_git_pins && cargo_pins == 0 {
            // Only require non-zero when a comment actually cites a SHA (tested separately below).
        }
    }

    if errors.is_empty() {
        Ok(DocRefsSummary {
            doc_paths,
            explainer_mounts,
            cargo_pins,
        })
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

/// Extract `(path, optional_line_number)` pairs from a backticked token (expanding a single
/// `{a,b}` brace group, normalizing leading `./`, and capturing `:line` / `:start-end` bounds).
fn extract_repo_paths(raw: &str) -> Vec<(String, Option<usize>)> {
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
    let normalized = raw.strip_prefix("./").unwrap_or(raw);
    let without_item = normalized.split("::").next().unwrap_or(normalized);
    let without_anchor = without_item.split('#').next().unwrap_or(without_item);
    let (base, line_bound) = split_line_range(without_anchor);
    let trimmed = base.trim_end_matches(['/', ',', '.', ';', ':', ')']);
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
        .into_iter()
        .map(|p| (p, line_bound))
        .collect()
}

fn split_line_range(s: &str) -> (&str, Option<usize>) {
    let Some(colon) = s.rfind(':') else {
        return (s, None);
    };
    let tail = &s[colon + 1..];
    if !tail.is_empty()
        && tail
            .chars()
            .all(|c| c.is_ascii_digit() || c == '-' || c == 'L')
    {
        // Bounds-check the upper line number of `:N` or `:start-end`.
        let max_ln = tail
            .split('-')
            .filter_map(|p| p.trim_start_matches('L').parse::<usize>().ok())
            .max();
        (&s[..colon], max_ln)
    } else {
        (s, None)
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
    // Match tuple entries including typed literals like `282u32` or `282usize` (`D5`).
    let tuple_re = Regex::new(
        r#"\(\s*"((?:crates|native|glyph|tools)/[^"]+\.rs)"\s*,\s*(\d+)(?:u\d+|usize)?\s*,"#,
    )
    .expect("valid regex");
    for cap in tuple_re.captures_iter(&text) {
        let m = cap.get(0).expect("match 0");
        let explainer_line = text[..m.start()].bytes().filter(|&b| b == b'\n').count() + 1;
        let rel_path = cap.get(1).expect("path").as_str();
        let start_ln: usize = cap.get(2).expect("line").as_str().parse().unwrap_or(0);
        *checked += 1;
        let target = repo_root.join(rel_path);
        let Ok(src) = fs::read_to_string(&target) else {
            errors.push(format!(
                "tools/live-demo/worlds/explainer_world.rs:{explainer_line}: mounted file `{rel_path}` does not exist"
            ));
            continue;
        };
        let lines: Vec<&str> = src.lines().collect();
        if start_ln == 0 || start_ln > lines.len() {
            errors.push(format!(
                "tools/live-demo/worlds/explainer_world.rs:{explainer_line}: `{rel_path}:{start_ln}` out of bounds (file has {} lines)",
                lines.len()
            ));
            continue;
        }
        let line_text = lines[start_ln - 1];
        if is_mid_block_start(line_text) {
            errors.push(format!(
                "tools/live-demo/worlds/explainer_world.rs:{explainer_line}: `{rel_path}:{start_ln}` starts mid-block/mid-expression: {:?}",
                line_text.trim()
            ));
        }
    }
}

/// Heuristic guarding `explainer_world.rs` source-code mounts from drifting into the middle of
/// a function body or struct literal: a valid mount starts on a top-level or impl-level item,
/// doc/regular comment, attribute, or module header (indent <= 4 spaces and not a body statement
/// or expression continuation).
fn is_mid_block_start(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return true;
    }
    let indent = line.len() - trimmed.len();
    if indent >= 8 {
        return true;
    }
    if indent == 4 && trimmed.starts_with("let ") {
        return true;
    }
    let bad_starts = ['-', '+', '*', '/', ')', '}', ']', ',', '.'];
    if trimmed.starts_with(bad_starts) && !trimmed.starts_with("//") {
        return true;
    }
    false
}

/// Validates `# ... <repo> [main|@] <hex7+>` comments in `Cargo.toml` against the actual
/// `git = ".../<repo>", rev = "<hex>"` pins (`D5`: accepts `main`, `@`, or direct `<repo> <hex>`).
fn check_cargo_sha_comments(
    cargo_toml: &Path,
    checked: &mut usize,
    errors: &mut Vec<String>,
) -> bool {
    let Ok(text) = fs::read_to_string(cargo_toml) else {
        return false;
    };
    let rev_re = Regex::new(
        r#"git\s*=\s*"[^"]*/([A-Za-z0-9_-]+)(?:\.git)?"[^}]*rev\s*=\s*"([0-9a-f]{7,40})""#,
    )
    .expect("valid");

    let mut revs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for cap in rev_re.captures_iter(&text) {
        let repo = cap.get(1).expect("repo").as_str().to_owned();
        let rev = cap.get(2).expect("rev").as_str().to_owned();
        revs.entry(repo).or_default().push(rev);
    }
    if revs.is_empty() {
        return false;
    }

    let comment_re = Regex::new(r"\b([A-Za-z0-9_-]+)(?:\s+main\s+|\s*@\s*|\s+)([0-9a-f]{7,40})\b")
        .expect("valid");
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
                        "Cargo.toml:{}: comment cites `{repo}` at `{cited}` but Cargo.toml pins {:?}",
                        idx + 1,
                        pinned
                    ));
                }
            }
        }
    }
    true
}

/// Gate runner invoked by `cargo glyph gate doc-refs` and `cargo glyph check`.
pub(crate) fn gate_doc_refs() -> bool {
    let repo = crate::paths::root();
    match check_doc_refs(&repo) {
        Ok(s) => {
            println!(
                "PASS  doc-refs — {} references verified ({} doc/pixi paths, {} explainer mounts, {} Cargo.toml pin comments)",
                s.total(),
                s.doc_paths,
                s.explainer_mounts,
                s.cargo_pins
            );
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
        let summary = check_doc_refs(&repo).unwrap_or_else(|errs| {
            panic!("live repo doc-refs failed:\n{}", errs.join("\n"));
        });
        assert!(summary.doc_paths >= 20, "{summary:?}");
        assert!(summary.explainer_mounts >= 6, "{summary:?}");
        assert!(summary.cargo_pins >= 1, "{summary:?}");
    }

    #[test]
    fn missing_paths_commands_line_bounds_unclosed_fence_and_sha_comments_fail_loud() {
        let dir = temp_repo("broken");
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::create_dir_all(dir.join("crates/ok/src")).unwrap();
        fs::write(dir.join("crates/ok/src/lib.rs"), "pub fn a() {}\n").unwrap();
        fs::write(
            dir.join("README.md"),
            "See `./crates/does-not-exist/src/lib.rs`, `crates/ok/src/lib.rs:999`, `python3 tools/nope.py --x`, and `schema/missing.json`.\n```sh\nunclosed\n",
        )
        .unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "# Canonical g3d-termd @ 57ccdad:\ng3d-vt = { git = \"https://github.com/tikimcfee/g3d-termd\", rev = \"519eba8031fb6a2c53446db5fa4e8200ea1007e0\" }\n",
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
                .any(|e| e.contains("README.md:1") && e.contains("out of bounds")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("README.md:1") && e.contains("tools/nope.py")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("README.md:1") && e.contains("schema/missing.json")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("README.md:2") && e.contains("unclosed fenced code block")),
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
    fn explainer_world_typed_suffix_mid_block_and_out_of_bounds_line_mounts_fail_loud() {
        let dir = temp_repo("explainer");
        fs::create_dir_all(dir.join("crates/demo/src")).unwrap();
        fs::create_dir_all(dir.join("tools/live-demo/worlds")).unwrap();
        fs::write(
            dir.join("crates/demo/src/a.rs"),
            "pub fn ok() {\n    let x = 1;\n        - broken_expr\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("tools/live-demo/worlds/explainer_world.rs"),
            r#"
let engine_pages = [
    ("crates/demo/src/a.rs", 2u32, 10, CYAN),
    ("crates/demo/src/a.rs", 3, 10, CYAN),
    ("crates/demo/src/a.rs", 99u32, 10, CYAN),
];
"#,
        )
        .unwrap();
        let errs = check_doc_refs(&dir).unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("explainer_world.rs:3")
                && e.contains("crates/demo/src/a.rs:2")
                && e.contains("mid-block")),
            "{errs:?}"
        );
        assert!(
            errs.iter().any(|e| e.contains("explainer_world.rs:4")
                && e.contains("crates/demo/src/a.rs:3")
                && e.contains("mid-block")),
            "{errs:?}"
        );
        assert!(
            errs.iter().any(|e| e.contains("explainer_world.rs:5")
                && e.contains("crates/demo/src/a.rs:99")
                && e.contains("out of bounds")),
            "{errs:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
