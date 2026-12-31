//! `Glyph3D Stage.app`, and the disk image it travels in (`cargo glyph bundle`, macOS).
//!
//! ```text
//! <out>/Glyph3D Stage.app/Contents/
//!   Info.plist  PkgInfo
//!   MacOS/      glyph3d-stage stagectl g3d-stage g3d-desk [g3d-termd [g3d]]
//!   Resources/  AppIcon.icns BUILD stage-guide.md atlas/ fonts/
//!               THIRD-PARTY-NOTICES.txt            (--portable)
//!               g3d-termd-THIRD-PARTY-NOTICES.txt  (when found beside g3d-termd)
//! <out>/glyph3d-stage.png                          (the icon, 512x512)
//! <out>/Glyph3D-Stage-<version>-<arch>.dmg         (--dmg)
//! ```
//!
//! Everything that can be refused is refused before the build, and the app is made in a work
//! directory and renamed into place once it is signed, verified and (when asked) notarized, so
//! a run that fails leaves the last good bundle where it was.

use crate::paths::root as workspace_root;
use crate::payload::{self, capture, install_file, install_text, run, PublicUmask, Termd};
use clap::Args;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// The application's name: the bundle's, the disk image's volume's and what `open -a` takes.
pub const APP_NAME: &str = "Glyph3D Stage";

/// CLI flags for `cargo glyph bundle`.
#[derive(Args, Debug, Clone)]
pub struct BundleArgs {
    /// Cargo profile to build and bundle (`release` is the edit loop's: quicker to build,
    /// slower to run).
    #[arg(long, default_value = "dist", value_name = "NAME")]
    pub profile: String,
    /// Build Stage with 2-stage LLVM Profile-Guided Optimization (requires `--profile dist`).
    #[arg(long, conflicts_with = "no_build")]
    pub pgo: bool,
    /// Bundle what that profile last built.
    #[arg(long)]
    pub no_build: bool,
    /// The g3d-termd to bundle, with the g3d beside it (default: $G3D_TERMD_BIN, else the
    /// installed one).
    #[arg(long, value_name = "PATH", conflicts_with = "without_termd")]
    pub termd_bin: Option<PathBuf>,
    /// Bundle no g3d-termd (development only: the app's terminals then need one installed).
    #[arg(long)]
    pub without_termd: bool,
    /// Icon image to use in place of the generated one.
    #[arg(long, value_name = "PATH")]
    pub icon: Option<PathBuf>,
    /// Output directory (default: target/bundle).
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,
    /// Codesign identity. `auto` takes the keychain's first "Developer ID Application" one and
    /// falls back to ad hoc; `-` is ad hoc.
    #[arg(
        long,
        default_value = "auto",
        value_name = "IDENTITY",
        allow_hyphen_values = true
    )]
    pub sign: String,
    /// Also pack a disk image (default: `<out>/Glyph3D-Stage-<version>-<arch>.dmg`).
    #[arg(long, value_name = "PATH", num_args = 0..=1)]
    pub dmg: Option<Option<PathBuf>>,
    /// Notarize and staple the app (and the disk image) through this notarytool keychain
    /// profile.
    #[arg(long, value_name = "PROFILE")]
    pub notarize: Option<String>,
    /// A bundle that leaves this machine: no `tree` line in BUILD, no binary that names this
    /// machine (g3d-termd's too), and the third-party notices of everything inside.
    #[arg(long)]
    pub portable: bool,
    /// Version to stamp (default: crates/glyph-host/Cargo.toml's).
    #[arg(long, value_name = "VERSION")]
    pub version: Option<String>,
}

/// A codesign identity: what `--sign` takes, and what to call it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    id: String,
    label: String,
}

impl Identity {
    fn ad_hoc() -> Self {
        Self {
            id: "-".to_owned(),
            label: "ad hoc (-)".to_owned(),
        }
    }

    fn is_ad_hoc(&self) -> bool {
        self.id == "-"
    }

    fn resolve(arg: &str) -> Result<Self, String> {
        match arg {
            "-" => Ok(Self::ad_hoc()),
            "auto" => {
                let listed = capture(Command::new("/usr/bin/security").args([
                    "find-identity",
                    "-v",
                    "-p",
                    "codesigning",
                ]))?;
                Ok(developer_id(&listed).unwrap_or_else(Self::ad_hoc))
            }
            named => Ok(Self {
                id: named.to_owned(),
                label: named.to_owned(),
            }),
        }
    }

