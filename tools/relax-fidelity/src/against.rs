//! `relax-fidelity against RELAX`: the battery as rustc built it (this program) against the same
//! source under relax in several configurations, every line compared. Outputs land in
//! `target/out/`.
//!
//! - `relax`: a warm run (the cache's O2 code links at start).
//! - `relax-cold`: a cold cache and 16 repetitions: baseline code first, O2/O3 builds installed
//!   while it runs (the per-repetition self-check shows any change).
//! - `relax-sse`: `RELAX_NO_AVX=1`: the SSE encodings, and `mul_add` through the C `fma` instead
//!   of `vfmadd` (relax's `fma_native()` is false without AVX).
//! - `relax-interp`: `RELAX_INTERP=all`: the interpreter tier (aarch64 only; relax has none on
//!   x86-64).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::Path;
use std::process::Command;

/// How many differing lines are printed per kernel.
const SHOWN: usize = 3;

fn finish(cmd: &mut Command) -> Result<(), String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    match cmd.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("{name} failed ({status})")),
        Err(e) => Err(format!("cannot run {name}: {e}")),
    }
}

/// Runs `cmd` with its output in `out/<name>.txt` and `.err`, and returns the first.
fn record(cmd: &mut Command, out: &Path, name: &str) -> Result<String, String> {
    let file = |ext: &str| out.join(format!("{name}.{ext}"));
    let create = |ext: &str| File::create(file(ext)).map_err(|e| format!("{}: {e}", file(ext).display()));
    finish(cmd.stdout(create("txt")?).stderr(create("err")?)).map_err(|e| format!("{name}: {e}, see its .err"))?;
    fs::read_to_string(file("txt")).map_err(|e| format!("{name}: {e}"))
}

pub fn run(relax: &str) -> Result<(), String> {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let relax = &std::path::absolute(relax).map_err(|e| format!("{relax}: {e}"))?;
    let out = &here.join("target/out");
    fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let under = |name: &str, reps: &str, more: &[(&str, &str)]| {
        let mut cmd = Command::new(relax);
        cmd.current_dir(here).args(["run", "--quiet", "relax-fidelity"]);
        cmd.env("RELAX_FIDELITY_REPS", reps).envs(more.iter().copied());
        record(&mut cmd, out, name)
    };
    // Each configuration gets a clean cache of its own: a cached build made with AVX must not
    // stand in for one without.
    let clean = || finish(Command::new(relax).current_dir(here).args(["clean", "-p", "relax-fidelity"]));

    let me = std::env::current_exe().map_err(|e| format!("this program: {e}"))?;
    let rustc = record(&mut Command::new(me), out, "rustc")?;
    under("relax-warmup", "1", &[])?;
    let mut runs = vec![("relax", under("relax", "3", &[])?)];
    clean()?;
    runs.push(("relax-cold", under("relax-cold", "16", &[])?));
    clean()?;
    runs.push(("relax-sse", under("relax-sse", "3", &[("RELAX_NO_AVX", "1")])?));
    clean()?;
    if cfg!(target_arch = "aarch64") {
        runs.push(("relax-interp", under("relax-interp", "3", &[("RELAX_INTERP", "all")])?));
    }
    println!("{:<13} {}", "rustc", rustc.lines().last().unwrap_or_default());
    for (name, text) in &runs {
        println!("== rustc vs {name}\n{}", compare(&rustc, text)?);
        let err = fs::read_to_string(out.join(format!("{name}.err"))).unwrap_or_default();
        if err.lines().any(|line| line.starts_with("rep ")) {
            println!("   {name} changed between repetitions (a tier installed mid-run computes differently):");
            err.lines().filter(|line| line.trim_start().starts_with("rep ")).take(12).for_each(|line| println!("   {line}"));
        }
    }
    Ok(())
}

/// Whether `hex` is a NaN's bits, f32's or f64's by its length.
fn is_nan(hex: &str) -> bool {
    let digits = hex.trim_start_matches("0x");
    match u64::from_str_radix(digits, 16) {
        Ok(bits) if digits.len() <= 8 => f32::from_bits(bits as u32).is_nan(),
        Ok(bits) => f64::from_bits(bits).is_nan(),
        Err(_) => false,
    }
}

/// Whether two differing lines of kernel `kernel` differ only in a NaN's payload, which Rust
/// leaves unspecified. A sweep's line carries two digests, NaNs folded to one pattern and raw:
/// only the first differing is a value difference.
fn same_values(kernel: &str, a: &str, b: &str) -> bool {
    let result = |line: &str| -> Vec<String> {
        line.rsplit("=> ").next().unwrap_or_default().split_whitespace().map(str::to_owned).collect()
    };
    let (a, b) = (result(a), result(b));
    if kernel.starts_with("sweep.") {
        return a.first() == b.first();
    }
    let float = kernel.starts_with("f32.") || kernel.starts_with("f64.");
    let nans = matches!((&a[..], &b[..]), ([a], [b]) if is_nan(a) && is_nan(b));
    float && nans && !kernel.ends_with("bits_rt")
}

/// The two outputs' differences by kernel: NaN payloads counted, values also shown.
fn compare(a: &str, b: &str) -> Result<String, String> {
    let (a, b): (Vec<&str>, Vec<&str>) = (a.lines().collect(), b.lines().collect());
    if a.len() != b.len() || a.is_empty() {
        return Err(format!("line counts differ, or are none: {} vs {}", a.len(), b.len()));
    }
    let mut nans: BTreeMap<&str, usize> = BTreeMap::new();
    let mut values: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    for (x, y) in a.iter().zip(&b).filter(|(x, y)| x != y && !x.starts_with("lines:")) {
        let kernel = x.split_whitespace().next().unwrap_or_default();
        if same_values(kernel, x, y) {
            *nans.entry(kernel).or_default() += 1;
        } else {
            values.entry(kernel).or_default().push((x, y));
        }
    }
    let mut out = format!(
        "{} lines; NaN-payload-only differences: {}; value differences: {}",
        a.len(),
        nans.values().sum::<usize>(),
        values.values().map(Vec::len).sum::<usize>()
    );
    for (kernel, n) in nans {
        out.push_str(&format!("\n  nan  {kernel}: {n}"));
    }
    for (kernel, lines) in values {
        out.push_str(&format!("\n  VALUE {kernel}: {}", lines.len()));
        for (x, y) in lines.iter().take(SHOWN) {
            out.push_str(&format!("\n    A {x}\n    B {y}"));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nan_payload_is_told_from_a_value() {
        let a = "f32.add 1 2 => 7fc00001\nf32.add 3 4 => 00000001\nf32.bits_rt 1 => 7fc00001\nsweep.sin 0 => aa bb\nsweep.sin 1 => aa bb";
        let b = "f32.add 1 2 => ffc00000\nf32.add 3 4 => 00000002\nf32.bits_rt 1 => 7fc00002\nsweep.sin 0 => aa cc\nsweep.sin 1 => ab bb";
        let said = compare(a, b).unwrap();
        assert!(said.starts_with("5 lines; NaN-payload-only differences: 2; value differences: 3"), "{said}");
        for expected in ["nan  f32.add: 1", "VALUE f32.add: 1", "VALUE f32.bits_rt: 1", "nan  sweep.sin: 1", "VALUE sweep.sin: 1"] {
            assert!(said.contains(expected), "{expected} in {said}");
        }
        assert!(compare(a, a).unwrap().contains("differences: 0; value differences: 0"));
        assert!(compare(a, "").is_err() && compare("", "").is_err());
    }
}
