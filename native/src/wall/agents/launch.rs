//! [`WallAgentsOptions`] from the launch config (`launch_config.toml`'s agent settings).

use agent_feed::{AgentCli, AgentCliConfig, HostFilter};

use super::options::WallAgentsOptions;

impl WallAgentsOptions {
    /// Build [`WallAgentsOptions`] from [`crate::launch_config::LaunchConfig`], passing
    /// `agent_binary`, `claude_projects_dir`, `agy_brain_dir`, and `kimi_sessions_dir` to
    /// [`AgentCli::from_config`], and `agent_hosts` to [`HostFilter::parse`].
    pub fn from_launch_config(cfg: &crate::launch_config::LaunchConfig) -> Result<Self, String> {
        let cli = AgentCli::from_config(&AgentCliConfig {
            agent_binary: cfg.agent_binary.clone(),
            claude_projects_dir: cfg.claude_projects_dir.clone(),
            agy_brain_dir: cfg.agy_brain_dir.clone(),
            kimi_sessions_dir: cfg.kimi_sessions_dir.clone(),
        })?;
        Ok(Self {
            cli,
            host_filter: HostFilter::parse(cfg.agent_hosts.as_deref()),
            ..Self::default()
        })
    }
}
