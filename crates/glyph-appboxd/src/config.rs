//! Configuration, runtime socket paths (enforcing macOS 104-byte `sun_path` cap), and local
//! VM image storage layout (`~/.local/share/glyph-appbox/`, never inside git).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One curated host VirtIO-FS directory share exposed into the Linux guest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostShareConfig {
    pub tag: String,
    pub host_path: PathBuf,
    #[serde(default)]
    pub read_only: bool,
}

/// Persistent user configuration loaded from `~/.config/glyph-appbox/config.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppBoxConfig {
    /// Stage group name used to locate `control-<group>.sock` and `appbox-<group>.sock`.
    pub stage_group: String,
    /// Number of vCPUs allocated to the Linux VM.
    pub cpu_count: u64,
    /// Demand-paged guest RAM ceiling in MiB.
    pub memory_mib: u64,
    /// VirtIO balloon target when idle, in MiB.
    pub idle_balloon_mib: u64,
    /// Attach `VZLinuxRosettaDirectoryShare` when installed on Apple Silicon.
    pub enable_rosetta: bool,
    /// Map macOS Cmd (`MetaLeft`) to Linux Ctrl (`ControlLeft`) in guest sessions.
    pub remap_super_to_ctrl: bool,
    /// Enable VirtIO NAT networking.
    pub enable_network_nat: bool,
    /// Enable VirtIO audio output (sink only; zero mic entitlement required).
    pub enable_sound_output: bool,
    /// Override for local VM image directory (defaults to `~/.local/share/glyph-appbox`).
    pub data_dir: Option<PathBuf>,
    /// Override for ARM64 Linux uncompressed `Image` path.
    pub kernel_path: Option<PathBuf>,
    /// Optional initial ramdisk path.
    pub initrd_path: Option<PathBuf>,
    /// Override for read-only `erofs` rootfs image path.
    pub rootfs_path: Option<PathBuf>,
    /// Override for writable user overlay ext4 image path.
    pub overlay_path: Option<PathBuf>,
    /// Kernel command line passed via `VZLinuxBootLoader`.
    pub cmdline: String,
    /// Curated non-TCC host directory shares.
    pub shares: Vec<HostShareConfig>,
}

impl Default for AppBoxConfig {
    fn default() -> Self {
        Self {
            stage_group: "default".to_owned(),
            cpu_count: 4,
            memory_mib: 4096,
            idle_balloon_mib: 768,
            enable_rosetta: true,
            remap_super_to_ctrl: true,
            enable_network_nat: true,
            enable_sound_output: false,
            data_dir: None,
            kernel_path: None,
            initrd_path: None,
            rootfs_path: None,
            overlay_path: None,
            cmdline: "console=hvc0 root=/dev/vda ro rootfstype=erofs udmabuf.size_limit_mb=512"
                .to_owned(),
            shares: Vec::new(),
        }
    }
}

impl AppBoxConfig {
    /// Load configuration from `path` (or defaults if `path` does not exist).
    pub fn load_or_default(path: Option<&Path>) -> Result<Self, String> {
        let resolved = match path {
            Some(p) => p.to_path_buf(),
            None => default_config_path()?,
        };
        if !resolved.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&resolved)
            .map_err(|e| format!("failed reading config {}: {e}", resolved.display()))?;
        toml::from_str(&raw).map_err(|e| format!("invalid TOML in {}: {e}", resolved.display()))
    }

    /// Resolved directory holding local VM images and checkpoints (`~/.local/share/glyph-appbox`).
    pub fn resolved_data_dir(&self) -> Result<PathBuf, String> {
        match &self.data_dir {
            Some(p) => Ok(p.clone()),
            None => default_data_dir(),
        }
    }

    /// Resolved path to the Linux kernel image.
    pub fn resolved_kernel_path(&self) -> Result<PathBuf, String> {
        match &self.kernel_path {
            Some(p) => Ok(p.clone()),
            None => Ok(self.resolved_data_dir()?.join("Image")),
        }
    }

    /// Resolved path to the read-only `erofs` rootfs image.
    pub fn resolved_rootfs_path(&self) -> Result<PathBuf, String> {
        match &self.rootfs_path {
            Some(p) => Ok(p.clone()),
            None => Ok(self.resolved_data_dir()?.join("rootfs-base.erofs")),
        }
    }

    /// Resolved path to the writable user overlay disk image.
    pub fn resolved_overlay_path(&self) -> Result<PathBuf, String> {
        match &self.overlay_path {
            Some(p) => Ok(p.clone()),
            None => Ok(self.resolved_data_dir()?.join("user-overlay.img")),
        }
    }

    /// Resolved path to the Linux golden `.vzsave` state file.
    pub fn resolved_golden_save_path(&self) -> Result<PathBuf, String> {
        Ok(self.resolved_data_dir()?.join("golden.vzsave"))
    }

    /// Resolved path to the Linux golden checkpoint manifest JSON.
    pub fn resolved_golden_manifest_path(&self) -> Result<PathBuf, String> {
        Ok(self.resolved_data_dir()?.join("golden.checkpoint.json"))
    }

    /// Resolved path to the persisted `VZGenericMachineIdentifier` file.
    pub fn resolved_machine_id_path(&self) -> Result<PathBuf, String> {
        Ok(self.resolved_data_dir()?.join("machine-id.bin"))
    }

    /// Resolved path to the M0 empirical spike image cache directory.
    pub fn resolved_spike_dir(&self) -> Result<PathBuf, String> {
        Ok(self.resolved_data_dir()?.join("m0-spike"))
    }
}

fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "HOME environment variable is unset".to_owned())
}

/// Default configuration file path (`~/.config/glyph-appbox/config.toml`).
pub fn default_config_path() -> Result<PathBuf, String> {
    Ok(home_dir()?
        .join(".config")
        .join("glyph-appbox")
        .join("config.toml"))
}

/// Default local VM image directory (`~/.local/share/glyph-appbox`).
pub fn default_data_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?
        .join(".local")
        .join("share")
        .join("glyph-appbox"))
}

/// Sanitize a Stage/AppBox group identifier for filenames (`[A-Za-z0-9._-]`, empty -> `"default"`).
#[must_use]
pub fn sanitize_group(group: &str) -> String {
    let trimmed = group.trim();
    let raw = if trimmed.is_empty() {
        "default"
    } else {
        trimmed
    };
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Private `0o700` short socket directory under `/tmp/glyph-stage-uid-<uid>/` (staying well within
/// macOS's 104-byte `sun_path` cap).
pub fn runtime_socket_dir() -> Result<PathBuf, String> {
    #[cfg(unix)]
    {
        let uid = local_sock::current_euid();
        let dir = PathBuf::from(format!("/tmp/glyph-stage-uid-{uid}"));
        local_sock::ensure_socket_dir(&dir, uid)
            .map_err(|e| format!("refusing unsafe runtime dir {}: {e}", dir.display()))?;
        Ok(dir)
    }
    #[cfg(not(unix))]
    {
        Err("Unix runtime socket dir requires Unix".to_owned())
    }
}

/// Control socket path for `glyph-appboxd` (`<runtime_dir>/appbox-<group>.sock`), verified against
/// the platform `sun_path` limit.
pub fn daemon_socket_path(group: &str) -> Result<PathBuf, String> {
    let dir = runtime_socket_dir()?;
    let name = sanitize_group(group);
    let sock = dir.join(format!("appbox-{name}.sock"));
    #[cfg(unix)]
    local_sock::check_socket_path_len(&sock)
        .map_err(|e| format!("daemon socket path too long ({}): {e}", sock.display()))?;
    Ok(sock)
}

/// Stage ControlPort socket path for `group`.
pub fn stage_control_socket(group: &str) -> Result<PathBuf, String> {
    glyph_port::default_control_socket(group)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_roundtrips_toml() {
        let cfg = AppBoxConfig::default();
        let encoded = toml::to_string(&cfg).expect("encode toml");
        let decoded: AppBoxConfig = toml::from_str(&encoded).expect("decode toml");
        assert_eq!(decoded, cfg);
    }

    #[test]
    fn daemon_socket_path_respects_sun_path_cap() {
        let path = daemon_socket_path("default").expect("daemon socket path");
        let bytes = path.as_os_str().len();
        assert!(
            bytes < 104,
            "daemon socket path {} ({bytes} bytes) must stay below macOS 104-byte sun_path cap",
            path.display()
        );
    }
}
