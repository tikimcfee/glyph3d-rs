//! Core CLI action types, exit codes, payload size limits, and help text for `stagectl`.

use std::path::PathBuf;

use glyph_port::{ControlCommand, StageShaderKind, STAGECTL_VERBS};

use crate::stagectl_live;

/// Maximum inline WGSL file size accepted for `shader reload --inline` (leaves JSON envelope room
/// under the 1 MiB server request cap).
pub(crate) const MAX_INLINE_SHADER_BYTES: u64 = 960 * 1024;
/// Maximum template / probe JSON document size accepted by `template set` and `probe set`.
pub(crate) const MAX_JSON_PAYLOAD_BYTES: u64 = MAX_INLINE_SHADER_BYTES;

pub(crate) const EXIT_OK: u8 = 0;
pub(crate) const EXIT_ERR: u8 = 1;
pub(crate) const EXIT_USAGE: u8 = 2;

pub(crate) fn usage_text() -> String {
    let mut out = String::from(
        "\
usage: stagectl [--socket PATH | --group NAME] [--json] <command> [args...]

Send ControlPort NDJSON commands to a running Stage compositor over its Unix control socket.

Global options:
  --socket PATH   Unix control socket path (mutually exclusive with --group; overrides GLYPH_STAGE_SOCKET)
  --group NAME    Target group's default socket (mutually exclusive with --socket; defaults to `default`)
  --json          Print raw ControlResponse JSON instead of human summaries
  -h, --help      Print this help

Commands:\n",
    );
    for spec in STAGECTL_VERBS {
        if spec.syntax.len() <= 42 {
            out.push_str(&format!("  {:<42}  {}\n", spec.syntax, spec.summary));
        } else {
            out.push_str(&format!("  {}\n{:46}{}\n", spec.syntax, "", spec.summary));
        }
    }
    out.push_str("\nExit codes: 0 = ok, 1 = server error or I/O failure, 2 = CLI usage error.");
    out
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ParsedAction {
    Command(ControlCommand),
    ReloadShaderFile {
        shader: StageShaderKind,
        file: String,
        inline: bool,
    },
    /// `template set` / `probe set` from a JSON file (`-` reads stdin).
    UpsertFile {
        kind: PayloadKind,
        file: String,
    },
    Watch,
    Tour {
        start_step: usize,
    },
    /// `live ...`: run by `stagectl_live`, which reads the guest's source and may send it in parts.
    Live(stagectl_live::LiveAction),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PayloadKind {
    Template,
    Probe,
}

impl PayloadKind {
    pub(crate) const fn noun(self) -> &'static str {
        match self {
            Self::Template => "template",
            Self::Probe => "probe",
        }
    }

    pub(crate) fn upsert(self, value: serde_json::Value) -> ControlCommand {
        match self {
            Self::Template => ControlCommand::UpsertTemplate { template: value },
            Self::Probe => ControlCommand::UpsertProbe { probe: value },
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CliOutcome {
    Help,
    Run {
        socket: PathBuf,
        raw_json: bool,
        action: ParsedAction,
    },
}
