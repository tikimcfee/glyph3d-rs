//! Thin Rust wrapper over Apple's `Virtualization.framework` and headless `IOKit` power
//! notifications on macOS, with a typed stub on non-macOS hosts so cross-platform workspace builds
//! stay green.
//!
//! SDK ownership invariants enforced by the macOS ARC Objective-C bridge:
//! 1. All `VZVirtualMachine` operations execute on a private serial `vm.queue`; callbacks never
//!    block GCD queues.
//! 2. Every `VZVirtioSocketConnection` is retained in an Objective-C handle table until Rust drops
//!    the owning [`VzVsockStream`], preventing premature FD closure.
//! 3. `VZCustomVirtioDevice.delegate` is assigned synchronously inside
//!    `-customVirtioConfiguration:didCreateDevice:`.
//! 4. Every `VZGuestMemoryMapping` is deterministically dropped on VM stop, reset, restore, and
//!    teardown.

#[cfg(target_os = "macos")]
mod ffi;
#[cfg(not(target_os = "macos"))]
mod stub;

use std::fmt;
use std::path::PathBuf;

#[cfg(target_os = "macos")]
pub use ffi::{
    generate_machine_id, query_capabilities, PowerMonitor, VzGuestMemory, VzVm, VzVsockStream,
};
#[cfg(not(target_os = "macos"))]
pub use stub::{
    generate_machine_id, query_capabilities, PowerMonitor, VzGuestMemory, VzVm, VzVsockStream,
};

/// Availability of Rosetta 2 translation inside Linux VMs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RosettaAvailability {
    NotSupported,
    NotInstalled,
    Installed,
}

/// Live host `Virtualization.framework` capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VzCapabilities {
    pub is_supported: bool,
    pub min_cpus: u64,
    pub max_cpus: u64,
    pub min_memory_bytes: u64,
    pub max_memory_bytes: u64,
    pub rosetta_availability: RosettaAvailability,
    pub nested_virt_supported: bool,
}

/// Execution state of a [`VzVm`], mirroring `VZVirtualMachineState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmState {
    Stopped,
    Running,
    Paused,
    Error,
    Starting,
    Pausing,
    Resuming,
    Stopping,
    Saving,
    Restoring,
}

/// Asynchronous lifecycle event emitted by `VZVirtualMachineDelegate`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VmEvent {
    GuestStopped,
    StoppedWithError(String),
}

/// Asynchronous host power or memory-pressure notification emitted by [`PowerMonitor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerEvent {
    /// Host macOS is about to sleep; caller should pause VMs and call
    /// [`PowerMonitor::allow_sleep`] with `token` (5s safety deadline enforced in IOKit bridge).
    WillSleep { token: u64 },
    /// Host macOS resumed from sleep; caller should resume VMs and re-sync guest clock/entropy.
    DidWake,
    /// Host memory pressure reached warning threshold.
    MemoryPressureWarn,
    /// Host memory pressure reached critical threshold.
    MemoryPressureCritical,
}

/// One VirtIO block disk attached to a Linux VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskConfig {
    pub path: PathBuf,
    pub read_only: bool,
    pub block_id: Option<String>,
}

/// One VirtIO-FS host directory share attached to a Linux VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareConfig {
    pub tag: String,
    pub host_path: PathBuf,
    pub read_only: bool,
}

