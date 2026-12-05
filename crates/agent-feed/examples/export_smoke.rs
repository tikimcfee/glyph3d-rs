//! Read-only smoke binary for `agent-feed`'s shared `agent-manager-core` projection.
//!
//! Runs `agent manage view --json --only agents` via [`agent_feed::read_view_slices`], projects it
//! through [`agent_feed::view_to_fleet_snapshot`], and prints the host, total/live agent counts,
//! and host-ordered roster.

use agent_feed::{read_view_slices, view_to_fleet_snapshot, AgentCli, HostFilter, Slice};

fn main() {
    let cli = AgentCli::discover();
    match read_view_slices(&cli.to_manager_cli(), &[Slice::Agents]) {
        Ok(view) => {
            let snap = view_to_fleet_snapshot(&view, &HostFilter::All, 1);
            let live = snap.agents.iter().filter(|a| a.live).count();
            println!(
                "host={:?} agents={} live={}",
                snap.host,
                snap.agents.len(),
                live,
            );
            for group in snap.by_host() {
                println!("  host {:?} ({} live):", group.host, group.agents.len());
                for a in group.agents {
                    println!(
                        "    {} status={:?} backend={} attachable={}",
                        a.target, a.status, a.backend, a.attachable
                    );
                }
            }
        }
        Err(e) => {
            eprintln!("manage view failed: {e}");
            std::process::exit(1);
        }
    }
}
