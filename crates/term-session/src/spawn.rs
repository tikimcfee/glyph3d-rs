//! Shared shell/command spawn validation and `SpawnOptions` normalization helpers for
//! `glyph-host` and `tinytab-stage`.

use crate::SpawnOptions;

/// Maximum byte length of a `g3d-termd` name segment (host, namespace, or terminal id).
pub const MAX_SEGMENT_LEN: usize = 64;
/// Maximum byte length of a validated shell command string.
pub const MAX_COMMAND_LEN: usize = 2048;
/// Maximum byte length of a validated working directory string.
pub const MAX_CWD_LEN: usize = 1024;

/// Validate a terminal segment name (`what`: `"host"`, `"namespace"`, `"terminal id"`, etc.):
/// - enforces [`termd_client::validate_name`] (`1..=64` ASCII `[A-Za-z0-9._-]`),
/// - enforces `name.len() <= max_len`,
/// - rejects `"."`, `".."`, and any leading `'-'` (preventing option/path injection).
pub fn validate_shell_name(what: &str, name: &str, max_len: usize) -> Result<(), String> {
    termd_client::validate_name(what, name).map_err(|e| e.to_string())?;
    if name.len() > max_len {
        return Err(format!(
            "{what} {name:?} exceeds maximum length of {max_len} bytes"
        ));
    }
    if name == "." || name == ".." || name.starts_with('-') {
        return Err(format!(
            "{what} {name:?} may not be '.', '..' or start with '-'"
        ));
    }
    Ok(())
}

/// Normalize an optional remote working directory: `None`, blank strings, and bare `"~"` become
/// `None` so remote `g3d-termd` opens in that host's `$HOME` instead of rejecting a literal tilde.
#[must_use]
pub fn normalize_remote_cwd(cwd: Option<&str>) -> Option<String> {
    cwd.and_then(|dir| {
        let trimmed = dir.trim();
        (!trimmed.is_empty() && trimmed != "~").then(|| trimmed.to_owned())
    })
}

/// Build [`SpawnOptions`] for a remote shell with an optional explicit `argv` and normalized
/// working directory (`None`, blank, or `"~"` omitted).
#[must_use]
pub fn build_remote_shell_spawn(
    id: impl Into<String>,
    argv: Option<Vec<String>>,
    cwd: Option<&str>,
    cols: u16,
    rows: u16,
) -> SpawnOptions {
    let mut opts = SpawnOptions::shell(id, cols, rows);
    opts.argv = argv.filter(|a| !a.is_empty());
    opts.cwd = normalize_remote_cwd(cwd);
    opts
}

