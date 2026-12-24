//! Path resolution against `stagectl`'s working directory, bounded UTF-8/JSON payload reads, and
//! [`ParsedAction`] materialization into wire [`ControlCommand`] values.

use std::io::{self, Read};
use std::path::Path;

use glyph_port::{ControlCommand, ShaderSource};

use crate::types::{ParsedAction, PayloadKind, MAX_INLINE_SHADER_BYTES, MAX_JSON_PAYLOAD_BYTES};

fn resolve_for_peer_cwd(raw: &str) -> Result<String, String> {
    let p = Path::new(raw);
    if p.is_absolute() {
        return Ok(raw.to_owned());
    }
    let cwd = std::env::current_dir()
        .map_err(|e| format!("failed resolving current working directory: {e}"))?;
    let joined = cwd.join(p);
    joined.into_os_string().into_string().map_err(|_| {
        format!(
            "cannot resolve relative path '{raw}' against non-UTF-8 current directory; pass an absolute path"
        )
    })
}

pub(crate) fn read_bounded_utf8<R: io::Read>(
    reader: R,
    max_bytes: u64,
    label: &str,
) -> Result<String, String> {
    let mut bytes = Vec::new();
    reader
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed reading {label}: {e}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("{label} exceeds {max_bytes}-byte limit"));
    }
    String::from_utf8(bytes).map_err(|e| format!("{label} is not valid UTF-8: {e}"))
}

/// Read and parse one bounded JSON document from `file`, or from `stdin` when `file` is `-`.
pub(crate) fn read_json_payload<R: io::Read>(
    kind: PayloadKind,
    file: &str,
    stdin: R,
) -> Result<serde_json::Value, String> {
    let noun = kind.noun();
    let (text, label) = if file == "-" {
        let label = format!("stdin {noun} JSON");
        (
            read_bounded_utf8(stdin, MAX_JSON_PAYLOAD_BYTES, &label)?,
            label,
        )
    } else {
        let f = std::fs::File::open(file)
            .map_err(|e| format!("failed opening {noun} file {file}: {e}"))?;
        (
            read_bounded_utf8(f, MAX_JSON_PAYLOAD_BYTES, file)?,
            file.to_owned(),
        )
    };
    serde_json::from_str(&text).map_err(|e| format!("invalid JSON in {label}: {e}"))
}

fn resolve_if_relative_non_tilde(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "~" || trimmed.starts_with("~/") {
        return Ok(raw.to_owned());
    }
    resolve_for_peer_cwd(trimmed)
}

pub(crate) fn materialize_command(action: ParsedAction) -> Result<ControlCommand, String> {
    match action {
        ParsedAction::Watch => Ok(ControlCommand::SubscribeEvents),
        ParsedAction::Tour { .. } => {
            Err("internal error: tour should be dispatched directly".to_owned())
        }
        ParsedAction::Live(_) => {
            Err("internal error: live should be dispatched directly".to_owned())
        }
        ParsedAction::Command(ControlCommand::CaptureOutput { output_id, path }) => {
            Ok(ControlCommand::CaptureOutput {
                output_id,
                path: resolve_for_peer_cwd(&path)?,
            })
        }
        ParsedAction::Command(ControlCommand::SpawnTerminal {
            title,
            command,
            split,
            cwd,
        }) => {
            let cwd = match cwd {
                Some(dir) => Some(resolve_if_relative_non_tilde(&dir)?),
                None => None,
            };
            Ok(ControlCommand::SpawnTerminal {
                title,
                command,
                split,
                cwd,
            })
        }
        ParsedAction::Command(ControlCommand::SpawnRepoScene { path, title }) => {
            let path = resolve_if_relative_non_tilde(&path)?;
            Ok(ControlCommand::SpawnRepoScene { path, title })
        }
        ParsedAction::Command(ControlCommand::SetFileViewer {
            open: true,
            path: Some(path),
            line,
        }) => {
            let path = resolve_if_relative_non_tilde(&path)?;
            Ok(ControlCommand::SetFileViewer {
                open: true,
                path: Some(path),
                line,
            })
        }
        // The path goes to the host as written (only made absolute): resolving symlinks here
        // would bypass the host's own checks on the leaf.
        ParsedAction::Command(ControlCommand::ReloadPlugin { path: Some(path) }) => {
            Ok(ControlCommand::ReloadPlugin {
                path: Some(resolve_for_peer_cwd(&path)?),
            })
        }
        ParsedAction::Command(cmd) => Ok(cmd),
        ParsedAction::UpsertFile { kind, file } => {
            read_json_payload(kind, &file, io::stdin().lock()).map(|v| kind.upsert(v))
        }
        ParsedAction::ReloadShaderFile {
            shader,
            file,
            inline,
        } => {
            if inline {
                let wgsl = if file == "-" {
                    read_bounded_utf8(io::stdin().lock(), MAX_INLINE_SHADER_BYTES, "stdin WGSL")?
                } else {
                    let f = std::fs::File::open(&file)
                        .map_err(|e| format!("failed opening shader file {file}: {e}"))?;
                    read_bounded_utf8(f, MAX_INLINE_SHADER_BYTES, &file)?
                };
                Ok(ControlCommand::ReloadShader {
                    shader,
                    source: ShaderSource::Inline(wgsl),
                })
            } else {
                Ok(ControlCommand::ReloadShader {
                    shader,
                    source: ShaderSource::Path(resolve_for_peer_cwd(&file)?),
                })
            }
        }
    }
}
