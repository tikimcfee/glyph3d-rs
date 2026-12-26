//! glyph — build, test and run this project.
//!
//! Three verbs, because that is the loop:
//!
//!     glyph build          bring the runnable binary up to date
//!     glyph test [scope]   run the checks; nonzero if anything is wrong
//!     glyph run  [args]    launch the renderer
//!
//! Scope is an argument, not a family of verbs: `glyph test rust` after
//! touching Rust, `glyph test render` after touching a shader, and so on. The
//! twelve-item gate list this replaced was organised around the checks; this is
//! organised around what you just changed. The gates still exist — they are an
//! implementation detail behind `test`, and `glyph gates` prints them.
//!
//! `test` BUILDS what it needs, because that is the iterating intent — a stale
//! artifact silently tests the wrong build, which has cost this repo a day and
//! a bogus bisect. `test --frozen` is the other intent: assert everything is already
//! current and fail if it is not. A check that silently rebuilds can never tell
//! you your commit was incomplete.
//!
//! The manifest (`build.toml`) is parsed into the types in `manifest` with
//! `deny_unknown_fields`, so a key the code does not know is a hard error, and
//! an unread field is a `dead_code` warning against a zero-warning gate. Both
//! directions matter: this repo shipped a manifest whose `needs` edges were
//! declared and read by nothing.

mod artifacts;
mod bounded;
mod build_env;
mod bundle;
mod check;
mod dist;
mod doc_refs;
mod emoji;
mod floor;
mod gates;
mod golden;
mod gpu_run;
mod install;
mod live;
mod manifest;
mod paths;
mod payload;
mod plugin_watch;
mod private_names;
mod products;
mod relax;
mod release;
mod schedule;
mod stage_icon;
mod test_build;
mod thirdparty;
mod tools_port;
mod worktree;

use clap::{Parser, Subcommand};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};

use crate::artifacts::verify_committed;
use crate::gates::run_gate;
use crate::golden::cmd_drift;
use crate::manifest::{load, validate, Gate, Manifest, Scope, Tier};
use crate::paths::self_exe;
use crate::paths::{resolve_gpu, root, step};
use crate::products::ensure_products;
use crate::schedule::{run_gates, time_line};

