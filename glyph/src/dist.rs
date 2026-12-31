//! The one way a `dist` build is made (`cargo glyph dist`).
//!
//! `dist` is the profile an install and a release run (Cargo.toml). Built through here, a
//! binary carries no path into the machine that built it:
//!
//! - `--remap-path-prefix` rewrites the build user's home, cargo's home and this checkout in
//!   every path rustc writes. The panic locations of registry and git dependencies are
//!   absolute paths: one Stage binary held 610 strings naming the home directory, all but two
//!   of them these (measured 2026-12-21, on the macOS laptop).
//! - `--cfg glyph_dist` compiles `glyph_text::checkout_root`'s compile-time path out: the other
//!   two.
//! - The toolchain's own sources are remapped to `/rustc/<commit hash>`, which is how the
//!   prebuilt standard library already spells them (84 strings in the same binary). The other
//!   64 were of generic code instantiated here, and read as wherever this host's package manager
//!   unpacked `rust-src`. Nothing reads that path at run time; this gives a release one spelling
//!   for the standard library, the same from any host with the same toolchain.
//! - The profile strips debug info, which on macOS is what names every object file by its
//!   absolute path under `target/`.
//!
//! Afterwards every binary is read back, and the build fails if the home directory or this
//! checkout is still named in one. A host whose own configuration displaces the flags is then
//! a red build, not a quiet leak.
//!
//! The flags travel as `--config target.'cfg(all())'.rustflags=[..]`. Cargo joins that with a
//! host's own `target.*.rustflags` (a linker argument, say); `build.rustflags` beside one would
//! be dropped whole. `RUSTFLAGS` in the environment outranks both, so it is removed for this
//! build: a dist build takes its flags from here and from files, not from a shell.
//!
//! `cargo build --profile dist` by hand still works and still leaves the paths in: it is this
//! command's build that `cargo glyph install`, `bundle` and `release` run. Flags that
//! differ rebuild the whole profile, which is the other reason to have one door.

use crate::paths::root as workspace_root;
use clap::Args;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// What a dist build makes when no `--bin` names one: Stage, its control client, its launcher,
/// and its zero-idle desktop KVM daemon.
pub const DIST_BINS: [&str; 4] = ["glyph3d-stage", "stagectl", "g3d-stage", "g3d-desk"];

/// Headless CPU training binary built in Stage 1 of `cargo glyph dist --pgo` (never installed).
pub const PGO_TRAIN_BIN: &str = "glyph-pgo-train";

/// CLI flags for `cargo glyph dist`.
#[derive(Args, Debug, Clone)]
pub struct DistArgs {
    /// Binary to build; repeat for several (default: glyph3d-stage, stagectl, g3d-stage and g3d-desk).
    #[arg(long = "bin", value_name = "NAME", conflicts_with = "check")]
    pub bins: Vec<String>,
    /// Build with 3-stage LLVM Profile-Guided Optimization (instrument -> headless CPU train ->
    /// llvm-profdata merge -> profile-use dist build).
    #[arg(long, conflicts_with = "check")]
    pub pgo: bool,
    /// Enforce portable Linux `x86_64` ISA (`<= x86-64-v2`): prefer `ld.lld` over host Wild/ld.bfd
    /// and verify no `x86-64-v3`/`x86-64-v4` `GNU_PROPERTY_X86_ISA_1_NEEDED` note is emitted.
    /// With `--check`, also runs the ISA guard on the given files.
    #[arg(long)]
    pub portable: bool,
    /// Build nothing: read these files and exit 1 if one names this machine's home
    /// directory or this checkout.
    #[arg(long, value_name = "FILE", num_args = 1..)]
    pub check: Vec<PathBuf>,
}

/// The toolchain's standard-library sources and the name its own build gave them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    /// `<sysroot>/lib/rustlib/src/rust`, where the `rust-src` component is unpacked.
    pub sources: PathBuf,
    /// What follows `/rustc/` in the paths the prebuilt standard library carries
    /// ([`toolchain_id`]).
    pub id: String,
}

/// The rustc flags of a dist build: the cfg, then one remap per path that would name this
/// machine. rustc applies the LAST prefix that matches, so the widest path comes first, and
/// the toolchain's sources (under the home with rustup) after the home.
pub fn dist_rustflags(
    home: Option<&Path>,
    cargo_home: Option<&Path>,
    toolchain: Option<&Toolchain>,
    repo: &Path,
) -> Vec<String> {
    let mut flags = vec!["--cfg".to_owned(), "glyph_dist".to_owned()];
    let rustc_dir = toolchain.map(|t| format!("/rustc/{}", t.id));
    let remaps = [
        (home, "~"),
        (cargo_home, "~/.cargo"),
        (
            toolchain.map(|t| t.sources.as_path()),
            rustc_dir.as_deref().unwrap_or_default(),
        ),
        (Some(repo), "."),
    ];
    for (from, to) in remaps {
        if let Some(from) = from.filter(|p| is_nameable(p)) {
            flags.push(format!("--remap-path-prefix={}={to}", from.display()));
        }
    }
    flags
}

/// Rustflags for Stage 1/3 (instrumented PGO training build): preserves [`dist_rustflags`] so
/// crate disambiguators and symbol names match Stage 3/3 identically.
pub fn pgo_generate_rustflags(base: &[String], pgo_build_dir: &Path) -> Vec<String> {
    pgo_rustflags(base, "profile-generate", pgo_build_dir)
}

/// Rustflags for Stage 3/3 (PGO-optimized `dist` build) consuming `merged_profdata`.
pub fn pgo_use_rustflags(base: &[String], merged_profdata: &Path) -> Vec<String> {
    pgo_rustflags(base, "profile-use", merged_profdata)
}

/// Rustflags for a PGO stage: preserves `base`, then adds `-C <profile_flag>=<path>`.
fn pgo_rustflags(base: &[String], profile_flag: &str, path: &Path) -> Vec<String> {
    let mut flags = base.to_vec();
    flags.push("-C".to_owned());
    flags.push(format!("{profile_flag}={}", path.display()));
    flags
}

/// Appends portable `ld.lld` linker flags after `base` when `ld_lld` is `Some`.
///
/// Cargo joins a host's `target.<triple>.rustflags` BEFORE `target.'cfg(all())'.rustflags`:
/// - When both `clang` and `ld_lld` are available, emitting `-C linker=<clang>` and
///   `-C link-arg=--ld-path=<ld.lld>` ensures clang is the linker driver (even on gcc-default
///   hosts) and takes our final `--ld-path=` over any host `Wild` `--ld-path=`, while preserving
///   `--jobs-frontend` and every `--remap-path-prefix` flag.
/// - When `clang` is absent and only `ld_lld` is available, emitting `-C link-arg=-fuse-ld=lld`
///   selects LLD through the default gcc driver (`--ld-path=` is clang-only).
pub fn portable_linux_x86_64_rustflags(
    base: &[String],
    clang: Option<&Path>,
    ld_lld: Option<&Path>,
) -> Vec<String> {
    let mut flags = base.to_vec();
    if let Some(lld) = ld_lld {
        if let Some(cc) = clang {
            flags.push("-C".to_owned());
            flags.push(format!("linker={}", cc.display()));
            flags.push("-C".to_owned());
            flags.push(format!("link-arg=--ld-path={}", lld.display()));
        } else {
            flags.push("-C".to_owned());
            flags.push("link-arg=-fuse-ld=lld".to_owned());
        }
    }
    flags
}

