//! [`WallAgentsOptions`] from the launch config (`launch_config.toml`'s agent settings), kept
//! in the wall's host because `crates/wall-agents` does not know the launch config.

use wall_agents::{agent_binary, control_socket_for, HostFilter, WallAgentsOptions};

/// Build [`WallAgentsOptions`] from [`crate::launch_config::LaunchConfig`]: `agent_binary` (or
/// the one found on `PATH`) locates the bus's `control.sock`, and `agent_hosts` goes to
/// [`HostFilter::parse`]. The session-directory settings are the standalone viewer's: the wall
/// reads sessions from the bus, which discovers them itself.
pub fn options_from_launch_config(
    cfg: &crate::launch_config::LaunchConfig,
) -> Result<WallAgentsOptions, String> {
    let agent_program = agent_binary(cfg.agent_binary.as_deref());
    let wall_hosts = cfg
        .settings
        .get("wall")
        .and_then(|v| v.as_table())
        .and_then(|t| t.get("agent_hosts"))
        .and_then(|v| v.as_str());
    let effective_hosts = cfg.agent_hosts.as_deref().or(wall_hosts);
    Ok(WallAgentsOptions {
        control_socket: control_socket_for(&agent_program),
        agent_program,
        host_filter: HostFilter::parse(effective_hosts),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fleet_follows_every_host_unless_the_config_says_otherwise() {
        use crate::launch_config::LaunchConfig;
        let filter = |agent_hosts: Option<&str>| {
            let cfg = LaunchConfig {
                agent_hosts: agent_hosts.map(str::to_string),
                ..LaunchConfig::default()
            };
            options_from_launch_config(&cfg)
                .expect("options")
                .host_filter
        };
        assert_eq!(
            filter(None),
            HostFilter::All,
            "unset follows every host, as the JS relay did"
        );
        assert_eq!(
            filter(Some("")),
            HostFilter::LocalOnly,
            "an empty value keeps this machine only"
        );
        assert_eq!(
            filter(Some("workstation,far-host")),
            HostFilter::Only(vec!["workstation".to_string(), "far-host".to_string()])
        );
    }
}
