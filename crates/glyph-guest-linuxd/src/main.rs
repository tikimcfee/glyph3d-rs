//! `glyph-guest-linuxd` binary: see the crate docs and `--help`.
use std::process::ExitCode;

use glyph_guest_linuxd::cli::{parse, Parsed, USAGE};

fn main() -> ExitCode {
    match parse(std::env::args().skip(1)) {
        Ok(Parsed::Help) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(Parsed::Run(args)) => match run(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("glyph-guest-linuxd: {e}");
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eprintln!("glyph-guest-linuxd: {e}\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(target_os = "linux")]
fn run(a: glyph_guest_linuxd::cli::Args) -> Result<(), String> {
    use glyph_guest_linuxd::{ctl::CtlSource, daemon, transport::StreamSource, vm};
    use std::io::Write;

    let pid1 = a.vm_init || std::process::id() == 1;
    let body = move || -> Result<daemon::StopReason, String> {
        let (cfg, reaper) = if pid1 {
            let reaper = vm::init()?;
            (vm::vm_config(a.spawn, a.remap_super_to_ctrl), Some(reaper))
        } else {
            let runtime_dir = match a.runtime_dir {
                Some(d) => d,
                None => std::env::var_os("XDG_RUNTIME_DIR")
                    .filter(|d| !d.is_empty())
                    .map(Into::into)
                    .ok_or("XDG_RUNTIME_DIR is not set; pass --runtime-dir")?,
            };
            let source = match (a.listen_unix, a.connect_unix) {
                (Some(l), _) => StreamSource::Listen(l),
                (None, Some(c)) => StreamSource::Connect(c),
                (None, None) => return Err("no stream source".into()),
            };
            let cfg = daemon::Config {
                runtime_dir,
                socket_name: a
                    .socket_name
                    .unwrap_or_else(|| format!("glyph-guest-{}", std::process::id())),
                source,
                control: a.control_unix.map(CtlSource::Unix),
                apply_vm_system_ops: false,
                announce: a.connect_stage,
                inflight_window: a.inflight,
                remap_super_to_ctrl: a.remap_super_to_ctrl,
                output: a.output,
                spawn: a.spawn,
                spawn_as: None,
            };
            (cfg, None)
        };
        daemon::run_with_reaper(cfg, reaper, |ready| {
            let listen = ready
                .listen
                .as_ref()
                .map_or_else(|| "-".to_owned(), |p| p.display().to_string());
            let control = ready
                .control
                .as_ref()
                .map_or_else(|| "-".to_owned(), |p| p.display().to_string());
            let mut out = std::io::stdout().lock();
            let _ = writeln!(
                out,
                "ready wayland={} listen={listen} control={control}",
                ready.wayland_socket.display()
            );
            let _ = out.flush();
        })
    };

    if pid1 {
        // PID 1 must NEVER exit (exiting panics the guest kernel): catch boot errors and unwinds.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
            Ok(Ok(daemon::StopReason::Shutdown)) => vm::power_off(),
            Ok(Ok(daemon::StopReason::CompositorStopped)) => {
                eprintln!("glyph-guest-linuxd: compositor stopped unexpectedly");
            }
            Ok(Err(e)) => eprintln!("glyph-guest-linuxd: PID 1 fatal error: {e}"),
            Err(_) => eprintln!("glyph-guest-linuxd: PID 1 caught panic; holding VM inspectable"),
        }
        loop {
            std::thread::park();
        }
    }
    body().map(|_| ())
}

#[cfg(not(target_os = "linux"))]
fn run(_a: glyph_guest_linuxd::cli::Args) -> Result<(), String> {
    Err("glyph-guest-linuxd runs on Linux (it hosts a Wayland compositor)".to_owned())
}