    /// Signs one file or bundle: ad hoc plainly, a Developer ID with the hardened runtime and a
    /// secure timestamp, which notarization requires.
    fn sign(&self, target: &Path) -> Result<(), String> {
        let mut cmd = Command::new("/usr/bin/codesign");
        cmd.arg("--force");
        if !self.is_ad_hoc() {
            cmd.args(["--options", "runtime", "--timestamp"]);
        }
        run(cmd.args(["--sign", &self.id]).arg(target)).map_err(|e| {
            let hint = if self.is_ad_hoc() {
                String::new()
            } else {
                aqua_session_hint(&launchctl_managername())
            };
            format!(
                "{e} on {} with identity {}{hint}",
                target.display(),
                self.label
            )
        })
    }
}

/// The login session this shell belongs to on macOS; `"Aqua"` is the GUI session whose login
/// keychain is unlocked.
fn launchctl_managername() -> String {
    capture(Command::new("/bin/launchctl").arg("managername"))
        .map_or_else(|_| "unknown".to_owned(), |name| name.trim().to_owned())
}

/// Actionable hint appended to a codesign failure when the shell is not in the GUI `Aqua` session.
fn aqua_session_hint(session: &str) -> String {
    if session == "Aqua" {
        String::new()
    } else {
        format!(
            "\nThis shell is not in the Mac's GUI login session (launchctl managername: {session}), \
             and only there is the login keychain unlocked. Build in a terminal on the Mac or in a \
             g3d-termd daemon started from an Aqua LaunchAgent."
        )
    }
}

/// Diagnose why `security find-identity -v -p codesigning` found no valid Developer ID identity,
/// inspecting the unfiltered listing (`-p codesigning`) for expired or revoked certificates.
fn diagnose_missing_developer_id(all_listed: &str) -> String {
    let invalid: Vec<&str> = all_listed
        .lines()
        .filter_map(|line| {
            let (number, rest) = line.trim().split_once(") ")?;
            number.parse::<u32>().ok()?;
            let (_, name) = rest.split_once(' ')?;
            name.contains("Developer ID Application:").then_some(name)
        })
        .collect();
    if invalid.is_empty() {
        return "no Developer ID Application identity in this keychain".to_owned();
    }
    let names: String = invalid.iter().map(|n| format!("\n  {n}")).collect();
    if names.contains("CERT_EXPIRED") {
        format!(
            "the Developer ID Application certificate has expired:{names}\nRenew it in Xcode \
             (Settings > Accounts > Manage Certificates), then try again."
        )
    } else if names.contains("CERT_REVOKED") {
        format!(
            "the Developer ID Application certificate has been revoked:{names}\nReplace it in \
             Xcode (Settings > Accounts > Manage Certificates), then try again."
        )
    } else {
        format!(
            "no valid Developer ID Application identity; the keychain has these, which are not:\
             {names}\nFix or replace the certificate in Xcode, or pass --sign IDENTITY."
        )
    }
}

/// The first "Developer ID Application" identity `security find-identity` lists. An "Apple
/// Distribution" one is never picked: it signs for the App Store, not for a download.
fn developer_id(listed: &str) -> Option<Identity> {
    listed.lines().find_map(|line| {
        // `  1) <40 hex digits> "<name>"`
        let (head, rest) = line.split_once('"')?;
        let label = rest.split_once('"')?.0;
        let id = head.split_whitespace().last()?;
        (label.starts_with("Developer ID Application:")
            && id.len() == 40
            && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| Identity {
            id: id.to_owned(),
            label: label.to_owned(),
        })
    })
}

/// The oldest macOS a program runs on: `minos` of its `LC_BUILD_VERSION`, from `otool -l`.
fn min_macos(load_commands: &str) -> Option<&str> {
    load_commands
        .lines()
        .skip_while(|line| !line.contains("LC_BUILD_VERSION"))
        .find_map(|line| line.trim().strip_prefix("minos "))
        .map(str::trim)
}

