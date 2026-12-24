//! What a release owes the crates it is built from: `cargo glyph notices` and
//! `cargo glyph audit` (2026-12-21).
//!
//! Two tools do the reading, and this module only runs them and refuses a result that says
//! nothing. Both are built by `pixi run setup` into `.pixi/cargo-tools`:
//!
//! - **cargo-about** writes the third-party notices: every crate linked into Stage, with the
//!   text of the licence it is used under (`about.toml`, `about.hbs`). The licences of those
//!   crates ask that their text travel with a binary. It reads the locked graph of
//!   `glyph-host`, which holds `glyph-port`'s, for the platform being built, and it runs
//!   `--frozen`: the registry sources a build already fetched, no network, the same text on
//!   every run. `--fail` makes a crate whose licence it cannot find an error.
//! - **cargo-deny** holds the whole workspace's graph to `deny.toml`: no advisory against a
//!   locked version, no yanked version (`yanked = "deny"`: cargo-deny only warns of one by
//!   default), only licences on the list, only sources on the list.
//!   It fetches the advisory database, so it needs the network and its answer changes without
//!   a commit here. That is why it is no gate of the battery: `cargo glyph release` runs it
//!   before it builds, and `cargo glyph audit` runs it on demand.
//!
//! This workspace's own crates are `publish = false`, which is how both tools know them from
//! third parties.
//!
//! `g3d-termd` and `g3d`, which a release carries beside Stage, are built in their own
//! repository from their own lock file, so neither tool here sees their graph. That repository
//! writes their notices beside the binaries (`make notices`, [`TERMD_NOTICES_FILE`]) and audits
//! its own graph (`make audit`); a release copies the file and refuses to go without it.

use clap::Args;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use crate::paths::root as workspace_root;

/// The name the notices carry in a bundle and in a tarball.
pub const NOTICES_FILE: &str = "THIRD-PARTY-NOTICES.txt";

/// The notices of the bundled `g3d-termd` and `g3d`: the name their repository's
/// `make notices` writes beside the binaries, and the name a release carries them under.
pub const TERMD_NOTICES_FILE: &str = "g3d-termd-THIRD-PARTY-NOTICES.txt";

/// The manifests whose graphs the notices cover: `glyph3d-stage`/`stagectl`/`g3d-stage`
/// (`crates/glyph-host`) plus `g3d-desk` (`crates/glyph-desk`, which adds Linux PipeWire/EIS/zbus
/// dependencies not in `glyph-host`).
const NOTICES_ROOTS: [&str; 2] = [
    "crates/glyph-host/Cargo.toml",
    "crates/glyph-desk/Cargo.toml",
];

/// How `about.hbs` starts the line of each crate, which is how they are counted.
const CRATE_LINE: &str = "  - ";

const SECTION_BAR: &str =
    "================================================================================";
const TEXT_BAR: &str =
    "--------------------------------------------------------------------------------";

/// CLI flags for `cargo glyph notices`.
#[derive(Args, Debug, Clone)]
pub struct NoticesArgs {
    /// File to write (default: target/THIRD-PARTY-NOTICES.txt).
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,
}

/// Where a tool `pixi run setup` builds is: this checkout's `.pixi/cargo-tools/bin`, else the
/// first directory of `path` that holds it.
pub fn find_tool(repo: &Path, name: &str, path: Option<&OsStr>) -> Result<PathBuf, String> {
    let own = repo.join(".pixi/cargo-tools/bin").join(name);
    if own.is_file() {
        return Ok(own);
    }
    path.into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            format!("{name} is not in .pixi/cargo-tools/bin or on PATH: `pixi run setup` builds it")
        })
}

/// How many crates a notices text lists. A crate under two licences is listed under each, and
/// counted once.
pub fn crates_listed(notices: &str) -> usize {
    let lines: std::collections::BTreeSet<&str> = notices
        .lines()
        .filter(|line| line.starts_with(CRATE_LINE))
        .collect();
    lines.len()
}

