//! Which hosts the wall shows ([`HostFilter`], `launch_config.toml`'s `agent_hosts`), and what
//! that asks of the bus once its local host name is known (from `control.sock`'s `hello`).

/// Which hosts to include in the projected fleet snapshot and message stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum HostFilter {
    /// Every host the bus reports (`agent_hosts = "all"` or unset).
    #[default]
    All,
    /// Only this machine's host (`agent_hosts = ""`).
    LocalOnly,
    /// This machine's host plus the named remote hosts (`"host-a,host-b"`).
    Only(Vec<String>),
}

impl HostFilter {
    /// Parse `agent_hosts` (`None` or `"all"` -> [`Self::All`], `Some("")` ->
    /// [`Self::LocalOnly`], a comma-separated list -> [`Self::Only`]).
    pub fn parse(spec: Option<&str>) -> Self {
        let Some(raw) = spec else {
            return Self::All;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::LocalOnly;
        }
        if trimmed.eq_ignore_ascii_case("all") {
            return Self::All;
        }
        let hosts: Vec<String> = trimmed
            .split(',')
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if hosts.is_empty() {
            Self::LocalOnly
        } else {
            Self::Only(hosts)
        }
    }

    /// Whether `host` passes this filter when the local machine is `local_host`.
    pub fn includes(&self, host: &str, local_host: &str) -> bool {
        match self {
            Self::All => true,
            Self::LocalOnly => host.is_empty() || (!local_host.is_empty() && host == local_host),
            Self::Only(hosts) => {
                host.is_empty()
                    || (!local_host.is_empty() && host == local_host)
                    || hosts.iter().any(|h| h == host)
            }
        }
    }

    /// The hosts to read and follow, given the bus's `local_host`: empty means every host.
    /// [`Self::Only`] puts this host first (deduplicated), matching `agent_hosts` semantics.
    pub fn hosts(&self, local_host: &str) -> Vec<String> {
        match self {
            Self::All => Vec::new(),
            Self::LocalOnly => vec![local_host.to_string()],
            Self::Only(hosts) => {
                let mut out = vec![local_host.to_string()];
                for h in hosts {
                    if !out.iter().any(|existing| existing == h) {
                        out.push(h.clone());
                    }
                }
                out
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_filter_parses_all_local_and_explicit_lists() {
        let all = HostFilter::parse(None);
        assert_eq!(all, HostFilter::All);
        assert_eq!(HostFilter::parse(Some("all")), HostFilter::All);
        assert!(all.includes("remote", "laptop"));
        assert!(all.hosts("laptop").is_empty());

        let local = HostFilter::parse(Some(""));
        assert_eq!(local, HostFilter::LocalOnly);
        assert!(local.includes("laptop", "laptop"));
        assert!(!local.includes("remote", "laptop"));
        assert_eq!(local.hosts("laptop"), ["laptop"]);

        let subset = HostFilter::parse(Some("workstation, far-host ,laptop"));
        assert_eq!(
            subset,
            HostFilter::Only(vec![
                "workstation".into(),
                "far-host".into(),
                "laptop".into()
            ])
        );
        assert!(subset.includes("laptop", "laptop"));
        assert!(subset.includes("workstation", "laptop"));
        assert!(subset.includes("far-host", "laptop"));
        assert!(!subset.includes("other", "laptop"));
        assert_eq!(
            subset.hosts("laptop"),
            ["laptop", "workstation", "far-host"]
        );
    }
}