/// The libraries `otool -L` lists that a Mac without this one's Homebrew does not have.
fn foreign_libraries(listed: &str) -> Vec<&str> {
    const SYSTEM: [&str; 5] = [
        "/usr/lib/",
        "/System/Library/",
        "@rpath/",
        "@executable_path/",
        "@loader_path/",
    ];
    listed
        .lines()
        .filter(|line| line.starts_with(char::is_whitespace))
        .filter_map(|line| line.split_whitespace().next())
        .filter(|lib| !SYSTEM.iter().any(|dir| lib.starts_with(dir)))
        .collect()
}

fn check_program(name: &str, bin: &Path, arch: &str) -> Result<(), String> {
    let archs = capture(Command::new("/usr/bin/lipo").arg("-archs").arg(bin))?;
    if !archs.split_whitespace().any(|a| a == arch) {
        return Err(format!(
            "{name} ({}) is built for {}, not {arch}",
            bin.display(),
            archs.trim()
        ));
    }
    let linked = capture(Command::new("/usr/bin/otool").arg("-L").arg(bin))?;
    for lib in foreign_libraries(&linked) {
        eprintln!("WARN  {name} links {lib}, which another Mac may not have");
    }
    Ok(())
}

/// Over ssh a Mac with only the command line tools may have no selected developer directory,
/// and then `xcrun` and `otool` find nothing.
fn select_developer_dir() {
    const CLT: &str = "/Library/Developer/CommandLineTools";
    if std::env::var_os("DEVELOPER_DIR").is_none()
        && capture(Command::new("/usr/bin/xcode-select").arg("-p")).is_err()
        && Path::new(CLT).is_dir()
    {
        eprintln!("note  no developer directory is selected; using {CLT}");
        std::env::set_var("DEVELOPER_DIR", CLT);
    }
}

/// The version of the crate Stage's binary is built from.
fn stage_version(repo: &Path) -> Result<String, String> {
    let manifest = repo.join("crates/glyph-host/Cargo.toml");
    let text = fs::read_to_string(&manifest)
        .map_err(|e| format!("failed to read {}: {e}", manifest.display()))?;
    let table: toml::Table =
        toml::from_str(&text).map_err(|e| format!("{}: {e}", manifest.display()))?;
    table
        .get("package")
        .and_then(|p| p.get("version"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("{} names no version", manifest.display()))
}

fn info_plist(version: &str, min_macos: &str) -> String {
    let escape = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let (v, m) = (escape(version), escape(min_macos));
    let strings = [
        ("CFBundleDevelopmentRegion", "en"),
        ("CFBundleDisplayName", APP_NAME),
        ("CFBundleExecutable", "glyph3d-stage"),
        ("CFBundleIconFile", "AppIcon"),
        ("CFBundleIdentifier", "dev.glyph3d.stage"),
        ("CFBundleInfoDictionaryVersion", "6.0"),
        ("CFBundleName", APP_NAME),
        ("CFBundlePackageType", "APPL"),
        ("CFBundleShortVersionString", &v),
        ("CFBundleSignature", "????"),
        ("CFBundleVersion", &v),
        (
            "LSApplicationCategoryType",
            "public.app-category.developer-tools",
        ),
        ("LSMinimumSystemVersion", &m),
    ];
    let mut text = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n",
    );
    for (key, value) in strings {
        text.push_str(&format!(
            "    <key>{key}</key>\n    <string>{value}</string>\n"
        ));
    }
    for key in [
        "NSHighResolutionCapable",
        "NSSupportsAutomaticGraphicsSwitching",
    ] {
        text.push_str(&format!("    <key>{key}</key>\n    <true/>\n"));
    }
    text.push_str("</dict>\n</plist>\n");
    text
}

/// Scales `src` to `px` square, as a PNG.
fn scale_png(src: &Path, px: u32, dst: &Path) -> Result<(), String> {
    let px = px.to_string();
    // sips prints both paths on stdout; `capture` keeps it for an error.
    capture(
        Command::new("/usr/bin/sips")
            .args(["-s", "format", "png", "-z", &px, &px])
            .arg(src)
            .arg("--out")
            .arg(dst),
    )
    .map(drop)
}