const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EM_X86_64: u16 = 62;
const PT_NOTE: u32 = 4;
const NT_GNU_PROPERTY_TYPE_0: u32 = 5;
const GNU_PROPERTY_X86_ISA_1_NEEDED: u32 = 0xc000_8002;
const X86_ISA_1_V3: u32 = 1 << 2;
const X86_ISA_1_V4: u32 = 1 << 3;
const FORBIDDEN_X86_ISA_MASK: u32 = X86_ISA_1_V3 | X86_ISA_1_V4;

fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(bytes: &[u8], off: usize) -> Option<u64> {
    let slice = bytes.get(off..off.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn align_up(val: usize, align: usize) -> Option<usize> {
    let rem = val % align;
    if rem == 0 {
        Some(val)
    } else {
        val.checked_add(align - rem)
    }
}

fn scan_gnu_properties_forbidden_isa(desc: &[u8]) -> u32 {
    let mut forbidden = 0u32;
    let mut off = 0usize;
    while off.checked_add(8).is_some_and(|end| end <= desc.len()) {
        let pr_type = read_u32_le(desc, off).unwrap_or(0);
        let Some(pr_datasz) = read_u32_le(desc, off + 4).and_then(|v| usize::try_from(v).ok())
        else {
            break;
        };
        let Some(data_start) = off.checked_add(8) else {
            break;
        };
        let Some(data_end) = data_start.checked_add(pr_datasz) else {
            break;
        };
        if data_end > desc.len() {
            break;
        }
        if pr_type == GNU_PROPERTY_X86_ISA_1_NEEDED && pr_datasz >= 4 {
            if let Some(mask) = read_u32_le(desc, data_start) {
                forbidden |= mask & FORBIDDEN_X86_ISA_MASK;
            }
        }
        let Some(next) = align_up(data_end, 8) else {
            break;
        };
        if next <= off {
            break;
        }
        off = next;
    }
    forbidden
}

fn scan_pt_note_forbidden_isa(seg: &[u8], align: usize) -> Result<u32, String> {
    let mut forbidden = 0u32;
    let mut pos = 0usize;
    while pos.checked_add(12).is_some_and(|end| end <= seg.len()) {
        let namesz = read_u32_le(seg, pos)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| format!("malformed PT_NOTE header at offset {pos}"))?;
        let descsz = read_u32_le(seg, pos + 4)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| format!("malformed PT_NOTE header at offset {pos}"))?;
        let ntype = read_u32_le(seg, pos + 8).unwrap_or(0);
        if namesz == 0 && descsz == 0 && ntype == 0 {
            break;
        }
        let name_start = pos
            .checked_add(12)
            .ok_or_else(|| format!("PT_NOTE offset overflow at {pos}"))?;
        let name_end = name_start
            .checked_add(namesz)
            .filter(|&end| end <= seg.len())
            .ok_or_else(|| format!("truncated PT_NOTE name at offset {pos}"))?;
        let desc_start = align_up(name_end, align)
            .filter(|&start| start <= seg.len())
            .ok_or_else(|| format!("truncated PT_NOTE name padding at offset {pos}"))?;
        let desc_end = desc_start
            .checked_add(descsz)
            .filter(|&end| end <= seg.len())
            .ok_or_else(|| format!("truncated PT_NOTE descriptor at offset {pos}"))?;
        if ntype == NT_GNU_PROPERTY_TYPE_0 && &seg[name_start..name_end] == b"GNU\0" {
            forbidden |= scan_gnu_properties_forbidden_isa(&seg[desc_start..desc_end]);
        }
        let Some(next) = align_up(desc_end, align) else {
            break;
        };
        if next <= pos {
            break;
        }
        pos = next;
    }
    Ok(forbidden)
}

/// Pure-Rust, bounds-checked ELF64 `PT_NOTE` guard ensuring a Linux `x86_64` binary does not
/// declare `x86-64-v3` or `x86-64-v4` in `GNU_PROPERTY_X86_ISA_1_NEEDED`.
///
/// Non-ELF, non-ELF64, non-LSB, and non-`EM_X86_64` inputs (e.g. macOS Mach-O or `aarch64` ELFs)
/// return `Ok(())` untouched; truncated or malformed `EM_X86_64` program headers or `PT_NOTE`
/// segments fail closed with `Err` and never panic.
pub fn check_portable_x86_64_isa(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 64 || bytes[0..4] != ELF_MAGIC {
        return Ok(());
    }
    if bytes[4] != ELFCLASS64 || bytes[5] != ELFDATA2LSB {
        return Ok(());
    }
    if read_u16_le(bytes, 18) != Some(EM_X86_64) {
        return Ok(());
    }
    let phoff_raw = read_u64_le(bytes, 32).unwrap_or(0);
    let phentsize = read_u16_le(bytes, 54).unwrap_or(0) as usize;
    let phnum = read_u16_le(bytes, 56).unwrap_or(0) as usize;
    if phoff_raw == 0 || phnum == 0 {
        return Ok(());
    }
    if phentsize < 56 {
        return Err(format!(
            "malformed ELF64 x86_64 program header entry size ({phentsize} < 56)"
        ));
    }
    let phoff = usize::try_from(phoff_raw)
        .map_err(|_| format!("ELF64 x86_64 e_phoff ({phoff_raw}) overflows usize"))?;
    let ph_table_end = phnum
        .checked_mul(phentsize)
        .and_then(|sz| phoff.checked_add(sz))
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| {
            format!(
                "truncated ELF64 x86_64 program header table (phoff={phoff}, phnum={phnum}, \
                 phentsize={phentsize}, len={})",
                bytes.len()
            )
        })?;
    let _ = ph_table_end;

    let mut forbidden_mask = 0u32;
    for i in 0..phnum {
        let hdr_off = phoff + i * phentsize;
        if read_u32_le(bytes, hdr_off) != Some(PT_NOTE) {
            continue;
        }
        let seg_off_raw = read_u64_le(bytes, hdr_off + 8).unwrap_or(0);
        let seg_sz_raw = read_u64_le(bytes, hdr_off + 32).unwrap_or(0);
        let seg_off = usize::try_from(seg_off_raw)
            .map_err(|_| format!("PT_NOTE[{i}] offset ({seg_off_raw}) overflows usize"))?;
        let seg_sz = usize::try_from(seg_sz_raw)
            .map_err(|_| format!("PT_NOTE[{i}] size ({seg_sz_raw}) overflows usize"))?;
        let seg_end = seg_off
            .checked_add(seg_sz)
            .filter(|&end| end <= bytes.len())
            .ok_or_else(|| {
                format!(
                    "truncated ELF64 x86_64 PT_NOTE[{i}] segment (offset={seg_off}, \
                     size={seg_sz}, len={})",
                    bytes.len()
                )
            })?;
        let p_align = read_u64_le(bytes, hdr_off + 48).unwrap_or(4);
        let align = if p_align == 8 { 8 } else { 4 };
        forbidden_mask |= scan_pt_note_forbidden_isa(&bytes[seg_off..seg_end], align)?;
    }

    if forbidden_mask != 0 {
        let mut levels = Vec::new();
        if forbidden_mask & X86_ISA_1_V3 != 0 {
            levels.push("x86-64-v3");
        }
        if forbidden_mask & X86_ISA_1_V4 != 0 {
            levels.push("x86-64-v4");
        }
        return Err(format!(
            "requires non-portable GNU_PROPERTY_X86_ISA_1_NEEDED level(s): {} \
             (mask 0x{forbidden_mask:x}); hint: ensure `ld.lld` is on PATH or link with \
             `-C linker=clang -C link-arg=--ld-path=/usr/bin/ld.lld` (or `rust-lld`) because \
             Wild/ld.bfd propagate host CRT ISA property notes",
            levels.join(", ")
        ));
    }
    Ok(())
}

