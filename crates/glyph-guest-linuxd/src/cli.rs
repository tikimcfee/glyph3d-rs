//! Command-line flags (typed, no ambient configuration besides `XDG_RUNTIME_DIR`).
use std::path::PathBuf;

pub const USAGE: &str = "\
glyph-guest-linuxd: run a Wayland compositor and stream each toplevel to Stage (remote v2)

USAGE:
  glyph-guest-linuxd [OPTIONS] (--listen-unix SOCK | --connect-unix SOCK) [-- APP ARGS...]
  glyph-guest-linuxd --vm-init [--remap-super-to-ctrl] [-- APP ARGS...]

STREAMS (standalone; exactly one):
  --listen-unix SOCK     Listen on SOCK; each connection (Stage dialing `unix:SOCK`) streams the
                         oldest toplevel still waiting for one
  --connect-unix SOCK    Dial SOCK once per toplevel (a relay)

OPTIONS:
  --control-unix SOCK    Listen for glyph-appbox-ctl sideband messages on SOCK (standalone/test)
  --connect-stage SOCK   With --listen-unix: ask Stage's ControlPort at SOCK to dial each new
                         toplevel (ConnectRemoteStream)
  --runtime-dir DIR      Wayland socket directory (default: $XDG_RUNTIME_DIR)
  --socket-name NAME     Wayland socket name (default: glyph-guest-<pid>)
  --inflight N           Batches in flight per stream (default 1, local link)
  --output WxH           Initial wl_output logical size (default 1920x1080)
  --remap-super-to-ctrl  Send Command/Super as Control (macOS hosts)
  --vm-init              PID-1 mode inside an app-box VM (also when running as PID 1)
  -h, --help             Show this help

Prints `ready wayland=<socket> listen=<socket|-> control=<socket|->` on stdout once bound.";

/// Parsed flags.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Args {
    pub vm_init: bool,
    pub runtime_dir: Option<PathBuf>,
    pub socket_name: Option<String>,
    pub listen_unix: Option<PathBuf>,
    pub connect_unix: Option<PathBuf>,
    pub control_unix: Option<PathBuf>,
    pub connect_stage: Option<PathBuf>,
    pub inflight: u16,
    pub output: (u32, u32),
    pub remap_super_to_ctrl: bool,
    /// App to start on the compositor (after `--`).
    pub spawn: Vec<String>,
}

/// What the command line asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Parsed {
    Help,
    Run(Args),
}

fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let (w, h) = s
        .split_once('x')
        .ok_or_else(|| format!("--output {s:?}: expected WxH"))?;
    let n = |v: &str| v.parse::<u32>().ok().filter(|v| *v > 0);
    match (n(w), n(h)) {
        (Some(w), Some(h)) => Ok((w, h)),
        _ => Err(format!("--output {s:?}: expected positive WxH")),
    }
}

/// Parse the arguments after the program name.
///
/// # Errors
/// On an unknown flag, a missing or bad value, or a stream-source combination that cannot work.
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Parsed, String> {
    let mut a = Args {
        inflight: 1,
        output: (1920, 1080),
        ..Args::default()
    };
    let mut it = args.into_iter();
    while let Some(flag) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--vm-init" => a.vm_init = true,
            "--remap-super-to-ctrl" => a.remap_super_to_ctrl = true,
            "--runtime-dir" => a.runtime_dir = Some(value(&flag)?.into()),
            "--socket-name" => a.socket_name = Some(value(&flag)?),
            "--listen-unix" => a.listen_unix = Some(value(&flag)?.into()),
            "--connect-unix" => a.connect_unix = Some(value(&flag)?.into()),
            "--control-unix" => a.control_unix = Some(value(&flag)?.into()),
            "--connect-stage" => a.connect_stage = Some(value(&flag)?.into()),
            "--inflight" => {
                let v = value(&flag)?;
                a.inflight = v
                    .parse::<u16>()
                    .ok()
                    .filter(|n| (1..=16).contains(n))
                    .ok_or_else(|| format!("--inflight {v:?}: expected 1..=16"))?;
            }
            "--output" => a.output = parse_size(&value(&flag)?)?,
            "--" => {
                a.spawn = it.by_ref().collect();
                break;
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if !a.vm_init {
        match (&a.listen_unix, &a.connect_unix) {
            (Some(_), Some(_)) => {
                return Err("--listen-unix and --connect-unix are exclusive".into())
            }
            (None, None) => {
                return Err("standalone mode needs --listen-unix or --connect-unix".into())
            }
            _ => {}
        }
        if a.connect_stage.is_some() && a.listen_unix.is_none() {
            return Err("--connect-stage announces a --listen-unix socket".into());
        }
    }
    Ok(Parsed::Run(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Parsed, String> {
        parse(args.iter().map(|s| (*s).to_owned()))
    }

    #[test]
    fn standalone_listen_with_announce_and_app() {
        let Parsed::Run(a) = p(&[
            "--listen-unix",
            "/r/s.sock",
            "--control-unix",
            "/r/ctl.sock",
            "--connect-stage",
            "/r/control.sock",
            "--socket-name",
            "wl-0",
            "--output",
            "800x600",
            "--",
            "foot",
            "-e",
            "htop",
        ])
        .unwrap() else {
            panic!("run expected")
        };
        assert_eq!(
            a.listen_unix.as_deref(),
            Some(std::path::Path::new("/r/s.sock"))
        );
        assert_eq!(
            a.control_unix.as_deref(),
            Some(std::path::Path::new("/r/ctl.sock"))
        );
        assert_eq!(
            a.connect_stage.as_deref(),
            Some(std::path::Path::new("/r/control.sock"))
        );
        assert_eq!(a.socket_name.as_deref(), Some("wl-0"));
        assert_eq!(a.output, (800, 600));
        assert_eq!(a.inflight, 1);
        assert_eq!(a.spawn, ["foot", "-e", "htop"]);
    }

    #[test]
    fn refuses_what_cannot_work() {
        assert!(p(&[]).is_err());
        assert!(p(&["--listen-unix", "a", "--connect-unix", "b"]).is_err());
        assert!(p(&["--connect-unix", "a", "--connect-stage", "c"]).is_err());
        assert!(p(&["--listen-unix", "a", "--inflight", "0"]).is_err());
        assert!(p(&["--listen-unix", "a", "--output", "10"]).is_err());
        assert!(p(&["--listen-unix"]).is_err());
        assert!(p(&["--bogus"]).is_err());
        assert_eq!(p(&["--help"]), Ok(Parsed::Help));
        assert!(matches!(p(&["--vm-init"]), Ok(Parsed::Run(a)) if a.vm_init));
    }
}
