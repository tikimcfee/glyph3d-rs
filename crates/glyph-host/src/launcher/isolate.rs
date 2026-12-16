//! Isolating a nested app from the outer desktop: its own profile and single-instance flags for browsers and editors.

use super::*;

pub(super) fn has_flag(args: &[String], flag: &str) -> bool {
    let prefix = format!("{flag}=");
    args.iter().any(|a| a == flag || a.starts_with(&prefix))
}

pub(super) fn is_env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// If `argv` starts with `env` (or `/usr/bin/env`) followed by simple options / `KEY=VAL`
/// assignments, return the index of the wrapped target command; otherwise `0`.
pub(super) fn unwrap_env_prefix(argv: &[String]) -> usize {
    let Some(first) = argv.first() else {
        return 0;
    };
    let first_base = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first.as_str());
    if first_base != "env" {
        return 0;
    }
    let mut i = 1;
    let mut parsing_opts = true;
    while i < argv.len() {
        let tok = argv[i].as_str();
        if parsing_opts {
            if tok == "--" {
                i += 1;
                parsing_opts = false;
                continue;
            }
            if matches!(tok, "-i" | "-" | "-0" | "--ignore-environment" | "--null") {
                i += 1;
                continue;
            }
            if matches!(tok, "-u" | "--unset" | "-C" | "--chdir") {
                if i + 1 >= argv.len() {
                    return 0;
                }
                i += 2;
                continue;
            }
            if tok.starts_with("--unset=") || tok.starts_with("--chdir=") {
                i += 1;
                continue;
            }
            if tok.starts_with('-') {
                // Unknown flag (e.g. `-S` split-string): avoid misinterpreting the command line.
                return 0;
            }
            parsing_opts = false;
        }
        if let Some((key, _)) = tok.split_once('=') {
            if is_env_var_name(key) {
                i += 1;
                continue;
            }
        }
        return i;
    }
    0
}

pub(super) fn is_versioned_electron(basename: &str) -> bool {
    basename
        .strip_prefix("electron")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Arch/AUR `*-electron` wrapper scripts (e.g. `/usr/bin/vscodium-electron`) read
/// `<UPPER_SNAKE_BASENAME>_OZONE_PLATFORM` (defaulting to `x11`) and ignore
/// `ELECTRON_OZONE_PLATFORM_HINT`. Return that env var name for `*-electron` wrappers.
pub(super) fn electron_wrapper_ozone_env_var(basename: &str) -> Option<String> {
    if !basename.ends_with("-electron") {
        return None;
    }
    let mut out = String::with_capacity(basename.len() + "_OZONE_PLATFORM".len());
    for ch in basename.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_uppercase());
        } else {
            out.push('_');
        }
    }
    out.push_str("_OZONE_PLATFORM");
    Some(out)
}

pub(super) fn is_code_editor_family(basename: &str) -> bool {
    matches!(
        basename,
        "code"
            | "code-oss"
            | "code-insiders"
            | "codium"
            | "codium-insiders"
            | "vscodium"
            | "vscodium-bin"
            | "vscodium-electron"
            | "vscodium-insiders"
            | "cursor"
            | "windsurf"
            | "antigravity"
    ) || basename.starts_with("vscodium-")
        || basename.starts_with("codium-")
}

pub(super) fn is_chromium_or_electron_family(basename: &str) -> bool {
    matches!(
        basename,
        "chromium"
            | "chromium-browser"
            | "ungoogled-chromium"
            | "thorium-browser"
            | "google-chrome"
            | "google-chrome-stable"
            | "google-chrome-beta"
            | "google-chrome-unstable"
            | "brave"
            | "brave-browser"
            | "brave-browser-stable"
            | "brave-browser-beta"
            | "brave-browser-nightly"
            | "vivaldi"
            | "vivaldi-stable"
            | "vivaldi-snapshot"
            | "microsoft-edge"
            | "microsoft-edge-stable"
            | "microsoft-edge-beta"
            | "microsoft-edge-dev"
            | "opera"
            | "opera-beta"
            | "opera-developer"
            | "electron"
            | "vesktop"
            | "discord"
            | "discord-canary"
            | "discord-ptb"
            | "slack"
            | "obsidian"
            | "heroic"
            | "1password"
            | "element-desktop"
            | "signal-desktop"
    ) || is_versioned_electron(basename)
        || basename.ends_with("-electron")
}

