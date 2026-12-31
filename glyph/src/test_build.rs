//! The test build, as cargo describes it: `cargo test --release --no-run
//! --message-format=json`, read for the binaries it made (cargo-test runs
//! them) and the dep-info beside every unit it compiled (orphans reads it).
//! One compile, two gates.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::paths::root;

/// One unit the test build compiled (or found fresh).
pub(crate) struct Unit {
    /// The package's directory: cargo runs a test binary from here.
    pub(crate) package_dir: PathBuf,
    /// `lib`, `bin`, `test`, ... as cargo names the target kind.
    pub(crate) kind: String,
    pub(crate) name: String,
    /// A test harness (`profile.test`): a binary cargo test would run.
    pub(crate) harness: bool,
    pub(crate) executable: Option<PathBuf>,
    pub(crate) filenames: Vec<PathBuf>,
}

impl Unit {
    /// The file this unit names in reports: `glyph3d-native lib (test)`.
    pub(crate) fn label(&self) -> String {
        let pkg = self
            .package_dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!(
            "{pkg} {} {}{}",
            self.kind,
            self.name,
            if self.harness { " (test)" } else { "" }
        )
    }

    /// The dep-info rustc wrote for this unit: every source file it read.
    /// Beside the unit in `deps/` (build-dir layout v1) or `build/<pkg>/<hash>/out/`
    /// (build-dir layout v2, Cargo 1.100+): `<crate>-<hash>.d` (the `lib` prefix and
    /// extension dropped), or cargo's own beside an uplifted binary
    /// (`target/release/<name>.d`). On a fresh `cargo test --no-run`, cargo
    /// hardlinks uplifted bins without uplifting a top-level `<name>.d`, so fall
    /// back to the matching inode in `deps/` or `build/*/*/out/`.
    pub(crate) fn dep_info(&self) -> Option<PathBuf> {
        self.filenames.iter().chain(&self.executable).find_map(|f| {
            let dir = f.parent()?;
            let file = f.file_name()?.to_string_lossy();
            let d = if dir.ends_with("deps") || dir.ends_with("out") {
                let stem = match file.rsplit_once('.') {
                    Some((stem, "rlib" | "rmeta" | "so" | "dylib" | "a")) => {
                        stem.strip_prefix("lib").unwrap_or(stem)
                    }
                    _ => &file,
                };
                dir.join(format!("{stem}.d"))
            } else {
                let direct = f.with_extension("d");
                if direct.exists() {
                    return Some(direct);
                }
                return uplifted_bin_dep_info(f, dir);
            };
            d.exists().then_some(d)
        })
    }
}

/// Find the `<crate>-<hash>.d` (or `<bin>.d`) sibling of an uplifted binary `f`
/// by matching its `(dev, ino)` against entries in `dir/deps/` (layout v1) or
/// `dir/build/*/*/out/` (layout v2, Cargo 1.100+).
fn uplifted_bin_dep_info(bin: &Path, dir: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let target_meta = std::fs::metadata(bin).ok()?;
        let bin_name = bin.file_name()?.to_string_lossy();
        let underscored = bin_name.replace('-', "_");
        let prefix = format!("{underscored}-");
        let match_in_dir = |search_dir: &Path| -> Option<PathBuf> {
            for entry in std::fs::read_dir(search_dir).ok()?.flatten() {
                let name = entry.file_name();
                let Some(name_s) = name.to_str() else {
                    continue;
                };
                if name_s.ends_with(".d") {
                    continue;
                }
                if !name_s.starts_with(&prefix) && name_s != bin_name && name_s != underscored {
                    continue;
                }
                if let Ok(meta) = entry.metadata() {
                    if meta.dev() == target_meta.dev() && meta.ino() == target_meta.ino() {
                        let d = search_dir.join(format!("{name_s}.d"));
                        if d.exists() {
                            return Some(d);
                        }
                    }
                }
            }
            None
        };
        if let Some(found) = match_in_dir(&dir.join("deps")) {
            return Some(found);
        }
        // Build-dir layout v2: <profile>/build/<pkg>/<hash>/out/<bin>
        if let Ok(pkgs) = std::fs::read_dir(dir.join("build")) {
            for pkg in pkgs.flatten() {
                let Ok(hashes) = std::fs::read_dir(pkg.path()) else {
                    continue;
                };
                for hash in hashes.flatten() {
                    let out_dir = hash.path().join("out");
                    if out_dir.is_dir() {
                        if let Some(found) = match_in_dir(&out_dir) {
                            return Some(found);
                        }
                    }
                }
            }
        }
    }
    let _ = (bin, dir);
    None
}

