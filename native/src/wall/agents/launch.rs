//! [`WallAgentsOptions`] from the launch config (`launch_config.toml`'s agent settings), kept
//! in the wall's host because `crates/wall-agents` does not know the launch config.

use agent_feed::{AgentCli, AgentCliConfig, HostFilter};
use wall_agents::WallAgentsOptions;

/// Build [`WallAgentsOptions`] from [`crate::launch_config::LaunchConfig`], passing
/// `agent_binary`, `claude_projects_dir`, `agy_brain_dir`, and `kimi_sessions_dir` to
/// [`AgentCli::from_config`], and `agent_hosts` to [`HostFilter::parse`].
pub fn options_from_launch_config(
    cfg: &crate::launch_config::LaunchConfig,
) -> Result<WallAgentsOptions, String> {
    let cli = AgentCli::from_config(&AgentCliConfig {
        agent_binary: cfg.agent_binary.clone(),
        claude_projects_dir: cfg.claude_projects_dir.clone(),
        agy_brain_dir: cfg.agy_brain_dir.clone(),
        kimi_sessions_dir: cfg.kimi_sessions_dir.clone(),
    })?;
    let wall_hosts = cfg
        .settings
        .get("wall")
        .and_then(|v| v.as_table())
        .and_then(|t| t.get("agent_hosts"))
        .and_then(|v| v.as_str());
    let effective_hosts = cfg.agent_hosts.as_deref().or(wall_hosts);
    Ok(WallAgentsOptions {
        cli,
        host_filter: HostFilter::parse(effective_hosts),
        ..WallAgentsOptions::default()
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
