//! Zero-dependency C-ABI and unified `(op, &[u8]) -> Result<Vec<u8>, PluginCallError>`
//! contract shared by Stage Tier-2 `cdylib` plugins (`glyph-ui-live`) and future Tier-3
//! sandboxed WASM modules (`wasmtime`/`wasmi`).
//!
//! # Safety Model
//!
//! No Rust-ABI types (`String`, `Vec`, `Option`, trait objects) cross the dynamic library
//! boundary. Plugins borrow input bytes from the host, build output inside their own allocator,
//! copy bytes back through the host-provided [`HostWriteFn`] sink, and catch all panics before
//! returning across `extern "C"`.

use core::ffi::c_void;
use std::fmt;

/// Magic tag identifying a `glyph3d-rs` Stage plugin (`"G3DP"`).
pub const PLUGIN_ABI_MAGIC: u32 = 0x4733_4450;

/// Current C-ABI contract version.
pub const PLUGIN_ABI_VERSION: u32 = 1;

/// Plugin kind for native `glyph-ui` chrome builders.
pub const PLUGIN_KIND_UI_CHROME: u32 = 1;

/// Reserved plugin kind for pluggable `glyph-wm` `LayoutEngine` policies.
pub const PLUGIN_KIND_LAYOUT_ENGINE: u32 = 2;

/// Maximum input payload accepted across the plugin boundary (`4 MiB`).
pub const MAX_PLUGIN_INPUT_BYTES: usize = 4 * 1024 * 1024;

/// Maximum output payload accepted from a plugin (`8 MiB`).
pub const MAX_PLUGIN_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

/// Maximum error message accepted from a plugin (`64 KiB`).
pub const MAX_PLUGIN_ERROR_BYTES: usize = 64 * 1024;

/// Maximum UTF-8 byte length of a plugin's descriptor name.
pub const MAX_PLUGIN_NAME_BYTES: usize = 128;

/// Explicit wire schema version for `glyph_ui::plugin_wire` + `UiDrawList` payloads.
/// Bump whenever any request/response struct field changes so old plugins fail at descriptor check.
pub const UI_CHROME_WIRE_VERSION: u32 = 1;

/// Canonical versioned schema tag for `PLUGIN_KIND_UI_CHROME`.
pub const UI_CHROME_SCHEMA_TAG: &str =
    "glyph-ui-chrome:wire=1:status_bar,title_bar,minimap,palette,perf_hud,window_frame";

/// Deterministic 64-bit FNV-1a hash used to stamp schema compatibility at compile time.
#[must_use]
pub const fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    hash
}

/// Compile-time schema hash for `PLUGIN_KIND_UI_CHROME` v1.
pub const UI_CHROME_SCHEMA_HASH: u64 = fnv1a_64(UI_CHROME_SCHEMA_TAG.as_bytes());

/// Exported C symbol returning [`PluginDescriptor`] (NUL-terminated for `dlsym`).
pub const SYMBOL_DESCRIPTOR: &[u8] = b"glyph_plugin_descriptor\0";

/// Exported C symbol invoking one plugin operation (NUL-terminated for `dlsym`).
pub const SYMBOL_INVOKE: &[u8] = b"glyph_plugin_invoke\0";

/// Return code: invocation succeeded and wrote output via `out_cb`.
pub const RC_OK: i32 = 0;
/// Return code: unknown or unsupported `op` id.
pub const RC_BAD_OP: i32 = 1;
/// Return code: invalid input bytes or JSON schema mismatch.
pub const RC_DECODE_ERR: i32 = 2;
/// Return code: plugin execution error.
pub const RC_PLUGIN_ERR: i32 = 3;
/// Return code: host output sink rejected bytes (e.g. cap exceeded or null callback).
pub const RC_WRITE_ERR: i32 = 4;
/// Return code: plugin caught a Rust panic before crossing `extern "C"`.
pub const RC_PANIC: i32 = -2;

/// Operation code: build top/bottom status bar `UiDrawList`.
pub const OP_UI_STATUS_BAR: u32 = 1;
/// Operation code: build window titlebar `UiDrawList`.
pub const OP_UI_TITLE_BAR: u32 = 2;
/// Operation code: build workspace minimap `UiDrawList`.
pub const OP_UI_MINIMAP: u32 = 3;
/// Operation code: build command palette `UiDrawList`.
pub const OP_UI_PALETTE: u32 = 4;
/// Operation code: build performance HUD card `UiDrawList`.
pub const OP_UI_PERF_HUD: u32 = 5;
/// Operation code: build decorative window frame `UiDrawList`.
pub const OP_UI_WINDOW_FRAME: u32 = 6;