/// Writes `AppIcon.icns` and returns the 512-pixel PNG it holds.
fn make_icon(given: Option<&Path>, work: &Path, icns: &Path) -> Result<PathBuf, String> {
    let master = work.join("icon-1024.png");
    match given {
        Some(icon) if !icon.is_file() => {
            return Err(format!("--icon {} does not exist", icon.display()))
        }
        Some(icon) => scale_png(icon, 1024, &master)?,
        None => crate::stage_icon::write_stage_icon(&master, 1024)?,
    }
    let iconset = work.join("AppIcon.iconset");
    fs::create_dir_all(&iconset).map_err(|e| format!("{}: {e}", iconset.display()))?;
    for size in [16, 32, 128, 256, 512] {
        scale_png(
            &master,
            size,
            &iconset.join(format!("icon_{size}x{size}.png")),
        )?;
        scale_png(
            &master,
            size * 2,
            &iconset.join(format!("icon_{size}x{size}@2x.png")),
        )?;
    }
    run(Command::new("/usr/bin/iconutil")
        .args(["-c", "icns"])
        .arg(&iconset)
        .arg("-o")
        .arg(icns))?;
    Ok(iconset.join("icon_512x512.png"))
}

/// Submits `file` to Apple, then staples the ticket to `target` and validates it.
fn notarize(profile: &str, file: &Path, target: &Path) -> Result<(), String> {
    let xcrun = || Command::new("/usr/bin/xcrun");
    run(xcrun().args(["notarytool", "submit"]).arg(file).args([
        "--keychain-profile",
        profile,
        "--wait",
    ]))?;
    run(xcrun().args(["stapler", "staple"]).arg(target))?;
    run(xcrun().args(["stapler", "validate"]).arg(target))
}

const DMG_README: &str = r#"Glyph3D Stage for macOS
=======================

Install
-------
1. Drag "Glyph3D Stage.app" onto the "Applications" shortcut in this disk image
   (or copy it into ~/Applications).
2. Open "Glyph3D Stage" from Applications, Spotlight, or a terminal:
     open -a "Glyph3D Stage"

Optional command-line tools
---------------------------
The application carries `g3d-stage` (starts Stage), `stagectl` (controls a running
one), `g3d-desk` (desktop KVM/snapshot host daemon) and, when packaged with them,
`g3d-termd` and `g3d`. To have one on your PATH, link it from a directory that is
on it:

  ln -sfn "/Applications/Glyph3D Stage.app/Contents/MacOS/stagectl" ~/.local/bin/stagectl

User Guide
----------
Press Cmd+K inside Stage and choose "Open User Guide", or read
`Glyph3D Stage.app/Contents/Resources/stage-guide.md`.
"#;

fn make_dmg(
    app: &Path,
    dmg: &Path,
    work: &Path,
    identity: &Identity,
    profile: Option<&str>,
) -> Result<(), String> {
    let stage = work.join("dmg");
    fs::create_dir_all(&stage).map_err(|e| format!("{}: {e}", stage.display()))?;
    // ditto keeps the signatures and a stapled ticket intact.
    run(Command::new("/usr/bin/ditto")
        .arg(app)
        .arg(stage.join(format!("{APP_NAME}.app"))))?;
    std::os::unix::fs::symlink("/Applications", stage.join("Applications"))
        .map_err(|e| format!("failed to link /Applications: {e}"))?;
    install_text(DMG_README, &stage.join("README.txt"), 0o644)?;

    println!("==> Packing {}", dmg.display());
    let new = work.join("stage.dmg");
    run(Command::new("/usr/bin/hdiutil")
        .args(["create", "-quiet", "-volname", APP_NAME, "-srcfolder"])
        .arg(&stage)
        .args(["-ov", "-format", "UDZO", "-imagekey", "zlib-level=9"])
        .arg(&new))?;
    if !identity.is_ad_hoc() {
        run(Command::new("/usr/bin/codesign")
            .args(["--force", "--timestamp", "--sign", &identity.id])
            .arg(&new))?;
        run(Command::new("/usr/bin/codesign")
            .args(["--verify", "--verbose=2"])
            .arg(&new))?;
    }
    if let Some(profile) = profile {
        println!("==> Notarizing the disk image (profile {profile})");
        notarize(profile, &new, &new)?;
        run(Command::new("/usr/sbin/spctl")
            .args(["-a", "-t", "open", "--context", "context:primary-signature"])
            .arg("-vv")
            .arg(&new))?;
    }
    if let Some(dir) = dmg.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    install_file(&new, dmg, 0o644)
}

