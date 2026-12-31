//! Reusable CLI flags mixin (`HostCliArgs`) and validated window-size parsing.

use std::path::PathBuf;

use anyhow::{anyhow, bail, Result};

/// Minimum accepted logical width for `--size`.
pub const MIN_WINDOW_WIDTH: u32 = 480;
/// Minimum accepted logical height for `--size`.
pub const MIN_WINDOW_HEIGHT: u32 = 360;
/// Maximum accepted logical width or height for `--size`.
pub const MAX_WINDOW_DIM: u32 = 8192;

/// Reusable CLI arguments flattened into standalone `glyph-app` binaries (`#[command(flatten)]`).
///
/// Derives [`clap::Args`] when the `cli` feature is enabled while remaining usable as plain data
/// under `--no-default-features` or `--features windowed`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct HostCliArgs {
    /// Initial window or capture dimensions (`WxH`, e.g. `1160x800`; clamped to `480..=8192` x `360..=8192`).
    #[cfg_attr(feature = "cli", arg(long, value_parser = parse_window_size))]
    pub size: Option<(u32, u32)>,

    /// Ephemeral theme preset override (e.g. `dark`, `tokyo_night`, `nord`). Never persisted to disk.
    #[cfg_attr(feature = "cli", arg(long))]
    pub theme: Option<String>,

    /// Deterministic fixture mode: disables live I/O, host theme files, and disk pref writes.
    #[cfg_attr(feature = "cli", arg(long))]
    pub fixture: bool,

    /// Render a single frame headlessly on GPU to `<PNG>` and exit 0.
    #[cfg_attr(feature = "cli", arg(long, value_name = "PNG"))]
    pub capture: Option<PathBuf>,
}

impl HostCliArgs {
    /// Deterministic fixture defaults for unit tests (`fixture: true`, all overrides `None`).
    #[must_use]
    pub const fn fixture_default() -> Self {
        Self {
            size: None,
            theme: None,
            fixture: true,
            capture: None,
        }
    }
}

/// Parse logical window dimensions `WxH` (e.g. `1160x800`), validated within
/// `480..=8192` x `360..=8192`.
///
/// # Errors
/// Returns an error if `raw` is not `WxH` integers or falls outside the supported bounds.
pub fn parse_window_size(raw: &str) -> Result<(u32, u32)> {
    let Some((w_str, h_str)) = raw.trim().split_once(['x', 'X']) else {
        bail!("--size must be WxH (e.g. 1160x800), got {raw:?}");
    };
    let w: u32 = w_str
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid width in --size {raw:?}"))?;
    let h: u32 = h_str
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid height in --size {raw:?}"))?;
    if !(MIN_WINDOW_WIDTH..=MAX_WINDOW_DIM).contains(&w)
        || !(MIN_WINDOW_HEIGHT..=MAX_WINDOW_DIM).contains(&h)
    {
        bail!(
            "--size dimensions must be within {MIN_WINDOW_WIDTH}..={MAX_WINDOW_DIM} x \
             {MIN_WINDOW_HEIGHT}..={MAX_WINDOW_DIM} (got {w}x{h})"
        );
    }
    Ok((w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_window_size_validates_format_and_bounds() {
        assert_eq!(parse_window_size("1160x800").unwrap(), (1160, 800));
        assert_eq!(parse_window_size(" 960X640 ").unwrap(), (960, 640));
        assert_eq!(parse_window_size("480x360").unwrap(), (480, 360));
        assert_eq!(parse_window_size("8192x8192").unwrap(), (8192, 8192));

        assert!(parse_window_size("479x360").is_err());
        assert!(parse_window_size("480x359").is_err());
        assert!(parse_window_size("8193x600").is_err());
        assert!(parse_window_size("bad").is_err());
        assert!(parse_window_size("800x").is_err());
    }

    #[test]
    fn fixture_default_sets_fixture_only() {
        let args = HostCliArgs::fixture_default();
        assert!(args.fixture);
        assert!(args.size.is_none());
        assert!(args.theme.is_none());
        assert!(args.capture.is_none());
    }

    #[cfg(feature = "cli")]
    #[test]
    fn clap_parses_all_host_flags() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            host: HostCliArgs,
        }

        let parsed = TestCli::try_parse_from([
            "test-app",
            "--size",
            "960x640",
            "--theme",
            "tokyo_night",
            "--fixture",
            "--capture",
            "out.png",
        ])
        .unwrap();
        assert_eq!(parsed.host.size, Some((960, 640)));
        assert_eq!(parsed.host.theme.as_deref(), Some("tokyo_night"));
        assert!(parsed.host.fixture);
        assert_eq!(parsed.host.capture, Some(PathBuf::from("out.png")));
    }
}
