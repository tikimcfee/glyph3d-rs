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
    use glyph_guest_linuxd::{daemon, transport::StreamSource, vm};
    use std::io::Write;

    let pid1 = a.vm_init || std::process::id() == 1;
    let cfg = if pid1 {
        vm::init()?;
        vm::vm_config(a.spawn, a.remap_super_to_ctrl)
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
        daemon::Config {
            runtime_dir,
            socket_name: a
                .socket_name
                .unwrap_or_else(|| format!("glyph-guest-{}", std::process::id())),
            source,
            announce: a.connect_stage,
            inflight_window: a.inflight,
            remap_super_to_ctrl: a.remap_super_to_ctrl,
            output: a.output,
            spawn: a.spawn,
            spawn_as: None,
        }
    };
    let result = daemon::run(cfg, |ready| {
        let listen = ready
            .listen
            .as_ref()
            .map_or_else(|| "-".to_owned(), |p| p.display().to_string());
        let mut out = std::io::stdout().lock();
        let _ = writeln!(
            out,
            "ready wayland={} listen={listen}",
            ready.wayland_socket.display()
        );
        let _ = out.flush();
    });
    if pid1 {
        // PID 1 must not exit (the kernel panics): report and keep the VM inspectable.
        if let Err(e) = &result {
            eprintln!("glyph-guest-linuxd: daemon stopped: {e}");
        }
        loop {
            std::thread::park();
        }
    }
    result
}

#[cfg(not(target_os = "linux"))]
fn run(_a: glyph_guest_linuxd::cli::Args) -> Result<(), String> {
    Err("glyph-guest-linuxd runs on Linux (it hosts a Wayland compositor)".to_owned())
}
