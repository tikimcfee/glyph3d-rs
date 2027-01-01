//! macOS `extern "C"` FFI bindings and safe RAII wrappers over `glyph_vz_bridge_objc`.

use std::ffi::{c_char, c_void, CStr, CString};
use std::io::{self, Read, Write};
use std::os::fd::RawFd;
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use crate::{
    LinuxVmConfig, PowerEvent, RosettaAvailability, VmEvent, VmState, VzCapabilities, VzError,
};

const ERR_BUF_LEN: usize = 1024;

const VZ_OK: i32 = 0;
const VZ_ERR_INVALID_ARG: i32 = 1;
const VZ_ERR_UNSUPPORTED: i32 = 2;
const VZ_ERR_CONFIG: i32 = 3;
const VZ_ERR_STATE: i32 = 4;
const VZ_ERR_SAVE: i32 = 5;
const VZ_ERR_RESTORE: i32 = 6;

#[repr(C)]
struct VzVmHandle {
    _opaque: [u8; 0],
}

#[repr(C)]
struct VzPowerHandle {
    _opaque: [u8; 0],
}

#[repr(C)]
struct RawCapabilities {
    is_supported: bool,
    min_cpus: u64,
    max_cpus: u64,
    min_memory_bytes: u64,
    max_memory_bytes: u64,
    rosetta_availability: i32,
    nested_virt_supported: bool,
}

#[repr(C)]
struct RawDiskSpec {
    path: *const c_char,
    read_only: bool,
    block_id: *const c_char,
}

#[repr(C)]
struct RawShareSpec {
    tag: *const c_char,
    host_path: *const c_char,
    read_only: bool,
}

#[repr(C)]
struct RawLinuxVmConfig {
    kernel_path: *const c_char,
    initrd_path: *const c_char,
    cmdline: *const c_char,
    cpu_count: u64,
    memory_bytes: u64,
    machine_id_bytes: *const u8,
    machine_id_len: usize,
    disks: *const RawDiskSpec,
    disk_count: usize,
    shares: *const RawShareSpec,
    share_count: usize,
    enable_rosetta: bool,
    rosetta_tag: *const c_char,
    rosetta_socket_path: *const c_char,
    enable_vsock: bool,
    enable_network_nat: bool,
    mac_address: *const c_char,
    enable_entropy: bool,
    enable_balloon: bool,
    enable_sound_output: bool,
    serial_read_fd: i32,
    serial_write_fd: i32,
    enable_custom_virtio: bool,
    custom_virtio_device_id: u16,
    custom_virtio_save_restore: bool,
    label: *const c_char,
}

type VzVmEventCallback =
    extern "C" fn(userdata: *mut c_void, event_kind: i32, message: *const c_char);
type VzVsockAcceptCallback = extern "C" fn(userdata: *mut c_void, port: u32, conn_id: u64, fd: i32);
type VzPowerEventCallback = extern "C" fn(userdata: *mut c_void, event_kind: i32, token: u64);