// ── CLI ──────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(name = "glyph", about = "Build, test and run glyph3d-native.", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Bring the renderer and the committed artifacts up to date.
    Build,
    /// Run the checks. No scope runs all of them.
    Test {
        /// Only what this scope covers: rust, render, corpus.
        scope: Option<Scope>,
        /// Assert everything is already current instead of building it.
        /// Use this to validate a commit: if something is stale, that IS the finding.
        #[arg(long)]
        frozen: bool,
        /// Only the `inner` tier: what to run after each change. The `merge`
        /// gates (the compiler's diagnostics) are skipped, and named; a run
        /// without this flag runs every tier, and is the one to land on.
        #[arg(long)]
        inner: bool,
        /// The inner tier under makepad's relax JIT, with no native build:
        /// cargo-test is every test target under `relax test`, and the
        /// renderer gates run the renderer under `relax run`
        /// (`GLYPH_RELAX` names the binary). For iterating; never a landing
        /// run, which stays the native `glyph test`.
        #[arg(long, conflicts_with = "frozen")]
        relax: bool,
        /// With --relax: how many `relax test` processes cargo-test runs at
        /// once. One peaks near 3 GB on the renderer's graph; size it to RAM.
        #[arg(long, default_value_t = 4, requires = "relax")]
        jobs: usize,
    },
    /// Bring the renderer up to date, then launch it. Arguments are passed
    /// through; none at all prints help (`--launcher` opens its launcher).
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run a single check by name. Used by `test`, and useful on its own.
    Gate {
        name: String,
        /// As `glyph test --inner` runs it: a gate's own merge-tier parts
        /// (pixel-ab's `golden_equivalents_merge`) are skipped, and named.
        #[arg(long)]
        inner: bool,
    },
    /// Run the unified Rust check suite (fmt, clippy, doc-refs, nextest + test_floor,
    /// doctest, cargo-doc, cargo-check-no-ui, orphans, clean-tree).
    Check(crate::check::CheckArgs),
    /// The cargo-test floor (main's). `--raise`: run cargo-test and raise the floor to its
    /// count, never lower. `--set <N> --reason ...`: deliberately set the floor with an audit
    /// comment in build.toml (e.g. after upstream test deduplication).
    Floor {
        #[arg(long, conflicts_with = "set")]
        raise: bool,
        #[arg(long, value_name = "N", requires = "reason")]
        set: Option<u32>,
        #[arg(long, value_name = "TEXT", requires = "set")]
        reason: Option<String>,
    },
    /// Check build.toml is internally consistent.
    Validate,
    /// What each check compares, and what it cannot see.
    Gates,
    /// The artifact graph.
    Graph,
    /// Render this host's golden views and lay them against every OTHER
    /// rasterizer's golden set: how many pixels differ and in what shape.
    /// An instrument, not a gate — cross-vendor equality is not a goal.
    Drift,
    /// The renderer's terminal launcher: `run --launcher` (C27, 2026-10-10;
    /// the launcher is part of the renderer now, `native/src/launcher/`).
    Tui,
    /// Manage seeded copy-on-write worktrees (`<repo>-<4char>`).
    Wt {
        #[command(subcommand)]
        cmd: crate::worktree::WtCmd,
    },
    /// Guard tracked text files against private host names, accounts, and home paths.
    #[command(alias = "check-private-names")]
    PrivateNames {
        /// Repository root to scan (default: workspace root).
        #[arg(long)]
        root: Option<PathBuf>,
        /// Patterns file (default: $PUSH_SCAN_PATTERNS or ~/.config/push-scan/patterns.txt).
        #[arg(long)]
        patterns: Option<PathBuf>,
    },
    /// Build, checksum, tag, and publish a local signed GitHub Release (dry-run by default).
    Release(crate::release::ReleaseArgs),
    /// Build Stage in the dist profile, the one an install and a release run, with no path
    /// into this machine left in it; `--check FILE...` only reads files for such paths.
    Dist(crate::dist::DistArgs),
    /// Run a command holding this repository's GPU lock: one GPU-using suite at a time across
    /// its worktrees.
    GpuRun(crate::gpu_run::GpuRunArgs),
    /// Run Stage as a Relax live session: a saved edit to its source patches the running Stage,
    /// and `stagectl live ...` loads programs into it. `--run PROGRAM` runs a program against
    /// a private one; `--check` only checks the types.
    Live(crate::live::LiveArgs),
    /// Rebuild `glyph-ui-live` and reload it into a running Stage after every change to the
    /// UI's sources. The Stage must run with --stage-dev-plugins and allow target/PROFILE.
    PluginWatch(crate::plugin_watch::PluginWatchArgs),
    /// Build and install Stage for this user (dist profile; `--fast` for the edit loop's);
    /// `--uninstall` removes it.
    Install(crate::install::InstallArgs),
    /// macOS: make `Glyph3D Stage.app`, and a disk image of it with `--dmg`.
    Bundle(crate::bundle::BundleArgs),
    /// Write the third-party notices of the Stage built on this host: every crate linked into
    /// it, with the licence it is used under (cargo-about; `about.toml`, `about.hbs`).
    Notices(crate::thirdparty::NoticesArgs),
    /// Hold the dependency graph to `deny.toml`: advisories, licences, sources (cargo-deny;
    /// fetches the advisory database).
    Audit,
    /// Bake or verify `assets/atlas/emoji-sheet.bin` (`G3ES`) from Noto Color Emoji.
    EmojiSheet(crate::emoji::EmojiSheetArgs),
    /// Print diagnostic emoji font summary and assert uniform-cell / reachability invariants.
    EmojiInventory(crate::emoji::EmojiInventoryArgs),
    /// Bake, check, or render-verify `native/fixtures/emoji-corpus-{small,large}.txt`.
    EmojiCorpus(crate::emoji::EmojiCorpusArgs),
    /// Validate `schema/glyph-identity.json` and emit or check `engine/glyph_schema.mjs`.
    GenSchema(crate::tools_port::GenSchemaArgs),
    /// Bake or verify `assets/atlas/cluster-classes.bin` (`G3CC`) from vendored UCD files.
    ClusterTable(crate::tools_port::ClusterTableArgs),
    /// Cross-check `assets/atlas/codepoints.bin` against `glyphs.bin` and pinned lookups.
    AtlasTables(crate::tools_port::AtlasTablesArgs),
    /// Full structural verification of all six baked atlas binaries.
    AtlasVerify(crate::tools_port::AtlasVerifyArgs),
    /// Verify `tools/vendor/SHA256SUMS`, re-derive `hb.*`, and regenerate `PROVENANCE.md`.
    VendorManifest(crate::tools_port::VendorManifestArgs),
}

