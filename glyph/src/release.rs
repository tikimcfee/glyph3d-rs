//! Local signed GitHub Release builder (`cargo glyph release`).
//!
//! Dry-run by default: prints the exact preflight, build, signing/notarization,
//! checksum, tag, and `gh release create` plan (human-readable or `--json`).
//! Pass `--apply` to execute.

use crate::paths::root as workspace_root;
use crate::payload::{self, PublicUmask, Termd};
use crate::private_names::run_private_names_checked;
use clap::Args;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// CLI flags for `cargo glyph release`.
#[derive(Args, Debug, Clone)]
pub struct ReleaseArgs {
    /// Release version (`0.1.0` or `v0.1.0`; optional `-prerelease` suffix allowed).
    #[arg(long)]
    pub version: String,
    /// Output directory for release artifacts, `SHA256SUMS.txt`, and `RELEASE_NOTES.md`.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Remote macOS SSH host for building/signing/notarizing `.dmg` when run from Linux.
    #[arg(long)]
    pub mac_host: Option<String>,
    /// Remote repository checkout path on `--mac-host` (e.g. `~/localdev/glyph3d-rs`).
    #[arg(long)]
    pub mac_repo: Option<String>,
    /// Path to an already-built/notarized macOS `.dmg` to include in this release.
    #[arg(long)]
    pub mac_dmg: Option<PathBuf>,
    /// macOS codesign identity (`auto` prefers Developer ID Application; `-` ad-hoc).
    #[arg(long, default_value = "auto")]
    pub sign: String,
    /// macOS `notarytool` keychain profile name (e.g. `glyph-notary`).
    #[arg(long)]
    pub notarize: Option<String>,
    /// Explicit path to `g3d-termd` binary to bundle (sibling `g3d` included if present).
    #[arg(long)]
    pub termd_bin: Option<PathBuf>,
    /// Allow packaging without bundling `g3d-termd`.
    #[arg(long)]
    pub without_termd: bool,
    /// Skip building the Linux `x86_64` tarball.
    #[arg(long)]
    pub skip_linux: bool,
    /// Skip building/attaching the macOS `arm64` `.dmg`.
    #[arg(long)]
    pub skip_macos: bool,
    /// Create the GitHub Release as a draft for review before publishing.
    #[arg(long)]
    pub draft: bool,
    /// Skip creating and pushing the `v<version>` git tag.
    #[arg(long)]
    pub no_tag: bool,
    /// Allow dirty working tree during dry-run/local staging.
    #[arg(long)]
    pub allow_dirty: bool,
    /// Execute builds, checksums, tagging, and `gh release create` (default: dry-run).
    #[arg(long)]
    pub apply: bool,
    /// Print structured JSON plan/result output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ReleasePlan {
    pub version: String,
    pub tag: String,
    pub commit: String,
    pub prev_tag: Option<String>,
    pub out_dir: PathBuf,
    pub draft: bool,
    pub apply: bool,
    pub linux_archive: Option<String>,
    pub macos_dmg: Option<String>,
    pub macos_mode: String,
    pub sign: String,
    pub notarize: Option<String>,
    pub tag_and_push: bool,
    pub steps: Vec<String>,
}

/// Normalize a release version string (`"0.1.0"` or `"v0.1.0"`) into `(version, tag)`.
pub fn normalize_version(raw: &str) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    let bare = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let (core, pre) = match bare.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (bare, None),
    };
    let mut parts = core.split('.');
    let (Some(maj), Some(min), Some(pat), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(format!(
            "invalid version {raw:?}: expected MAJOR.MINOR.PATCH (optional leading 'v' or '-prerelease')"
        ));
    };
    for p in [maj, min, pat] {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "invalid version {raw:?}: numeric MAJOR.MINOR.PATCH required"
            ));
        }
    }
    if let Some(p) = pre {
        if p.is_empty()
            || !p
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        {
            return Err(format!(
                "invalid prerelease suffix in {raw:?}: use [A-Za-z0-9.-]"
            ));
        }
    }
    Ok((bare.to_owned(), format!("v{bare}")))
}

