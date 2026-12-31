//! What a packaged Stage carries, shared by the three ways one is made: `cargo glyph install`,
//! `cargo glyph bundle` (the macOS app and disk image) and `cargo glyph release` (the Linux
//! tarball). Which programs, which assets, which `g3d-termd`, and the small file operations a
//! package needs: explicit modes, and a rename over what is there so a running Stage keeps the
//! file it started with.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The atlas files Stage reads at run time. Named one by one, because a copy of the whole
/// directory ships whatever a build once left there: a checkout that ran before the full-sheet
/// mip cache was retired still holds one (`emoji-sheet.cache`, git-ignored, 379 MB where it was
/// measured).
pub const ATLAS_FILES: [&str; 5] = [
    "emoji-sheet.bin",
    "curves.bin",
    "glyphmap.bin",
    "glyphs.bin",
    "codepoints.bin",
];

/// The licence of the colour-emoji font `assets/atlas/emoji-sheet.bin` is baked from.
pub const EMOJI_FONT_LICENCE: &str = "tools/vendor/third-party/noto-emoji/LICENSE.txt";

/// Whether a file of `assets/fonts/` is one Stage ships: a font, or a font's licence.
fn is_font_asset(name: &str) -> bool {
    name.ends_with(".ttf") || name.ends_with(".txt")
}

/// Runs `cmd` with this process's stdio; `Err` names the program when it fails.
pub fn run(cmd: &mut Command) -> Result<(), String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let status = cmd
        .status()
        .map_err(|e| format!("failed to run {name}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{name} failed ({status})"))
    }
}

/// Runs `cmd` and returns its stdout; `Err` carries its stderr when it fails.
pub fn capture(cmd: &mut Command) -> Result<String, String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run {name}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "{name} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// `path` as this process's directory sees it.
pub fn absolutize(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// A file someone can run: a regular file (or a link to one) with an execute bit.
pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The path a new version of `dst` is written at before it is renamed over it.
fn beside(dst: &Path) -> PathBuf {
    let mut name = dst.file_name().unwrap_or_default().to_owned();
    name.push(".new");
    dst.with_file_name(name)
}

fn put(
    dst: &Path,
    mode: u32,
    fill: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("failed to write {}: {e}", dst.display());
    if let Some(dir) = dst.parent() {
        fs::create_dir_all(dir).map_err(failed)?;
    }
    let new = beside(dst);
    let _ = fs::remove_file(&new);
    fill(&new)
        .and_then(|()| fs::set_permissions(&new, fs::Permissions::from_mode(mode)))
        .and_then(|()| fs::rename(&new, dst))
        .map_err(|e| {
            let _ = fs::remove_file(&new);
            failed(e)
        })
}

/// Copies `src` to `dst` with `mode`, written beside it and renamed over.
pub fn install_file(src: &Path, dst: &Path, mode: u32) -> Result<(), String> {
    if !src.is_file() {
        return Err(format!("missing {}", src.display()));
    }
    put(dst, mode, |new| fs::copy(src, new).map(drop))
}

/// Writes `text` to `dst` with `mode`, written beside it and renamed over.
pub fn install_text(text: &str, dst: &Path, mode: u32) -> Result<(), String> {
    put(dst, mode, |new| {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(new)?
            .write_all(text.as_bytes())
    })
}

/// While held, files and directories this process and its children make are readable by whoever
/// receives them (umask 022), whatever umask the shell came with. The tool makes packages from
/// one thread, so the process-wide setting is that package's alone.
pub struct PublicUmask(libc::mode_t);

impl PublicUmask {
    pub fn set() -> Self {
        // SAFETY: umask(2) has no preconditions and cannot fail.
        Self(unsafe { libc::umask(0o022) })
    }
}

impl Drop for PublicUmask {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { libc::umask(self.0) };
    }
}