/// Typed operation selector for `PLUGIN_KIND_UI_CHROME`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum UiPluginOp {
    StatusBar = OP_UI_STATUS_BAR,
    TitleBar = OP_UI_TITLE_BAR,
    Minimap = OP_UI_MINIMAP,
    Palette = OP_UI_PALETTE,
    PerfHud = OP_UI_PERF_HUD,
    WindowFrame = OP_UI_WINDOW_FRAME,
}

impl UiPluginOp {
    /// Convert a raw `u32` opcode into a [`UiPluginOp`].
    #[must_use]
    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            OP_UI_STATUS_BAR => Some(Self::StatusBar),
            OP_UI_TITLE_BAR => Some(Self::TitleBar),
            OP_UI_MINIMAP => Some(Self::Minimap),
            OP_UI_PALETTE => Some(Self::Palette),
            OP_UI_PERF_HUD => Some(Self::PerfHud),
            OP_UI_WINDOW_FRAME => Some(Self::WindowFrame),
            _ => None,
        }
    }

    /// Raw numeric opcode transmitted across C-ABI or WASM boundaries.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    /// Human-readable operation identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StatusBar => "status_bar",
            Self::TitleBar => "title_bar",
            Self::Minimap => "minimap",
            Self::Palette => "palette",
            Self::PerfHud => "perf_hud",
            Self::WindowFrame => "window_frame",
        }
    }
}

/// Self-describing C-ABI header returned by `glyph_plugin_descriptor`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PluginDescriptor {
    pub magic: u32,
    pub abi_version: u32,
    pub kind: u32,
    pub _reserved: u32,
    pub schema_hash: u64,
    pub name_ptr: *const u8,
    pub name_len: usize,
}

/// Host-supplied byte sink: copies `ptr[..len]` into a host-owned buffer.
///
/// Returning `0` signals success; any non-zero value instructs the plugin to abort writing
/// (e.g. output cap exceeded).
pub type HostWriteFn = extern "C" fn(ctx: *mut c_void, ptr: *const u8, len: usize) -> i32;

/// Signature of the exported `glyph_plugin_descriptor` symbol.
pub type PluginDescriptorFn = extern "C" fn() -> PluginDescriptor;

/// Signature of the exported `glyph_plugin_invoke` symbol.
pub type PluginInvokeFn = extern "C" fn(
    op: u32,
    in_ptr: *const u8,
    in_len: usize,
    out_ctx: *mut c_void,
    out_cb: HostWriteFn,
    err_ctx: *mut c_void,
    err_cb: HostWriteFn,
) -> i32;

/// Error returned by [`ByteSlicePlugin::invoke`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginCallError {
    pub code: i32,
    pub message: String,
}

impl PluginCallError {
    /// Construct a new plugin invocation error.
    #[must_use]
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for PluginCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "plugin error (rc={}): {}", self.code, self.message)
    }
}

impl std::error::Error for PluginCallError {}

/// Unified host-side plugin invocation contract shared by Tier-2 `cdylib` loaders and
/// future Tier-3 `wasmtime`/`wasmi` sandboxes.
pub trait ByteSlicePlugin: Send + Sync {
    /// Human-readable plugin name reported by its descriptor.
    fn name(&self) -> &str;

    /// Invoke one operation with borrowed input bytes and return host-owned output bytes.
    fn invoke(&self, op: u32, input: &[u8]) -> Result<Vec<u8>, PluginCallError>;
}