/// Removes a work directory when the run ends, however it ends.
struct Work(PathBuf);

impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Makes the bundle `args` asks for and returns the application's path.
pub fn bundle(repo: &Path, args: &BundleArgs) -> Result<PathBuf, String> {
    if args.pgo && args.profile != "dist" {
        return Err("--pgo requires --profile dist".to_owned());
    }
    if std::env::consts::OS != "macos" {
        return Err(
            "a bundle is a macOS application, made on a Mac (sips, iconutil, codesign)".to_owned(),
        );
    }
    let _umask = PublicUmask::set();
    select_developer_dir();
    let arch = capture(Command::new("/usr/bin/uname").arg("-m"))?;
    let arch = arch.trim();
    let identity = Identity::resolve(&args.sign)?;
    if let Some(profile) = args.notarize.as_deref().filter(|_| identity.is_ad_hoc()) {
        let reason =
            capture(Command::new("/usr/bin/security").args(["find-identity", "-p", "codesigning"]))
                .map(|all| diagnose_missing_developer_id(&all))
                .unwrap_or_else(|_| "found none in this keychain".to_owned());
        return Err(format!(
            "--notarize {profile} needs a \"Developer ID Application\" identity, and --sign {} \
             failed: {reason}",
            args.sign
        ));
    }
    let termd = if args.without_termd {
        None
    } else {
        Some(Termd::find(args.termd_bin.as_deref())?)
    };
    if let Some(termd) = &termd {
        for (name, bin) in termd.programs() {
            check_program(name, bin, arch)?;
        }
        if args.portable {
            termd.check_portable(repo)?;
        }
    }
    let version = match &args.version {
        Some(version) => version.clone(),
        None => stage_version(repo)?,
    };

    let build_label = if args.pgo {
        "dist+pgo"
    } else {
        args.profile.as_str()
    };
    println!("==> Building the {build_label} profile");
    let built = payload::stage_binaries(repo, &args.profile, !args.no_build, args.pgo)?;
    let programs = crate::dist::DIST_BINS.map(|bin| built.join(bin));
    for (name, bin) in crate::dist::DIST_BINS.iter().zip(&programs) {
        check_program(name, bin, arch)?;
    }
    if args.portable {
        // Whatever built them: --no-build takes what is there.
        let paths = crate::dist::host_machine_paths(repo);
        crate::dist::check_files(&programs, &paths)?;
    }

    let out = args
        .out
        .as_deref()
        .map_or_else(|| repo.join("target/bundle"), payload::absolutize);
    // Beside the result, so the finished app is renamed into place, not copied.
    let work = Work(out.join(format!(".work-{}", std::process::id())));
    let app = work.0.join(format!("{APP_NAME}.app"));
    let contents = app.join("Contents");
    let (bin_dir, resources) = (contents.join("MacOS"), contents.join("Resources"));
    fs::create_dir_all(&resources).map_err(|e| format!("{}: {e}", resources.display()))?;

    println!("==> Staging {APP_NAME}.app");
    for (name, bin) in crate::dist::DIST_BINS.iter().zip(&programs) {
        install_file(bin, &bin_dir.join(name), 0o755)?;
    }
    payload::install_assets(repo, &resources)?;
    if let Some(termd) = &termd {
        println!("    g3d-termd from {}", termd.bin.display());
        termd.install(&bin_dir, &resources)?;
    }
    if args.portable {
        let notices = resources.join(crate::thirdparty::NOTICES_FILE);
        let listed = crate::thirdparty::write_notices(repo, &notices)?;
        println!(
            "    {listed} crates listed in {}",
            crate::thirdparty::NOTICES_FILE
        );
    }
    let stamp_profile = crate::dist::dist_profile_label(repo, &args.profile);
    let stamp = payload::build_stamp(
        &payload::checkout_stamp(repo),
        (!args.portable).then_some(repo),
        &stamp_profile,
        termd.as_ref().and_then(Termd::version).as_deref(),
    );
    install_text(&stamp, &resources.join("BUILD"), 0o644)?;
    let icon = make_icon(
        args.icon.as_deref(),
        &work.0,
        &resources.join("AppIcon.icns"),
    )?;
    install_text("APPL????", &contents.join("PkgInfo"), 0o644)?;
    let load_commands = capture(Command::new("/usr/bin/otool").arg("-l").arg(&programs[0]))?;
    let min_macos = min_macos(&load_commands)
        .ok_or_else(|| format!("{} names no minimum macOS", programs[0].display()))?;
    let plist = contents.join("Info.plist");
    install_text(&info_plist(&version, min_macos), &plist, 0o644)?;
    capture(Command::new("/usr/bin/plutil").arg("-lint").arg(&plist))?;

    // Finder info and quarantine marks would be sealed into the signature, or refused by it.
    run(Command::new("/usr/bin/xattr").arg("-cr").arg(&app))?;
    println!("==> Signing, inside out, as {}", identity.label);
    let termd_names = termd
        .iter()
        .flat_map(|t| t.programs().map(|(name, _)| name));
    // The main executable is signed again with the bundle, whose seal it carries.
    for name in termd_names.chain(crate::dist::DIST_BINS.iter().rev().copied()) {
        identity.sign(&bin_dir.join(name))?;
    }
    identity.sign(&app)?;
    run(Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict", "--verbose=2"])
        .arg(&app))?;

    if let Some(profile) = &args.notarize {
        println!("==> Notarizing {APP_NAME}.app (profile {profile})");
        let zip = work.0.join("Glyph3D-Stage.zip");
        run(Command::new("/usr/bin/ditto")
            .args(["-c", "-k", "--keepParent"])
            .arg(&app)
            .arg(&zip))?;
        notarize(profile, &zip, &app)?;
        run(Command::new("/usr/sbin/spctl")
            .args(["-a", "-t", "exec", "-vv"])
            .arg(&app))?;
    }

    let installed = out.join(format!("{APP_NAME}.app"));
    swap_dir(&app, &installed)?;
    install_file(&icon, &out.join("glyph3d-stage.png"), 0o644)?;

    let dmg = match &args.dmg {
        None => None,
        Some(path) => {
            let name = format!("Glyph3D-Stage-{version}-{arch}.dmg");
            let path = match path.as_deref().map(payload::absolutize) {
                Some(dir) if dir.is_dir() => dir.join(name),
                Some(file) => file,
                None => out.join(name),
            };
            make_dmg(
                &installed,
                &path,
                &work.0,
                &identity,
                args.notarize.as_deref(),
            )?;
            Some(path)
        }
    };
    println!(
        "==> Built {} ({version}, {arch}, macOS {min_macos} and later, signed: {})",
        installed.display(),
        identity.label
    );
    if termd.is_none() {
        println!("WARN  no g3d-termd inside (--without-termd): its terminals need one installed");
    }
    if let Some(dmg) = &dmg {
        println!("    disk image: {}", dmg.display());
    }
    Ok(installed)
}