/// `run`: the renderer, current, in YOUR directory. Until C27 (2026-10-10)
/// this ran whatever binary was there, current or not; the products step
/// costs a hash of the inputs when nothing changed.
fn cmd_run(m: &Manifest, args: &[String]) -> bool {
    if !ensure_products(m, false) {
        return false;
    }
    // Runs in YOUR directory, not native/. A file argument means what it says
    // relative to where you typed it — anything else would make
    // `--render-file main.rs` from your own project silently open
    // native/main.rs. The checks cd to native/ because they pass
    // native-relative fixture paths on purpose; that is their business, not
    // yours.
    //
    // stdio is inherited rather than captured: this launches a windowed app
    // (or the terminal launcher), and buffering its output is useless.
    let cwd = std::env::current_dir().unwrap_or_else(|_| root());
    Command::new(root().join("target/release/glyph3d-native"))
        .args(args)
        .current_dir(cwd)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// `glyph test --relax` (2026-11-01): the gates read the tree from source
/// under relax, so nothing is built. Exports the mode to the gates, which run
/// as child `glyph gate`s: `GLYPH_RENDERER` is the renderer under `relax
/// run` and `GLYPH_UNDER_RELAX` carries the suite's job count
/// (`paths::under_relax`). Set here, before any thread is spawned.
fn enter_relax(jobs: usize) -> bool {
    step("relax: the tree under makepad's relax JIT, nothing built natively");
    if let Err(e) = relax::relax_available() {
        println!("FAIL  relax does not run: {e}");
        println!("      build one in a makepad checkout (cargo build --release -p relax-runner --bin relax)");
        println!(
            "      beside this repository's main checkout (../makepad), or set GLYPH_RELAX=<path>"
        );
        return false;
    }
    match relax::relax_renderer() {
        Ok(wrapper) => {
            std::env::set_var("GLYPH_RENDERER", &wrapper);
            std::env::set_var(paths::UNDER_RELAX, jobs.max(1).to_string());
            println!(
                "PASS  relax runs; the renderer is {} (relax run), the suite {} at once",
                wrapper.display(),
                jobs.max(1)
            );
            true
        }
        Err(e) => {
            println!("FAIL  the relax renderer wrapper could not be written: {e}");
            false
        }
    }
}

fn cmd_test(
    m: &Manifest,
    scope: Option<Scope>,
    frozen: bool,
    inner: bool,
    relax: Option<usize>,
) -> bool {
    let t_run = std::time::Instant::now();
    // --relax is the inner tier: the merge tier is the compiler's
    // diagnostics (rustc, clippy, rustdoc), which relax is not.
    let inner = inner || relax.is_some();
    let mut ok = if let Some(jobs) = relax {
        if !enter_relax(jobs) {
            println!("\nCHECK: FAILURES — see above");
            return false;
        }
        true
    } else {
        step(if frozen {
            "products: asserting currency (--frozen)"
        } else {
            "products"
        });
        ensure_products(m, frozen)
    };
    let products = t_run.elapsed().as_secs_f64();
    if !ok && frozen {
        // Everything below would test an artifact we just said is wrong.
        println!("\nCHECK: FAILURES — see above");
        return false;
    }
    let in_scope: Vec<&Gate> = m
        .gate
        .iter()
        .filter(|g| scope.is_none_or(|s| g.scope == s))
        .collect();
    let (selected, skipped): (Vec<&Gate>, Vec<&Gate>) = in_scope
        .into_iter()
        .partition(|g| !inner || g.tier == Tier::Inner);
    if !skipped.is_empty() {
        step("skipped: the merge tier (--inner)");
        for g in &skipped {
            println!(
                "SKIP  {} — tier merge: runs in a full `glyph test`, not after each change",
                g.name
            );
        }
    }
    if selected.is_empty() {
        // Say WHY nothing ran, so whoever reads this can tell a wrong scope
        // from a manifest that lost its gates.
        step("nothing to run");
        println!("      gates by scope:");
        for s in [Scope::Rust, Scope::Render, Scope::Corpus] {
            let names: Vec<&str> = m
                .gate
                .iter()
                .filter(|g| g.scope == s)
                .map(|g| g.name.as_str())
                .collect();
            println!(
                "        {:<7} {}",
                scope_name(s),
                if names.is_empty() {
                    "(none)".to_string()
                } else {
                    names.join(", ")
                }
            );
        }
    }
    let ran = run_gates(m, &selected, inner);
    ok &= ran.iter().all(|r| r.ok);
    let (ok, verdict) = test_verdict(
        selected.len(),
        m.gate.len(),
        scope,
        inner,
        relax.is_some(),
        ok,
    );
    println!();
    println!(
        "{}",
        time_line(&selected, &ran, products, t_run.elapsed().as_secs_f64())
    );
    println!("{verdict}");
    ok
}

fn scope_name(s: Scope) -> String {
    format!("{s:?}").to_lowercase()
}

/// The last line of `glyph test`, and whether the run passed.
///
/// A run that selected NO gate is not green, whatever else held: it checked
/// nothing, and "ALL GATES GREEN" over an empty set is the check-that-cannot-
/// fail shape AGENTS.md warns about. Every verdict also says how many gates
/// ran, so a reader (or an agent) can see an unexpected count even when the
/// run is green.
fn test_verdict(
    selected: usize,
    total: usize,
    scope: Option<Scope>,
    inner: bool,
    relax: bool,
    ok: bool,
) -> (bool, String) {
    let mut which = format!("{selected} of {total} gates ran");
    if let Some(s) = scope {
        which.push_str(&format!(", scope {}", scope_name(s)));
    }
    if relax {
        which.push_str(", tier inner under relax — not a landing run");
    } else if inner {
        which.push_str(", tier inner — not a landing run");
    }
    if selected == 0 {
        return (
            false,
            format!("CHECK-ALL: NOTHING RAN — {which}; a run that checks nothing is not a pass"),
        );
    }
    if ok {
        (true, format!("CHECK-ALL: ALL GATES GREEN — {which}"))
    } else {
        (false, format!("CHECK-ALL: FAILURES — see above ({which})"))
    }
}

/// What `cargo glyph` expands to — `.cargo/config.toml`'s alias, pinned to it
/// by `alias_expansion_matches_cargo_config`.
const ALIAS_EXPANSION: [&str; 6] = ["run", "--quiet", "--release", "-p", "glyph", "--"];

/// D2 (2026-10-09). Cargo merges `.cargo/config.toml` from every ancestor
/// directory and CONCATENATES alias arrays, so in a worktree nested inside the
/// repo (`.claude/worktrees/<name>`, where Claude Code puts its own) `cargo
/// glyph test` reaches us as `run --quiet --release -p glyph -- test`, once per
/// extra level. Strip every leading copy. Done here rather than by making the
/// alias a string (which cargo does not merge): a checkout on the array form
/// and a worktree on the string form make cargo refuse to load its config at
/// all (measured), so that fix breaks every nested worktree on another branch.
fn strip_doubled_alias(mut args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let n = ALIAS_EXPANSION.len();
    while args.len() > n && args[1..=n].iter().zip(ALIAS_EXPANSION).all(|(a, b)| a == b) {
        args.drain(1..=n);
    }
    args
}

/// Canonicalize `path` when it exists; when a trailing component does not
/// exist yet (e.g. a fresh checkout without `target/` or a non-existent
/// `CARGO_TARGET_DIR`), canonicalize the deepest existing ancestor and append
/// the remaining normalized components.
fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut tail: Vec<Component<'_>> = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(canon) = std::fs::canonicalize(cur) {
            let mut out = canon;
            for comp in tail.into_iter().rev() {
                match comp {
                    Component::CurDir => {}
                    Component::ParentDir => {
                        out.pop();
                    }
                    Component::Normal(seg) => out.push(seg),
                    _ => {}
                }
            }
            return out;
        }
        let mut comps = cur.components();
        let Some(last) = comps.next_back() else {
            break;
        };
        match last {
            Component::Normal(_) | Component::CurDir | Component::ParentDir => {
                tail.push(last);
                cur = comps.as_path();
            }
            _ => break,
        }
    }
    path.to_path_buf()
}