/// Validate scalar fields and pointer/length invariants of a [`PluginDescriptor`] before
/// reading `name_ptr[..name_len]`.
pub fn validate_descriptor_fields(
    desc: &PluginDescriptor,
    expected_kind: u32,
    expected_schema_hash: u64,
) -> Result<(), String> {
    if desc.magic != PLUGIN_ABI_MAGIC {
        return Err(format!(
            "plugin ABI magic mismatch: got 0x{:08x}, expected 0x{:08x}",
            desc.magic, PLUGIN_ABI_MAGIC
        ));
    }
    if desc.abi_version != PLUGIN_ABI_VERSION {
        return Err(format!(
            "plugin ABI version mismatch: got {}, expected {}",
            desc.abi_version, PLUGIN_ABI_VERSION
        ));
    }
    if desc.kind != expected_kind {
        return Err(format!(
            "plugin kind mismatch: got {}, expected {}",
            desc.kind, expected_kind
        ));
    }
    if desc._reserved != 0 {
        return Err(format!(
            "plugin descriptor reserved field must be 0, got {}",
            desc._reserved
        ));
    }
    if desc.schema_hash != expected_schema_hash {
        return Err(format!(
            "plugin schema hash mismatch: got 0x{:016x}, expected 0x{:016x}",
            desc.schema_hash, expected_schema_hash
        ));
    }
    if desc.name_len == 0 || desc.name_len > MAX_PLUGIN_NAME_BYTES {
        return Err(format!(
            "plugin name length {} out of valid range 1..={}",
            desc.name_len, MAX_PLUGIN_NAME_BYTES
        ));
    }
    if desc.name_ptr.is_null() {
        return Err("plugin descriptor name_ptr is null".to_owned());
    }
    Ok(())
}

/// Write `bytes` to a [`HostWriteFn`] sink without passing null pointers for empty slices.
#[must_use]
pub fn write_to_host_cb(ctx: *mut c_void, cb: HostWriteFn, bytes: &[u8]) -> bool {
    let ptr = if bytes.is_empty() {
        core::ptr::NonNull::<u8>::dangling().as_ptr()
    } else {
        bytes.as_ptr()
    };
    cb(ctx, ptr, bytes.len()) == RC_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a_schema_hash_is_nonzero_and_deterministic() {
        assert_ne!(UI_CHROME_SCHEMA_HASH, 0);
        assert!(
            UI_CHROME_SCHEMA_TAG.contains(&format!("wire={UI_CHROME_WIRE_VERSION}:")),
            "UI_CHROME_SCHEMA_TAG must embed UI_CHROME_WIRE_VERSION={UI_CHROME_WIRE_VERSION}"
        );
        assert_eq!(
            UI_CHROME_SCHEMA_HASH,
            fnv1a_64(UI_CHROME_SCHEMA_TAG.as_bytes())
        );
        assert_ne!(fnv1a_64(b"a"), fnv1a_64(b"b"));
    }

    #[test]
    fn ui_plugin_op_roundtrips() {
        for op in [
            UiPluginOp::StatusBar,
            UiPluginOp::TitleBar,
            UiPluginOp::Minimap,
            UiPluginOp::Palette,
            UiPluginOp::PerfHud,
            UiPluginOp::WindowFrame,
        ] {
            assert_eq!(UiPluginOp::from_u32(op.as_u32()), Some(op));
            assert!(!op.as_str().is_empty());
        }
        assert_eq!(UiPluginOp::from_u32(0), None);
        assert_eq!(UiPluginOp::from_u32(999), None);
    }

    #[test]
    fn descriptor_validation_rejects_bad_fields() {
        let name = b"test-plugin";
        let valid = PluginDescriptor {
            magic: PLUGIN_ABI_MAGIC,
            abi_version: PLUGIN_ABI_VERSION,
            kind: PLUGIN_KIND_UI_CHROME,
            _reserved: 0,
            schema_hash: UI_CHROME_SCHEMA_HASH,
            name_ptr: name.as_ptr(),
            name_len: name.len(),
        };
        assert!(
            validate_descriptor_fields(&valid, PLUGIN_KIND_UI_CHROME, UI_CHROME_SCHEMA_HASH)
                .is_ok()
        );

        let mut bad = valid;
        bad.magic = 0x1234_5678;
        assert!(
            validate_descriptor_fields(&bad, PLUGIN_KIND_UI_CHROME, UI_CHROME_SCHEMA_HASH).is_err()
        );

        let mut bad = valid;
        bad.schema_hash ^= 1;
        assert!(
            validate_descriptor_fields(&bad, PLUGIN_KIND_UI_CHROME, UI_CHROME_SCHEMA_HASH).is_err()
        );

        let mut bad = valid;
        bad.name_ptr = core::ptr::null();
        assert!(
            validate_descriptor_fields(&bad, PLUGIN_KIND_UI_CHROME, UI_CHROME_SCHEMA_HASH).is_err()
        );
    }
}