/// Puts the runtime resources into `share_dir`: [`ATLAS_FILES`], the emoji font's licence, the
/// fonts with theirs and the user guide, and nothing else those directories hold.
pub fn install_assets(repo: &Path, share_dir: &Path) -> Result<(), String> {
    for name in ATLAS_FILES {
        install_file(
            &repo.join("assets/atlas").join(name),
            &share_dir.join("atlas").join(name),
            0o644,
        )?;
    }
    install_file(
        &repo.join(EMOJI_FONT_LICENCE),
        &share_dir.join("atlas/NotoColorEmoji-LICENSE.txt"),
        0o644,
    )?;
    let fonts_src = repo.join("assets/fonts");
    let entries =
        fs::read_dir(&fonts_src).map_err(|e| format!("read_dir {}: {e}", fonts_src.display()))?;
    let mut copied = 0;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read_dir entry {}: {e}", fonts_src.display()))?;
        let name = entry.file_name();
        if entry.path().is_file() && name.to_str().is_some_and(is_font_asset) {
            install_file(&entry.path(), &share_dir.join("fonts").join(&name), 0o644)?;
            copied += 1;
        }
    }
    if copied == 0 {
        return Err(format!("no font assets found in {}", fonts_src.display()));
    }
    install_file(
        &repo.join("docs/stage-guide.md"),
        &share_dir.join("stage-guide.md"),
        0o644,
    )
}

/// The first line of a `BUILD` stamp made from a checkout: what was built, on which branch, when.
pub fn checkout_stamp(repo: &Path) -> String {
    let git = |args: &[&str]| capture(Command::new("git").args(args).current_dir(repo)).ok();
    let line = |text: Option<String>, otherwise: &str| {
        text.map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| otherwise.to_owned())
    };
    format!(
        "{} {} {}",
        line(
            git(&["describe", "--always", "--long", "--dirty"]),
            "unknown"
        ),
        line(git(&["rev-parse", "--abbrev-ref", "HEAD"]), "?"),
        line(
            capture(Command::new("date").arg("+%Y-%m-%d %H:%M")).ok(),
            "unknown time"
        ),
    )
}

/// A `BUILD` stamp. `tree` is how a dist build finds the checkout it was made in
/// (`glyph_text::checkout_root`); a package that leaves this machine has none.
pub fn build_stamp(stamp: &str, tree: Option<&Path>, profile: &str, termd: Option<&str>) -> String {
    let mut text = format!("{stamp}\n");
    if let Some(tree) = tree {
        text.push_str(&format!("tree {}\n", tree.display()));
    }
    text.push_str(&format!("profile {profile}\n"));
    if let Some(version) = termd {
        text.push_str(&format!("termd {version}\n"));
    }
    text
}

/// The `g3d-termd` a package carries: built in its own repository and copied from this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Termd {
    pub bin: PathBuf,
    /// Its client, when one sits beside it.
    pub g3d: Option<PathBuf>,
    /// What `make notices` wrote beside it.
    pub notices: Option<PathBuf>,
}

/// Where a `g3d-termd` is looked for, in order, when no flag names one.
fn termd_candidates(home: Option<&Path>, path: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let in_home = |rel: &str| home.map(|h| h.join(rel));
    in_home(".local/bin/g3d-termd")
        .into_iter()
        .chain(
            path.into_iter()
                .flat_map(std::env::split_paths)
                .map(|dir| dir.join("g3d-termd")),
        )
        .chain([PathBuf::from("/opt/homebrew/bin/g3d-termd")])
        .chain(in_home(".cargo/bin/g3d-termd"))
        .chain([PathBuf::from("/usr/local/bin/g3d-termd")])
        .collect()
}