extern "C" {
    fn vz_query_capabilities(out_caps: *mut RawCapabilities);
    fn vz_generate_machine_id(out_buf: *mut u8, out_cap: usize, out_len: *mut usize) -> i32;

    fn vz_vm_create_linux(
        cfg: *const RawLinuxVmConfig,
        event_cb: VzVmEventCallback,
        event_userdata: *mut c_void,
        out_save_restore_supported: *mut bool,
        out_vm: *mut *mut VzVmHandle,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
    fn vz_vm_start(vm: *mut VzVmHandle, err_buf: *mut c_char, err_cap: usize) -> i32;
    fn vz_vm_stop(vm: *mut VzVmHandle, err_buf: *mut c_char, err_cap: usize) -> i32;
    fn vz_vm_request_stop(vm: *mut VzVmHandle, err_buf: *mut c_char, err_cap: usize) -> i32;
    fn vz_vm_pause(vm: *mut VzVmHandle, err_buf: *mut c_char, err_cap: usize) -> i32;
    fn vz_vm_resume(vm: *mut VzVmHandle, err_buf: *mut c_char, err_cap: usize) -> i32;
    fn vz_vm_save_state(
        vm: *mut VzVmHandle,
        path: *const c_char,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
    fn vz_vm_restore_state(
        vm: *mut VzVmHandle,
        path: *const c_char,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
    fn vz_vm_state(vm: *mut VzVmHandle) -> i32;
    fn vz_vm_set_balloon_target(
        vm: *mut VzVmHandle,
        target_bytes: u64,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
    fn vz_vm_destroy(vm: *mut VzVmHandle);

    fn vz_vsock_connect(
        vm: *mut VzVmHandle,
        port: u32,
        out_conn_id: *mut u64,
        out_fd: *mut i32,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
    fn vz_vsock_listen(
        vm: *mut VzVmHandle,
        port: u32,
        accept_cb: VzVsockAcceptCallback,
        accept_userdata: *mut c_void,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
    fn vz_vsock_unlisten(
        vm: *mut VzVmHandle,
        port: u32,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
    fn vz_vsock_close(vm: *mut VzVmHandle, conn_id: u64);

    fn vz_guest_mem_has_device(vm: *mut VzVmHandle) -> bool;
    fn vz_guest_mem_map(
        vm: *mut VzVmHandle,
        phys_addr: u64,
        length: usize,
        out_mapping_id: *mut u64,
        out_mapped_len: *mut usize,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
    fn vz_guest_mem_read(
        vm: *mut VzVmHandle,
        mapping_id: u64,
        offset: usize,
        dst_buf: *mut u8,
        len: usize,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
    fn vz_guest_mem_unmap(vm: *mut VzVmHandle, mapping_id: u64);
    fn vz_guest_mem_invalidate_all(vm: *mut VzVmHandle);

    fn vz_power_create(
        cb: VzPowerEventCallback,
        userdata: *mut c_void,
        out_power: *mut *mut VzPowerHandle,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
    fn vz_power_allow_sleep(power: *mut VzPowerHandle, token: u64);
    fn vz_power_destroy(power: *mut VzPowerHandle);
}

fn c_err_to_vz(code: i32, buf: &[c_char]) -> VzError {
    // SAFETY: `buf` is NUL-terminated by `strlcpy` or zero-initialized in callers.
    let msg = unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    let msg = if msg.is_empty() {
        format!("Virtualization error code {code}")
    } else {
        msg
    };
    match code {
        VZ_ERR_INVALID_ARG => VzError::InvalidArg(msg),
        VZ_ERR_UNSUPPORTED => VzError::Unsupported(msg),
        VZ_ERR_CONFIG => VzError::Config(msg),
        VZ_ERR_STATE => VzError::InvalidState(msg),
        VZ_ERR_SAVE => VzError::SaveFailed(msg),
        VZ_ERR_RESTORE => VzError::RestoreFailed(msg),
        _ => VzError::Internal(msg),
    }
}

fn path_to_cstring(p: &Path, label: &str) -> Result<CString, VzError> {
    let s = p
        .to_str()
        .ok_or_else(|| VzError::InvalidArg(format!("{label} is not valid UTF-8")))?;
    CString::new(s).map_err(|_| VzError::InvalidArg(format!("{label} contains interior NUL")))
}

fn str_to_cstring(s: &str, label: &str) -> Result<CString, VzError> {
    CString::new(s).map_err(|_| VzError::InvalidArg(format!("{label} contains interior NUL")))
}

/// Query live macOS `Virtualization.framework` capabilities.
#[must_use]
pub fn query_capabilities() -> VzCapabilities {
    let mut raw = RawCapabilities {
        is_supported: false,
        min_cpus: 0,
        max_cpus: 0,
        min_memory_bytes: 0,
        max_memory_bytes: 0,
        rosetta_availability: 0,
        nested_virt_supported: false,
    };
    // SAFETY: `raw` is a valid writable `RawCapabilities` struct matching `VzCapabilities` in C.
    unsafe { vz_query_capabilities(&raw mut raw) };
    let rosetta_availability = match raw.rosetta_availability {
        1 => RosettaAvailability::NotInstalled,
        2 => RosettaAvailability::Installed,
        _ => RosettaAvailability::NotSupported,
    };
    VzCapabilities {
        is_supported: raw.is_supported,
        min_cpus: raw.min_cpus,
        max_cpus: raw.max_cpus,
        min_memory_bytes: raw.min_memory_bytes,
        max_memory_bytes: raw.max_memory_bytes,
        rosetta_availability,
        nested_virt_supported: raw.nested_virt_supported,
    }
}

/// Generate a fresh serialized `VZGenericMachineIdentifier` suitable for persisting alongside
/// disk-welded snapshots.
pub fn generate_machine_id() -> Result<Vec<u8>, VzError> {
    let mut buf = vec![0u8; 256];
    let mut len: usize = 0;
    // SAFETY: `buf` is writable for 256 bytes and `len` is valid writable storage.
    let rc = unsafe { vz_generate_machine_id(buf.as_mut_ptr(), buf.len(), &raw mut len) };
    if rc != VZ_OK {
        return Err(VzError::Internal(format!(
            "vz_generate_machine_id failed (rc={rc}, len={len})"
        )));
    }
    buf.truncate(len);
    Ok(buf)
}

struct VmEventSink {
    tx: mpsc::Sender<VmEvent>,
}

extern "C" fn vm_event_trampoline(userdata: *mut c_void, event_kind: i32, message: *const c_char) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: `userdata` is a valid `VmEventSink` owned by `VmInner` until after `vz_vm_destroy`.
    let sink = unsafe { &*(userdata.cast::<VmEventSink>()) };
    let ev = match event_kind {
        1 => VmEvent::GuestStopped,
        _ => {
            let msg = if message.is_null() {
                "virtual machine stopped with error".to_owned()
            } else {
                // SAFETY: `message` is a valid NUL-terminated C string for the duration of the call.
                unsafe { CStr::from_ptr(message) }
                    .to_string_lossy()
                    .into_owned()
            };
            VmEvent::StoppedWithError(msg)
        }
    };
    let _ = sink.tx.send(ev);
}

struct VsockListenerSink {
    vm_inner: std::sync::Weak<VmInner>,
    tx: mpsc::Sender<VzVsockStream>,
}

extern "C" fn vsock_accept_trampoline(userdata: *mut c_void, _port: u32, conn_id: u64, fd: i32) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: `userdata` is a valid `VsockListenerSink` retained in `VmInner::listener_sinks` until
    // after `vz_vsock_unlisten` / `vz_vm_destroy`.
    let sink = unsafe { &*(userdata.cast::<VsockListenerSink>()) };
    let Some(inner) = sink.vm_inner.upgrade() else {
        return;
    };
    let stream = VzVsockStream::from_raw(inner, conn_id, fd);
    let _ = sink.tx.send(stream);
}

struct VmInner {
    raw: *mut VzVmHandle,
    _event_sink: Box<VmEventSink>,
    listener_sinks: Mutex<std::collections::HashMap<u32, Box<VsockListenerSink>>>,
}

// SAFETY: `VzVmHandle` synchronizes all internal Virtualization.framework access onto its private
// serial `vmQueue` and `os_unfair_lock` tables.
unsafe impl Send for VmInner {}
// SAFETY: All C bridge entry points on `VzVmHandle` are thread-safe by design.
unsafe impl Sync for VmInner {}

impl Drop for VmInner {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` was created by `vz_vm_create_linux` and is destroyed once here
            // before `_event_sink` and `listener_sinks` are dropped.
            unsafe { vz_vm_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

/// Owned macOS `Virtualization.framework` virtual machine handle.
pub struct VzVm {
    inner: Arc<VmInner>,
    save_restore_supported: bool,
    events: Mutex<mpsc::Receiver<VmEvent>>,
}

impl VzVm {
    /// Validate and instantiate a Linux VM from `cfg`.
    pub fn create_linux(cfg: &LinuxVmConfig) -> Result<Self, VzError> {
        let kernel_c = path_to_cstring(&cfg.kernel_path, "kernel_path")?;
        let initrd_c = cfg
            .initrd_path
            .as_deref()
            .map(|p| path_to_cstring(p, "initrd_path"))
            .transpose()?;
        let cmdline_c = str_to_cstring(&cfg.cmdline, "cmdline")?;
        let rosetta_tag_c = str_to_cstring(&cfg.rosetta_tag, "rosetta_tag")?;
        let rosetta_sock_c = cfg
            .rosetta_socket_path
            .as_deref()
            .map(|s| str_to_cstring(s, "rosetta_socket_path"))
            .transpose()?;
        let mac_c = cfg
            .mac_address
            .as_deref()
            .map(|s| str_to_cstring(s, "mac_address"))
            .transpose()?;
        let label_c = cfg
            .label
            .as_deref()
            .map(|s| str_to_cstring(s, "label"))
            .transpose()?;

        let mut disk_cstrings = Vec::with_capacity(cfg.disks.len());
        for d in &cfg.disks {
            let p = path_to_cstring(&d.path, "disk.path")?;
            let bid = d
                .block_id
                .as_deref()
                .map(|s| str_to_cstring(s, "disk.block_id"))
                .transpose()?;
            disk_cstrings.push((p, d.read_only, bid));
        }
        let raw_disks: Vec<RawDiskSpec> = disk_cstrings
            .iter()
            .map(|(p, ro, bid)| RawDiskSpec {
                path: p.as_ptr(),
                read_only: *ro,
                block_id: bid.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            })
            .collect();

        let mut share_cstrings = Vec::with_capacity(cfg.shares.len());
        for s in &cfg.shares {
            let tag = str_to_cstring(&s.tag, "share.tag")?;
            let host = path_to_cstring(&s.host_path, "share.host_path")?;
            share_cstrings.push((tag, host, s.read_only));
        }
        let raw_shares: Vec<RawShareSpec> = share_cstrings
            .iter()
            .map(|(t, h, ro)| RawShareSpec {
                tag: t.as_ptr(),
                host_path: h.as_ptr(),
                read_only: *ro,
            })
            .collect();

        let raw_cfg = RawLinuxVmConfig {
            kernel_path: kernel_c.as_ptr(),
            initrd_path: initrd_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            cmdline: cmdline_c.as_ptr(),
            cpu_count: cfg.cpu_count,
            memory_bytes: cfg.memory_bytes,
            machine_id_bytes: cfg
                .machine_id
                .as_ref()
                .map_or(std::ptr::null(), Vec::as_ptr),
            machine_id_len: cfg.machine_id.as_ref().map_or(0, Vec::len),
            disks: if raw_disks.is_empty() {
                std::ptr::null()
            } else {
                raw_disks.as_ptr()
            },
            disk_count: raw_disks.len(),
            shares: if raw_shares.is_empty() {
                std::ptr::null()
            } else {
                raw_shares.as_ptr()
            },
            share_count: raw_shares.len(),
            enable_rosetta: cfg.enable_rosetta,
            rosetta_tag: rosetta_tag_c.as_ptr(),
            rosetta_socket_path: rosetta_sock_c
                .as_ref()
                .map_or(std::ptr::null(), |c| c.as_ptr()),
            enable_vsock: cfg.enable_vsock,
            enable_network_nat: cfg.enable_network_nat,
            mac_address: mac_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            enable_entropy: cfg.enable_entropy,
            enable_balloon: cfg.enable_balloon,
            enable_sound_output: cfg.enable_sound_output,
            serial_read_fd: cfg.serial_read_fd.unwrap_or(-1),
            serial_write_fd: cfg.serial_write_fd.unwrap_or(-1),
            enable_custom_virtio: cfg.enable_custom_virtio,
            custom_virtio_device_id: cfg.custom_virtio_device_id,
            custom_virtio_save_restore: cfg.custom_virtio_save_restore,
            label: label_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
        };

        let (tx, rx) = mpsc::channel();
        let mut event_sink = Box::new(VmEventSink { tx });
        let sink_ptr: *mut c_void = (&raw mut *event_sink).cast();

        let mut save_restore_supported = false;
        let mut raw_vm: *mut VzVmHandle = std::ptr::null_mut();
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];

        // SAFETY: All pointers in `raw_cfg` remain valid for the synchronous call; `event_sink` is
        // moved into `VmInner` and dropped strictly after `vz_vm_destroy`.
        let rc = unsafe {
            vz_vm_create_linux(
                &raw const raw_cfg,
                vm_event_trampoline,
                sink_ptr,
                &raw mut save_restore_supported,
                &raw mut raw_vm,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != VZ_OK || raw_vm.is_null() {
            return Err(c_err_to_vz(rc, &err_buf));
        }

        Ok(Self {
            inner: Arc::new(VmInner {
                raw: raw_vm,
                _event_sink: event_sink,
                listener_sinks: Mutex::new(std::collections::HashMap::new()),
            }),
            save_restore_supported,
            events: Mutex::new(rx),
        })
    }

    /// Whether `validateSaveRestoreSupportWithError:` returned `YES` for this configuration.
    #[must_use]
    pub const fn save_restore_supported(&self) -> bool {
        self.save_restore_supported
    }

    /// Current VM execution state.
    #[must_use]
    pub fn state(&self) -> VmState {
        // SAFETY: `self.inner.raw` is a live `VzVmHandle`.
        match unsafe { vz_vm_state(self.inner.raw) } {
            1 => VmState::Running,
            2 => VmState::Paused,
            3 => VmState::Error,
            4 => VmState::Starting,
            5 => VmState::Pausing,
            6 => VmState::Resuming,
            7 => VmState::Stopping,
            8 => VmState::Saving,
            9 => VmState::Restoring,
            _ => VmState::Stopped,
        }
    }

    /// Drain any queued asynchronous [`VmEvent`]s without blocking.
    #[must_use]
    pub fn drain_events(&self) -> Vec<VmEvent> {
        let rx = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// Start a stopped VM.
    pub fn start(&self) -> Result<(), VzError> {
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];
        // SAFETY: `self.inner.raw` is valid and `err_buf` is writable.
        let rc = unsafe { vz_vm_start(self.inner.raw, err_buf.as_mut_ptr(), err_buf.len()) };
        if rc == VZ_OK {
            Ok(())
        } else {
            Err(c_err_to_vz(rc, &err_buf))
        }
    }

    /// Force-stop a running or paused VM, deterministically dropping all guest memory mappings.
    pub fn stop(&self) -> Result<(), VzError> {
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];
        // SAFETY: `self.inner.raw` is valid and `err_buf` is writable.
        let rc = unsafe { vz_vm_stop(self.inner.raw, err_buf.as_mut_ptr(), err_buf.len()) };
        if rc == VZ_OK {
            Ok(())
        } else {
            Err(c_err_to_vz(rc, &err_buf))
        }
    }

    /// Ask the guest to power off gracefully.
    pub fn request_stop(&self) -> Result<(), VzError> {
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];
        // SAFETY: `self.inner.raw` is valid and `err_buf` is writable.
        let rc = unsafe { vz_vm_request_stop(self.inner.raw, err_buf.as_mut_ptr(), err_buf.len()) };
        if rc == VZ_OK {
            Ok(())
        } else {
            Err(c_err_to_vz(rc, &err_buf))
        }
    }

    /// Pause a running VM.
    pub fn pause(&self) -> Result<(), VzError> {
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];
        // SAFETY: `self.inner.raw` is valid and `err_buf` is writable.
        let rc = unsafe { vz_vm_pause(self.inner.raw, err_buf.as_mut_ptr(), err_buf.len()) };
        if rc == VZ_OK {
            Ok(())
        } else {
            Err(c_err_to_vz(rc, &err_buf))
        }
    }

    /// Resume a paused VM.
    pub fn resume(&self) -> Result<(), VzError> {
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];
        // SAFETY: `self.inner.raw` is valid and `err_buf` is writable.
        let rc = unsafe { vz_vm_resume(self.inner.raw, err_buf.as_mut_ptr(), err_buf.len()) };
        if rc == VZ_OK {
            Ok(())
        } else {
            Err(c_err_to_vz(rc, &err_buf))
        }
    }

    /// Save a paused VM's state to `path` (`.vzsave`).
    pub fn save_state(&self, path: &Path) -> Result<(), VzError> {
        let path_c = path_to_cstring(path, "save_path")?;
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];
        // SAFETY: `self.inner.raw` is valid, `path_c` is NUL-terminated, `err_buf` is writable.
        let rc = unsafe {
            vz_vm_save_state(
                self.inner.raw,
                path_c.as_ptr(),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc == VZ_OK {
            Ok(())
        } else {
            Err(c_err_to_vz(rc, &err_buf))
        }
    }

    /// Restore a stopped VM into the paused state from `path` (`.vzsave`).
    pub fn restore_state(&self, path: &Path) -> Result<(), VzError> {
        let path_c = path_to_cstring(path, "restore_path")?;
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];
        // SAFETY: `self.inner.raw` is valid, `path_c` is NUL-terminated, `err_buf` is writable.
        let rc = unsafe {
            vz_vm_restore_state(
                self.inner.raw,
                path_c.as_ptr(),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc == VZ_OK {
            Ok(())
        } else {
            Err(c_err_to_vz(rc, &err_buf))
        }
    }

    /// Set the VirtIO memory balloon target size in bytes.
    pub fn set_balloon_target(&self, target_bytes: u64) -> Result<(), VzError> {
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];
        // SAFETY: `self.inner.raw` is valid and `err_buf` is writable.
        let rc = unsafe {
            vz_vm_set_balloon_target(
                self.inner.raw,
                target_bytes,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc == VZ_OK {
            Ok(())
        } else {
            Err(c_err_to_vz(rc, &err_buf))
        }
    }

    /// Connect from host to guest listening on `AF_VSOCK` `port`.
    pub fn vsock_connect(&self, port: u32) -> Result<VzVsockStream, VzError> {
        let mut conn_id: u64 = 0;
        let mut fd: i32 = -1;
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];
        // SAFETY: `self.inner.raw` and output pointers are valid.
        let rc = unsafe {
            vz_vsock_connect(
                self.inner.raw,
                port,
                &raw mut conn_id,
                &raw mut fd,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != VZ_OK {
            return Err(c_err_to_vz(rc, &err_buf));
        }
        Ok(VzVsockStream::from_raw(
            Arc::clone(&self.inner),
            conn_id,
            fd,
        ))
    }

    /// Register a host-side listener for guest-initiated `AF_VSOCK` connections on `port`.
    pub fn vsock_listen(&self, port: u32) -> Result<mpsc::Receiver<VzVsockStream>, VzError> {
        let (tx, rx) = mpsc::channel();
        let mut sink = Box::new(VsockListenerSink {
            vm_inner: Arc::downgrade(&self.inner),
            tx,
        });
        let sink_ptr: *mut c_void = (&raw mut *sink).cast();
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];

        let mut map = self
            .inner
            .listener_sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: `sink` is inserted into `listener_sinks` and lives until `vsock_unlisten` or
        // `VmInner::drop` (which unregisters all listeners before dropping `listener_sinks`).
        let rc = unsafe {
            vz_vsock_listen(
                self.inner.raw,
                port,
                vsock_accept_trampoline,
                sink_ptr,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != VZ_OK {
            return Err(c_err_to_vz(rc, &err_buf));
        }
        map.insert(port, sink);
        Ok(rx)
    }

    /// Remove any registered host-side `AF_VSOCK` listener on `port`.
    pub fn vsock_unlisten(&self, port: u32) -> Result<(), VzError> {
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];
        let mut map = self
            .inner
            .listener_sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: `self.inner.raw` is valid and `vz_vsock_unlisten` synchronizes on `vmQueue`.
        let rc =
            unsafe { vz_vsock_unlisten(self.inner.raw, port, err_buf.as_mut_ptr(), err_buf.len()) };
        map.remove(&port);
        if rc == VZ_OK {
            Ok(())
        } else {
            Err(c_err_to_vz(rc, &err_buf))
        }
    }

    /// Whether a `VZCustomVirtioDevice` was attached and created for this VM.
    #[must_use]
    pub fn has_custom_virtio_device(&self) -> bool {
        // SAFETY: `self.inner.raw` is valid.
        unsafe { vz_guest_mem_has_device(self.inner.raw) }
    }

    /// Map guest physical DRAM `[phys_addr, phys_addr + length)` via `VZGuestMemoryMapping`.
    pub fn map_guest_memory(
        &self,
        phys_addr: u64,
        length: usize,
    ) -> Result<VzGuestMemory, VzError> {
        let mut mapping_id: u64 = 0;
        let mut mapped_len: usize = 0;
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];
        // SAFETY: `self.inner.raw` and output pointers are valid.
        let rc = unsafe {
            vz_guest_mem_map(
                self.inner.raw,
                phys_addr,
                length,
                &raw mut mapping_id,
                &raw mut mapped_len,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != VZ_OK {
            return Err(c_err_to_vz(rc, &err_buf));
        }
        Ok(VzGuestMemory {
            vm: Arc::clone(&self.inner),
            mapping_id,
            phys_addr,
            len: mapped_len,
        })
    }

    /// Deterministically drop all active `VZGuestMemoryMapping` objects on this VM.
    pub fn invalidate_guest_memory(&self) {
        // SAFETY: `self.inner.raw` is valid.
        unsafe { vz_guest_mem_invalidate_all(self.inner.raw) };
    }
}

struct VsockConnGuard {
    vm: Arc<VmInner>,
    conn_id: u64,
    fd: RawFd,
}

impl Drop for VsockConnGuard {
    fn drop(&mut self) {
        // SAFETY: `vz_vsock_close` removes the retained `VZVirtioSocketConnection` and closes its FD.
        unsafe { vz_vsock_close(self.vm.raw, self.conn_id) };
    }
}

/// Safe RAII wrapper over a retained `VZVirtioSocketConnection`.
///
/// The Objective-C `VZVirtioSocketConnection` stays retained in the bridge handle table until the
/// last clone of this stream drops, satisfying `VZVirtioSocketConnection.h:40`.
#[derive(Clone)]
pub struct VzVsockStream {
    guard: Arc<VsockConnGuard>,
}

impl VzVsockStream {
    fn from_raw(vm: Arc<VmInner>, conn_id: u64, fd: RawFd) -> Self {
        let one: libc::c_int = 1;
        // SAFETY: `fd` is an open socket descriptor owned by `VZVirtioSocketConnection`.
        let _ = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const one).cast(),
                core::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        Self {
            guard: Arc::new(VsockConnGuard { vm, conn_id, fd }),
        }
    }

    /// Half-close the write direction (`SHUT_WR`).
    pub fn shutdown_write(&self) -> io::Result<()> {
        // SAFETY: `self.guard.fd` remains open while `self.guard` is alive.
        if unsafe { libc::shutdown(self.guard.fd, libc::SHUT_WR) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Close both directions (`SHUT_RDWR`) to wake any blocked reader or writer immediately.
    pub fn shutdown_both(&self) -> io::Result<()> {
        // SAFETY: `self.guard.fd` remains open while `self.guard` is alive.
        if unsafe { libc::shutdown(self.guard.fd, libc::SHUT_RDWR) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Configure `SO_RCVTIMEO` on the underlying vsock file descriptor.
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        set_sock_timeout(self.guard.fd, libc::SO_RCVTIMEO, dur)
    }

    /// Configure `SO_SNDTIMEO` on the underlying vsock file descriptor.
    pub fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        set_sock_timeout(self.guard.fd, libc::SO_SNDTIMEO, dur)
    }

    /// Non-blocking check (`poll(POLLIN, 0)`) for queued inbound data or EOF.
    #[must_use]
    pub fn has_readable_data(&self) -> bool {
        let mut pfd = libc::pollfd {
            fd: self.guard.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to one valid `pollfd` for the live vsock descriptor.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, 0) };
        rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
    }
}

fn set_sock_timeout(fd: RawFd, opt: libc::c_int, dur: Option<Duration>) -> io::Result<()> {
    let tv = match dur {
        Some(d) => {
            if d.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "socket timeout cannot be zero",
                ));
            }
            libc::timeval {
                tv_sec: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
                tv_usec: d.subsec_micros() as libc::suseconds_t,
            }
        }
        None => libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
    };
    // SAFETY: `fd` is a live open socket and `tv` is an initialized `timeval`.
    if unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            opt,
            (&raw const tv).cast(),
            core::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Read for VzVsockStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            // SAFETY: `self.guard.fd` is open and `buf` is writable for `buf.len()` bytes.
            let n = unsafe { libc::read(self.guard.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(n as usize);
        }
    }
}

impl Write for VzVsockStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            // SAFETY: `self.guard.fd` is open and `buf` is readable for `buf.len()` bytes.
            let n = unsafe { libc::write(self.guard.fd, buf.as_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(n as usize);
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Safe RAII wrapper over a retained `VZGuestMemoryMapping`.
///
/// Every read validates liveness and bounds under the Objective-C mapping table lock, so VM stop,
/// reset, or restore invalidation never causes use-after-free.
pub struct VzGuestMemory {
    vm: Arc<VmInner>,
    mapping_id: u64,
    phys_addr: u64,
    len: usize,
}

impl VzGuestMemory {
    /// Guest physical base address of this mapping.
    #[must_use]
    pub const fn phys_addr(&self) -> u64 {
        self.phys_addr
    }

    /// Length of this guest DRAM mapping in bytes.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether the mapping is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Safely copy `dst.len()` bytes from `offset` within this guest memory mapping.
    pub fn read_at(&self, offset: usize, dst: &mut [u8]) -> Result<(), VzError> {
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];
        // SAFETY: `self.vm.raw` is valid and `dst` is writable for `dst.len()` bytes.
        let rc = unsafe {
            vz_guest_mem_read(
                self.vm.raw,
                self.mapping_id,
                offset,
                dst.as_mut_ptr(),
                dst.len(),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc == VZ_OK {
            Ok(())
        } else {
            Err(c_err_to_vz(rc, &err_buf))
        }
    }
}

impl Drop for VzGuestMemory {
    fn drop(&mut self) {
        // SAFETY: `self.vm.raw` is live while `Arc<VmInner>` is held; `vz_guest_mem_unmap` is idempotent.
        unsafe { vz_guest_mem_unmap(self.vm.raw, self.mapping_id) };
    }
}

struct PowerSink {
    tx: mpsc::Sender<PowerEvent>,
}

extern "C" fn power_event_trampoline(userdata: *mut c_void, event_kind: i32, token: u64) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: `userdata` is a valid `PowerSink` owned by `PowerMonitor` until after `vz_power_destroy`.
    let sink = unsafe { &*(userdata.cast::<PowerSink>()) };
    let ev = match event_kind {
        1 => PowerEvent::WillSleep { token },
        2 => PowerEvent::DidWake,
        3 => PowerEvent::MemoryPressureWarn,
        4 => PowerEvent::MemoryPressureCritical,
        _ => return,
    };
    let _ = sink.tx.send(ev);
}

/// Headless macOS `IOKit` sleep/wake and `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE` monitor.
pub struct PowerMonitor {
    raw: *mut VzPowerHandle,
    _sink: Box<PowerSink>,
    rx: Mutex<mpsc::Receiver<PowerEvent>>,
}

// SAFETY: `VzPowerHandle` serializes all state onto its private GCD queue and `os_unfair_lock`.
unsafe impl Send for PowerMonitor {}
// SAFETY: All `vz_power_*` C functions are thread-safe.
unsafe impl Sync for PowerMonitor {}

impl PowerMonitor {
    /// Register with `IORegisterForSystemPower` and system memory-pressure notifications.
    pub fn new() -> Result<Self, VzError> {
        let (tx, rx) = mpsc::channel();
        let mut sink = Box::new(PowerSink { tx });
        let sink_ptr: *mut c_void = (&raw mut *sink).cast();
        let mut raw: *mut VzPowerHandle = std::ptr::null_mut();
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];

        // SAFETY: `sink` is moved into `PowerMonitor` and dropped strictly after `vz_power_destroy`.
        let rc = unsafe {
            vz_power_create(
                power_event_trampoline,
                sink_ptr,
                &raw mut raw,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != VZ_OK || raw.is_null() {
            return Err(c_err_to_vz(rc, &err_buf));
        }
        Ok(Self {
            raw,
            _sink: sink,
            rx: Mutex::new(rx),
        })
    }

    /// Acknowledge a [`PowerEvent::WillSleep`] token once VMs have paused.
    pub fn allow_sleep(&self, token: u64) {
        // SAFETY: `self.raw` is a live `VzPowerHandle`.
        unsafe { vz_power_allow_sleep(self.raw, token) };
    }

    /// Drain queued [`PowerEvent`]s without blocking.
    #[must_use]
    pub fn drain_events(&self) -> Vec<PowerEvent> {
        let rx = self
            .rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

impl Drop for PowerMonitor {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` was created by `vz_power_create` and is destroyed once before
            // `_sink` drops.
            unsafe { vz_power_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}