/// Reads each file in `files` and verifies [`check_portable_x86_64_isa`]; `Err` names every
/// offending (or unreadable) file.
pub fn check_portable_x86_64_isa_files(files: &[PathBuf]) -> Result<(), String> {
    let mut failures = Vec::new();
    for file in files {
        let bytes =
            fs::read(file).map_err(|e| format!("failed to read {}: {e}", file.display()))?;
        if let Err(err) = check_portable_x86_64_isa(&bytes) {
            failures.push(format!("{}: {err}", file.display()));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

/// Expected location of rustup's `llvm-tools` `llvm-profdata` inside `sysroot` for `host`.
pub fn sysroot_llvm_profdata(sysroot: &Path, host: &str) -> PathBuf {
    sysroot
        .join("lib/rustlib")
        .join(host)
        .join("bin")
        .join("llvm-profdata")
}

fn find_executable_in_path(name: &str, path_env: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    path_env.and_then(|paths| {
        std::env::split_paths(paths)
            .map(|dir| dir.join(name))
            .find(|candidate| crate::payload::is_executable(candidate))
    })
}

/// Locate an `llvm-profdata` binary compatible with `repo`'s `rustc`, preferring rustup's own
/// `llvm-tools` component (exact LLVM match), then `PATH`, then `xcrun` on macOS.
pub fn find_llvm_profdata(repo: &Path) -> Result<PathBuf, String> {
    if let (Some(sysroot), Some(verbose)) = (
        rustc_says(repo, &["--print", "sysroot"]),
        rustc_verbose(repo),
    ) {
        if let Some(host) = rustc_field(&verbose, "host") {
            let candidate = sysroot_llvm_profdata(Path::new(sysroot.trim()), host);
            if crate::payload::is_executable(&candidate) {
                return Ok(candidate);
            }
        }
    }
    if let Some(found) =
        find_executable_in_path("llvm-profdata", std::env::var_os("PATH").as_deref())
    {
        return Ok(found);
    }
    if cfg!(target_os = "macos") {
        if let Ok(out) = Command::new("xcrun")
            .args(["--find", "llvm-profdata"])
            .output()
        {
            if out.status.success() {
                let candidate = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
                if crate::payload::is_executable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }
    Err(
        "llvm-profdata not found (checked rustc sysroot llvm-tools, PATH, and xcrun). \
         Install with `rustup component add llvm-tools` or your system LLVM package."
            .to_owned(),
    )
}

/// Marker written beside `target/dist` binaries when built with `--pgo` and cleared by plain
/// `dist`, so `--no-build` installs stamp the true profile.
pub const PGO_STAMP_MARKER: &str = ".pgo";

/// Effective `BUILD` stamp profile label for `target/<profile>` (`"dist+pgo"` when `profile` is
/// `"dist"` and [`PGO_STAMP_MARKER`] sits beside the binaries).
pub fn dist_profile_label(repo: &Path, profile: &str) -> String {
    if profile == "dist" && repo.join("target/dist").join(PGO_STAMP_MARKER).is_file() {
        "dist+pgo".to_owned()
    } else {
        profile.to_owned()
    }
}

/// Pattern passed via `LLVM_PROFILE_FILE` during PGO Stage 2/3, escaping any literal `%`
/// in `pgo_train_dir` so LLVM does not treat it as a format specifier.
pub fn llvm_profile_file_pattern(pgo_train_dir: &Path) -> String {
    let escaped = pgo_train_dir.display().to_string().replace('%', "%%");
    format!("{escaped}/train-%p-%m.profraw")
}

/// Removes a scratch directory on drop so raw PGO profiles never linger after a failed build.
struct CleanupDir(PathBuf);

impl Drop for CleanupDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Collect sorted trainer `train-*.profraw` profile outputs from `dir`, ignoring any stray
/// `default_*.profraw` files; fails if none were produced.
pub fn collect_profraw_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries =
        fs::read_dir(dir).map_err(|e| format!("failed to read {}: {e}", dir.display()))?;
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("train-") && name.ends_with(".profraw"))
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(format!(
            "PGO training produced no train-*.profraw files in {}",
            dir.display()
        ));
    }
    Ok(files)
}

/// One `name: value` line of `rustc -vV`'s output (`release`, `host`).
pub fn rustc_field<'a>(version_verbose: &'a str, name: &str) -> Option<&'a str> {
    version_verbose
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The directory under `/rustc/` that a toolchain's own build remapped its sources to: its
/// commit hash, or its release when it was built without one (`commit-hash: unknown`), which is
/// the choice rustc's build makes. Read from `rustc -vV`.
pub fn toolchain_id(version_verbose: &str) -> Option<&str> {
    rustc_field(version_verbose, "commit-hash")
        .filter(|hash| *hash != "unknown")
        .or_else(|| rustc_field(version_verbose, "release"))
}

/// What the `rustc` a build in `repo` runs says of itself (`rustc -vV`).
pub fn rustc_verbose(repo: &Path) -> Option<String> {
    rustc_says(repo, &["-vV"])
}

fn rustc_says(repo: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("rustc")
        .current_dir(repo)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// What the `rustc` a build here runs calls its sources; `None` when it cannot be asked or has
/// no `rust-src` (nothing is remapped then, and nothing needs to be).
fn toolchain(repo: &Path) -> Option<Toolchain> {
    let sysroot = rustc_says(repo, &["--print", "sysroot"])?;
    let sources = PathBuf::from(sysroot.trim()).join("lib/rustlib/src/rust");
    let id = toolchain_id(&rustc_verbose(repo)?)?.to_owned();
    sources.is_dir().then_some(Toolchain { sources, id })
}

/// Whether `path` is one worth remapping or searching for: absolute, and not the root, which
/// is a prefix of every path.
fn is_nameable(path: &Path) -> bool {
    path.is_absolute() && path.parent().is_some()
}

/// `items` as a TOML array of basic strings, for a `--config KEY=VALUE` argument.
fn toml_string_array(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("[{}]", quoted.join(", "))
}

/// The paths a dist binary must not name: the build user's home, cargo's home, the toolchain's
/// sources, and this checkout — skipping any already covered by a wider path (e.g. a checkout
/// under the home, which the home already matches).
pub fn machine_paths(
    home: Option<&Path>,
    cargo_home: Option<&Path>,
    toolchain: Option<&Toolchain>,
    repo: &Path,
) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for path in [
        home,
        cargo_home,
        toolchain.map(|t| t.sources.as_path()),
        Some(repo),
    ]
    .into_iter()
    .flatten()
    {
        if is_nameable(path) && !paths.iter().any(|p| path.starts_with(p)) {
            paths.push(path.to_path_buf());
        }
    }
    paths
}

/// How many times `bytes` holds one of `paths`.
pub fn count_machine_paths(bytes: &[u8], paths: &[PathBuf]) -> usize {
    paths
        .iter()
        .map(|path| {
            let needle = path.as_os_str().as_encoded_bytes();
            bytes.windows(needle.len()).filter(|w| *w == needle).count()
        })
        .sum()
}

/// Reads each file and counts the machine paths in it; `Err` names every file that holds one
/// (or could not be read), with its count.
pub fn check_files(files: &[PathBuf], paths: &[PathBuf]) -> Result<(), String> {
    if paths.is_empty() {
        return Err(
            "no home directory or checkout path to look for: the check would pass \
             whatever the files hold"
                .to_owned(),
        );
    }
    let mut found = Vec::new();
    for file in files {
        let bytes =
            fs::read(file).map_err(|e| format!("failed to read {}: {e}", file.display()))?;
        let n = count_machine_paths(&bytes, paths);
        if n > 0 {
            found.push(format!("{}: {n} path(s) into this machine", file.display()));
        }
    }
    if found.is_empty() {
        Ok(())
    } else {
        Err(found.join("\n"))
    }
}

/// The build user's home directory, as the environment names it.
pub fn home_dir() -> Option<PathBuf> {
    env_path("HOME")
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The machine paths discovered for this host and `repo` (`HOME`, `CARGO_HOME`, `rustc` sysroot
/// sources, and `repo`).
pub fn host_machine_paths(repo: &Path) -> Vec<PathBuf> {
    machine_paths(
        home_dir().as_deref(),
        env_path("CARGO_HOME").as_deref(),
        toolchain(repo).as_ref(),
        repo,
    )
}

fn run_dist_cargo_build(
    repo: &Path,
    bins: &[String],
    flags: &[String],
    target_dir: Option<&Path>,
) -> Result<(), String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(repo)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .args([
            "build",
            "--profile",
            "dist",
            "-p",
            "glyph-host",
            "-p",
            "glyph-port",
            "-p",
            "glyph-desk",
        ]);
    if let Some(dir) = target_dir {
        cmd.arg("--target-dir").arg(dir);
    }
    cmd.args(bins.iter().map(|bin| format!("--bin={bin}")))
        .arg("--config")
        .arg(format!(
            "target.'cfg(all())'.rustflags={}",
            toml_string_array(flags)
        ));
    let status = cmd
        .status()
        .map_err(|e| format!("failed to run cargo build --profile dist: {e}"))?;
    if !status.success() {
        return Err(format!(
            "cargo build --profile dist failed for {}",
            bins.join(", ")
        ));
    }
    Ok(())
}

fn verify_dist_outputs(
    repo: &Path,
    bins: &[String],
    home: Option<&Path>,
    cargo_home: Option<&Path>,
    tc: Option<&Toolchain>,
) -> Result<Vec<PathBuf>, String> {
    let built: Vec<PathBuf> = bins
        .iter()
        .map(|bin| repo.join("target/dist").join(bin))
        .collect();
    check_files(&built, &machine_paths(home, cargo_home, tc, repo)).map_err(|found| {
        format!(
            "{found}\na dist build must not name the machine that made it: something displaced \
             this build's rustc flags (a `target.*.rustflags` of this host's that contradicts \
             them?), or a new compile-time path wants `glyph_text::checkout_root`"
        )
    })?;
    Ok(built)
}

/// The host facts and the dist rustflags for `repo`, computed once so `build` and
/// `build_with_pgo` share one source of truth.
fn dist_env(
    repo: &Path,
) -> (
    Option<PathBuf>,
    Option<PathBuf>,
    Option<Toolchain>,
    Vec<String>,
) {
    let home = home_dir();
    let cargo_home = env_path("CARGO_HOME");
    let tc = toolchain(repo);
    let flags = dist_rustflags(home.as_deref(), cargo_home.as_deref(), tc.as_ref(), repo);
    (home, cargo_home, tc, flags)
}

/// Builds `bins` in the dist profile with [`dist_rustflags`], optionally applying 3-stage LLVM
/// PGO (`pgo`) and/or portable Linux `x86_64` ISA enforcement (`portable_isa`: overrides the
/// linker with `ld.lld` when found on `PATH` and verifies [`check_portable_x86_64_isa_files`]).
pub fn build_opts(
    repo: &Path,
    bins: &[String],
    pgo: bool,
    portable_isa: bool,
) -> Result<Vec<PathBuf>, String> {
    let (home, cargo_home, tc, mut base_flags) = dist_env(repo);
    let enforce_portable_isa =
        portable_isa && cfg!(all(target_os = "linux", target_arch = "x86_64"));
    if enforce_portable_isa {
        let path_env = std::env::var_os("PATH");
        let clang = find_executable_in_path("clang", path_env.as_deref());
        let ld_lld = find_executable_in_path("ld.lld", path_env.as_deref());
        base_flags =
            portable_linux_x86_64_rustflags(&base_flags, clang.as_deref(), ld_lld.as_deref());
    }

    let built = if pgo {
        build_pgo_with_flags(
            repo,
            bins,
            home.as_deref(),
            cargo_home.as_deref(),
            tc.as_ref(),
            &base_flags,
        )?
    } else {
        run_dist_cargo_build(repo, bins, &base_flags, None)?;
        let _ = fs::remove_file(repo.join("target/dist").join(PGO_STAMP_MARKER));
        verify_dist_outputs(
            repo,
            bins,
            home.as_deref(),
            cargo_home.as_deref(),
            tc.as_ref(),
        )?
    };

    if enforce_portable_isa {
        check_portable_x86_64_isa_files(&built)?;
    }
    Ok(built)
}

/// Builds `bins` in the dist profile with [`dist_rustflags`], then checks each against
/// [`machine_paths`]. Returns where they are.
pub fn build(repo: &Path, bins: &[String]) -> Result<Vec<PathBuf>, String> {
    build_opts(repo, bins, false, false)
}

/// Builds `bins` in the dist profile with 3-stage LLVM Profile-Guided Optimization:
/// 1. Stage 1/3: instrumented build of [`PGO_TRAIN_BIN`] in isolated `target/pgo-gen`
///    (build-script/proc-macro profiles land in `target/pgo-data/build` and are discarded)
/// 2. Stage 2/3: headless CPU training run into isolated `target/pgo-data/train` and
///    `llvm-profdata merge` into `target/pgo-data/merged.profdata`
/// 3. Stage 3/3: profile-guided build of `bins` into `target/dist`, [`check_files`] verification,
///    `.pgo` marker write, and cleanup of `target/pgo-data`.
pub fn build_with_pgo(repo: &Path, bins: &[String]) -> Result<Vec<PathBuf>, String> {
    build_opts(repo, bins, true, false)
}

fn build_pgo_with_flags(
    repo: &Path,
    bins: &[String],
    home: Option<&Path>,
    cargo_home: Option<&Path>,
    tc: Option<&Toolchain>,
    base_flags: &[String],
) -> Result<Vec<PathBuf>, String> {
    let profdata_tool = find_llvm_profdata(repo)?;

    let pgo_gen_dir = repo.join("target/pgo-gen");
    let pgo_data_dir = repo.join("target/pgo-data");
    let pgo_build_dir = pgo_data_dir.join("build");
    let pgo_train_dir = pgo_data_dir.join("train");
    if pgo_data_dir.exists() {
        fs::remove_dir_all(&pgo_data_dir)
            .map_err(|e| format!("failed to clear {}: {e}", pgo_data_dir.display()))?;
    }
    fs::create_dir_all(&pgo_build_dir)
        .map_err(|e| format!("failed to create {}: {e}", pgo_build_dir.display()))?;
    fs::create_dir_all(&pgo_train_dir)
        .map_err(|e| format!("failed to create {}: {e}", pgo_train_dir.display()))?;
    let _cleanup_pgo_data = CleanupDir(pgo_data_dir.clone());

    println!("==> PGO stage 1/3: building instrumented {PGO_TRAIN_BIN}");
    let gen_flags = pgo_generate_rustflags(base_flags, &pgo_build_dir);
    run_dist_cargo_build(
        repo,
        &[PGO_TRAIN_BIN.to_owned()],
        &gen_flags,
        Some(&pgo_gen_dir),
    )?;

    let trainer = pgo_gen_dir.join("dist").join(PGO_TRAIN_BIN);
    println!("==> PGO stage 2/3: running headless training workload");
    let status = Command::new(&trainer)
        .current_dir(repo)
        .arg("--repo")
        .arg(repo)
        .env(
            "LLVM_PROFILE_FILE",
            llvm_profile_file_pattern(&pgo_train_dir),
        )
        .status()
        .map_err(|e| format!("failed to run {}: {e}", trainer.display()))?;
    if !status.success() {
        return Err(format!("{PGO_TRAIN_BIN} failed ({status})"));
    }

    let profraws = collect_profraw_files(&pgo_train_dir)?;
    let merged = pgo_data_dir.join("merged.profdata");
    let merge_out = Command::new(&profdata_tool)
        .arg("merge")
        .arg("-o")
        .arg(&merged)
        .args(&profraws)
        .output()
        .map_err(|e| format!("failed to run {}: {e}", profdata_tool.display()))?;
    if !merge_out.status.success() {
        let stderr = String::from_utf8_lossy(&merge_out.stderr);
        return Err(format!(
            "{} merge failed ({}): {}\n\
             hint: if llvm-profdata's LLVM version lags rustc's, run `rustup component add llvm-tools`",
            profdata_tool.display(),
            merge_out.status,
            stderr.trim()
        ));
    }
    let merged_len = fs::metadata(&merged)
        .map_err(|e| format!("missing merged profile {}: {e}", merged.display()))?
        .len();
    if merged_len == 0 {
        return Err(format!("merged profile {} is empty", merged.display()));
    }
    println!(
        "ok    merged {} .profraw file(s) -> {:.1} MiB ({})",
        profraws.len(),
        merged_len as f64 / (1024.0 * 1024.0),
        profdata_tool.display()
    );

    println!("==> PGO stage 3/3: building profile-guided dist binaries");
    let use_flags = pgo_use_rustflags(base_flags, &merged);
    run_dist_cargo_build(repo, bins, &use_flags, None)?;
    let built = verify_dist_outputs(repo, bins, home, cargo_home, tc)?;
    fs::write(repo.join("target/dist").join(PGO_STAMP_MARKER), "pgo\n")
        .map_err(|e| format!("failed to write {}: {e}", PGO_STAMP_MARKER))?;

    Ok(built)
}

/// Entry point for `cargo glyph dist`.
pub fn run_dist(args: DistArgs) -> ExitCode {
    let repo = workspace_root();
    let result = if args.check.is_empty() {
        let bins: Vec<String> = if args.bins.is_empty() {
            DIST_BINS.iter().map(|&b| b.to_owned()).collect()
        } else {
            args.bins
        };
        let portable = args.portable;
        build_opts(&repo, &bins, args.pgo, portable).map(|built| {
            let suffix = if portable && cfg!(all(target_os = "linux", target_arch = "x86_64")) {
                " and passes portable x86_64 ISA guard"
            } else {
                ""
            };
            for bin in built {
                println!(
                    "ok    {} names no path into this machine{suffix}",
                    bin.display()
                );
            }
        })
    } else {
        check_files(&args.check, &host_machine_paths(&repo)).and_then(|()| {
            if args.portable {
                check_portable_x86_64_isa_files(&args.check)
            } else {
                Ok(())
            }
        })
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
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
    fn rustflags_carry_the_cfg_and_remap_widest_first() {
        // A rustup toolchain: its sources are under the home, so their remap must come after.
        let toolchain = Toolchain {
            sources: PathBuf::from("/home/user/.rustup/toolchains/stable/lib/rustlib/src/rust"),
            id: "abcdef1234".to_owned(),
        };
        let flags = dist_rustflags(
            Some(Path::new("/home/user")),
            Some(Path::new("/opt/cargo")),
            Some(&toolchain),
            Path::new("/home/user/src/glyph3d"),
        );
        assert_eq!(
            flags,
            [
                "--cfg",
                "glyph_dist",
                "--remap-path-prefix=/home/user=~",
                "--remap-path-prefix=/opt/cargo=~/.cargo",
                "--remap-path-prefix=/home/user/.rustup/toolchains/stable/lib/rustlib/src/rust=/rustc/abcdef1234",
                "--remap-path-prefix=/home/user/src/glyph3d=.",
            ]
        );
        // No home, no toolchain sources, and nothing remaps the root or a relative path: every
        // path starts with `/`.
        assert_eq!(
            dist_rustflags(None, Some(Path::new("/")), None, Path::new("checkout")),
            ["--cfg", "glyph_dist"]
        );
    }

    #[test]
    fn fields_are_read_from_rustc_verbose_version() {
        let text = "rustc 1.98.0 (abcdef123 2026-11-20)\nbinary: rustc\ncommit-hash: abcdef1234\nhost: aarch64-apple-darwin\nrelease: 1.98.0\nLLVM version: 21.1\n";
        assert_eq!(rustc_field(text, "release"), Some("1.98.0"));
        assert_eq!(rustc_field(text, "host"), Some("aarch64-apple-darwin"));
        // A name is the whole key: `host` is not `host-something`, and an empty value is none.
        assert_eq!(rustc_field("hostile: x\n", "host"), None);
        assert_eq!(rustc_field("rustc 1.98.0\nrelease: \n", "release"), None);
        assert_eq!(rustc_field("no such line", "release"), None);
        // The sources' own name: the commit hash, and the release for a toolchain built
        // without one.
        assert_eq!(toolchain_id(text), Some("abcdef1234"));
        assert_eq!(
            toolchain_id("commit-hash: unknown\nrelease: 1.98.0\n"),
            Some("1.98.0")
        );
        assert_eq!(toolchain_id("release: 1.98.0\n"), Some("1.98.0"));
        assert_eq!(toolchain_id("binary: rustc\n"), None);
    }

    #[test]
    fn the_config_argument_survives_quotes_backslashes_and_spaces() {
        let flags = vec![
            "--remap-path-prefix=/srv/a b=~".to_owned(),
            r#"--x=q"u\o"#.to_owned(),
        ];
        let toml_text = format!("flags = {}", toml_string_array(&flags));
        let parsed: toml::Table = toml_text.parse().expect("a TOML array");
        let back: Vec<String> = parsed["flags"]
            .as_array()
            .expect("array")
            .iter()
            .map(|v| v.as_str().expect("string").to_owned())
            .collect();
        assert_eq!(back, flags);
    }

    #[test]
    fn machine_paths_are_counted_and_a_clean_file_passes() {
        let home = Path::new("/home/user");
        let repo = Path::new("/home/user/src/glyph3d");
        let tc = Toolchain {
            sources: PathBuf::from("/opt/rust/lib/rustlib/src/rust"),
            id: "abcdef1234".to_owned(),
        };
        // A checkout under the home is found by the home; one elsewhere is its own path.
        let paths = machine_paths(Some(home), None, None, repo);
        assert_eq!(paths, [home.to_path_buf()]);
        assert_eq!(
            machine_paths(
                Some(home),
                Some(Path::new("/opt/cargo")),
                Some(&tc),
                Path::new("/srv/glyph3d")
            ),
            [
                home.to_path_buf(),
                PathBuf::from("/opt/cargo"),
                tc.sources.clone(),
                PathBuf::from("/srv/glyph3d"),
            ]
        );
        // The root and a relative path are never searched for.
        assert_eq!(
            machine_paths(Some(Path::new("/")), None, None, Path::new("rel")),
            Vec::<PathBuf>::new()
        );
        assert_eq!(machine_paths(None, None, None, repo), [repo.to_path_buf()]);

        let clean = b"\0panicked at ~/.cargo/registry/src/x-1.0/src/lib.rs\0crates/a/src/b.rs\0";
        assert_eq!(count_machine_paths(clean, &paths), 0);
        // One registry path and one checkout path, each counted once.
        let dirty =
            b"\0/home/user/.cargo/registry/src/x-1.0/src/lib.rs\0/home/user/src/glyph3d/crates/a\0";
        assert_eq!(count_machine_paths(dirty, &paths), 2);

        let dir = std::env::temp_dir().join(format!("glyph-dist-check-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (clean_file, dirty_file) = (dir.join("clean"), dir.join("dirty"));
        fs::write(&clean_file, clean).unwrap();
        fs::write(&dirty_file, dirty).unwrap();
        assert_eq!(
            check_files(std::slice::from_ref(&clean_file), &paths),
            Ok(())
        );
        let err = check_files(&[clean_file.clone(), dirty_file], &paths).unwrap_err();
        assert!(err.contains("dirty: 2 path(s)"), "{err}");
        assert!(!err.contains("clean:"), "{err}");
        // Nothing to look for is not a pass, and neither is a file that cannot be read.
        assert!(check_files(&[clean_file], &[]).is_err());
        assert!(check_files(&[dir.join("absent")], &paths).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pgo_rustflags_preserve_dist_remaps_and_sysroot_lookup() {
        let base = dist_rustflags(
            Some(Path::new("/home/user")),
            None,
            None,
            Path::new("/home/user/src/glyph3d"),
        );
        let gen = pgo_generate_rustflags(&base, Path::new("/srv/repo/target/pgo-data"));
        assert_eq!(&gen[..base.len()], base.as_slice());
        assert_eq!(
            &gen[base.len()..],
            ["-C", "profile-generate=/srv/repo/target/pgo-data"]
        );

        let use_flags = pgo_use_rustflags(
            &base,
            Path::new("/srv/repo/target/pgo-data/merged.profdata"),
        );
        assert_eq!(&use_flags[..base.len()], base.as_slice());
        assert_eq!(
            &use_flags[base.len()..],
            [
                "-C",
                "profile-use=/srv/repo/target/pgo-data/merged.profdata"
            ]
        );

        assert_eq!(
            sysroot_llvm_profdata(Path::new("/opt/rust"), "x86_64-unknown-linux-gnu"),
            PathBuf::from("/opt/rust/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata")
        );
        assert_eq!(
            llvm_profile_file_pattern(Path::new("/srv/100%/target/pgo-data/train")),
            "/srv/100%%/target/pgo-data/train/train-%p-%m.profraw"
        );
    }

    #[test]
    fn collect_profraw_files_keeps_only_trainer_profiles_and_ignores_default_ones() {
        let dir = crate::payload::Scratch::new("dist-profraw");
        assert!(collect_profraw_files(&dir.0).is_err());
        fs::write(dir.0.join("notes.txt"), "ignore").unwrap();
        fs::write(dir.0.join("default_12345_0.profraw"), b"build-script").unwrap();
        assert!(
            collect_profraw_files(&dir.0).is_err(),
            "stray build-script/proc-macro default_*.profraw must not be merged"
        );
        fs::write(dir.0.join("train-200-b.profraw"), b"b").unwrap();
        fs::write(dir.0.join("train-100-a.profraw"), b"a").unwrap();
        let found = collect_profraw_files(&dir.0).expect("trainer profraw files");
        let names: Vec<&str> = found
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["train-100-a.profraw", "train-200-b.profraw"]);
    }

    #[test]
    fn dist_profile_label_reflects_pgo_marker_for_no_build_installs() {
        let dir = crate::payload::Scratch::new("dist-pgo-label");
        assert_eq!(dist_profile_label(&dir.0, "dist"), "dist");
        assert_eq!(dist_profile_label(&dir.0, "release"), "release");
        let dist_dir = dir.0.join("target/dist");
        fs::create_dir_all(&dist_dir).unwrap();
        fs::write(dist_dir.join(PGO_STAMP_MARKER), "pgo\n").unwrap();
        assert_eq!(dist_profile_label(&dir.0, "dist"), "dist+pgo");
        assert_eq!(dist_profile_label(&dir.0, "release"), "release");
        fs::remove_file(dist_dir.join(PGO_STAMP_MARKER)).unwrap();
        assert_eq!(dist_profile_label(&dir.0, "dist"), "dist");
    }

    /// Synthesizes a minimal valid ELF64 LSB binary carrying the supplied `(p_type, p_align,
    /// payload)` program segments.
    fn synthetic_elf64_segments(e_machine: u16, segments: &[(u32, u64, &[u8])]) -> Vec<u8> {
        let phoff: u64 = 64;
        let phentsize: u16 = 56;
        let phnum = u16::try_from(segments.len()).expect("phnum fits u16");
        let mut buf = vec![0u8; phoff as usize + segments.len() * usize::from(phentsize)];
        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[4] = ELFCLASS64;
        buf[5] = ELFDATA2LSB;
        buf[6] = 1; // EV_CURRENT
        buf[18..20].copy_from_slice(&e_machine.to_le_bytes());
        buf[32..40].copy_from_slice(&phoff.to_le_bytes());
        buf[54..56].copy_from_slice(&phentsize.to_le_bytes());
        buf[56..58].copy_from_slice(&phnum.to_le_bytes());

        for (i, &(p_type, p_align, payload)) in segments.iter().enumerate() {
            let seg_off = buf.len() as u64;
            let seg_len = payload.len() as u64;
            buf.extend_from_slice(payload);
            let ph = phoff as usize + i * usize::from(phentsize);
            buf[ph..ph + 4].copy_from_slice(&p_type.to_le_bytes());
            buf[ph + 8..ph + 16].copy_from_slice(&seg_off.to_le_bytes());
            buf[ph + 32..ph + 40].copy_from_slice(&seg_len.to_le_bytes());
            buf[ph + 40..ph + 48].copy_from_slice(&seg_len.to_le_bytes());
            buf[ph + 48..ph + 56].copy_from_slice(&p_align.to_le_bytes());
        }
        buf
    }

    /// Synthesizes a minimal valid ELF64 LSB binary carrying one `PT_NOTE` segment with `p_align`
    /// and the supplied raw note payload.
    fn synthetic_elf64(e_machine: u16, p_align: u64, note_segment: &[u8]) -> Vec<u8> {
        synthetic_elf64_segments(e_machine, &[(PT_NOTE, p_align, note_segment)])
    }

    /// Encodes one `NT_GNU_PROPERTY_TYPE_0` note with the given `(pr_type, data)` entries.
    fn gnu_property_note(entries: &[(u32, &[u8])]) -> Vec<u8> {
        let mut desc = Vec::new();
        for &(pr_type, data) in entries {
            desc.extend_from_slice(&pr_type.to_le_bytes());
            desc.extend_from_slice(&(data.len() as u32).to_le_bytes());
            desc.extend_from_slice(data);
            while desc.len() % 8 != 0 {
                desc.push(0);
            }
        }
        let mut note = Vec::new();
        note.extend_from_slice(&4u32.to_le_bytes()); // namesz ("GNU\0")
        note.extend_from_slice(&(desc.len() as u32).to_le_bytes());
        note.extend_from_slice(&NT_GNU_PROPERTY_TYPE_0.to_le_bytes());
        note.extend_from_slice(b"GNU\0");
        note.extend_from_slice(&desc);
        note
    }

    #[test]
    fn portable_x86_64_isa_guard_checks_gnu_property_notes() {
        // Baseline + x86-64-v2 (0b0011) passes.
        let v2_note = gnu_property_note(&[
            (0xc000_0002, &3u32.to_le_bytes()), // X86_FEATURE_1_AND (IBT|SHSTK)
            (GNU_PROPERTY_X86_ISA_1_NEEDED, &0b0011u32.to_le_bytes()),
        ]);
        assert_eq!(
            check_portable_x86_64_isa(&synthetic_elf64(EM_X86_64, 8, &v2_note)),
            Ok(())
        );

        // x86-64-v3 (bit 2 = 0x4) fails naming x86-64-v3 and hinting ld.lld.
        let v3_note = gnu_property_note(&[(GNU_PROPERTY_X86_ISA_1_NEEDED, &0x4u32.to_le_bytes())]);
        let err = check_portable_x86_64_isa(&synthetic_elf64(EM_X86_64, 8, &v3_note)).unwrap_err();
        assert!(err.contains("x86-64-v3"), "{err}");
        assert!(!err.contains("x86-64-v4"), "{err}");
        assert!(err.contains("ld.lld"), "{err}");

        // x86-64-v4 (bit 3 = 0x8) fails naming x86-64-v4 and hinting ld.lld.
        let v4_note = gnu_property_note(&[(GNU_PROPERTY_X86_ISA_1_NEEDED, &0x8u32.to_le_bytes())]);
        let err = check_portable_x86_64_isa(&synthetic_elf64(EM_X86_64, 8, &v4_note)).unwrap_err();
        assert!(err.contains("x86-64-v4"), "{err}");
        assert!(!err.contains("x86-64-v3"), "{err}");
        assert!(err.contains("ld.lld"), "{err}");

        // Combined v3+v4 (0x0f, as emitted by Wild on CachyOS Scrt1.o) names both.
        let v34_note =
            gnu_property_note(&[(GNU_PROPERTY_X86_ISA_1_NEEDED, &0x0fu32.to_le_bytes())]);
        let err = check_portable_x86_64_isa(&synthetic_elf64(EM_X86_64, 8, &v34_note)).unwrap_err();
        assert!(
            err.contains("x86-64-v3") && err.contains("x86-64-v4") && err.contains("ld.lld"),
            "{err}"
        );

        // Preceding 4-byte-aligned ABI-tag note + GNU property note inside one PT_NOTE works.
        let mut combined_seg = Vec::new();
        combined_seg.extend_from_slice(&4u32.to_le_bytes()); // namesz
        combined_seg.extend_from_slice(&16u32.to_le_bytes()); // descsz (ABI tag)
        combined_seg.extend_from_slice(&1u32.to_le_bytes()); // NT_GNU_ABI_TAG
        combined_seg.extend_from_slice(b"GNU\0");
        combined_seg.extend_from_slice(&[0u8; 16]);
        combined_seg.extend_from_slice(&v4_note);
        assert!(check_portable_x86_64_isa(&synthetic_elf64(EM_X86_64, 4, &combined_seg)).is_err());

        // EM_AARCH64 (183) passes untouched even with identical note bytes.
        assert_eq!(
            check_portable_x86_64_isa(&synthetic_elf64(183, 8, &v34_note)),
            Ok(())
        );

        // Non-ELF (Mach-O magic, plain text, empty) passes untouched.
        assert_eq!(check_portable_x86_64_isa(b""), Ok(()));
        assert_eq!(check_portable_x86_64_isa(b"\xcf\xfa\xed\xfehello"), Ok(()));
        assert_eq!(check_portable_x86_64_isa(b"#!/bin/sh\necho ok\n"), Ok(()));

        // Truncated / malformed ELF64 headers and crafted huge offsets never panic and fail closed.
        let mut full = synthetic_elf64(EM_X86_64, 8, &v34_note);
        for cut in 0..full.len() {
            let _ = check_portable_x86_64_isa(&full[..cut]);
        }
        // Truncating inside a PT_NOTE segment fails closed rather than silently passing.
        assert!(check_portable_x86_64_isa(&full[..full.len() - 4]).is_err());
        full[32..40].copy_from_slice(&u64::MAX.to_le_bytes()); // overflowing e_phoff
        assert!(check_portable_x86_64_isa(&full).is_err());

        // File-batch helper checks multiple files and reports offending paths.
        let dir = crate::payload::Scratch::new("dist-isa-files");
        let ok_bin = dir.0.join("ok-v2");
        let bad_bin = dir.0.join("bad-v4");
        fs::write(&ok_bin, synthetic_elf64(EM_X86_64, 8, &v2_note)).unwrap();
        fs::write(&bad_bin, synthetic_elf64(EM_X86_64, 8, &v4_note)).unwrap();
        assert_eq!(
            check_portable_x86_64_isa_files(std::slice::from_ref(&ok_bin)),
            Ok(())
        );
        let err = check_portable_x86_64_isa_files(&[ok_bin, bad_bin]).unwrap_err();
        assert!(err.contains("bad-v4") && err.contains("x86-64-v4"), "{err}");
        assert!(!err.contains("ok-v2"), "{err}");
    }

    #[test]
    fn portable_x86_64_isa_guard_handles_alignment_names_and_multi_phdr() {
        let v4_note = gnu_property_note(&[(GNU_PROPERTY_X86_ISA_1_NEEDED, &0x8u32.to_le_bytes())]);

        // Build-id note (descsz=20, 4-aligned but NOT 8-aligned) ahead of a v4 property note:
        // distinguishes p_align=4 vs p_align=8 note stepping (kills hardcoded align=8 or align=4).
        let build_id_raw = |pad_to_8: bool| {
            let mut seg = Vec::new();
            seg.extend_from_slice(&4u32.to_le_bytes()); // namesz ("GNU\0")
            seg.extend_from_slice(&20u32.to_le_bytes()); // descsz (SHA-1 build-id = 20 bytes)
            seg.extend_from_slice(&3u32.to_le_bytes()); // NT_GNU_BUILD_ID
            seg.extend_from_slice(b"GNU\0");
            seg.extend_from_slice(&[0xab; 20]);
            if pad_to_8 {
                seg.extend_from_slice(&[0u8; 4]); // 36 -> 40 for p_align=8
            }
            seg.extend_from_slice(&v4_note);
            seg
        };
        let err4 = check_portable_x86_64_isa(&synthetic_elf64(EM_X86_64, 4, &build_id_raw(false)))
            .unwrap_err();
        assert!(err4.contains("x86-64-v4"), "{err4}");
        let err8 = check_portable_x86_64_isa(&synthetic_elf64(EM_X86_64, 8, &build_id_raw(true)))
            .unwrap_err();
        assert!(err8.contains("x86-64-v4"), "{err8}");

        // Property entries inside ELF64 NT_GNU_PROPERTY_TYPE_0 are 8-byte aligned: a 4-byte
        // preceding property pads 12 -> 16 bytes before the v4 ISA property (kills 4-byte pad).
        let two_props = gnu_property_note(&[
            (0xc000_0002, &3u32.to_le_bytes()), // 8 hdr + 4 data = 12, padded to 16
            (GNU_PROPERTY_X86_ISA_1_NEEDED, &0x8u32.to_le_bytes()),
        ]);
        let err_prop =
            check_portable_x86_64_isa(&synthetic_elf64(EM_X86_64, 8, &two_props)).unwrap_err();
        assert!(err_prop.contains("x86-64-v4"), "{err_prop}");

        // Non-GNU note sharing ntype=5 (NT_GNU_PROPERTY_TYPE_0) must be ignored (kills dropping
        // the `== b"GNU\0"` name check).
        let mut foreign_note = v4_note.clone();
        foreign_note[12..16].copy_from_slice(b"FOO\0");
        assert_eq!(
            check_portable_x86_64_isa(&synthetic_elf64(EM_X86_64, 8, &foreign_note)),
            Ok(())
        );

        // Multi-segment ELF64 (PT_LOAD + ABI PT_NOTE + second PT_NOTE carrying v4, matching
        // ld.bfd's layout; kills scanning only the first program header).
        let mut abi_note = Vec::new();
        abi_note.extend_from_slice(&4u32.to_le_bytes());
        abi_note.extend_from_slice(&16u32.to_le_bytes());
        abi_note.extend_from_slice(&1u32.to_le_bytes());
        abi_note.extend_from_slice(b"GNU\0");
        abi_note.extend_from_slice(&[0u8; 16]);
        let multi = synthetic_elf64_segments(
            EM_X86_64,
            &[
                (1 /* PT_LOAD */, 4096, &[0u8; 16]),
                (PT_NOTE, 4, &abi_note),
                (PT_NOTE, 8, &v4_note),
            ],
        );
        let err_multi = check_portable_x86_64_isa(&multi).unwrap_err();
        assert!(err_multi.contains("x86-64-v4"), "{err_multi}");
    }

    #[test]
    fn portable_linux_x86_64_rustflags_handles_clang_gcc_and_missing_lld() {
        let base = dist_rustflags(
            Some(Path::new("/home/user")),
            None,
            None,
            Path::new("/home/user/src/glyph3d"),
        );
        assert_eq!(portable_linux_x86_64_rustflags(&base, None, None), base);
        assert_eq!(
            portable_linux_x86_64_rustflags(&base, Some(Path::new("/usr/bin/clang")), None),
            base
        );

        // Both clang and ld.lld: explicit clang driver + --ld-path override.
        let with_clang_lld = portable_linux_x86_64_rustflags(
            &base,
            Some(Path::new("/usr/bin/clang")),
            Some(Path::new("/usr/bin/ld.lld")),
        );
        assert_eq!(&with_clang_lld[..base.len()], base.as_slice());
        assert_eq!(
            &with_clang_lld[base.len()..],
            [
                "-C",
                "linker=/usr/bin/clang",
                "-C",
                "link-arg=--ld-path=/usr/bin/ld.lld",
            ]
        );

        // GCC-only host (ld.lld without clang): uses gcc-compatible -fuse-ld=lld.
        let gcc_lld =
            portable_linux_x86_64_rustflags(&base, None, Some(Path::new("/usr/bin/ld.lld")));
        assert_eq!(&gcc_lld[..base.len()], base.as_slice());
        assert_eq!(&gcc_lld[base.len()..], ["-C", "link-arg=-fuse-ld=lld"]);
    }
}