/// Build validated [`SpawnOptions`] from user-supplied `raw_cwd` (`"~"`, `"~/..."`, or `"/..."`)
/// and optional shell command string `raw_cmd`.
///
/// - Rejects control characters, oversized command/cwd strings, `..` path segments, and relative
///   paths other than `"~"` / `"~/..."`.
/// - Bare `"~"` normalizes to `cwd: None` (`$HOME`); `"~/sub"` wraps in `/bin/sh -lc` so it
///   expands on the target host across Linux and macOS alike.
/// - **Shell execution:** `raw_cmd` is passed verbatim to `/bin/sh -lc` and is shell-interpreted.
///   Validation only rejects control characters and oversized strings (not shell metacharacters),
///   so callers must pass only caller-trusted user commands.
pub fn build_shell_spawn_options(
    id: &str,
    raw_cwd: Option<&str>,
    raw_cmd: Option<&str>,
    cols: u16,
    rows: u16,
) -> Result<SpawnOptions, String> {
    let mut opts = SpawnOptions::shell(id, cols, rows);
    let cmd = raw_cmd.map(str::trim).filter(|s| !s.is_empty());
    if let Some(c) = cmd {
        if c.len() > MAX_COMMAND_LEN || c.chars().any(char::is_control) {
            return Err("Invalid command string".to_owned());
        }
    }

    let mut tilde_rel: Option<String> = None;
    if let Some(c) = normalize_remote_cwd(raw_cwd) {
        if c.len() > MAX_CWD_LEN || c.chars().any(char::is_control) {
            return Err("Invalid working directory".to_owned());
        }
        if c.split('/').any(|seg| seg == "..") {
            return Err("Working directory must not contain '..'".to_owned());
        }
        if c.starts_with('/') {
            opts.cwd = Some(c);
        } else if let Some(rel) = c.strip_prefix("~/") {
            if !rel.is_empty() {
                tilde_rel = Some(rel.to_owned());
            }
        } else {
            return Err("Directory must be '~', '~/...', or '/...'".to_owned());
        }
    }

    if let Some(rel) = tilde_rel {
        let quoted_rel = rel.replace('\'', "'\"'\"'");
        let script = if let Some(c) = cmd {
            format!("cd ~/'{quoted_rel}' && {c}")
        } else {
            format!("cd ~/'{quoted_rel}' && exec \"${{SHELL:-/bin/sh}}\" -l")
        };
        opts.argv = Some(vec!["/bin/sh".into(), "-lc".into(), script]);
    } else if let Some(c) = cmd {
        opts.argv = Some(vec!["/bin/sh".into(), "-lc".into(), c.to_owned()]);
    }

    Ok(opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_shell_name_enforces_charset_length_and_injection_guards() {
        assert!(validate_shell_name("namespace", "default", MAX_SEGMENT_LEN).is_ok());
        assert!(validate_shell_name("host", "build-01.lan", MAX_SEGMENT_LEN).is_ok());
        assert!(validate_shell_name("session", "abc_123", 48).is_ok());

        for bad in ["", ".", "..", "-flag", "a/b", "a b", "a;b", "a\nb"] {
            assert!(
                validate_shell_name("segment", bad, MAX_SEGMENT_LEN).is_err(),
                "{bad:?} must be rejected"
            );
        }
        assert!(validate_shell_name("session", &"a".repeat(49), 48).is_err());
        assert!(validate_shell_name("host", &"a".repeat(65), MAX_SEGMENT_LEN).is_err());
    }

    #[test]
    fn remote_shell_spawn_normalizes_blank_and_tilde_cwd() {
        let opts = build_remote_shell_spawn("t1", Some(vec![]), Some(" ~ "), 100, 30);
        assert_eq!(opts.id, "t1");
        assert_eq!(opts.argv, None);
        assert_eq!(opts.cwd, None);

        let opts2 =
            build_remote_shell_spawn("t2", Some(vec!["htop".into()]), Some(" /srv/app "), 120, 40);
        assert_eq!(opts2.argv, Some(vec!["htop".into()]));
        assert_eq!(opts2.cwd.as_deref(), Some("/srv/app"));
    }

    #[test]
    fn build_shell_spawn_options_validates_paths_tilde_and_commands() {
        let home = build_shell_spawn_options("s1", Some("~"), None, 80, 24).expect("bare ~");
        assert_eq!(home.cwd, None);
        assert_eq!(home.argv, None);

        let abs = build_shell_spawn_options("s2", Some("/tmp/work"), Some("ls -la"), 80, 24)
            .expect("abs path + cmd");
        assert_eq!(abs.cwd.as_deref(), Some("/tmp/work"));
        assert_eq!(
            abs.argv,
            Some(vec!["/bin/sh".into(), "-lc".into(), "ls -la".into()])
        );

        let tilde_sub =
            build_shell_spawn_options("s3", Some("~/dev/app"), None, 80, 24).expect("~/sub");
        assert_eq!(tilde_sub.cwd, None);
        let argv = tilde_sub.argv.expect("wrapped login shell");
        assert_eq!(argv[0], "/bin/sh");
        assert_eq!(argv[1], "-lc");
        assert!(argv[2].starts_with("cd ~/'dev/app' && exec "));

        // Reject traversal, relative paths, control chars, and oversized strings.
        assert!(build_shell_spawn_options("s4", Some("/tmp/../etc"), None, 80, 24).is_err());
        assert!(build_shell_spawn_options("s5", Some("relative/dir"), None, 80, 24).is_err());
        assert!(build_shell_spawn_options("s6", Some("/tmp\n/x"), None, 80, 24).is_err());
        assert!(build_shell_spawn_options("s7", None, Some("echo\x00hi"), 80, 24).is_err());
        assert!(build_shell_spawn_options(
            "s8",
            None,
            Some(&"x".repeat(MAX_COMMAND_LEN + 1)),
            80,
            24
        )
        .is_err());
    }
}