/// Refuse to run when `CARGO_TARGET_DIR` is set and does not resolve to
/// `<root>/target`. `glyph` reads `<root>/target` directly (renderer, stamps,
/// scratch), so a redirected `CARGO_TARGET_DIR` makes cargo build in one place
/// while the gates test a stale or missing binary in another.
fn check_cargo_target_dir_at(
    target_dir: Option<&OsStr>,
    root_dir: &Path,
    cwd: &Path,
) -> Result<(), String> {
    let Some(raw) = target_dir else {
        return Ok(());
    };
    let expected = root_dir.join("target");
    let expected_canon = canonicalize_best_effort(&expected);
    if raw.is_empty() {
        return Err(format!(
            "CARGO_TARGET_DIR is set to an empty string, but glyph reads {} and ignores CARGO_TARGET_DIR; unset CARGO_TARGET_DIR before running glyph",
            expected_canon.display(),
        ));
    }
    let raw_path = Path::new(raw);
    let candidate = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        cwd.join(raw_path)
    };
    let candidate_canon = canonicalize_best_effort(&candidate);
    if candidate_canon == expected_canon {
        return Ok(());
    }
    Err(format!(
        "CARGO_TARGET_DIR={} resolves to {}, but glyph reads {} and ignores CARGO_TARGET_DIR (gates would test a stale or missing binary); unset CARGO_TARGET_DIR before running glyph",
        raw_path.display(),
        candidate_canon.display(),
        expected_canon.display(),
    ))
}

fn check_cargo_target_dir() -> Result<(), String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| root());
    check_cargo_target_dir_at(
        std::env::var_os("CARGO_TARGET_DIR").as_deref(),
        &root(),
        &cwd,
    )
}