impl Termd {
    /// The binary `flag` names, else `$G3D_TERMD_BIN` (what a running Stage reads too), else the
    /// first installed one. A named one that cannot be run is an error, not a reason to look on.
    pub fn find(flag: Option<&Path>) -> Result<Self, String> {
        let env = std::env::var_os("G3D_TERMD_BIN").filter(|v| !v.is_empty());
        let named = flag
            .map(|p| ("--termd-bin", p.to_path_buf()))
            .or_else(|| env.map(|p| ("G3D_TERMD_BIN", PathBuf::from(p))));
        if let Some((what, bin)) = named {
            return if is_executable(&bin) {
                Ok(Self::at(&bin))
            } else {
                Err(format!(
                    "{what} {} is not an executable file",
                    bin.display()
                ))
            };
        }
        termd_candidates(
            crate::dist::home_dir().as_deref(),
            std::env::var_os("PATH").as_deref(),
        )
        .iter()
        .find(|bin| is_executable(bin))
        .map(|bin| Self::at(bin))
        .ok_or_else(|| {
            "no g3d-termd to package: looked in ~/.local/bin, PATH, /opt/homebrew/bin, \
             ~/.cargo/bin and /usr/local/bin. Name one with --termd-bin PATH, or package without \
             it (--without-termd, for development only)"
                .to_owned()
        })
    }

    fn at(bin: &Path) -> Self {
        let bin = absolutize(bin);
        let beside = |bin: &Path| {
            bin.parent()
                .map(|dir| dir.join("g3d"))
                .filter(|g3d| is_executable(g3d))
        };
        let g3d = beside(&bin).or_else(|| beside(&fs::canonicalize(&bin).ok()?));
        let notices = crate::thirdparty::termd_notices_beside(&bin);
        Self { bin, g3d, notices }
    }

    /// `g3d-termd` and, when there is one, `g3d`.
    pub fn programs(&self) -> impl Iterator<Item = (&'static str, &Path)> {
        [
            Some(("g3d-termd", self.bin.as_path())),
            self.g3d.as_deref().map(|g3d| ("g3d", g3d)),
        ]
        .into_iter()
        .flatten()
    }

    /// The first line of its `--version`.
    pub fn version(&self) -> Option<String> {
        let text = capture(Command::new(&self.bin).arg("--version")).ok()?;
        let line = text.lines().next()?.trim();
        (!line.is_empty()).then(|| line.to_owned())
    }

    /// Whether it can leave this machine: its programs name no path into it, and its notices
    /// are there. Nothing here can rebuild it, so each error says what does.
    pub fn check_portable(&self, repo: &Path) -> Result<(), String> {
        let files: Vec<PathBuf> = self.programs().map(|(_, p)| p.to_path_buf()).collect();
        let paths = crate::dist::host_machine_paths(repo);
        crate::dist::check_files(&files, &paths).map_err(|found| {
            format!(
                "{found}\nthe g3d-termd binaries to package name this machine: `make` in \
                 g3d-termd's repository builds them without (--termd-bin PATH if that build is \
                 not the installed one)"
            )
        })?;
        if self.notices.is_none() {
            return Err(format!(
                "no {} beside {}: `make notices` in g3d-termd's repository writes it, for the \
                 build it has just made",
                crate::thirdparty::TERMD_NOTICES_FILE,
                self.bin.display()
            ));
        }
        Ok(())
    }

    /// Copies its programs into `bin_dir` and its notices, when it has them, into `share_dir`.
    pub fn install(&self, bin_dir: &Path, share_dir: &Path) -> Result<(), String> {
        for (name, src) in self.programs() {
            install_file(src, &bin_dir.join(name), 0o755)?;
        }
        if let Some(notices) = &self.notices {
            install_file(
                notices,
                &share_dir.join(crate::thirdparty::TERMD_NOTICES_FILE),
                0o644,
            )?;
        }
        Ok(())
    }
}

/// The directory under `target/` a profile builds into: its own name, but for cargo's `dev`.
fn profile_dir(profile: &str) -> &str {
    if profile == "dev" {
        "debug"
    } else {
        profile
    }
}

/// Builds [`crate::dist::DIST_BINS`] in `profile` and returns the directory they are in; with
/// `build` false, what that profile last built. `dist` goes through [`crate::dist::build_opts`],
/// so an install and a release share what `target/dist` holds.
pub fn stage_binaries(
    repo: &Path,
    profile: &str,
    build: bool,
    pgo: bool,
) -> Result<PathBuf, String> {
    stage_binaries_portable(repo, profile, build, pgo, false)
}