/// Makes a notices file readable by whoever receives it (0644), whatever umask wrote it or
/// the file it was copied from.
pub fn make_readable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o644))
            .map_err(|e| format!("failed to chmod 0644 {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// The notices beside a `g3d-termd` binary: next to it, or next to what it is a link to.
pub fn termd_notices_beside(termd_bin: &Path) -> Option<PathBuf> {
    let beside = |bin: &Path| {
        bin.parent()
            .map(|dir| dir.join(TERMD_NOTICES_FILE))
            .filter(|file| file.is_file())
    };
    beside(termd_bin).or_else(|| beside(&fs::canonicalize(termd_bin).ok()?))
}

struct ParsedNotices {
    preamble: String,
    sections: Vec<LicenseSection>,
}

struct LicenseSection {
    name: String,
    crates: std::collections::BTreeSet<String>,
    text: String,
}

fn parse_notices(raw: &str) -> Result<ParsedNotices, String> {
    let first_bar = raw
        .find(&format!("\n{SECTION_BAR}\n"))
        .ok_or_else(|| "notices output has no license section separator".to_owned())?;
    let head = &raw[..first_bar];
    // Strip the generated `overview` block (lines starting with two spaces after the intro
    // paragraph) so merge can recompute accurate counts for the combined crate set.
    let preamble = head
        .split("\n\n")
        .take_while(|para| !para.lines().all(|l| l.starts_with("  ")))
        .collect::<Vec<_>>()
        .join("\n\n");

    let mut sections = Vec::new();
    let rest = &raw[first_bar + 1..];
    for chunk in rest.split(&format!("{SECTION_BAR}\n")).skip(1) {
        let Some((header, text)) = chunk.split_once(&format!("\n{TEXT_BAR}\n")) else {
            return Err("malformed license section in cargo-about output".to_owned());
        };
        let mut lines = header.lines();
        let name = lines
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "license section missing name".to_owned())?
            .to_owned();
        let crates: std::collections::BTreeSet<String> = lines
            .filter(|l| l.starts_with(CRATE_LINE))
            .map(str::to_owned)
            .collect();
        sections.push(LicenseSection {
            name,
            crates,
            text: text.trim_end_matches('\n').to_owned(),
        });
    }
    if sections.is_empty() {
        return Err("notices output contains zero license sections".to_owned());
    }
    Ok(ParsedNotices { preamble, sections })
}

/// Merge two or more `cargo-about` outputs rendered with `about.hbs` into one deduplicated
/// notices document: identical `(name, text)` license sections union their `Used by:` crate
/// lists, distinct license texts stay separate, and overview counts reflect the merged union.
pub fn merge_notices(docs: &[&str]) -> Result<String, String> {
    let first = docs
        .first()
        .ok_or_else(|| "no notices documents to merge".to_owned())?;
    let mut base = parse_notices(first)?;
    for doc in &docs[1..] {
        let parsed = parse_notices(doc)?;
        for sec in parsed.sections {
            if let Some(existing) = base
                .sections
                .iter_mut()
                .find(|s| s.name == sec.name && s.text == sec.text)
            {
                existing.crates.extend(sec.crates);
            } else {
                base.sections.push(sec);
            }
        }
    }

    // Overview counts unique crates per license name, preserving first-seen license order.
    let mut order: Vec<String> = Vec::new();
    let mut by_name: std::collections::HashMap<String, std::collections::BTreeSet<String>> =
        std::collections::HashMap::new();
    for sec in &base.sections {
        if !by_name.contains_key(&sec.name) {
            order.push(sec.name.clone());
        }
        by_name
            .entry(sec.name.clone())
            .or_default()
            .extend(sec.crates.iter().cloned());
    }

    let mut out = String::new();
    out.push_str(base.preamble.trim_end());
    out.push_str("\n\n");
    for name in &order {
        let count = by_name.get(name).map_or(0, std::collections::BTreeSet::len);
        out.push_str(&format!("  {name} ({count})\n"));
    }
    out.push('\n');
    for sec in &base.sections {
        out.push_str(SECTION_BAR);
        out.push('\n');
        out.push_str(&sec.name);
        out.push_str("\nUsed by:\n");
        for line in &sec.crates {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str(TEXT_BAR);
        out.push('\n');
        out.push_str(&sec.text);
        out.push_str("\n\n");
    }
    Ok(out)
}

fn generate_for_manifest(
    repo: &Path,
    tool: &Path,
    manifest: &str,
    host: &str,
    out: &Path,
) -> Result<String, String> {
    let status = Command::new(tool)
        .current_dir(repo)
        .env_remove("CARGO_TARGET_DIR")
        .args(["generate", "about.hbs", "--config", "about.toml"])
        .args(["--manifest-path", manifest, "--target", host])
        .args(["--frozen", "--fail", "--output-file"])
        .arg(out)
        .status()
        .map_err(|e| format!("failed to run {}: {e}", tool.display()))?;
    if !status.success() {
        return Err(format!(
            "cargo-about could not write the notices for {manifest} ({host}): a crate above has \
             a licence about.toml does not accept or that it could not find, or the registry \
             sources are not fetched (build once first)"
        ));
    }
    fs::read_to_string(out).map_err(|e| format!("failed to read back {}: {e}", out.display()))
}

/// Writes the combined third-party notices of all Stage binaries (`glyph-host` + `glyph-desk`)
/// built on this host to `out`, and returns how many unique crates they list. Nothing listed is
/// an error: a release would carry an empty promise.
pub fn write_notices(repo: &Path, out: &Path) -> Result<usize, String> {
    let tool = find_tool(repo, "cargo-about", std::env::var_os("PATH").as_deref())?;
    let host = crate::dist::rustc_verbose(repo)
        .as_deref()
        .and_then(|text| crate::dist::rustc_field(text, "host"))
        .map(str::to_owned)
        .ok_or_else(|| "rustc -vV names no host to list dependencies for".to_owned())?;
    if let Some(dir) = out.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    }
    let pid = std::process::id();
    let mut rendered = Vec::with_capacity(NOTICES_ROOTS.len());
    for (idx, manifest) in NOTICES_ROOTS.iter().enumerate() {
        let tmp = out.with_file_name(format!(".notices-{pid}-{idx}.tmp"));
        let res = generate_for_manifest(repo, &tool, manifest, &host, &tmp);
        let _ = fs::remove_file(&tmp);
        rendered.push(res?);
    }
    let refs: Vec<&str> = rendered.iter().map(String::as_str).collect();
    let merged = merge_notices(&refs)?;
    crate::payload::install_text(&merged, out, 0o644)?;
    make_readable(out)?;
    match crates_listed(&merged) {
        0 => Err(format!("{} lists no crate", out.display())),
        n => Ok(n),
    }
}

/// Holds the dependency graph to `deny.toml`: advisories, licences, sources.
pub fn audit(repo: &Path) -> Result<(), String> {
    let tool = find_tool(repo, "cargo-deny", std::env::var_os("PATH").as_deref())?;
    let status = Command::new(&tool)
        .current_dir(repo)
        .env_remove("CARGO_TARGET_DIR")
        .args(["check", "advisories", "licenses", "sources"])
        .status()
        .map_err(|e| format!("failed to run {}: {e}", tool.display()))?;
    if status.success() {
        Ok(())
    } else {
        Err(
            "the dependency graph does not meet deny.toml (above): update the crate an \
             advisory names, or record in deny.toml why it does not apply"
                .to_owned(),
        )
    }
}

/// Entry point for `cargo glyph notices`.
pub fn run_notices(args: NoticesArgs) -> ExitCode {
    let repo = workspace_root();
    let out = args
        .out
        .unwrap_or_else(|| repo.join("target").join(NOTICES_FILE));
    let out = if out.is_absolute() {
        out
    } else {
        std::env::current_dir().map_or(out.clone(), |cwd| cwd.join(&out))
    };
    match write_notices(&repo, &out) {
        Ok(n) => {
            println!("ok    {n} crates listed in {}", out.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("FAIL  {e}");
            ExitCode::from(1)
        }
    }
}

/// Entry point for `cargo glyph audit`.
pub fn run_audit() -> ExitCode {
    match audit(&workspace_root()) {
        Ok(()) => {
            println!("ok    the dependency graph meets deny.toml");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("FAIL  {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_is_found_in_the_checkout_first_then_on_the_path() {
        let root = std::env::temp_dir().join(format!("glyph-find-tool-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (repo, elsewhere) = (root.join("repo"), root.join("bin"));
        fs::create_dir_all(repo.join(".pixi/cargo-tools/bin")).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        let path = std::env::join_paths([root.join("empty"), elsewhere.clone()]).unwrap();

        let missing = find_tool(&repo, "cargo-about", Some(&path)).unwrap_err();
        assert!(missing.contains("pixi run setup"), "{missing}");
        assert!(find_tool(&repo, "cargo-about", None).is_err());

        fs::write(elsewhere.join("cargo-about"), "").unwrap();
        assert_eq!(
            find_tool(&repo, "cargo-about", Some(&path)),
            Ok(elsewhere.join("cargo-about"))
        );
        let own = repo.join(".pixi/cargo-tools/bin/cargo-about");
        fs::write(&own, "").unwrap();
        assert_eq!(find_tool(&repo, "cargo-about", Some(&path)), Ok(own));
        let _ = fs::remove_dir_all(&root);
    }

    /// The count reads the lines `about.hbs` writes, so the template and the count cannot
    /// drift apart without this going red.
    #[test]
    fn crates_are_counted_by_the_line_the_template_writes() {
        let template = fs::read_to_string(workspace_root().join("about.hbs")).unwrap();
        let crate_lines: Vec<&str> = template
            .lines()
            .filter(|line| line.contains("{{crate.name}}"))
            .collect();
        assert_eq!(crate_lines.len(), 1, "{crate_lines:?}");
        assert!(crate_lines[0].starts_with(CRATE_LINE), "{crate_lines:?}");

        // `a` is under two licences: listed twice, one crate.
        let notices = "MIT License\nUsed by:\n  - a 1.0.0  https://example.org/a\n  - b 0.2.1\n\
                       ----\n  Permission is hereby granted\n - not a crate line\n\
                       Apache License\nUsed by:\n  - a 1.0.0  https://example.org/a\n";
        assert_eq!(crates_listed(notices), 2);
        assert_eq!(crates_listed("Third-party notices\n\n"), 0);
    }

    #[test]
    fn merge_notices_unions_identical_sections_preserves_distinct_texts_and_recounts() {
        let host = format!(
            "Third-party notices\n===================\n\nIntro.\n\n  MIT (1)\n\n\
             {SECTION_BAR}\nMIT\nUsed by:\n  - a 1.0.0\n{TEXT_BAR}\nMIT text 1\n\n"
        );
        let desk = format!(
            "Third-party notices\n===================\n\nIntro.\n\n  MIT (2)\n  Apache-2.0 (1)\n\n\
             {SECTION_BAR}\nMIT\nUsed by:\n  - a 1.0.0\n  - pipewire 0.10.1\n{TEXT_BAR}\nMIT text 1\n\n\
             {SECTION_BAR}\nMIT\nUsed by:\n  - reis 0.7.1\n{TEXT_BAR}\nMIT text 2\n\n\
             {SECTION_BAR}\nApache-2.0\nUsed by:\n  - zbus 5.19.0\n{TEXT_BAR}\nApache text\n\n"
        );
        let merged = merge_notices(&[&host, &desk]).expect("merge");
        assert_eq!(crates_listed(&merged), 4);
        assert!(merged.contains("  MIT (3)\n"), "{merged}");
        assert!(merged.contains("  Apache-2.0 (1)\n"), "{merged}");
        // Identical MIT text 1 appears once with deduplicated crates; distinct MIT text 2 stays.
        assert_eq!(merged.matches("MIT text 1").count(), 1);
        assert_eq!(merged.matches("MIT text 2").count(), 1);
        assert_eq!(merged.matches("  - a 1.0.0\n").count(), 1);
        assert!(merged.contains("  - pipewire 0.10.1\n"));
        assert!(merged.contains("  - reis 0.7.1\n"));
        assert!(merged.contains("  - zbus 5.19.0\n"));
    }

    #[test]
    fn termd_notices_are_found_beside_the_binary_or_what_it_links_to() {
        let root = std::env::temp_dir().join(format!("glyph-termd-notices-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (built, linked) = (root.join("built"), root.join("linked"));
        fs::create_dir_all(&built).unwrap();
        fs::create_dir_all(&linked).unwrap();
        let bin = built.join("g3d-termd");
        fs::write(&bin, "").unwrap();
        assert_eq!(termd_notices_beside(&bin), None);

        let notices = built.join(TERMD_NOTICES_FILE);
        fs::write(&notices, "notices").unwrap();
        assert_eq!(termd_notices_beside(&bin), Some(notices));
        #[cfg(unix)]
        {
            let link = linked.join("g3d-termd");
            std::os::unix::fs::symlink(&bin, &link).unwrap();
            let found = termd_notices_beside(&link).unwrap();
            assert_eq!(fs::read_to_string(found).unwrap(), "notices");
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// A notices file written under a tight umask, or copied from one, still reaches its reader.
    #[cfg(unix)]
    #[test]
    fn a_notices_file_is_made_readable_to_everyone() {
        use std::os::unix::fs::PermissionsExt;
        let file = std::env::temp_dir().join(format!("glyph-notices-mode-{}", std::process::id()));
        fs::write(&file, "notices").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        make_readable(&file).unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "{mode:o}");
        fs::remove_file(&file).unwrap();
        assert!(make_readable(&file).is_err());
    }

    /// Both tools tell this workspace's crates from third parties by `publish = false`, and
    /// every one of them is under the workspace's licence.
    #[test]
    fn every_workspace_crate_is_unpublished_and_under_the_workspace_licence() {
        let root = workspace_root();
        let mut manifests = vec![
            root.join("native/Cargo.toml"),
            root.join("glyph/Cargo.toml"),
        ];
        for entry in fs::read_dir(root.join("crates")).unwrap() {
            let manifest = entry.unwrap().path().join("Cargo.toml");
            if manifest.is_file() {
                manifests.push(manifest);
            }
        }
        assert!(manifests.len() > 20, "{}", manifests.len());
        let workspace = fs::read_to_string(root.join("Cargo.toml")).unwrap();
        assert!(
            workspace
                .lines()
                .any(|line| line.trim() == "license = \"AGPL-3.0-or-later\""),
            "the workspace manifest names no licence"
        );
        assert!(root.join("LICENSE").is_file());
        for manifest in manifests {
            let text = fs::read_to_string(&manifest).unwrap();
            assert!(
                text.lines().any(|line| line.trim() == "publish = false"),
                "{} has no `publish = false`",
                manifest.display()
            );
            assert!(
                text.lines()
                    .any(|line| line.trim() == "license.workspace = true"),
                "{} has no `license.workspace = true`",
                manifest.display()
            );
        }
    }
}
