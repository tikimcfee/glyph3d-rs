//! Single zero-idle `glyph-appbox` binary (`serve`, `run`, `status`, `ps`, `save-golden`,
//! `stop`, `image`, `spike`, `doctor`).

use std::process::ExitCode;

use clap::Parser;
use glyph_appboxd::cli::{dispatch, AppBoxCli};

fn main() -> ExitCode {
    dispatch(AppBoxCli::parse())
}
