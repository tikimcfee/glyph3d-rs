//! Typed non-macOS stub so workspace checks on Linux stay green without Virtualization.framework.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use crate::{
    LinuxVmConfig, PowerEvent, RosettaAvailability, VmEvent, VmState, VzCapabilities, VzError,
};

const UNSUPPORTED_MSG: &str = "Virtualization.framework requires macOS";

/// Query host `Virtualization.framework` capabilities (always unsupported off macOS).
#[must_use]
pub const fn query_capabilities() -> VzCapabilities {
    VzCapabilities {
        is_supported: false,
        min_cpus: 0,
        max_cpus: 0,
        min_memory_bytes: 0,
        max_memory_bytes: 0,
        rosetta_availability: RosettaAvailability::NotSupported,
        nested_virt_supported: false,
    }
}

/// Generate a serialized `VZGenericMachineIdentifier` (unsupported off macOS).
pub fn generate_machine_id() -> Result<Vec<u8>, VzError> {
    Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
}

/// Stub VM handle on non-macOS hosts.
pub struct VzVm {
    _private: (),
}

impl VzVm {
    /// Validate and instantiate a Linux VM (unsupported off macOS).
    pub fn create_linux(_cfg: &LinuxVmConfig) -> Result<Self, VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    #[must_use]
    pub const fn save_restore_supported(&self) -> bool {
        false
    }

    #[must_use]
    pub const fn state(&self) -> VmState {
        VmState::Stopped
    }

    #[must_use]
    pub fn drain_events(&self) -> Vec<VmEvent> {
        Vec::new()
    }

    pub fn start(&self) -> Result<(), VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    pub fn stop(&self) -> Result<(), VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    pub fn request_stop(&self) -> Result<(), VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    pub fn pause(&self) -> Result<(), VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    pub fn resume(&self) -> Result<(), VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    pub fn save_state(&self, _path: &Path) -> Result<(), VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    pub fn restore_state(&self, _path: &Path) -> Result<(), VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    pub fn set_balloon_target(&self, _target_bytes: u64) -> Result<(), VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    pub fn vsock_connect(&self, _port: u32) -> Result<VzVsockStream, VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    pub fn vsock_listen(&self, _port: u32) -> Result<mpsc::Receiver<VzVsockStream>, VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    pub fn vsock_unlisten(&self, _port: u32) -> Result<(), VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    #[must_use]
    pub const fn has_custom_virtio_device(&self) -> bool {
        false
    }

    pub fn map_guest_memory(
        &self,
        _phys_addr: u64,
        _length: usize,
    ) -> Result<VzGuestMemory, VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    pub fn invalidate_guest_memory(&self) {}
}

/// Stub `vsock` stream on non-macOS hosts.
#[derive(Clone)]
pub struct VzVsockStream {
    _private: (),
}

impl VzVsockStream {
    pub fn shutdown_write(&self) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED_MSG))
    }

    pub fn shutdown_both(&self) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED_MSG))
    }

    pub fn set_read_timeout(&self, _dur: Option<Duration>) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED_MSG))
    }

    pub fn set_write_timeout(&self, _dur: Option<Duration>) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED_MSG))
    }

    #[must_use]
    pub const fn has_readable_data(&self) -> bool {
        false
    }
}

impl Read for VzVsockStream {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED_MSG))
    }
}

impl Write for VzVsockStream {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED_MSG))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Stub guest memory mapping on non-macOS hosts.
pub struct VzGuestMemory {
    _private: (),
}

impl VzGuestMemory {
    #[must_use]
    pub const fn phys_addr(&self) -> u64 {
        0
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        0
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        true
    }

    pub fn read_at(&self, _offset: usize, _dst: &mut [u8]) -> Result<(), VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }
}

/// Stub headless power monitor on non-macOS hosts.
pub struct PowerMonitor {
    _private: (),
}

impl PowerMonitor {
    pub fn new() -> Result<Self, VzError> {
        Err(VzError::Unsupported(UNSUPPORTED_MSG.to_owned()))
    }

    pub fn allow_sleep(&self, _token: u64) {}

    #[must_use]
    pub fn drain_events(&self) -> Vec<PowerEvent> {
        Vec::new()
    }
}

impl Drop for VzVm {
    fn drop(&mut self) {}
}

impl Drop for VzVsockStream {
    fn drop(&mut self) {}
}

impl Drop for VzGuestMemory {
    fn drop(&mut self) {}
}

impl Drop for PowerMonitor {
    fn drop(&mut self) {}
}