/// Build a portable `BUILD` stamp with no local checkout paths or hostnames.
///
/// Line 1 of `BUILD` matches `git describe --always --long` (`v<version>-0-g<commit>`) so
/// `g3d-stage --installed` (which prints the installed path on line 1 and `BUILD` starting at
/// line 2) reports the commit revision consistently on line 2 across local installs and tarballs.
pub fn format_portable_build_stamp(
    version: &str,
    commit: &str,
    profile: &str,
    termd_version: Option<&str>,
) -> String {
    let bare_ver = version.trim().strip_prefix('v').unwrap_or(version.trim());
    let mut out = format!(
        "v{bare_ver}-0-g{commit}\nversion {bare_ver}\ncommit {commit}\nprofile {profile}\n"
    );
    if let Some(tv) = termd_version.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!("termd {tv}\n"));
    }
    out
}

/// Compute lowercase hex SHA-256 digest of a file.
pub fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let mut file =
        File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

/// Format sorted `<sha256>  <filename>` entries compatible with `sha256sum -c`.
pub fn format_sha256sums(entries: &[(String, String)]) -> String {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.1.cmp(&b.1));
    let mut out = String::new();
    for (digest, name) in sorted {
        out.push_str(&format!("{digest}  {name}\n"));
    }
    out
}

/// Build clean Markdown release notes free of private paths or hostnames.
pub fn format_release_notes(
    tag: &str,
    prev_tag: Option<&str>,
    commits: &[String],
    termd_version: Option<&str>,
    assets: &[String],
) -> String {
    let mut md = String::new();
    md.push_str(&format!("## Glyph3D Stage {tag}\n\n"));
    if let Some(tv) = termd_version.map(str::trim).filter(|s| !s.is_empty()) {
        md.push_str(&format!("- Bundled `g3d-termd`: `{tv}`\n"));
    }
    if !assets.is_empty() {
        md.push_str("\n### Assets\n");
        for asset in assets {
            md.push_str(&format!("- `{asset}`\n"));
        }
        md.push_str("- `SHA256SUMS.txt`\n");
    }
    md.push_str("\n### Changes\n");
    if let Some(prev) = prev_tag {
        md.push_str(&format!("Changes since `{prev}`:\n\n"));
    }
    if commits.is_empty() {
        md.push_str("- Release cut.\n");
    } else {
        for line in commits.iter().take(60) {
            md.push_str(&format!("- {line}\n"));
        }
        if commits.len() > 60 {
            md.push_str(&format!("- ...and {} more commit(s)\n", commits.len() - 60));
        }
    }
    md
}

