//! `cargo glyph check`: the unified Rust verification suite for `glyph3d-rs`.
//!
//! Runs every Rust check in order without bailing early so a single run reports every issue:
//! 1. `fmt` — `cargo fmt --all --check`
//! 2. `clippy` — `cargo clippy --workspace --all-targets -- -D warnings`
//! 3. `doc-refs` — `glyph gate doc-refs` (dead doc/pixi/explainer_world/Cargo.toml refs)
//! 4. `nextest` — `cargo nextest run --workspace --no-fail-fast`
//! 5. `doctest` — `cargo test --workspace --doc`, summed with nextest against `test_floor`
//! 6. `cargo-doc` — `cargo-doc` gate from `build.toml` (zero rustdoc warnings)
//! 7. `cargo-check-no-ui` — bare & windowed `--no-default-features` + no winit/egui/wgpu check
//! 8. `orphans` — rustc dep-info orphan `.rs` check
//! 9. `clean-tree` — `git status --porcelain` empty (unless `--allow-dirty`)
//!
//! Designed so `~/.local/bin/.rmuxai/scripts/glyph3d-rs-check` can shrink to a thin shim calling
//! `cargo glyph check`.

use clap::Args;
use std::io::Write;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

use crate::doc_refs::gate_doc_refs;
use crate::gates::{gate_cargo_by_name, gate_orphans};
use crate::manifest::Manifest;
use crate::paths::root;

#[derive(Args, Debug)]
pub(crate) struct CheckArgs {
    /// Skip the final clean-tree (`git status --porcelain`) check (for local iteration).
    #[arg(long)]
    pub(crate) allow_dirty: bool,
}

fn run_streamed(name: &str, mut cmd: Command) -> (bool, String) {
    let t0 = Instant::now();
    println!("== {name}");
    let _ = std::io::stdout().flush();
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let output = match cmd.output() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("== {name} failed to start: {e}");
            return (false, String::new());
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stdout.is_empty() {
        print!("{stdout}");
    }
    if !stderr.is_empty() {
        eprint!("{stderr}");
    }
    let ok = output.status.success();
    let code = output.status.code().unwrap_or(1);
    println!("== {name} exit {code} ({} s)", t0.elapsed().as_secs());
    let mut combined = String::with_capacity(stdout.len() + stderr.len() + 1);
    combined.push_str(&stdout);
    combined.push('\n');
    combined.push_str(&stderr);
    (ok, combined)
}

/// Strip ANSI CSI escapes so nextest's colorized summary line parses reliably.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        let ch = s[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Parse the total passed test count from `cargo nextest run` summary output:
/// e.g. `Summary [  12.345s] 2520 tests run: 2520 passed, 15 skipped`.
pub(crate) fn parse_nextest_passed(output: &str) -> Option<u32> {
    let clean = strip_ansi(output);
    let mut passed: Option<u32> = None;
    for line in clean.lines() {
        let t = line.trim();
        if !t.starts_with("Summary ") {
            continue;
        }
        if let Some((_, rest)) = t.split_once("tests run:") {
            for part in rest.split(',') {
                let words: Vec<&str> = part.split_whitespace().collect();
                if words.len() >= 2 && words[1] == "passed" {
                    if let Ok(n) = words[0].parse::<u32>() {
                        passed = Some(n);
                    }
                }
            }
        }
    }
    passed
}

/// Sum every `test result: ok. N passed; ...` line from `cargo test --workspace --doc` output,
/// matching `glyph/src/gates.rs`'s `cargo-test` floor accounting (`D1`).
pub(crate) fn parse_doctest_passed(output: &str) -> Option<u32> {
    let clean = strip_ansi(output);
    let mut saw_any = false;
    let mut total: u32 = 0;
    for line in clean.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("test result: ") {
            saw_any = true;
            if let Some((_, after_dot)) = rest.split_once('.') {
                let words: Vec<&str> = after_dot.split_whitespace().collect();
                if words.len() >= 2 && words[1].starts_with("passed") {
                    if let Ok(n) = words[0].parse::<u32>() {
                        total = total.saturating_add(n);
                    }
                }
            }
        }
    }
    saw_any.then_some(total)
}

/// Evaluate combined `passed` (`nextest + doctest`) against `build.toml [settings] test_floor`,
/// returning `(ok, message)`.
pub(crate) fn evaluate_floor_delta(passed: u32, floor: u32) -> (bool, String) {
    if passed < floor {
        (
            false,
            format!(
                "FAIL  test_floor regression: {passed} passed < floor {floor} (-{}); branches leave build.toml alone — restore missing tests or coordinate a deliberate reduction on main (`cargo glyph floor --set`)",
                floor - passed
            ),
        )
    } else if passed > floor {
        (
            true,
            format!(
                "NOTE  test_floor delta: {passed} passed (+{} over main's floor {floor}; landing lead raises with `cargo glyph floor --raise`)",
                passed - floor
            ),
        )
    } else {
        (true, format!("PASS  test_floor: {passed} == floor {floor}"))
    }
}

