//! `glyph-appboxd` signed host daemon entrypoint (defaults to `serve`, also accepts `doctor` and
//! `spike` so a single signed binary with `com.apple.security.virtualization` can execute both
//! daemon supervision and direct M0 spikes).

use std::process::ExitCode;

use clap::Parser;
use glyph_appboxd::cli::{dispatch, AppBoxCli, AppBoxCommand};

fn main() -> ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.len() == 1 {
        return dispatch(AppBoxCli {
            config: None,
            group: None,
            json: false,
            command: AppBoxCommand::Serve,
        });
    }
    dispatch(AppBoxCli::parse())
}
