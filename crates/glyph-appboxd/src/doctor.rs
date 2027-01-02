//! Host diagnostics (`glyph-appbox doctor`) reporting Virtualization.framework limits, Rosetta 2
//! availability, binary code-signing entitlements, Stage ControlPort reachability, and local VM
//! image inventory.

use std::path::Path;

use glyph_vz_bridge::{query_capabilities, RosettaAvailability};
use serde::Serialize;

use crate::config::{daemon_socket_path, stage_control_socket, AppBoxConfig};
use crate::image::inspect_images;

/// Structured report emitted by `glyph-appbox doctor [--json]`.
#[derive(Clone, Debug, Serialize)]
pub struct DoctorReport {
    pub vz_supported: bool,
    pub min_cpus: u64,
    pub max_cpus: u64,
    pub min_memory_mib: u64,
    pub max_memory_mib: u64,
    pub rosetta: String,
    pub nested_virt_supported: bool,
    pub has_virtualization_entitlement: Option<bool>,
    pub stage_control_socket: String,
    pub stage_control_reachable: bool,
    pub daemon_socket: String,
    pub daemon_socket_bytes: usize,
    pub data_dir: String,
    pub kernel_present: bool,
    pub rootfs_present: bool,
    pub overlay_present: bool,
    pub golden_checkpoint_present: bool,
    pub spike_kernel_present: bool,
    pub spike_initrd_present: bool,
}

/// Collect live host diagnostic state without mutating any VM or Stage state.
pub fn collect_doctor_report(cfg: &AppBoxConfig) -> Result<DoctorReport, String> {
    let caps = query_capabilities();
    let rosetta = match caps.rosetta_availability {
        RosettaAvailability::Installed => "installed",
        RosettaAvailability::NotInstalled => "not_installed",
        RosettaAvailability::NotSupported => "not_supported",
    }
    .to_owned();

    let stage_sock = stage_control_socket(&cfg.stage_group)?;
    let stage_reachable = stage_sock.exists()
        && glyph_port::client::send_one_request(&stage_sock, glyph_port::ControlCommand::Ping)
            .is_ok();

    let daemon_sock = daemon_socket_path(&cfg.stage_group)?;
    let daemon_socket_bytes = daemon_sock.as_os_str().len();
    let inv = inspect_images(cfg)?;
    let has_virtualization_entitlement = probe_current_exe_entitlement();

    Ok(DoctorReport {
        vz_supported: caps.is_supported,
        min_cpus: caps.min_cpus,
        max_cpus: caps.max_cpus,
        min_memory_mib: caps.min_memory_bytes / (1024 * 1024),
        max_memory_mib: caps.max_memory_bytes / (1024 * 1024),
        rosetta,
        nested_virt_supported: caps.nested_virt_supported,
        has_virtualization_entitlement,
        stage_control_socket: stage_sock.display().to_string(),
        stage_control_reachable: stage_reachable,
        daemon_socket: daemon_sock.display().to_string(),
        daemon_socket_bytes,
        data_dir: inv.data_dir.display().to_string(),
        kernel_present: inv.kernel_present,
        rootfs_present: inv.rootfs_present,
        overlay_present: inv.overlay_present,
        golden_checkpoint_present: inv.golden_checkpoint_present,
        spike_kernel_present: inv.spike_kernel_present,
        spike_initrd_present: inv.spike_initrd_present,
    })
}

/// Format a human-readable multi-line doctor report.
#[must_use]
pub fn format_doctor_report(r: &DoctorReport) -> String {
    let ent = match r.has_virtualization_entitlement {
        Some(true) => "present (com.apple.security.virtualization)",
        Some(false) => "MISSING (ad-hoc sign with crates/glyph-appboxd/entitlements/glyph-appboxd.entitlements)",
        None => "n/a (non-macOS)",
    };
    format!(
        "glyph-appbox doctor\n\
         -------------------\n\
         Virtualization.framework : {}\n\
         CPU range                : {}..={}\n\
         Memory range             : {} MiB..={} MiB\n\
         Rosetta 2 (Linux)        : {}\n\
         Nested virtualization    : {}\n\
         Binary VZ entitlement    : {ent}\n\
         Stage ControlPort        : {} ({})\n\
         Daemon socket            : {} ({} bytes, cap 104)\n\
         Data directory           : {}\n\
           kernel Image           : {}\n\
           rootfs-base.erofs      : {}\n\
           user-overlay.img       : {}\n\
           golden.vzsave          : {}\n\
           m0-spike/Image         : {}\n\
           m0-spike/initrd        : {}\n",
        if r.vz_supported {
            "supported"
        } else {
            "unsupported"
        },
        r.min_cpus,
        r.max_cpus,
        r.min_memory_mib,
        r.max_memory_mib,
        r.rosetta,
        r.nested_virt_supported,
        r.stage_control_socket,
        if r.stage_control_reachable {
            "reachable"
        } else {
            "not running"
        },
        r.daemon_socket,
        r.daemon_socket_bytes,
        r.data_dir,
        yes_no(r.kernel_present),
        yes_no(r.rootfs_present),
        yes_no(r.overlay_present),
        yes_no(r.golden_checkpoint_present),
        yes_no(r.spike_kernel_present),
        yes_no(r.spike_initrd_present),
    )
}

fn yes_no(v: bool) -> &'static str {
    if v {
        "present"
    } else {
        "missing"
    }
}

/// Check whether `binary` carries `com.apple.security.virtualization` via `codesign`.
#[must_use]
pub fn probe_binary_entitlement(binary: &Path) -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("codesign")
            .args(["-d", "--entitlements", "-", "--xml"])
            .arg(binary)
            .output()
            .ok()?;
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Some(combined.contains("com.apple.security.virtualization"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = binary;
        None
    }
}

fn probe_current_exe_entitlement() -> Option<bool> {
    let raw = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&raw).unwrap_or(raw);
    probe_binary_entitlement(&exe)
}
