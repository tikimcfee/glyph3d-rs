//! Stamps git build metadata (`G3D_DESK_BUILD_REV`, `G3D_DESK_SHORT_REV`,
//! `G3D_DESK_LOCAL_CHANGES`, `G3D_DESK_COMMIT_TIME`) into `g3d-desk` without embedding any local
//! filesystem paths into the binary.

use std::process::Command;

fn git_output(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn main() {
    // Re-run whenever HEAD, the active branch ref, or the git index changes.
    for path_arg in ["HEAD", "index"] {
        if let Some(p) = git_output(&["rev-parse", "--git-path", path_arg]) {
            println!("cargo:rerun-if-changed={p}");
        }
    }
    if let Some(symref) = git_output(&["symbolic-ref", "-q", "HEAD"]) {
        if let Some(p) = git_output(&["rev-parse", "--git-path", &symref]) {
            println!("cargo:rerun-if-changed={p}");
        }
    }

    let full_rev = git_output(&["rev-parse", "HEAD"]).unwrap_or_default();
    let short_rev = git_output(&["rev-parse", "--short=8", "HEAD"]).unwrap_or_default();
    let commit_time = Command::new("git")
        .env("TZ", "UTC")
        .args([
            "show",
            "-s",
            "--format=%cd",
            "--date=format-local:%Y-%m-%dT%H:%M:%SZ",
            "HEAD",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| !o.stdout.is_empty());

    println!("cargo:rustc-env=G3D_DESK_BUILD_REV={full_rev}");
    println!("cargo:rustc-env=G3D_DESK_SHORT_REV={short_rev}");
    println!("cargo:rustc-env=G3D_DESK_COMMIT_TIME={commit_time}");
    let dirty_flag = match dirty {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    };
    println!("cargo:rustc-env=G3D_DESK_LOCAL_CHANGES={dirty_flag}");
}