/// Build (or find fresh) everything `cargo test --release` would run. Err
/// carries the compiler's own rendered errors when it does not build.
pub(crate) fn test_build() -> Result<Vec<Unit>, String> {
    let out = Command::new("cargo")
        .args(["test", "--release", "--no-run", "--message-format=json"])
        .current_dir(root())
        .output()
        .map_err(|e| format!("could not spawn cargo: {e}"))?;
    let mut units = Vec::new();
    let mut rendered = String::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match msg["reason"].as_str() {
            Some("compiler-artifact") => {
                let path = |v: &serde_json::Value| v.as_str().map(PathBuf::from);
                units.push(Unit {
                    package_dir: path(&msg["manifest_path"])
                        .and_then(|p| p.parent().map(Path::to_path_buf))
                        .unwrap_or_default(),
                    kind: msg["target"]["kind"][0]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    name: msg["target"]["name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    harness: msg["profile"]["test"].as_bool().unwrap_or(false),
                    executable: path(&msg["executable"]),
                    filenames: msg["filenames"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(path)
                        .collect(),
                });
            }
            Some("compiler-message") => {
                if let Some(r) = msg["message"]["rendered"].as_str() {
                    rendered.push_str(r);
                }
            }
            _ => {}
        }
    }
    if out.status.success() {
        Ok(units)
    } else {
        rendered.push_str(&String::from_utf8_lossy(&out.stderr));
        Err(rendered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uplifted_bin_dep_info_finds_hardlinked_deps_d_file() {
        let dir = std::env::temp_dir().join(format!("glyph-dep-info-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let deps = dir.join("deps");
        std::fs::create_dir_all(&deps).unwrap();

        let dep_bin = deps.join("g3d_stage-deadbeef");
        let dep_d = deps.join("g3d_stage-deadbeef.d");
        let uplifted = dir.join("g3d-stage");
        std::fs::write(&dep_bin, b"elf").unwrap();
        std::fs::write(&dep_d, b"g3d_stage: src/main.rs\n").unwrap();
        std::fs::hard_link(&dep_bin, &uplifted).unwrap();

        let unit = Unit {
            package_dir: dir.clone(),
            kind: "bin".into(),
            name: "g3d-stage".into(),
            harness: false,
            executable: Some(uplifted.clone()),
            filenames: vec![uplifted],
        };
        assert_eq!(unit.dep_info(), Some(dep_d));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dep_info_supports_build_dir_v2_out_libs_and_uplifted_bins() {
        let dir = std::env::temp_dir().join(format!("glyph-dep-info-v2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lib_out = dir.join("build/glyph-host/0123456789abcdef/out");
        let bin_out = dir.join("build/glyph-port/fedcba9876543210/out");
        std::fs::create_dir_all(&lib_out).unwrap();
        std::fs::create_dir_all(&bin_out).unwrap();

        let rlib = lib_out.join("libglyph_host-0123456789abcdef.rlib");
        let lib_d = lib_out.join("glyph_host-0123456789abcdef.d");
        std::fs::write(&rlib, b"rlib").unwrap();
        std::fs::write(&lib_d, b"lib: src/lib.rs\n").unwrap();
        let lib_unit = Unit {
            package_dir: dir.clone(),
            kind: "lib".into(),
            name: "glyph-host".into(),
            harness: false,
            executable: None,
            filenames: vec![rlib],
        };
        assert_eq!(lib_unit.dep_info(), Some(lib_d));

        let bin_inner = bin_out.join("g3d-stage");
        let bin_d = bin_out.join("g3d-stage.d");
        let uplifted = dir.join("g3d-stage");
        std::fs::write(&bin_inner, b"elf").unwrap();
        std::fs::write(&bin_d, b"bin: src/main.rs\n").unwrap();
        std::fs::hard_link(&bin_inner, &uplifted).unwrap();
        let bin_unit = Unit {
            package_dir: dir.clone(),
            kind: "bin".into(),
            name: "g3d-stage".into(),
            harness: false,
            executable: Some(uplifted.clone()),
            filenames: vec![uplifted],
        };
        assert_eq!(bin_unit.dep_info(), Some(bin_d));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
