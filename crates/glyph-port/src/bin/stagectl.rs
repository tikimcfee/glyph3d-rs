//! Lean zero-GUI CLI client (`stagectl`) for the `glyph-port` Unix-socket `ControlPort` protocol.
//!
//! Speaks generic newline-delimited JSON [`glyph_port::ControlRequest`] /
//! [`glyph_port::ControlResponse`] / [`glyph_port::WmEvent`] frames over a Unix domain socket
//! (`--socket <PATH>` or `GLYPH_STAGE_SOCKET`) while remaining 100% host- and adapter-agnostic.

mod stagectl_live;
mod stagectl_tour;

#[path = "stagectl/args.rs"]
mod args;
#[path = "stagectl/exec.rs"]
mod exec;
#[path = "stagectl/format.rs"]
mod format;
#[path = "stagectl/materialize.rs"]
mod materialize;
#[path = "stagectl/parse_input.rs"]
mod parse_input;
#[path = "stagectl/parse_ops.rs"]
mod parse_ops;
#[path = "stagectl/parse_wm.rs"]
mod parse_wm;
#[path = "stagectl/types.rs"]
mod types;

#[cfg(test)]
#[path = "stagectl/tests_format.rs"]
mod tests_format;
#[cfg(test)]
#[path = "stagectl/tests_parse_core.rs"]
mod tests_parse_core;
#[cfg(test)]
#[path = "stagectl/tests_parse_driving.rs"]
mod tests_parse_driving;
#[cfg(test)]
#[path = "stagectl/tests_parse_input.rs"]
mod tests_parse_input;
#[cfg(test)]
#[path = "stagectl/tests_roundtrip.rs"]
mod tests_roundtrip;

use std::io::{self, Write};
use std::process::ExitCode;

#[cfg(unix)]
pub(crate) use glyph_port::client::{read_bounded_line, send_one_request, CONTROL_IO_TIMEOUT};
pub(crate) use materialize::read_bounded_utf8;
pub(crate) use types::{EXIT_ERR, EXIT_OK};

fn main() -> ExitCode {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let mut args = Vec::new();
    for raw in std::env::args_os().skip(1) {
        match raw.into_string() {
            Ok(s) => args.push(s),
            Err(_) => {
                let _ = writeln!(stderr, "usage error: non-UTF-8 command-line argument");
                return ExitCode::from(types::EXIT_USAGE);
            }
        }
    }
    let env_socket = std::env::var_os("GLYPH_STAGE_SOCKET");
    exec::run_cli(args, env_socket, &mut stdout, &mut stderr)
}