fn git_output(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .map_err(|e| format!("failed to run git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git {} failed: {}", args.join(" "), stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn find_prev_tag(repo: &Path, current_tag: &str) -> Option<String> {
    let out = Command::new("git")
        .args(["tag", "--sort=-v:refname", "--list", "v*"])
        .current_dir(repo)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|t| !t.is_empty() && *t != current_tag)
        .map(str::to_owned)
}

fn commits_since(repo: &Path, prev_tag: Option<&str>) -> Vec<String> {
    let range = prev_tag.map_or_else(|| "HEAD".to_owned(), |p| format!("{p}..HEAD"));
    let mut args = vec!["log", "--no-merges", "--format=%s (%h)"];
    if prev_tag.is_none() {
        args.push("-n");
        args.push("25");
    }
    args.push(&range);
    git_output(repo, &args)
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// POSIX single-quote a string safely for remote SSH shell invocations.
fn sh_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Quote a remote path while preserving a leading `~/` for shell tilde expansion.
fn sh_quote_remote_path(s: &str) -> String {
    if let Some(rest) = s.strip_prefix("~/") {
        format!("~/{}", sh_quote(rest))
    } else if s == "~" {
        "~".to_owned()
    } else {
        sh_quote(s)
    }
}

fn build_plan(repo: &Path, args: &ReleaseArgs, host_os: &str) -> Result<ReleasePlan, String> {
    let (version, tag) = normalize_version(&args.version)?;
    if args.skip_linux && args.skip_macos {
        return Err("nothing to release: both --skip-linux and --skip-macos were set".to_owned());
    }
    if args.termd_bin.is_some() && args.without_termd {
        return Err("cannot combine --termd-bin and --without-termd".to_owned());
    }
    let commit = git_output(repo, &["rev-parse", "--short", "HEAD"])?;
    let prev_tag = find_prev_tag(repo, &tag);
    let out_dir = args
        .out
        .as_deref()
        .map(payload::absolutize)
        .unwrap_or_else(|| repo.join("target/release-dist").join(&tag));

    let linux_archive = (!args.skip_linux && host_os == "linux")
        .then(|| format!("glyph3d-stage-{version}-x86_64-linux.tar.gz"));
    let macos_dmg = (!args.skip_macos).then(|| format!("Glyph3D-Stage-{version}-arm64.dmg"));
    let macos_mode = if args.skip_macos {
        "skip".to_owned()
    } else if args.mac_dmg.is_some() {
        "prebuilt".to_owned()
    } else if host_os == "macos" {
        "local-macos".to_owned()
    } else if args.mac_host.is_some() {
        "remote-ssh".to_owned()
    } else {
        "unavailable (pass --mac-host, --mac-dmg, or --skip-macos)".to_owned()
    };

    let tag_and_push = !args.no_tag && !args.draft;
    let mut steps = vec![
        "verify clean git tree (unless --allow-dirty)".to_owned(),
        "run cargo glyph private-names scan".to_owned(),
        "run cargo glyph audit (advisories, licences, sources)".to_owned(),
        "verify gh auth status".to_owned(),
    ];
    if let Some(ref name) = linux_archive {
        steps.push(format!("build Linux dist tarball -> {name}"));
    }
    if let Some(ref name) = macos_dmg {
        match macos_mode.as_str() {
            "prebuilt" => steps.push(format!("copy prebuilt macOS dmg -> {name}")),
            "local-macos" => steps.push(format!(
                "build/sign macOS dmg locally (sign={}, notarize={:?}) -> {name}",
                args.sign, args.notarize
            )),
            "remote-ssh" => steps.push(format!(
                "build/sign macOS dmg via ssh {} (sign={}, notarize={:?}) -> {name}",
                args.mac_host.as_deref().unwrap_or(""),
                args.sign,
                args.notarize
            )),
            _ => steps.push(format!("BLOCKED macOS dmg: {macos_mode}")),
        }
    }
    steps.push("write SHA256SUMS.txt (sha2)".to_owned());
    steps.push("write RELEASE_NOTES.md".to_owned());
    if tag_and_push {
        steps.push(format!("git tag -a {tag} && git push origin {tag}"));
    }
    steps.push(format!(
        "gh release create {tag} --title \"Glyph3D Stage {tag}\"{}",
        if args.draft { " --draft" } else { "" }
    ));

    Ok(ReleasePlan {
        version,
        tag,
        commit,
        prev_tag,
        out_dir,
        draft: args.draft,
        apply: args.apply,
        linux_archive,
        macos_dmg,
        macos_mode,
        sign: args.sign.clone(),
        notarize: args.notarize.clone(),
        tag_and_push,
        steps,
    })
}

fn stage_linux_tarball(
    repo: &Path,
    plan: &ReleasePlan,
    termd: Option<&Termd>,
) -> Result<PathBuf, String> {
    let archive_name = plan
        .linux_archive
        .as_deref()
        .ok_or_else(|| "internal error: no linux archive name".to_owned())?;
    let _umask = PublicUmask::set();
    if let Some(termd) = termd {
        termd.check_portable(repo)?;
        let termd_files: Vec<PathBuf> = termd.programs().map(|(_, p)| p.to_path_buf()).collect();
        crate::dist::check_portable_x86_64_isa_files(&termd_files)?;
    }
    let built = payload::stage_binaries_portable(repo, "dist", true, false, true)?;

    let stage_root = plan.out_dir.join(".stage-linux");
    if stage_root.exists() {
        fs::remove_dir_all(&stage_root)
            .map_err(|e| format!("failed to clean {}: {e}", stage_root.display()))?;
    }
    let bin_dir = stage_root.join("bin");
    let share_dir = stage_root.join("share/glyph3d");
    for bin in crate::dist::DIST_BINS {
        payload::install_file(&built.join(bin), &bin_dir.join(bin), 0o755)?;
    }
    payload::install_assets(repo, &share_dir)?;
    if let Some(termd) = termd {
        termd.install(&bin_dir, &share_dir)?;
    }
    // The crates linked into the programs, with the licences they are used under.
    let notices = share_dir.join(crate::thirdparty::NOTICES_FILE);
    let listed = crate::thirdparty::write_notices(repo, &notices)?;
    println!("ok    {listed} crates listed in {}", notices.display());
    let stamp = format_portable_build_stamp(
        &plan.version,
        &plan.commit,
        "dist",
        termd.and_then(Termd::version).as_deref(),
    );
    payload::install_text(&stamp, &share_dir.join("BUILD"), 0o644)?;

    let archive_path = plan.out_dir.join(archive_name);
    let packed = payload::run(
        Command::new("tar")
            .args(["--numeric-owner", "--owner=0", "--group=0", "-czf"])
            .arg(&archive_path)
            .arg("-C")
            .arg(&stage_root)
            .arg("."),
    );
    let _ = fs::remove_dir_all(&stage_root);
    packed.map(|()| archive_path)
}

fn prepare_macos_dmg(
    repo: &Path,
    args: &ReleaseArgs,
    plan: &ReleasePlan,
) -> Result<PathBuf, String> {
    let dmg_name = plan
        .macos_dmg
        .as_deref()
        .ok_or_else(|| "internal error: no macOS dmg name".to_owned())?;
    let dst = plan.out_dir.join(dmg_name);

    match plan.macos_mode.as_str() {
        "prebuilt" => {
            let src = args
                .mac_dmg
                .as_deref()
                .map(payload::absolutize)
                .ok_or_else(|| "missing --mac-dmg path".to_owned())?;
            fs::copy(&src, &dst).map_err(|e| {
                format!("failed to copy {} -> {}: {e}", src.display(), dst.display())
            })?;
            // A dmg is compressed, so its programs cannot be read for machine paths from here.
            println!(
                "WARN  prebuilt dmg not checked for machine paths: {} (the bundler checks what it builds with --portable)",
                src.display()
            );
            Ok(dst)
        }
        "local-macos" => {
            crate::bundle::bundle(
                repo,
                &crate::bundle::BundleArgs {
                    profile: "dist".to_owned(),
                    pgo: false,
                    no_build: false,
                    termd_bin: args.termd_bin.clone(),
                    without_termd: args.without_termd,
                    icon: None,
                    out: Some(plan.out_dir.clone()),
                    sign: args.sign.clone(),
                    dmg: Some(Some(dst.clone())),
                    notarize: args.notarize.clone(),
                    portable: true,
                    version: Some(plan.version.clone()),
                },
            )
            .map_err(|e| {
                format!("{e}\n(signing needs the login keychain unlocked, in an Aqua session)")
            })?;
            if !dst.is_file() {
                return Err(format!("expected dmg not produced: {}", dst.display()));
            }
            Ok(dst)
        }
        "remote-ssh" => {
            let host = args
                .mac_host
                .as_deref()
                .ok_or_else(|| "missing --mac-host".to_owned())?;
            let remote_repo = args.mac_repo.as_deref().unwrap_or("~/localdev/glyph3d-rs");
            // An ssh command gets no login shell's PATH.
            let mut remote_cmd = format!(
                "cd {} && export PATH=\"/opt/homebrew/bin:$HOME/.cargo/bin:$PATH\" && \
                 cargo glyph bundle --portable --dmg --version {} --sign {}",
                sh_quote_remote_path(remote_repo),
                sh_quote(&plan.version),
                sh_quote(&args.sign),
            );
            if let Some(ref prof) = args.notarize {
                remote_cmd.push_str(&format!(" --notarize {}", sh_quote(prof)));
            }
            if let Some(ref tb) = args.termd_bin {
                remote_cmd.push_str(&format!(
                    " --termd-bin {}",
                    sh_quote_remote_path(&tb.to_string_lossy())
                ));
            } else if args.without_termd {
                remote_cmd.push_str(" --without-termd");
            }
            let status = Command::new("ssh")
                .args([host, &remote_cmd])
                .status()
                .map_err(|e| format!("failed to run ssh {host}: {e}"))?;
            if !status.success() {
                return Err(format!(
                    "remote macOS bundle failed on {host} (note: codesign + notarytool require an unlocked Aqua keychain)"
                ));
            }
            let remote_dmg = format!("{host}:{remote_repo}/target/bundle/{dmg_name}");
            let scp_status = Command::new("scp")
                .arg(&remote_dmg)
                .arg(&dst)
                .status()
                .map_err(|e| format!("failed to scp {remote_dmg}: {e}"))?;
            if !scp_status.success() {
                return Err(format!("failed to copy {remote_dmg} -> {}", dst.display()));
            }
            Ok(dst)
        }
        other => Err(format!("cannot prepare macOS dmg: {other}")),
    }
}

/// Entry point for `cargo glyph release`.
pub fn run_release(args: ReleaseArgs) -> ExitCode {
    let repo = workspace_root();
    let plan = match build_plan(&repo, &args, std::env::consts::OS) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("FAIL  {e}");
            return ExitCode::from(1);
        }
    };

    if !args.apply {
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&plan).unwrap_or_default()
            );
        } else {
            println!(
                "[DRY RUN] Glyph3D Stage {} ({}) — pass --apply to execute",
                plan.tag, plan.commit
            );
            println!("  out: {}", plan.out_dir.display());
            for (i, step) in plan.steps.iter().enumerate() {
                println!("  {}. {step}", i + 1);
            }
        }
        return ExitCode::SUCCESS;
    }

    if let Err(e) = execute_release(&repo, &args, &plan) {
        eprintln!("FAIL  {e}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn execute_release(repo: &Path, args: &ReleaseArgs, plan: &ReleasePlan) -> Result<(), String> {
    if !args.allow_dirty {
        let status = git_output(repo, &["status", "--porcelain"])?;
        if !status.is_empty() {
            return Err(
                "working tree is dirty; commit or stash changes (or pass --allow-dirty)".to_owned(),
            );
        }
    }
    if run_private_names_checked(Some(repo.to_path_buf()), None, true) != ExitCode::SUCCESS {
        return Err("private-names scan failed; refusing to publish release".to_owned());
    }
    crate::thirdparty::audit(repo)
        .map_err(|e| format!("{e}\ndependency audit failed; refusing to publish release"))?;
    let gh_ok = Command::new("gh")
        .args(["auth", "status"])
        .status()
        .map_err(|e| format!("failed to run gh auth status: {e}"))?;
    if !gh_ok.success() {
        return Err("gh is not authenticated; run `gh auth login` first".to_owned());
    }

    if plan.macos_dmg.is_some() {
        if plan.macos_mode.starts_with("unavailable") {
            return Err(format!("cannot prepare macOS dmg: {}", plan.macos_mode));
        }
        if plan.macos_mode == "prebuilt" {
            let p = args
                .mac_dmg
                .as_deref()
                .map(payload::absolutize)
                .ok_or_else(|| "missing --mac-dmg path".to_owned())?;
            if !p.is_file() {
                return Err(format!("prebuilt macOS dmg not found: {}", p.display()));
            }
        }
    }
    if plan.tag_and_push {
        let existing = Command::new("git")
            .args([
                "rev-parse",
                "-q",
                "--verify",
                &format!("refs/tags/{}", plan.tag),
            ])
            .current_dir(repo)
            .output()
            .map_err(|e| format!("failed to check existing tags: {e}"))?;
        if existing.status.success() {
            return Err(format!(
                "tag {} already exists locally; bump --version or pass --no-tag",
                plan.tag
            ));
        }
    }

    fs::create_dir_all(&plan.out_dir)
        .map_err(|e| format!("failed to create {}: {e}", plan.out_dir.display()))?;

    let mut asset_paths: Vec<PathBuf> = Vec::new();
    let mut asset_names: Vec<String> = Vec::new();
    // Packed by this host: into the tarball, or into the app a Mac makes here.
    let packs_termd = plan.linux_archive.is_some() || plan.macos_mode == "local-macos";
    let termd = if packs_termd && !args.without_termd {
        Some(Termd::find(args.termd_bin.as_deref())?)
    } else {
        None
    };
    if plan.linux_archive.is_some() {
        let p = stage_linux_tarball(repo, plan, termd.as_ref())?;
        asset_names.push(
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        );
        asset_paths.push(p);
    }
    if plan.macos_dmg.is_some() {
        let p = prepare_macos_dmg(repo, args, plan)?;
        asset_names.push(
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        );
        asset_paths.push(p);
    }

    let mut sums: Vec<(String, String)> = Vec::new();
    for path in &asset_paths {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let hex = sha256_file_hex(path)?;
        sums.push((hex, name));
    }
    let sums_path = plan.out_dir.join("SHA256SUMS.txt");
    fs::write(&sums_path, format_sha256sums(&sums))
        .map_err(|e| format!("failed to write {}: {e}", sums_path.display()))?;

    let commits = commits_since(repo, plan.prev_tag.as_deref());
    let notes_path = plan.out_dir.join("RELEASE_NOTES.md");
    fs::write(
        &notes_path,
        format_release_notes(
            &plan.tag,
            plan.prev_tag.as_deref(),
            &commits,
            termd.as_ref().and_then(Termd::version).as_deref(),
            &asset_names,
        ),
    )
    .map_err(|e| format!("failed to write {}: {e}", notes_path.display()))?;

    if plan.tag_and_push {
        let _ = git_output(
            repo,
            &[
                "tag",
                "-a",
                &plan.tag,
                "-m",
                &format!("Glyph3D Stage {}", plan.tag),
            ],
        )?;
        let _ = git_output(repo, &["push", "origin", &plan.tag])?;
    }

    let mut gh_cmd = Command::new("gh");
    gh_cmd
        .current_dir(repo)
        .args([
            "release",
            "create",
            &plan.tag,
            "--title",
            &format!("Glyph3D Stage {}", plan.tag),
        ])
        .arg("--notes-file")
        .arg(&notes_path);
    if plan.draft {
        gh_cmd.arg("--draft");
    }
    for p in &asset_paths {
        gh_cmd.arg(p);
    }
    gh_cmd.arg(&sums_path);

    let status = gh_cmd
        .status()
        .map_err(|e| format!("failed to run gh release create: {e}"))?;
    if !status.success() {
        return Err(format!("gh release create {} failed", plan.tag));
    }

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&plan).unwrap_or_default()
        );
    } else {
        println!("PASS  published GitHub Release {}", plan.tag);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_version_accepts_semver_and_rejects_bad_inputs() {
        assert_eq!(
            normalize_version("0.1.0").unwrap(),
            ("0.1.0".to_owned(), "v0.1.0".to_owned())
        );
        assert_eq!(
            normalize_version("v0.2.3-rc.1").unwrap(),
            ("0.2.3-rc.1".to_owned(), "v0.2.3-rc.1".to_owned())
        );
        assert!(normalize_version("0.1").is_err());
        assert!(normalize_version("v0.1.x").is_err());
        assert!(normalize_version("v0.1.0/../evil").is_err());
        assert!(normalize_version("").is_err());
    }

    #[test]
    fn portable_build_stamp_and_sha256sums_are_deterministic() {
        let stamp = format_portable_build_stamp(
            "0.1.0",
            "abc1234",
            "dist",
            Some("g3d-termd 0.1.0 fb687f5"),
        );
        assert!(stamp.starts_with("v0.1.0-0-gabc1234\n"));
        assert!(stamp.contains("version 0.1.0\n"));
        assert!(stamp.contains("commit abc1234\n"));
        assert!(stamp.contains("profile dist\n"));
        assert!(stamp.contains("termd g3d-termd 0.1.0 fb687f5\n"));
        assert!(!stamp.contains(concat!("/ho", "me/")));
        assert!(!stamp.contains(concat!("/Us", "ers/")));

        let sums = format_sha256sums(&[
            ("bbbb".to_owned(), "b.tar.gz".to_owned()),
            ("aaaa".to_owned(), "a.dmg".to_owned()),
        ]);
        assert_eq!(sums, "aaaa  a.dmg\nbbbb  b.tar.gz\n");
    }

    #[test]
    fn release_notes_include_assets_and_changes() {
        let notes = format_release_notes(
            "v0.1.0",
            Some("v0.0.9"),
            &["Add feature (abc1234)".to_owned()],
            Some("g3d-termd 0.1.0 fb687f5"),
            &["Glyph3D-Stage-0.1.0-arm64.dmg".to_owned()],
        );
        assert!(notes.contains("## Glyph3D Stage v0.1.0"));
        assert!(notes.contains("Changes since `v0.0.9`:"));
        assert!(notes.contains("`Glyph3D-Stage-0.1.0-arm64.dmg`"));
        assert!(notes.contains("`SHA256SUMS.txt`"));
        assert!(notes.contains("Add feature (abc1234)"));
    }

    #[test]
    fn sha256_file_hex_matches_known_digest() {
        let dir = std::env::temp_dir().join(format!("glyph-rel-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.bin");
        fs::write(&path, b"abc").unwrap();
        let hex = sha256_file_hex(&path).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sh_quote_handles_spaces_parens_and_single_quotes() {
        assert_eq!(
            sh_quote("Developer ID Application: Test (TEAMID)"),
            "'Developer ID Application: Test (TEAMID)'"
        );
        assert_eq!(sh_quote("a'b"), "'a'\\''b'");
        assert_eq!(
            sh_quote_remote_path("~/localdev/glyph3d-rs"),
            "~/'localdev/glyph3d-rs'"
        );
        assert_eq!(sh_quote_remote_path("/opt/repo"), "'/opt/repo'");
    }
}