/// Moves the directory `new` to `dst`, putting back what was there if that fails. Both are on
/// one volume, so a program running from the old one keeps its files until it exits.
pub fn swap_dir(new: &Path, dst: &Path) -> Result<(), String> {
    let mut name = std::ffi::OsString::from(".");
    name.push(dst.file_name().unwrap_or_default());
    name.push(".old");
    let old = dst.with_file_name(name);
    let failed = |e: std::io::Error| format!("failed to replace {}: {e}", dst.display());
    if old.exists() {
        fs::remove_dir_all(&old).map_err(failed)?;
    }
    let had = dst.exists();
    if had {
        fs::rename(dst, &old).map_err(failed)?;
    }
    if let Err(e) = fs::rename(new, dst) {
        if had {
            fs::rename(&old, dst).map_err(failed)?;
        }
        return Err(failed(e));
    }
    if had {
        fs::remove_dir_all(&old).map_err(failed)?;
    }
    Ok(())
}

/// Entry point for `cargo glyph bundle`.
pub fn run_bundle(args: &BundleArgs) -> ExitCode {
    match bundle(&workspace_root(), args) {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("FAIL  {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::Scratch;

    #[test]
    fn auto_signing_takes_a_developer_id_and_never_a_store_identity() {
        let hex = "0123456789ABCDEF0123456789ABCDEF01234567";
        let store = format!("  1) {hex} \"Apple Distribution: Someone (TEAM)\"\n");
        assert_eq!(developer_id(&store), None);
        let both = format!("{store}  2) {hex} \"Developer ID Application: Someone (TEAM)\"\n     2 valid identities found\n");
        assert_eq!(
            developer_id(&both),
            Some(Identity {
                id: hex.to_owned(),
                label: "Developer ID Application: Someone (TEAM)".to_owned()
            })
        );
        assert_eq!(developer_id("     0 valid identities found\n"), None);
    }

    #[test]
    fn signing_diagnostics_name_expired_revoked_and_non_aqua_sessions() {
        let hex = "0123456789ABCDEF0123456789ABCDEF01234567";
        let expired = format!(
            "  1) {hex} \"Developer ID Application: Someone (TEAM)\" (CSSMERR_TP_CERT_EXPIRED)\n"
        );
        let msg = diagnose_missing_developer_id(&expired);
        assert!(msg.contains("has expired") && msg.contains("Developer ID Application:"));
        assert!(!msg.contains(hex));

        let revoked = format!(
            "  1) {hex} \"Developer ID Application: Someone (TEAM)\" (CSSMERR_TP_CERT_REVOKED)\n"
        );
        assert!(diagnose_missing_developer_id(&revoked).contains("has been revoked"));
        assert!(diagnose_missing_developer_id("     0 identities found\n")
            .contains("no Developer ID Application identity"));

        assert_eq!(aqua_session_hint("Aqua"), "");
        let bg = aqua_session_hint("Background");
        assert!(bg.contains("Background") && bg.contains("Aqua"));
    }

    #[test]
    fn otool_output_is_read_for_the_oldest_macos_and_foreign_libraries() {
        let load = "Load command 9\n      cmd LC_VERSION\n    minos 1.0\n      cmd LC_BUILD_VERSION\n  cmdsize 32\n platform 1\n    minos 11.0\n      sdk 27.0\n";
        assert_eq!(min_macos(load), Some("11.0"));
        assert_eq!(min_macos("Load command 0\n"), None);
        let linked = "/x/opt/bin/stage:\n\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)\n\t/opt/homebrew/lib/libpng.dylib (compatibility version 1.0.0)\n\t@rpath/a.dylib (x)\n";
        assert_eq!(
            foreign_libraries(linked),
            ["/opt/homebrew/lib/libpng.dylib"]
        );
    }

    #[test]
    fn the_plist_names_the_program_and_escapes_the_version() {
        let text = info_plist("1.0<&>", "11.0");
        assert!(text.contains("<string>1.0&lt;&amp;&gt;</string>"), "{text}");
        assert!(text.contains("<key>CFBundleExecutable</key>\n    <string>glyph3d-stage</string>"));
        assert!(text.contains("<key>LSMinimumSystemVersion</key>\n    <string>11.0</string>"));
        assert!(!stage_version(&workspace_root()).unwrap().is_empty());
    }

    #[test]
    fn a_directory_is_swapped_whole_and_kept_when_the_new_one_is_missing() {
        let dir = Scratch::new("bundle-swap");
        let (new, dst) = (dir.0.join("new"), dir.0.join("Some App.app"));
        for round in ["first", "second"] {
            fs::create_dir_all(&new).unwrap();
            fs::write(new.join(round), "").unwrap();
            swap_dir(&new, &dst).unwrap();
        }
        assert!(dst.join("second").exists() && !dst.join("first").exists());
        assert!(swap_dir(&new, &dst).is_err(), "nothing to move in");
        assert!(dst.join("second").exists(), "the old one is put back");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn bundle_rejects_pgo_with_non_dist_profile() {
        let err = bundle(
            &workspace_root(),
            &BundleArgs {
                profile: "release".to_owned(),
                pgo: true,
                no_build: false,
                termd_bin: None,
                without_termd: true,
                icon: None,
                out: None,
                sign: "-".to_owned(),
                dmg: None,
                notarize: None,
                portable: false,
                version: None,
            },
        )
        .unwrap_err();
        assert!(err.contains("--pgo requires --profile dist"), "{err}");
    }
}
