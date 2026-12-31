//! Headless CPU workload driver for 2-stage LLVM PGO (`cargo glyph dist --pgo`).
//!
//! Built only in Stage 1 of `cargo glyph dist --pgo` (never installed or packaged). Links
//! `libglyph_host` with the exact same feature set as `glyph3d-stage` so every instrumented
//! crate symbol hash matches Stage 2.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

#[derive(Parser)]
#[command(name = "glyph-pgo-train")]
struct Args {
    /// Repository checkout containing `assets/atlas/` and fixture corpora.
    #[arg(long, value_name = "DIR", default_value = ".")]
    repo: PathBuf,
}

fn main() -> ExitCode {
    let args = Args::parse();
    match glyph_host::pgo_train::run(&args.repo) {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("FAIL  glyph-pgo-train: {e}");
            ExitCode::from(1)
        }
    }
}