/// Like [`stage_binaries`], with `portable_isa` forwarded to [`crate::dist::build_opts`] so
/// portable Linux `x86_64` releases link with `ld.lld` and verify `<= x86-64-v2`.
pub fn stage_binaries_portable(
    repo: &Path,
    profile: &str,
    build: bool,
    pgo: bool,
    portable_isa: bool,
) -> Result<PathBuf, String> {
    if pgo && (!build || profile != "dist") {
        return Err("--pgo requires building the dist profile".to_owned());
    }
    let bins = crate::dist::DIST_BINS.map(str::to_owned);
    if build && profile == "dist" {
        if portable_isa {
            crate::dist::build_opts(repo, &bins, pgo, true)?;
        } else if pgo {
            crate::dist::build_with_pgo(repo, &bins)?;
        } else {
            crate::dist::build(repo, &bins)?;
        }
    } else if build {
        run(Command::new("cargo")
            .current_dir(repo)
            .env_remove("CARGO_TARGET_DIR")
            .args(["build", "--profile", profile])
            .args(["-p", "glyph-host", "-p", "glyph-port", "-p", "glyph-desk"])
            .args(bins.iter().map(|bin| format!("--bin={bin}"))))?;
    }
    let dir = repo.join("target").join(profile_dir(profile));
    if let Some(bin) = bins.iter().find(|bin| !is_executable(&dir.join(bin))) {
        return Err(format!(
            "missing {} (run without --no-build first)",
            dir.join(bin).display()
        ));
    }
    if portable_isa && cfg!(all(target_os = "linux", target_arch = "x86_64")) && !build {
        let paths: Vec<PathBuf> = bins.iter().map(|bin| dir.join(bin)).collect();
        crate::dist::check_portable_x86_64_isa_files(&paths)?;
    }
    Ok(dir)
}

/// A directory of a test's own, removed when it ends.
#[cfg(test)]
pub struct Scratch(pub PathBuf);

#[cfg(test)]
impl Scratch {
    pub fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("glyph-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(fs::canonicalize(dir).unwrap())
    }
}