fn main() -> ExitCode {
    // Before anything can rebuild us out from under ourselves; see self_exe.
    let _ = self_exe();
    let cli = Cli::parse_from(strip_doubled_alias(std::env::args_os().collect()));
    match cli.cmd {
        Cmd::PrivateNames { root, patterns } => {
            return crate::private_names::run_private_names(root, patterns);
        }
        Cmd::Wt { cmd } => return crate::worktree::run_wt(cmd),
        Cmd::Release(args) => return crate::release::run_release(args),
        Cmd::Dist(args) => return crate::dist::run_dist(args),
        Cmd::GpuRun(args) => return crate::gpu_run::run_gpu_run(&args),
        Cmd::Live(args) => return crate::live::run_live(&args),
        Cmd::PluginWatch(args) => return crate::plugin_watch::run_plugin_watch(&args),
        Cmd::Install(args) => return crate::install::run_install(&args),
        Cmd::Bundle(args) => return crate::bundle::run_bundle(&args),
        Cmd::Notices(args) => return crate::thirdparty::run_notices(args),
        Cmd::Audit => return crate::thirdparty::run_audit(),
        Cmd::EmojiSheet(args) => return crate::emoji::run_emoji_sheet(&args),
        Cmd::EmojiInventory(args) => return crate::emoji::run_emoji_inventory(&args),
        Cmd::EmojiCorpus(args) => return crate::emoji::run_emoji_corpus(&args),
        Cmd::GenSchema(args) => return crate::tools_port::run_gen_schema(&args),
        Cmd::ClusterTable(args) => return crate::tools_port::run_cluster_table(&args),
        Cmd::AtlasTables(args) => return crate::tools_port::run_atlas_tables(&args),
        Cmd::AtlasVerify(args) => return crate::tools_port::run_atlas_verify(&args),
        Cmd::VendorManifest(args) => return crate::tools_port::run_vendor_manifest(&args),
        _ => {}
    }
    if let Err(msg) = check_cargo_target_dir() {
        eprintln!("FAIL  {msg}");
        return ExitCode::from(1);
    }

    let m = match load() {
        Ok(m) => m,
        Err(e) => {
            eprintln!("FAIL  {e}");
            return ExitCode::from(1);
        }
    };
    let ok = match cli.cmd {
        Cmd::Build => {
            let mut ok = ensure_products(&m, false);
            step("committed artifacts");
            ok &= verify_committed(&m);
            ok
        }
        Cmd::Test {
            scope,
            frozen,
            inner,
            relax,
            jobs,
        } => cmd_test(&m, scope, frozen, inner, relax.then_some(jobs)),
        Cmd::Run { args } => cmd_run(&m, &args),
        Cmd::Drift => cmd_drift(&m),
        Cmd::Tui => cmd_run(&m, &["--launcher".to_string()]),
        Cmd::Gate { name, inner } => match m.gate.iter().find(|g| g.name == name) {
            Some(g) => run_gate(g, &m, inner),
            None => {
                println!("FAIL  no gate named {name}");
                false
            }
        },
        Cmd::Check(args) => return crate::check::cmd_check(&m, &args),
        Cmd::Floor { raise, set, reason } => {
            crate::floor::cmd_floor(&m, raise, set, reason.as_deref())
        }
        Cmd::Validate => {
            let problems = validate(&m);
            if problems.is_empty() {
                println!("PASS  build.toml is internally consistent");
                println!(
                    "      {} artifacts, {} gates, all `needs` resolved and ordered",
                    m.artifact.len(),
                    m.gate.len()
                );
                true
            } else {
                for p in &problems {
                    println!("FAIL  {p}");
                }
                println!("\n{} problem(s) in build.toml", problems.len());
                false
            }
        }
        Cmd::Gates => {
            for g in &m.gate {
                println!("  {}  [{:?}, tier {:?}]", g.name, g.scope, g.tier);
                if !g.apart_from.is_empty() {
                    println!("    apart from : {}", g.apart_from.join(", "));
                }
                if let Some(c) = &g.compare {
                    println!("    compares : {c}");
                }
                if let Some(b) = &g.blind_to {
                    println!("    blind to : {b}");
                }
                // The pixel gate's equivalents, and every view exempt from
                // one: an exemption is a named blind spot, listed here so it
                // is priced like the rest.
                if g.kind == manifest::Kind::GoldenVerify {
                    if !m.settings.golden_equivalents.is_empty() {
                        println!(
                            "    equivalents : {}",
                            m.settings.golden_equivalents.join("; ")
                        );
                    }
                    if !m.settings.golden_equivalents_merge.is_empty() {
                        println!(
                            "    merge tier  : {}",
                            m.settings.golden_equivalents_merge.join("; ")
                        );
                    }
                    for v in &m.golden_view {
                        for e in &v.exempt {
                            println!(
                                "    exempt   : {} under {} — {}",
                                v.name, e.equivalent, e.why
                            );
                        }
                    }
                }
            }
            println!("\n  test floor: {} (ratchet)", m.settings.test_floor);
            println!("  {} golden views", m.golden_view.len());
            true
        }
        Cmd::Graph => {
            for (name, a) in &m.artifact {
                println!("  {name}  [{:?}]", a.class);
                for o in &a.outputs {
                    // Show the path this host would use when the key is known.
                    println!("    out:  {}", resolve_gpu(o).unwrap_or_else(|| o.clone()));
                }
                for i in &a.inputs {
                    println!("    in:   {i}");
                }
                if let Some(c) = &a.counts {
                    println!("    declared counts: {c:?}");
                }
                if let Some(n) = &a.note {
                    println!("    note: {n}");
                }
                println!();
            }
            for v in &m.golden_view {
                println!("  golden view {:<12} {}", v.name, v.cmd);
            }
            true
        }
        Cmd::Wt { .. }
        | Cmd::PrivateNames { .. }
        | Cmd::Release(_)
        | Cmd::Dist(_)
        | Cmd::GpuRun(_)
        | Cmd::Live(_)
        | Cmd::PluginWatch(_)
        | Cmd::Install(_)
        | Cmd::Bundle(_)
        | Cmd::Notices(_)
        | Cmd::Audit
        | Cmd::EmojiSheet(_)
        | Cmd::EmojiInventory(_)
        | Cmd::EmojiCorpus(_)
        | Cmd::GenSchema(_)
        | Cmd::ClusterTable(_)
        | Cmd::AtlasTables(_)
        | Cmd::AtlasVerify(_)
        | Cmd::VendorManifest(_) => {
            unreachable!()
        }
    };
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_gate_selection_is_refused() {
        let (ok, line) = test_verdict(0, 9, Some(Scope::Corpus), false, false, true);
        assert!(!ok, "a run that selected no gate must not pass");
        assert!(line.starts_with("CHECK-ALL: NOTHING RAN"), "{line}");
        assert!(line.contains("0 of 9 gates ran, scope corpus"), "{line}");
    }

    #[test]
    fn verdict_reports_how_many_gates_ran() {
        assert_eq!(
            test_verdict(4, 9, Some(Scope::Rust), false, false, true),
            (
                true,
                "CHECK-ALL: ALL GATES GREEN — 4 of 9 gates ran, scope rust".to_string()
            )
        );
        assert_eq!(
            test_verdict(12, 17, None, true, false, true),
            (
                true,
                "CHECK-ALL: ALL GATES GREEN — 12 of 17 gates ran, tier inner — not a landing run"
                    .to_string()
            )
        );
        assert_eq!(
            test_verdict(9, 9, None, false, false, false),
            (
                false,
                "CHECK-ALL: FAILURES — see above (9 of 9 gates ran)".to_string()
            )
        );
    }

    /// A run under relax says so in its verdict, and never reads as a
    /// landing run: the landing bar stays the native `glyph test`.
    #[test]
    fn a_relax_run_is_never_a_landing_run() {
        assert_eq!(
            test_verdict(6, 15, None, true, true, true),
            (true, "CHECK-ALL: ALL GATES GREEN — 6 of 15 gates ran, tier inner under relax — not a landing run".to_string())
        );
        let (ok, line) = test_verdict(6, 15, None, true, true, false);
        assert!(!ok);
        assert!(
            line.ends_with("(6 of 15 gates ran, tier inner under relax — not a landing run)"),
            "{line}"
        );
    }

    /// --relax builds nothing, so it cannot be --frozen's currency check, and
    /// --jobs means nothing without it.
    #[test]
    fn relax_flags_parse_as_declared() {
        assert!(Cli::try_parse_from(["glyph", "test", "--relax", "--frozen"]).is_err());
        assert!(Cli::try_parse_from(["glyph", "test", "--jobs", "2"]).is_err());
        match Cli::try_parse_from(["glyph", "test", "rust", "--relax", "--jobs", "2"])
            .map(|c| c.cmd)
        {
            Ok(Cmd::Test {
                scope, relax, jobs, ..
            }) => assert_eq!((scope, relax, jobs), (Some(Scope::Rust), true, 2)),
            _ => panic!("glyph test rust --relax --jobs 2 parses"),
        }
    }

    /// The doubled alias of a nested worktree is stripped, at any depth, and
    /// nothing else is.
    #[test]
    fn doubled_alias_is_stripped() {
        let os = |v: &[&str]| v.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        let mut nested = vec!["glyph"];
        nested.extend(ALIAS_EXPANSION);
        nested.extend(ALIAS_EXPANSION);
        nested.push("test");
        assert_eq!(strip_doubled_alias(os(&nested)), os(&["glyph", "test"]));
        assert_eq!(
            strip_doubled_alias(os(&["glyph", "test", "rust"])),
            os(&["glyph", "test", "rust"])
        );
        // `glyph run` passes its arguments to the renderer: left alone.
        assert_eq!(
            strip_doubled_alias(os(&["glyph", "run", "--demo"])),
            os(&["glyph", "run", "--demo"])
        );
    }

    /// The constant is the alias cargo actually expands.
    #[test]
    fn alias_expansion_matches_cargo_config() {
        let cfg: toml::Table = std::fs::read_to_string(root().join(".cargo/config.toml"))
            .expect(".cargo/config.toml reads")
            .parse()
            .expect(".cargo/config.toml parses");
        let alias = cfg["alias"]["glyph"]
            .as_array()
            .expect("alias.glyph is an array");
        let alias: Vec<&str> = alias.iter().map(|v| v.as_str().expect("string")).collect();
        assert_eq!(alias, ALIAS_EXPANSION);
    }

    #[test]
    fn cargo_target_dir_guard_accepts_unset_or_root_target_and_refuses_other() {
        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let base = TempDir(std::env::temp_dir().join(format!(
            "glyph-cargo-target-dir-test-{}",
            std::process::id()
        )));
        let _ = std::fs::remove_dir_all(&base.0);
        let repo = base.0.join("repo");
        let target = repo.join("target");
        let other = base.0.join("other-target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        // Unset is allowed.
        assert_eq!(check_cargo_target_dir_at(None, &repo, &repo), Ok(()));

        // Equal absolute path is allowed.
        assert_eq!(
            check_cargo_target_dir_at(Some(target.as_os_str()), &repo, &repo),
            Ok(())
        );

        // Trailing slash resolves to the same directory.
        let with_slash = format!("{}/", target.display());
        assert_eq!(
            check_cargo_target_dir_at(Some(OsStr::new(&with_slash)), &repo, &repo),
            Ok(())
        );

        // Relative path resolving to <root>/target is allowed.
        assert_eq!(
            check_cargo_target_dir_at(Some(OsStr::new("target/")), &repo, &repo),
            Ok(())
        );

        // Symlink pointing to <root>/target resolves equal and is allowed.
        #[cfg(unix)]
        {
            let target_link = base.0.join("target-link");
            std::os::unix::fs::symlink(&target, &target_link).unwrap();
            assert_eq!(
                check_cargo_target_dir_at(Some(target_link.as_os_str()), &repo, &repo),
                Ok(())
            );

            // Even before target/ exists, a symlink to <root> with /target/ resolves equal.
            let fresh_repo = base.0.join("fresh-repo");
            std::fs::create_dir_all(&fresh_repo).unwrap();
            let repo_link = base.0.join("fresh-repo-link");
            std::os::unix::fs::symlink(&fresh_repo, &repo_link).unwrap();
            let linked_target = format!("{}/target/", repo_link.display());
            assert_eq!(
                check_cargo_target_dir_at(
                    Some(OsStr::new(&linked_target)),
                    &fresh_repo,
                    &fresh_repo
                ),
                Ok(())
            );
        }

        // Different existing directory is refused, naming both paths and advising unset.
        let err = check_cargo_target_dir_at(Some(other.as_os_str()), &repo, &repo)
            .expect_err("different CARGO_TARGET_DIR must be refused");
        assert!(
            err.contains(&other.canonicalize().unwrap().display().to_string()),
            "error should name resolved CARGO_TARGET_DIR: {err}"
        );
        assert!(
            err.contains(&target.canonicalize().unwrap().display().to_string()),
            "error should name expected <root>/target: {err}"
        );
        assert!(
            err.contains("unset CARGO_TARGET_DIR"),
            "error should tell caller to unset CARGO_TARGET_DIR: {err}"
        );

        // Different non-existent directory is also refused.
        let missing = base.0.join("does-not-exist");
        let err = check_cargo_target_dir_at(Some(missing.as_os_str()), &repo, &repo)
            .expect_err("non-existent different CARGO_TARGET_DIR must be refused");
        assert!(err.contains("does-not-exist"), "{err}");
        assert!(err.contains("unset CARGO_TARGET_DIR"), "{err}");

        // Empty string is refused (cargo rejects it too).
        let err = check_cargo_target_dir_at(Some(OsStr::new("")), &repo, &repo)
            .expect_err("empty CARGO_TARGET_DIR must be refused");
        assert!(err.contains("unset CARGO_TARGET_DIR"), "{err}");
    }

    #[test]
    fn wt_and_private_names_subcommands_parse() {
        assert!(Cli::try_parse_from(["glyph", "wt", "start", "ab12"]).is_ok());
        assert!(Cli::try_parse_from(["glyph", "wt", "start", "ab12", "HEAD"]).is_ok());
        assert!(Cli::try_parse_from(["glyph", "wt", "clean", "ab12"]).is_ok());
        match Cli::try_parse_from(["glyph", "wt", "seed-refresh"]).map(|c| c.cmd) {
            Ok(Cmd::Wt {
                cmd:
                    crate::worktree::WtCmd::SeedRefresh {
                        clean,
                        max_gib,
                        keep_incremental,
                    },
            }) => assert_eq!((clean, max_gib, keep_incremental), (false, 32, false)),
            _ => panic!("`glyph wt seed-refresh` should parse with defaults"),
        }
        match Cli::try_parse_from([
            "glyph",
            "wt",
            "seed-refresh",
            "--clean",
            "--max-gib",
            "0",
            "--keep-incremental",
        ])
        .map(|c| c.cmd)
        {
            Ok(Cmd::Wt {
                cmd:
                    crate::worktree::WtCmd::SeedRefresh {
                        clean,
                        max_gib,
                        keep_incremental,
                    },
            }) => assert_eq!((clean, max_gib, keep_incremental), (true, 0, true)),
            _ => panic!("`glyph wt seed-refresh` flags should parse"),
        }
        match Cli::try_parse_from(["glyph", "wt", "seed-refresh", "--max-gib", "16"]).map(|c| c.cmd)
        {
            Ok(Cmd::Wt {
                cmd:
                    crate::worktree::WtCmd::SeedRefresh {
                        clean,
                        max_gib,
                        keep_incremental,
                    },
            }) => assert_eq!((clean, max_gib, keep_incremental), (false, 16, false)),
            _ => panic!("`glyph wt seed-refresh --max-gib 16` should parse"),
        }
        assert!(Cli::try_parse_from(["glyph", "private-names", "--root", "/tmp/r"]).is_ok());
        assert!(Cli::try_parse_from(["glyph", "check-private-names"]).is_ok());
        assert!(Cli::try_parse_from([
            "glyph",
            "release",
            "--version",
            "v0.1.0",
            "--notarize",
            "glyph-notary",
            "--json"
        ])
        .is_ok());
    }

    /// `dist` builds or checks, never both, and `--check` needs something to read.
    #[test]
    fn dist_builds_or_checks() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).map(|cli| cli.cmd);
        let Ok(Cmd::Dist(build)) = parse(&["glyph", "dist"]) else {
            panic!("`glyph dist` alone builds");
        };
        assert!(build.bins.is_empty() && build.check.is_empty());
        let Ok(Cmd::Dist(one)) = parse(&["glyph", "dist", "--bin=stagectl"]) else {
            panic!("`--bin` names a binary");
        };
        assert_eq!(one.bins, ["stagectl"]);
        let Ok(Cmd::Dist(check)) = parse(&["glyph", "dist", "--check", "a", "b c"]) else {
            panic!("`--check` takes files");
        };
        assert_eq!(check.check, [PathBuf::from("a"), PathBuf::from("b c")]);
        assert!(parse(&["glyph", "dist", "--check"]).is_err());
        assert!(parse(&["glyph", "dist", "--bin", "stagectl", "--check", "a"]).is_err());
    }

    #[test]
    fn notices_and_audit_parse() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).map(|cli| cli.cmd);
        let Ok(Cmd::Bundle(plain)) = parse(&["glyph", "bundle", "--sign", "-", "--dmg"]) else {
            panic!("`bundle --dmg` needs no path, and `-` is an identity");
        };
        assert_eq!((plain.sign.as_str(), plain.dmg), ("-", Some(None)));
        let Ok(Cmd::Bundle(named)) = parse(&["glyph", "bundle", "--dmg", "a b.dmg"]) else {
            panic!("`bundle --dmg` takes a path");
        };
        assert_eq!(named.dmg, Some(Some(PathBuf::from("a b.dmg"))));
        assert!(parse(&["glyph", "gpu-run", "cargo", "glyph", "test", "--inner"]).is_ok());
        assert!(parse(&["glyph", "gpu-run"]).is_err());
        assert!(parse(&["glyph", "install", "--uninstall", "--fast"]).is_err());
        assert!(parse(&["glyph", "install", "--uninstall", "--prefix", "/p"]).is_ok());
        let Ok(Cmd::Notices(default)) = parse(&["glyph", "notices"]) else {
            panic!("`notices` is a subcommand");
        };
        assert_eq!(default.out, None);
        let Ok(Cmd::Notices(to)) = parse(&["glyph", "notices", "--out", "a b/n.txt"]) else {
            panic!("`notices --out` takes a file");
        };
        assert_eq!(to.out, Some(PathBuf::from("a b/n.txt")));
        assert!(matches!(parse(&["glyph", "audit"]), Ok(Cmd::Audit)));
        assert!(parse(&["glyph", "audit", "extra"]).is_err());
        assert!(matches!(
            parse(&["glyph", "emoji-sheet", "--check"]),
            Ok(Cmd::EmojiSheet(_))
        ));
        assert!(matches!(
            parse(&["glyph", "emoji-inventory"]),
            Ok(Cmd::EmojiInventory(_))
        ));
        assert!(matches!(
            parse(&["glyph", "emoji-corpus", "--check"]),
            Ok(Cmd::EmojiCorpus(_))
        ));
        assert!(matches!(
            parse(&["glyph", "gen-schema", "--check"]),
            Ok(Cmd::GenSchema(_))
        ));
        assert!(matches!(
            parse(&["glyph", "cluster-table", "--check"]),
            Ok(Cmd::ClusterTable(_))
        ));
        assert!(matches!(
            parse(&["glyph", "atlas-tables"]),
            Ok(Cmd::AtlasTables(_))
        ));
        assert!(matches!(
            parse(&["glyph", "atlas-verify"]),
            Ok(Cmd::AtlasVerify(_))
        ));
        assert!(matches!(
            parse(&["glyph", "vendor-manifest", "--check"]),
            Ok(Cmd::VendorManifest(_))
        ));
    }
}
