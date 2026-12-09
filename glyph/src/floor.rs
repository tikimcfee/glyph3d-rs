//! `glyph floor [--raise]`: the cargo-test floor (`build.toml [settings] test_floor`).
//!
//! The floor is main's. Branches leave it alone (so two landings never conflict on it) and are
//! judged by the floor they carry from their last merge of main; the landing lead raises it
//! once per landed batch with `glyph floor --raise`, which runs the cargo-test gate and writes
//! the count it reports, never lower than the floor already there.

use crate::gates::{last_green_count, run_gate};
use crate::manifest::Manifest;
use crate::paths::root;

/// `glyph floor`: print the floor; with `raise`, run cargo-test and raise the floor to the
/// count it ran, if that is higher.
pub(crate) fn cmd_floor(m: &Manifest, raise: bool) -> bool {
    let floor = m.settings.test_floor;
    if !raise {
        println!("test floor: {floor} (main's; the landing lead raises it: glyph floor --raise)");
        return true;
    }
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
                println!("PASS  test_floor {floor} -> {count} in build.toml (commit it on main)");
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

/// `toml` with its one `test_floor = N` line set to `count`, or `None` when `count` is not
/// above `N` (the floor never goes down this way; lowering it is a deliberate edit). Every
/// other byte is kept.
pub(crate) fn raised_floor_text(toml: &str, count: u32) -> Result<Option<String>, String> {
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
    let Some((from, to, current)) = found else {
        return Err("build.toml: no `test_floor = N` line".to_string());
    };
    if count <= current {
        return Ok(None);
    }
    Ok(Some(format!(
        "{}test_floor = {count}{}",
        &toml[..from],
        &toml[to..]
    )))
}

#[cfg(test)]
mod tests {
    use super::raised_floor_text;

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
}
