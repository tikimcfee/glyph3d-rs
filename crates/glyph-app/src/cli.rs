//! Reusable CLI flags mixin (`HostCliArgs`) and validated window-size parsing.

use std::path::PathBuf;

use anyhow::{anyhow, bail, Result};

/// Minimum accepted logical width for `--size`.
pub const MIN_WINDOW_WIDTH: u32 = 480;
/// Minimum accepted logical height for `--size`.
pub const MIN_WINDOW_HEIGHT: u32 = 360;
/// Maximum accepted logical width or height for `--size`.
pub const MAX_WINDOW_DIM: u32 = 8192;

/// Environment variable exported by Glyph3D Stage pointing at its SurfacePort Unix socket.
pub const STAGE_SURFACE_SOCKET_ENV: &str = "GLYPH_STAGE_SURFACE_SOCKET";

/// Resolved Stage embedding target for a `glyph-app` launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmbedTarget {
    /// Explicitly requested via `--surface-socket <PATH>` or `--embed`: connection failure is fatal.
    Explicit(PathBuf),
    /// Automatically selected from `GLYPH_STAGE_SURFACE_SOCKET`: falls back to a standalone window
    /// with a warning if the inherited socket path is stale/unreachable.
    Auto(PathBuf),
}

impl EmbedTarget {
    #[must_use]
    pub fn socket_path(&self) -> &std::path::Path {
        match self {
            Self::Explicit(p) | Self::Auto(p) => p.as_path(),
        }
    }
}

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

    /// Embed inside Glyph3D Stage via SurfacePort (uses `--surface-socket`,
    /// `GLYPH_STAGE_SURFACE_SOCKET`, or Stage's default `default` surface socket).
    #[cfg_attr(feature = "cli", arg(long, conflicts_with = "standalone"))]
    pub embed: bool,

    /// Explicit Glyph3D Stage SurfacePort Unix socket path (implies `--embed`).
    #[cfg_attr(
        feature = "cli",
        arg(long, value_name = "PATH", conflicts_with = "standalone")
    )]
    pub surface_socket: Option<PathBuf>,

    /// Force a standalone native OS window even when `GLYPH_STAGE_SURFACE_SOCKET` is set.
    #[cfg_attr(feature = "cli", arg(long))]
    pub standalone: bool,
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
            embed: false,
            surface_socket: None,
            standalone: false,
        }
    }

    /// Resolve whether this launch should embed into Glyph3D Stage via SurfacePort:
    /// - `--standalone` always returns `Ok(None)` (forces a native winit window).
    /// - `--surface-socket <PATH>` returns `Ok(Some(EmbedTarget::Explicit(PATH)))`.
    /// - `--embed` uses `env_socket` if non-empty, else `default_socket()` (error if neither exists).
    /// - Otherwise, non-empty `env_socket` (`GLYPH_STAGE_SURFACE_SOCKET`) returns `Ok(Some(EmbedTarget::Auto(..)))`.
    ///
    /// # Errors
    /// Returns an error if `--standalone` is combined programmatically with `--embed` /
    /// `--surface-socket`, if `--surface-socket` is empty, or if `--embed` has no socket path.
    pub fn resolve_embed_target(
        &self,
        env_socket: Option<&str>,
        default_socket: impl FnOnce() -> Result<PathBuf>,
    ) -> Result<Option<EmbedTarget>> {
        if self.standalone {
            if self.embed || self.surface_socket.is_some() {
                bail!("--standalone cannot be combined with --embed or --surface-socket");
            }
            return Ok(None);
        }
        if let Some(path) = self.surface_socket.as_deref() {
            if path.as_os_str().is_empty() {
                bail!("--surface-socket path cannot be empty");
            }
            return Ok(Some(EmbedTarget::Explicit(path.to_path_buf())));
        }
        let env_path = env_socket
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        if self.embed {
            let path = match env_path {
                Some(p) => p,
                None => default_socket()?,
            };
            return Ok(Some(EmbedTarget::Explicit(path)));
        }
        Ok(env_path.map(EmbedTarget::Auto))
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
        assert!(!args.embed);
        assert!(args.surface_socket.is_none());
        assert!(!args.standalone);
    }

    #[test]
    fn resolve_embed_target_precedence_and_standalone_escape_hatch() {
        let default_sock = || Ok(PathBuf::from("/tmp/default-surface.sock"));

        // Plain launch without env -> standalone (None).
        let plain = HostCliArgs::default();
        assert_eq!(
            plain.resolve_embed_target(None, default_sock).unwrap(),
            None
        );
        assert_eq!(
            plain
                .resolve_embed_target(Some("  "), default_sock)
                .unwrap(),
            None
        );

        // Inherited GLYPH_STAGE_SURFACE_SOCKET -> Auto embed.
        assert_eq!(
            plain
                .resolve_embed_target(Some("/tmp/live.sock"), default_sock)
                .unwrap(),
            Some(EmbedTarget::Auto(PathBuf::from("/tmp/live.sock")))
        );

        // --standalone overrides GLYPH_STAGE_SURFACE_SOCKET.
        let standalone = HostCliArgs {
            standalone: true,
            ..HostCliArgs::default()
        };
        assert_eq!(
            standalone
                .resolve_embed_target(Some("/tmp/live.sock"), default_sock)
                .unwrap(),
            None
        );

        // --embed uses env when set, else default socket, always Explicit.
        let embed = HostCliArgs {
            embed: true,
            ..HostCliArgs::default()
        };
        assert_eq!(
            embed
                .resolve_embed_target(Some("/tmp/env.sock"), default_sock)
                .unwrap(),
            Some(EmbedTarget::Explicit(PathBuf::from("/tmp/env.sock")))
        );
        assert_eq!(
            embed.resolve_embed_target(None, default_sock).unwrap(),
            Some(EmbedTarget::Explicit(PathBuf::from(
                "/tmp/default-surface.sock"
            )))
        );

        // --surface-socket beats env and implies Explicit.
        let explicit = HostCliArgs {
            surface_socket: Some(PathBuf::from("/tmp/override.sock")),
            ..HostCliArgs::default()
        };
        assert_eq!(
            explicit
                .resolve_embed_target(Some("/tmp/env.sock"), default_sock)
                .unwrap(),
            Some(EmbedTarget::Explicit(PathBuf::from("/tmp/override.sock")))
        );

        // Programmatic conflict check.
        let bad = HostCliArgs {
            embed: true,
            standalone: true,
            ..HostCliArgs::default()
        };
        assert!(bad.resolve_embed_target(None, default_sock).is_err());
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
            "--embed",
            "--surface-socket",
            "/tmp/stage-surface.sock",
        ])
        .unwrap();
        assert_eq!(parsed.host.size, Some((960, 640)));
        assert_eq!(parsed.host.theme.as_deref(), Some("tokyo_night"));
        assert!(parsed.host.fixture);
        assert_eq!(parsed.host.capture, Some(PathBuf::from("out.png")));
        assert!(parsed.host.embed);
        assert_eq!(
            parsed.host.surface_socket,
            Some(PathBuf::from("/tmp/stage-surface.sock"))
        );
        assert!(!parsed.host.standalone);

        let standalone = TestCli::try_parse_from(["test-app", "--standalone"]).unwrap();
        assert!(standalone.host.standalone);

        assert!(TestCli::try_parse_from(["test-app", "--embed", "--standalone"]).is_err());
        assert!(TestCli::try_parse_from([
            "test-app",
            "--surface-socket",
            "/tmp/s.sock",
            "--standalone",
        ])
        .is_err());
    }
}
