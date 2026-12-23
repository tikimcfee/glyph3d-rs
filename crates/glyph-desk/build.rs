//! Stamps git build metadata (`G3D_DESK_BUILD_REV`, `G3D_DESK_SHORT_REV`,
//! `G3D_DESK_LOCAL_CHANGES`, `G3D_DESK_COMMIT_TIME`) into `g3d-desk` without embedding any local
//! filesystem paths into the binary.
//!
//! Watches git metadata (HEAD, index, loose ref or packed-refs), every tracked top-level working
//! tree path, and any currently-present untracked root entries using `git --no-optional-locks`,
//! so unstaged tracked edits always re-run `build.rs` and update `G3D_DESK_LOCAL_CHANGES` without
//! walking gitignored build outputs (`target/`, `out/`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git_bytes(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    // `--no-optional-locks` keeps git queries from rewriting the index and retriggering builds.
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("--no-optional-locks")
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(out.stdout)
}

fn git_str(dir: &Path, args: &[&str]) -> Option<String> {
    git_bytes(dir, args)
        .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn top_level_component(rel: &str) -> Option<&str> {
    let trimmed = rel.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.split('/').next().unwrap_or(trimmed))
}

fn watch_paths(dir: &Path, toplevel: Option<&Path>, status_z: &[u8]) -> BTreeSet<PathBuf> {
    let abs = |p: String| {
        let p = PathBuf::from(p);
        if p.is_absolute() {
            p
        } else {
            dir.join(p)
        }
    };
    let Some(git_dir) = git_str(dir, &["rev-parse", "--git-dir"]).map(abs) else {
        return BTreeSet::new();
    };
    let common = git_str(dir, &["rev-parse", "--git-common-dir"])
        .map(abs)
        .unwrap_or_else(|| git_dir.clone());
    let mut watch = BTreeSet::new();
    watch.insert(git_dir.join("HEAD"));
    watch.insert(git_dir.join("index"));
    if let Some(head_ref) = git_str(dir, &["symbolic-ref", "-q", "HEAD"]) {
        let loose = common.join(head_ref);
        if loose.exists() {
            watch.insert(loose);
        } else {
            watch.insert(common.join("packed-refs"));
            let refs_heads = common.join("refs/heads");
            let mut anc = loose.parent();
            while let Some(parent) = anc {
                if !parent.starts_with(&refs_heads) {
                    break;
                }
                if parent.exists() {
                    watch.insert(parent.to_path_buf());
                    break;
                }
                anc = parent.parent();
            }
        }
    }

    if let Some(root) = toplevel {
        if let Some(tracked) = git_bytes(root, &["ls-files", "-z"]) {
            for entry in tracked.split(|&b| b == 0) {
                if let Ok(rel) = std::str::from_utf8(entry) {
                    if let Some(top) = top_level_component(rel) {
                        watch.insert(root.join(top));
                    }
                }
            }
        }
        let mut fields = status_z.split(|&b| b == 0);
        while let Some(entry) = fields.next() {
            if entry.len() < 4 {
                continue;
            }
            let xy = &entry[..2];
            if xy.contains(&b'R') || xy.contains(&b'C') {
                let _ = fields.next();
            }
            if xy == b"??" {
                if let Ok(rel) = std::str::from_utf8(&entry[3..]) {
                    if let Some(top) = top_level_component(rel) {
                        watch.insert(root.join(top));
                    }
                }
            }
        }
    }

    watch.into_iter().filter(|p| p.exists()).collect()
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    println!("cargo:rerun-if-changed=build.rs");

    let full_rev = git_str(&manifest_dir, &["rev-parse", "HEAD"]).unwrap_or_default();
    let short_rev = git_str(&manifest_dir, &["rev-parse", "--short=8", "HEAD"]).unwrap_or_default();
    let commit_time = Command::new("git")
        .arg("-C")
        .arg(&manifest_dir)
        .arg("--no-optional-locks")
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

    let dirty = if !full_rev.is_empty() {
        let toplevel = git_str(&manifest_dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from);
        let status_dir = toplevel.as_deref().unwrap_or(&manifest_dir);
        let status_z = git_bytes(status_dir, &["status", "--porcelain", "-z"]);
        if let Some(ref bytes) = status_z {
            for p in watch_paths(&manifest_dir, toplevel.as_deref(), bytes) {
                println!("cargo:rerun-if-changed={}", p.display());
            }
        }
        status_z.map(|b| !b.is_empty())
    } else {
        None
    };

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