#[cfg(test)]
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::root;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_file_is_replaced_by_rename_with_the_mode_asked_for() {
        let dir = Scratch::new("payload-install");
        let (src, dst) = (dir.0.join("src"), dir.0.join("sub/dst"));
        fs::write(&src, "new").unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o600)).unwrap();
        install_text("old", &dst, 0o644).unwrap();
        // What a running program holds open is the old file, whole, after the swap.
        let mut held = fs::File::open(&dst).unwrap();
        install_file(&src, &dst, 0o755).unwrap();
        let mut old = String::new();
        std::io::Read::read_to_string(&mut held, &mut old).unwrap();
        assert_eq!(old, "old");
        assert_eq!(fs::read_to_string(&dst).unwrap(), "new");
        assert_eq!(mode(&dst), 0o755);
        assert!(!beside(&dst).exists());
        let missing = install_file(&dir.0.join("nothing"), &dst, 0o644).unwrap_err();
        assert!(missing.contains("missing"), "{missing}");
        assert_eq!(fs::read_to_string(&dst).unwrap(), "new");
    }

    /// The asset list names files this tree has, and leaves the derived cache and the atlas's
    /// own documentation out.
    #[test]
    fn assets_are_the_tracked_atlas_bins_the_fonts_with_licences_and_the_guide() {
        assert!(is_font_asset("Cousine-Regular.ttf") && is_font_asset("Cousine-LICENSE.txt"));
        assert!(!is_font_asset("emoji-sheet.cache") && !is_font_asset("notes.md"));
        let out = Scratch::new("payload-assets");
        install_assets(&root(), &out.0).expect("copy");
        let names = |dir: &str| -> Vec<String> {
            let mut v: Vec<String> = fs::read_dir(out.0.join(dir))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        };
        let mut atlas: Vec<String> = ATLAS_FILES.iter().map(|&n| n.to_owned()).collect();
        atlas.push("NotoColorEmoji-LICENSE.txt".to_owned());
        atlas.sort();
        assert_eq!(names("atlas"), atlas);
        let fonts = names("fonts");
        assert!(fonts.iter().all(|n| is_font_asset(n)), "{fonts:?}");
        assert!(
            fonts.contains(&"Cousine-Regular.ttf".to_owned()),
            "{fonts:?}"
        );
        assert_eq!(mode(&out.0.join("stage-guide.md")), 0o644);
    }

    #[test]
    fn checkout_stamp_always_includes_commit_hash() {
        let stamp = checkout_stamp(&root());
        let first = stamp.split_whitespace().next().unwrap_or("");
        // `git describe --always --long --dirty` yields either `<tag>-<n>-g<hex>[-dirty]` or `<hex>[-dirty]`.
        let rev_part = first
            .strip_suffix("-dirty")
            .unwrap_or(first)
            .rsplit("-g")
            .next()
            .unwrap_or("");
        assert!(
            rev_part.len() >= 7 && rev_part.bytes().all(|b| b.is_ascii_hexdigit()),
            "checkout_stamp must carry a commit hash even on exact tags; got {stamp:?}"
        );
    }

    #[test]
    fn a_stamp_names_the_tree_only_when_it_has_one() {
        assert_eq!(
            build_stamp(
                "abc main",
                Some(Path::new("/srv/tree")),
                "dist",
                Some("t 1")
            ),
            "abc main\ntree /srv/tree\nprofile dist\ntermd t 1\n"
        );
        assert_eq!(
            build_stamp("abc main", None, "dist", None),
            "abc main\nprofile dist\n"
        );
    }

    #[test]
    fn termd_is_found_with_what_sits_beside_it_or_beside_what_it_links_to() {
        let dir = Scratch::new("payload-termd");
        let (real, links) = (dir.0.join("real"), dir.0.join("links"));
        install_text("#!", &real.join("g3d-termd"), 0o755).unwrap();
        install_text("#!", &real.join("g3d"), 0o755).unwrap();
        fs::create_dir_all(&links).unwrap();
        std::os::unix::fs::symlink(real.join("g3d-termd"), links.join("g3d-termd")).unwrap();
        let found = Termd::find(Some(&links.join("g3d-termd"))).unwrap();
        assert_eq!(found.g3d, Some(real.join("g3d")));
        assert_eq!(found.notices, None);
        assert_eq!(found.programs().count(), 2);
        // Clean programs without notices still cannot leave this machine.
        let refused = found.check_portable(Path::new("/srv/tree")).unwrap_err();
        assert!(refused.contains("make notices"), "{refused}");
        let named = install_text(
            &format!("x {} x", crate::dist::home_dir().unwrap().display()),
            &real.join("g3d"),
            0o755,
        )
        .and_then(|()| found.check_portable(Path::new("/srv/tree")))
        .unwrap_err();
        assert!(named.contains("1 path(s) into this machine"), "{named}");
        // A named one that is not there is an error, whatever is installed.
        let err = Termd::find(Some(&dir.0.join("nothing"))).unwrap_err();
        assert!(err.contains("--termd-bin"), "{err}");
    }

    #[test]
    fn the_local_install_is_looked_at_before_path() {
        let found = termd_candidates(Some(Path::new("/h")), Some("/a:/b".as_ref()));
        let found: Vec<&str> = found.iter().filter_map(|p| p.to_str()).collect();
        assert_eq!(
            found,
            [
                "/h/.local/bin/g3d-termd",
                "/a/g3d-termd",
                "/b/g3d-termd",
                "/opt/homebrew/bin/g3d-termd",
                "/h/.cargo/bin/g3d-termd",
                "/usr/local/bin/g3d-termd",
            ]
        );
    }
}
