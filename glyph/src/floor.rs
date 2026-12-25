//! `glyph floor [--raise | --set <N> --reason <TEXT>]`: the cargo-test floor
//! (`build.toml [settings] test_floor`).
//!
//! The floor is main's. Branches leave it alone (so two landings never conflict on it) and are
//! judged by the floor they carry from their last merge of main; the landing lead raises it
//! once per landed batch with `glyph floor --raise`, which runs the cargo-test gate and writes
//! the count it reports, never lower than the floor already there. Deliberate reductions (e.g.
//! deduplicating tests upstream) use `glyph floor --set <N> --reason "..."`, which records the
//! rationale directly above `test_floor = <N>` in `build.toml`.

use crate::gates::{last_green_count, run_gate};
use crate::manifest::Manifest;
use crate::paths::root;

/// `glyph floor`: print the floor; with `raise`, run cargo-test and raise the floor to the
/// count it ran, if that is higher; with `set`, set the floor explicitly with an audit comment.
pub(crate) fn cmd_floor(m: &Manifest, raise: bool, set: Option<u32>, reason: Option<&str>) -> bool {
    let floor = m.settings.test_floor;
    if let Some(target) = set {
        let Some(why) = reason.map(str::trim).filter(|s| !s.is_empty()) else {
            println!("FAIL  glyph floor --set requires a non-empty --reason");
            return false;
        };
        if target == 0 {
            println!("FAIL  test_floor must be >= 1");
            return false;
        }
        let path = root().join("build.toml");
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                println!("FAIL  {}: {e}", path.display());
                return false;
            }
        };
        match set_floor_text(&text, target, why) {
            Ok(new) => match std::fs::write(&path, new) {
                Ok(()) => {
                    println!("PASS  test_floor {floor} -> {target} in build.toml ({why})");
                    true
                }
                Err(e) => {
                    println!("FAIL  {}: {e}", path.display());
                    false
                }
            },
            Err(e) => {
                println!("FAIL  {e}");
                false
            }
        }
    } else if !raise {
        println!(
            "test floor: {floor} (main's; raise: glyph floor --raise; deliberate change: glyph floor --set <N> --reason ...)"
        );
        true
    } else {
        let Some(gate) = m.gate.iter().find(|g| g.name == "cargo-test") else {
            println!("FAIL  no gate named cargo-test");
            return false;
        };
        if !run_gate(gate, m, false) {
            println!("FAIL  floor not raised: cargo-test is red");
            return false;
        }
        let Some(count) = last_green_count() else {
            println!("FAIL  floor not raised: cargo-test reported no count");
            return false;
        };
        let path = root().join("build.toml");
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                println!("FAIL  {}: {e}", path.display());
                return false;
            }
        };
        match raised_floor_text(&text, count) {
            Ok(None) => {
                println!("PASS  test_floor stays {floor}: {count} tests ran");
                true
            }
            Ok(Some(new)) => match std::fs::write(&path, new) {
                Ok(()) => {
                    println!(
                        "PASS  test_floor {floor} -> {count} in build.toml (commit it on main)"
                    );
                    true
                }
                Err(e) => {
                    println!("FAIL  {}: {e}", path.display());
                    false
                }
            },
            Err(e) => {
                println!("FAIL  {e}");
                false
            }
        }
    }
}

fn find_floor_line(toml: &str) -> Result<(usize, usize, u32), String> {
    let mut found: Option<(usize, usize, u32)> = None;
    let mut start = 0;
    for line in toml.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        if let Some(value) = body.strip_prefix("test_floor = ") {
            let n = value
                .trim()
                .parse::<u32>()
                .map_err(|_| format!("build.toml: test_floor is not a number: {body:?}"))?;
            if found.is_some() {
                return Err("build.toml: more than one test_floor line".to_string());
            }
            found = Some((start, start + body.len(), n));
        }
        start += line.len();
    }
    found.ok_or_else(|| "build.toml: no `test_floor = N` line".to_string())
}

/// `toml` with its one `test_floor = N` line set to `count`, or `None` when `count` is not
/// above `N` (the floor never goes down this way; lowering it is a deliberate edit). Every
/// other byte is kept.
pub(crate) fn raised_floor_text(toml: &str, count: u32) -> Result<Option<String>, String> {
    let (from, to, current) = find_floor_line(toml)?;
    if count <= current {
        return Ok(None);
    }
    Ok(Some(format!(
        "{}test_floor = {count}{}",
        &toml[..from],
        &toml[to..]
    )))
}

/// Rewrites `test_floor = N` in `toml` to `target` (allowing deliberate reductions) and inserts
/// a single-line audit comment naming `<old> -> <new>` and `reason` right above the line.
pub(crate) fn set_floor_text(toml: &str, target: u32, reason: &str) -> Result<String, String> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("reason must not be empty".to_string());
    }
    if reason.contains('\n') || reason.contains('\r') {
        return Err("reason must be a single line".to_string());
    }
    if target == 0 {
        return Err("test_floor must be >= 1".to_string());
    }
    let (from, to, current) = find_floor_line(toml)?;
    let verb = if target < current {
        "on purpose"
    } else {
        "set"
    };
    Ok(format!(
        "{}# {current} -> {target} {verb}: {reason}\ntest_floor = {target}{}",
        &toml[..from],
        &toml[to..]
    ))
}

#[cfg(test)]
mod tests {
    use super::{raised_floor_text, set_floor_text};

    const TOML: &str = "[settings]\n# a note about the floor\ntest_floor = 1780\nslack = 3\n";

    #[test]
    fn raise_rewrites_only_the_floor_line() {
        let new = raised_floor_text(TOML, 1790).unwrap().unwrap();
        assert_eq!(
            new,
            "[settings]\n# a note about the floor\ntest_floor = 1790\nslack = 3\n"
        );
    }

    #[test]
    fn raise_never_lowers_or_rewrites_an_equal_floor() {
        assert_eq!(raised_floor_text(TOML, 1780).unwrap(), None);
        assert_eq!(raised_floor_text(TOML, 12).unwrap(), None);
    }

    #[test]
    fn raise_refuses_a_missing_doubled_or_odd_floor() {
        assert!(raised_floor_text("[settings]\n", 5).is_err());
        assert!(raised_floor_text("test_floor = 1\ntest_floor = 2\n", 5).is_err());
        assert!(raised_floor_text("test_floor = many\n", 5).is_err());
    }

    #[test]
    fn set_records_audit_comment_for_deliberate_reduction_and_rejects_bad_args() {
        let lowered = set_floor_text(TOML, 1600, "deduped 180 upstream vt tests").unwrap();
        assert_eq!(
            lowered,
            "[settings]\n# a note about the floor\n# 1780 -> 1600 on purpose: deduped 180 upstream vt tests\ntest_floor = 1600\nslack = 3\n"
        );
        assert!(set_floor_text(TOML, 0, "zero").is_err());
        assert!(set_floor_text(TOML, 1600, "   ").is_err());
        assert!(set_floor_text(TOML, 1600, "line1\nline2").is_err());
    }
}