/// Configuration for creating a Linux [`VzVm`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxVmConfig {
    pub kernel_path: PathBuf,
    pub initrd_path: Option<PathBuf>,
    pub cmdline: String,
    pub cpu_count: u64,
    pub memory_bytes: u64,
    /// Optional persisted `VZGenericMachineIdentifier.dataRepresentation` (required for save/restore).
    pub machine_id: Option<Vec<u8>>,
    pub disks: Vec<DiskConfig>,
    pub shares: Vec<ShareConfig>,
    pub enable_rosetta: bool,
    pub rosetta_tag: String,
    pub rosetta_socket_path: Option<String>,
    pub enable_vsock: bool,
    pub enable_network_nat: bool,
    pub mac_address: Option<String>,
    pub enable_entropy: bool,
    pub enable_balloon: bool,
    /// Audio output sink ONLY (`VZHostAudioOutputStreamSink`; zero mic entitlement required).
    pub enable_sound_output: bool,
    /// Optional raw FD for host -> guest serial input (duplicated by bridge; caller retains FD).
    pub serial_read_fd: Option<i32>,
    /// Optional raw FD for guest -> host serial output (duplicated by bridge; caller retains FD).
    pub serial_write_fd: Option<i32>,
    /// Attach macOS 27+ `VZCustomVirtioDevice` (`deviceID = 0x0042` by default) for whole-RAM mapping.
    pub enable_custom_virtio: bool,
    pub custom_virtio_device_id: u16,
    pub custom_virtio_save_restore: bool,
    pub label: Option<String>,
}

impl LinuxVmConfig {
    /// Minimal sane Linux VM configuration ready for further device attachment.
    #[must_use]
    pub fn minimal(kernel_path: PathBuf, cmdline: impl Into<String>) -> Self {
        Self {
            kernel_path,
            initrd_path: None,
            cmdline: cmdline.into(),
            cpu_count: 2,
            memory_bytes: 512 * 1024 * 1024,
            machine_id: None,
            disks: Vec::new(),
            shares: Vec::new(),
            enable_rosetta: false,
            rosetta_tag: "rosetta".to_owned(),
            rosetta_socket_path: None,
            enable_vsock: true,
            enable_network_nat: false,
            mac_address: None,
            enable_entropy: true,
            enable_balloon: true,
            enable_sound_output: false,
            serial_read_fd: None,
            serial_write_fd: None,
            enable_custom_virtio: false,
            custom_virtio_device_id: 0x0042,
            custom_virtio_save_restore: true,
            label: None,
        }
    }
}

/// Typed errors returned by `glyph-vz-bridge`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VzError {
    InvalidArg(String),
    Unsupported(String),
    Config(String),
    InvalidState(String),
    SaveFailed(String),
    /// Distinct `VZErrorRestore` classification so callers fall back to cold boot on current disk.
    RestoreFailed(String),
    Internal(String),
}

impl fmt::Display for VzError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArg(s) => write!(f, "invalid VZ argument: {s}"),
            Self::Unsupported(s) => write!(f, "VZ unsupported: {s}"),
            Self::Config(s) => write!(f, "VZ config error: {s}"),
            Self::InvalidState(s) => write!(f, "VZ invalid VM state: {s}"),
            Self::SaveFailed(s) => write!(f, "VZ save failed: {s}"),
            Self::RestoreFailed(s) => write!(f, "VZ restore failed: {s}"),
            Self::Internal(s) => write!(f, "VZ internal error: {s}"),
        }
    }
}

impl std::error::Error for VzError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_query_succeeds_without_entitlement() {
        let caps = query_capabilities();
        #[cfg(target_os = "macos")]
        {
            assert!(caps.max_cpus >= caps.min_cpus);
            assert!(caps.max_memory_bytes >= caps.min_memory_bytes);
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert!(!caps.is_supported);
        }
    }

    #[test]
    fn generate_machine_id_matches_platform_contract() {
        let res = generate_machine_id();
        #[cfg(target_os = "macos")]
        {
            let a = res.expect("generate machine id on macOS");
            let b = generate_machine_id().expect("second machine id");
            assert!(!a.is_empty());
            assert_ne!(a, b);
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert!(matches!(res, Err(VzError::Unsupported(_))));
        }
    }

    #[test]
    fn power_monitor_initializes_and_drops_cleanly() {
        let res = PowerMonitor::new();
        #[cfg(target_os = "macos")]
        {
            let monitor = res.expect("IOKit power monitor on macOS");
            drop(monitor);
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert!(matches!(res, Err(VzError::Unsupported(_))));
        }
    }
}