fn check_clean_tree(repo: &Path) -> Result<(), String> {
    let out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(repo)
        .output()
        .map_err(|e| format!("git status: {e}"))?;
    if !out.status.success() {
        return Err("git status --porcelain failed".to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if text.trim().is_empty() {
        Ok(())
    } else {
        Err(format!("checkout has uncommitted changes:\n{text}"))
    }
}

pub(crate) fn cmd_check(m: &Manifest, args: &CheckArgs) -> ExitCode {
    let repo = root();
    let mut fail = false;

    // 1. fmt
    let mut fmt = Command::new("cargo");
    fmt.args(["fmt", "--all", "--check"]).current_dir(&repo);
    if !run_streamed("fmt", fmt).0 {
        fail = true;
    }

    // 2. clippy
    let mut clippy = Command::new("cargo");
    clippy
        .args([
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ])
        .current_dir(&repo);
    if !run_streamed("clippy", clippy).0 {
        fail = true;
    }

    // 3. doc-refs
    {
        let t0 = Instant::now();
        println!("== doc-refs");
        let ok = gate_doc_refs();
        println!(
            "== doc-refs exit {} ({} s)",
            if ok { 0 } else { 1 },
            t0.elapsed().as_secs()
        );
        if !ok {
            fail = true;
        }
    }

    // 4. nextest
    let mut nextest = Command::new("cargo");
    nextest
        .args(["nextest", "run", "--workspace", "--no-fail-fast"])
        .current_dir(&repo);
    let (nextest_ok, nextest_out) = run_streamed("nextest", nextest);
    if !nextest_ok {
        fail = true;
    }

    // 5. doctest (summed with nextest to match `cargo-test`'s exact floor count, `D1`)
    let mut doctest = Command::new("cargo");
    doctest
        .args(["test", "--workspace", "--doc"])
        .current_dir(&repo);
    let (doctest_ok, doctest_out) = run_streamed("doctest", doctest);
    if !doctest_ok {
        fail = true;
    }

    match (
        parse_nextest_passed(&nextest_out),
        parse_doctest_passed(&doctest_out),
    ) {
        (Some(nextest_n), Some(doc_n)) => {
            let total = nextest_n.saturating_add(doc_n);
            let (floor_ok, msg) = evaluate_floor_delta(total, m.settings.test_floor);
            println!("{msg} (nextest {nextest_n} + doctest {doc_n})");
            if !floor_ok {
                fail = true;
            }
        }
        (None, _) => {
            eprintln!("FAIL  could not parse passed test count from cargo-nextest summary");
            fail = true;
        }
        (_, None) => {
            eprintln!("FAIL  could not parse passed doctest count from cargo test --doc output");
            fail = true;
        }
    }

    // 6. cargo-doc (reuses build.toml's canonical cargo-doc gate definition)
    {
        let t0 = Instant::now();
        println!("== cargo-doc");
        let ok = gate_cargo_by_name(m, "cargo-doc");
        println!(
            "== cargo-doc exit {} ({} s)",
            if ok { 0 } else { 1 },
            t0.elapsed().as_secs()
        );
        if !ok {
            fail = true;
        }
    }

    // 7. cargo-check-no-ui
    {
        let t0 = Instant::now();
        println!("== cargo-check-no-ui");
        let ok = gate_cargo_by_name(m, "cargo-check-no-ui");
        println!(
            "== cargo-check-no-ui exit {} ({} s)",
            if ok { 0 } else { 1 },
            t0.elapsed().as_secs()
        );
        if !ok {
            fail = true;
        }
    }

    // 8. orphans
    {
        let t0 = Instant::now();
        println!("== orphans");
        let ok = gate_orphans();
        println!(
            "== orphans exit {} ({} s)",
            if ok { 0 } else { 1 },
            t0.elapsed().as_secs()
        );
        if !ok {
            fail = true;
        }
    }

    // 9. clean-tree
    if !args.allow_dirty {
        let t0 = Instant::now();
        println!("== clean-tree");
        match check_clean_tree(&repo) {
            Ok(()) => println!("PASS  clean-tree ({} s)", t0.elapsed().as_secs()),
            Err(msg) => {
                eprintln!("FAIL  {msg}");
                fail = true;
            }
        }
    }

    if fail {
        println!("glyph check: RED");
        ExitCode::from(1)
    } else {
        println!("glyph check: green");
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::{evaluate_floor_delta, parse_doctest_passed, parse_nextest_passed};

    #[test]
    fn parses_plain_and_ansi_nextest_summary_lines() {
        let plain = "Summary [  14.231s] 2520 tests run: 2520 passed, 12 skipped\n";
        assert_eq!(parse_nextest_passed(plain), Some(2520));

        let ansi = "\x1b[1;32m     Summary\x1b[0m [  11.001s] 2513 tests run: \x1b[1;32m2513 passed\x1b[0m, 8 skipped\n";
        assert_eq!(parse_nextest_passed(ansi), Some(2513));

        assert_eq!(parse_nextest_passed("nothing here"), None);
    }

    #[test]
    fn parses_and_sums_doctest_passed_counts() {
        let sample = "\
running 0 tests\n\
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\
running 1 test\n\
test crates/glyph-font/src/lib.rs - (line 12) - compile ... ok\n\
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
        assert_eq!(parse_doctest_passed(sample), Some(3));
        assert_eq!(parse_doctest_passed("no result lines"), None);
    }

    #[test]
    fn floor_delta_includes_doctests_and_reports_regression_equal_and_surplus() {
        // Exact floor match when nextest (2512) + doctest (1) == floor (2513) (D1).
        let (ok, msg) = evaluate_floor_delta(2512 + 1, 2513);
        assert!(ok && msg.contains("2513 == floor 2513"), "{msg}");

        let (ok, msg) = evaluate_floor_delta(2510, 2513);
        assert!(!ok && msg.contains("(-3)"), "{msg}");

        let (ok, msg) = evaluate_floor_delta(2525, 2513);
        assert!(ok && msg.contains("(+12"), "{msg}");
    }
}
