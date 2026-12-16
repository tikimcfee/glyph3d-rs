//! Asking the Stage that launched this app (its control socket, `GLYPH_STAGE_SOCKET`) to
//! show an agent's terminal, and the plain reason when it can't.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use agent_manager_core::{is_local, View};
use glyph_port::{decode_response, encode_line, ControlCommand, ControlRequest};

/// The group and terminal of agent `agent` on `host`, or why there is none to open.
pub fn terminal_of(view: &View, host: usize, agent: usize) -> Result<(String, String), String> {
    let h = &view.hosts[host];
    let a = &h.agents[agent];
    if !is_local(view, host) {
        return Err(format!(
            "{} runs on {}; only this host's terminals open here.",
            a.name, h.host
        ));
    }
    if !a.live || a.status == "ended" {
        return Err(format!("{} has ended; its terminal is gone.", a.name));
    }
    if a.namespace.is_empty() || a.session.is_empty() {
        return Err(format!("{} has no terminal to open.", a.name));
    }
    Ok((a.namespace.clone(), a.session.clone()))
}

/// Asks Stage at `socket` to focus or open terminal `id` of group `ns`.
pub fn open_terminal(socket: &Path, ns: &str, id: &str) -> Result<(), String> {
    let mut stream = UnixStream::connect(socket).map_err(|e| format!("Stage: {e}"))?;
    local_sock::verify_peer_uid(&stream, local_sock::current_uid())
        .map_err(|e| format!("Stage: {e}"))?;
    let limit = Some(Duration::from_secs(2));
    stream.set_write_timeout(limit).map_err(|e| e.to_string())?;
    stream.set_read_timeout(limit).map_err(|e| e.to_string())?;
    let req = ControlRequest {
        id: 1,
        command: ControlCommand::OpenTerminal {
            ns: ns.to_string(),
            id: id.to_string(),
        },
    };
    let line = encode_line(&req).map_err(|e| e.to_string())?;
    stream
        .write_all(line.as_bytes())
        .map_err(|e| format!("Stage: {e}"))?;
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .map_err(|e| format!("Stage: {e}"))?;
    let resp = decode_response(reply.trim()).map_err(|e| format!("Stage: {e}"))?;
    match resp.error {
        Some(e) if !resp.ok => Err(e),
        _ => Ok(()),
    }
}