/// Inject isolated nested-compositor profile, single-instance flags, and per-app wrapper env
/// overrides for browsers, Electron apps, and editors that would otherwise fall back to X11 or
/// forward a window open request to an outer desktop session over DBus/IPC.
///
/// Unwraps leading `env KEY=VAL ...` prefixes before matching the target executable basename.
/// Fails closed (`Err`) if an isolated profile directory cannot be securely created or verified
/// (never injects an untrusted/missing profile path). Unknown apps pass through unchanged.
pub fn isolate_app_launch(argv: &[String], profile_root: &Path) -> Result<IsolatedLaunch, String> {
    if argv.is_empty() {
        return Ok(IsolatedLaunch {
            argv: Vec::new(),
            isolated_profile: None,
            extra_env: BTreeMap::new(),
        });
    }
    let env_prefix_len = unwrap_env_prefix(argv);
    let prefix = &argv[..env_prefix_len];
    let target = &argv[env_prefix_len..];
    let Some((program, rest)) = target.split_first() else {
        return Ok(IsolatedLaunch {
            argv: argv.to_vec(),
            isolated_profile: None,
            extra_env: BTreeMap::new(),
        });
    };
    let basename = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program.as_str())
        .to_ascii_lowercase();

    let mut extra_env = BTreeMap::new();
    let wrap = |mut inner: Vec<String>, isolated_profile: Option<PathBuf>, extra_env| {
        if prefix.is_empty() {
            IsolatedLaunch {
                argv: inner,
                isolated_profile,
                extra_env,
            }
        } else {
            let mut full = Vec::with_capacity(prefix.len() + inner.len());
            full.extend_from_slice(prefix);
            full.append(&mut inner);
            IsolatedLaunch {
                argv: full,
                isolated_profile,
                extra_env,
            }
        }
    };

    if matches!(
        basename.as_str(),
        "firefox"
            | "firefox-esr"
            | "firefox-developer-edition"
            | "firefox-nightly"
            | "librewolf"
            | "zen-browser"
            | "zen"
            | "waterfox"
            | "floorp"
    ) {
        let already_isolated = has_flag(rest, "--profile")
            || has_flag(rest, "-profile")
            || rest.iter().any(|a| {
                a == "-P" || a == "--new-instance" || a == "--no-remote" || a == "-no-remote"
            });
        if already_isolated {
            return Ok(wrap(target.to_vec(), None, extra_env));
        }
        let profile_dir = profile_root.join(&basename);
        local_sock::ensure_private_dir(&profile_dir, "isolated app profile")?;
        let mut out = Vec::with_capacity(target.len() + 3);
        out.push(program.clone());
        out.push("--new-instance".to_owned());
        out.push("--profile".to_owned());
        out.push(profile_dir.to_string_lossy().into_owned());
        out.extend_from_slice(rest);
        return Ok(wrap(out, Some(profile_dir), extra_env));
    }

    if is_code_editor_family(&basename) {
        if let Some(var) = electron_wrapper_ozone_env_var(&basename) {
            extra_env.insert(var, Some("wayland".to_owned()));
        }
        let has_new_window = rest.iter().any(|a| a == "--new-window" || a == "-n");
        let has_ozone = has_flag(rest, "--ozone-platform");
        let has_data_dir = has_flag(rest, "--user-data-dir");
        if has_new_window && has_ozone && has_data_dir {
            return Ok(wrap(target.to_vec(), None, extra_env));
        }
        let mut out = Vec::with_capacity(target.len() + 3);
        out.push(program.clone());
        if !has_new_window {
            out.push("--new-window".to_owned());
        }
        if !has_ozone {
            out.push("--ozone-platform=wayland".to_owned());
        }
        let isolated = if !has_data_dir {
            let profile_dir = profile_root.join(&basename);
            local_sock::ensure_private_dir(&profile_dir, "isolated app profile")?;
            out.push(format!("--user-data-dir={}", profile_dir.display()));
            Some(profile_dir)
        } else {
            None
        };
        out.extend_from_slice(rest);
        return Ok(wrap(out, isolated, extra_env));
    }

    if is_chromium_or_electron_family(&basename) {
        if let Some(var) = electron_wrapper_ozone_env_var(&basename) {
            extra_env.insert(var, Some("wayland".to_owned()));
        }
        let has_data_dir = has_flag(rest, "--user-data-dir");
        let has_ozone = has_flag(rest, "--ozone-platform");
        if has_data_dir && has_ozone {
            return Ok(wrap(target.to_vec(), None, extra_env));
        }
        let mut out = Vec::with_capacity(target.len() + 2);
        out.push(program.clone());
        let isolated = if !has_data_dir {
            let profile_dir = profile_root.join(&basename);
            local_sock::ensure_private_dir(&profile_dir, "isolated app profile")?;
            out.push(format!("--user-data-dir={}", profile_dir.display()));
            Some(profile_dir)
        } else {
            None
        };
        if !has_ozone {
            out.push("--ozone-platform=wayland".to_owned());
        }
        out.extend_from_slice(rest);
        return Ok(wrap(out, isolated, extra_env));
    }

    match basename.as_str() {
        "kate" | "kwrite" => {
            if rest.iter().any(|a| a == "-n" || a == "--new") {
                return Ok(wrap(target.to_vec(), None, extra_env));
            }
            let mut out = Vec::with_capacity(target.len() + 1);
            out.push(program.clone());
            out.push("-n".to_owned());
            out.extend_from_slice(rest);
            Ok(wrap(out, None, extra_env))
        }
        "ghostty" => {
            let mut out = Vec::with_capacity(target.len() + 1);
            out.push(program.clone());
            let mut saw_single_instance = false;
            let mut i = 0;
            while i < rest.len() {
                let arg = &rest[i];
                if let Some(val) = arg.strip_prefix("--gtk-single-instance=") {
                    saw_single_instance = true;
                    if val.eq_ignore_ascii_case("true") || val.eq_ignore_ascii_case("detect") {
                        out.push("--gtk-single-instance=false".to_owned());
                    } else {
                        out.push(arg.clone());
                    }
                    i += 1;
                } else if arg == "--gtk-single-instance" {
                    saw_single_instance = true;
                    out.push("--gtk-single-instance=false".to_owned());
                    if rest.get(i + 1).is_some_and(|next| {
                        next.eq_ignore_ascii_case("true")
                            || next.eq_ignore_ascii_case("false")
                            || next.eq_ignore_ascii_case("detect")
                    }) {
                        i += 2;
                    } else {
                        i += 1;
                    }
                } else {
                    out.push(arg.clone());
                    i += 1;
                }
            }
            if !saw_single_instance {
                out.insert(1, "--gtk-single-instance=false".to_owned());
            }
            Ok(wrap(out, None, extra_env))
        }
        _ => Ok(wrap(target.to_vec(), None, extra_env)),
    }
}
