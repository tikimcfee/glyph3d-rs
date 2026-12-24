//! Zero-dependency C-ABI, 128-bit BLAKE3 structural+nominal ABI digests, ABA-proof
//! generational handle tables, and unified `(op, &[u8]) -> Result<Vec<u8>, PluginCallError>`
//! contract shared by Stage Tier-2 `cdylib` plugins (`glyph-ui-live`), live resident host
//! handles (`glyph-live-api`), and future Tier-3 sandboxed WASM modules.
//!
//! # Safety Model
//!
//! No Rust-ABI types (`String`, `Vec`, `Option`, trait objects) cross the dynamic library
//! boundary. Plugins borrow input bytes from the host, build output inside their own allocator,
//! copy bytes back through the host-provided [`HostWriteFn`] sink, and catch all panics before
//! returning across `extern "C"`.

pub mod abi_digest;
pub mod blake3;
pub mod hot_handle;

use core::ffi::c_void;
use core::mem::size_of;
use std::fmt;

pub use abi_digest::{AbiDigest, AbiSchemaHasher, FnToken};
pub use blake3::{blake3_256, blake3_tag_128, derive_key_256, derive_key_cv, Blake3Hasher};
pub use hot_handle::{
    next_gen48, ClaimOutcome, HotHandle, HotTable, ScopedHandleTable, DEFAULT_HOT_SLOTS,
    HOT_SLOT_GEN_MAX, HOT_TABLE_TAG_MAX, MAX_HOT_SLOTS,
};

/// Magic tag identifying a `glyph3d-rs` Stage plugin (`"G3DP"`).
pub const PLUGIN_ABI_MAGIC: u32 = 0x4733_4450;

/// Current C-ABI contract version (v2: `descriptor_size` + 128-bit BLAKE3 [`AbiDigest`]).
pub const PLUGIN_ABI_VERSION: u32 = 2;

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
pub const UI_CHROME_WIRE_VERSION: u32 = 2;

/// Canonical nominal identity of the `PLUGIN_KIND_UI_CHROME` contract.
pub const UI_CHROME_NOMINAL_NAME: &str = "glyph_plugin_abi::ui_chrome";

/// Canonical versioned structural schema tag for `PLUGIN_KIND_UI_CHROME`.
pub const UI_CHROME_SCHEMA_TAG: &str =
    "glyph-ui-chrome:abi=2:wire=2:ops=title_bar=2,minimap=3,palette=4,perf_hud=5";

/// Compile-time 128-bit BLAKE3 nominal + structural ABI digest for `PLUGIN_KIND_UI_CHROME`.
pub const UI_CHROME_ABI_DIGEST: AbiDigest =
    AbiDigest::for_contract(UI_CHROME_NOMINAL_NAME, UI_CHROME_SCHEMA_TAG);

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

/// Operation code: build window titlebar `UiDrawList`.
pub const OP_UI_TITLE_BAR: u32 = 2;
/// Operation code: build workspace minimap `UiDrawList`.
pub const OP_UI_MINIMAP: u32 = 3;
/// Operation code: build command palette `UiDrawList`.
pub const OP_UI_PALETTE: u32 = 4;
/// Operation code: build performance HUD card `UiDrawList`.
pub const OP_UI_PERF_HUD: u32 = 5;

/// Typed operation selector for `PLUGIN_KIND_UI_CHROME`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum UiPluginOp {
    TitleBar = OP_UI_TITLE_BAR,
    Minimap = OP_UI_MINIMAP,
    Palette = OP_UI_PALETTE,
    PerfHud = OP_UI_PERF_HUD,
}

impl UiPluginOp {
    /// Convert a raw `u32` opcode into a [`UiPluginOp`].
    #[must_use]
    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            OP_UI_TITLE_BAR => Some(Self::TitleBar),
            OP_UI_MINIMAP => Some(Self::Minimap),
            OP_UI_PALETTE => Some(Self::Palette),
            OP_UI_PERF_HUD => Some(Self::PerfHud),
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
            Self::TitleBar => "title_bar",
            Self::Minimap => "minimap",
            Self::Palette => "palette",
            Self::PerfHud => "perf_hud",
        }
    }

    /// Stable 256-bit location-independent [`FnToken`] for this UI plugin operation.
    #[must_use]
    pub const fn fn_token(self) -> FnToken {
        match self {
            Self::TitleBar => FnToken::of("glyph_plugin_abi::ui_chrome::title_bar"),
            Self::Minimap => FnToken::of("glyph_plugin_abi::ui_chrome::minimap"),
            Self::Palette => FnToken::of("glyph_plugin_abi::ui_chrome::palette"),
            Self::PerfHud => FnToken::of("glyph_plugin_abi::ui_chrome::perf_hud"),
        }
    }
}

/// Self-describing C-ABI header returned by `glyph_plugin_descriptor` (ABI v2).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PluginDescriptor {
    pub magic: u32,
    pub abi_version: u32,
    pub kind: u32,
    /// `size_of::<PluginDescriptor>() as u32`, checked before reading trailing fields.
    pub descriptor_size: u32,
    /// 128-bit BLAKE3 nominal + structural ABI digest for `kind`.
    pub abi_digest: AbiDigest,
    pub name_ptr: *const u8,
    pub name_len: usize,
}

impl PluginDescriptor {
    /// Expected `descriptor_size` value for the compiled `PluginDescriptor` layout.
    pub const EXPECTED_SIZE: u32 = size_of::<Self>() as u32;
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

    /// 128-bit BLAKE3 ABI digest reported and validated for this plugin.
    fn abi_digest(&self) -> AbiDigest {
        UI_CHROME_ABI_DIGEST
    }

    /// Invoke one operation with borrowed input bytes and return host-owned output bytes.
    fn invoke(&self, op: u32, input: &[u8]) -> Result<Vec<u8>, PluginCallError>;
}

/// Validate scalar fields, struct size, 128-bit BLAKE3 ABI digest, and pointer/length invariants
/// of a [`PluginDescriptor`] before reading `name_ptr[..name_len]`.
pub fn validate_descriptor_fields(
    desc: &PluginDescriptor,
    expected_kind: u32,
    expected_abi_digest: AbiDigest,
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
    if desc.descriptor_size != PluginDescriptor::EXPECTED_SIZE {
        return Err(format!(
            "plugin descriptor_size mismatch: got {}, expected {}",
            desc.descriptor_size,
            PluginDescriptor::EXPECTED_SIZE
        ));
    }
    if expected_abi_digest.is_zero() || desc.abi_digest != expected_abi_digest {
        return Err(format!(
            "plugin ABI digest mismatch: got {}, expected {}",
            desc.abi_digest, expected_abi_digest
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
    fn ui_chrome_abi_digest_is_nonzero_and_binds_versions() {
        assert!(!UI_CHROME_ABI_DIGEST.is_zero());
        assert!(
            UI_CHROME_SCHEMA_TAG.contains(&format!("abi={PLUGIN_ABI_VERSION}:")),
            "UI_CHROME_SCHEMA_TAG must embed PLUGIN_ABI_VERSION={PLUGIN_ABI_VERSION}"
        );
        assert!(
            UI_CHROME_SCHEMA_TAG.contains(&format!("wire={UI_CHROME_WIRE_VERSION}:")),
            "UI_CHROME_SCHEMA_TAG must embed UI_CHROME_WIRE_VERSION={UI_CHROME_WIRE_VERSION}"
        );
        assert_eq!(
            UI_CHROME_ABI_DIGEST,
            AbiDigest::for_contract(UI_CHROME_NOMINAL_NAME, UI_CHROME_SCHEMA_TAG)
        );
        assert_ne!(
            UI_CHROME_ABI_DIGEST,
            AbiDigest::for_contract("other_plugin::ui_chrome", UI_CHROME_SCHEMA_TAG)
        );
    }

    #[test]
    fn ui_plugin_op_roundtrips_and_has_distinct_fn_tokens() {
        let ops = [
            UiPluginOp::TitleBar,
            UiPluginOp::Minimap,
            UiPluginOp::Palette,
            UiPluginOp::PerfHud,
        ];
        for (i, &op) in ops.iter().enumerate() {
            assert_eq!(UiPluginOp::from_u32(op.as_u32()), Some(op));
            assert!(!op.as_str().is_empty());
            for (j, &other) in ops.iter().enumerate() {
                if i != j {
                    assert_ne!(op.fn_token(), other.fn_token());
                }
            }
        }
        assert_eq!(UiPluginOp::from_u32(0), None);
        assert_eq!(UiPluginOp::from_u32(1), None);
        assert_eq!(UiPluginOp::from_u32(6), None);
        assert_eq!(UiPluginOp::from_u32(999), None);
    }

    #[test]
    fn descriptor_validation_rejects_bad_fields_and_both_digest_halves() {
        let name = b"test-plugin";
        let valid = PluginDescriptor {
            magic: PLUGIN_ABI_MAGIC,
            abi_version: PLUGIN_ABI_VERSION,
            kind: PLUGIN_KIND_UI_CHROME,
            descriptor_size: PluginDescriptor::EXPECTED_SIZE,
            abi_digest: UI_CHROME_ABI_DIGEST,
            name_ptr: name.as_ptr(),
            name_len: name.len(),
        };
        assert!(
            validate_descriptor_fields(&valid, PLUGIN_KIND_UI_CHROME, UI_CHROME_ABI_DIGEST).is_ok()
        );

        let mut bad = valid;
        bad.magic = 0x1234_5678;
        assert!(
            validate_descriptor_fields(&bad, PLUGIN_KIND_UI_CHROME, UI_CHROME_ABI_DIGEST).is_err()
        );

        let mut bad = valid;
        bad.abi_version = 1;
        assert!(
            validate_descriptor_fields(&bad, PLUGIN_KIND_UI_CHROME, UI_CHROME_ABI_DIGEST).is_err()
        );

        let mut bad = valid;
        bad.descriptor_size += 4;
        assert!(
            validate_descriptor_fields(&bad, PLUGIN_KIND_UI_CHROME, UI_CHROME_ABI_DIGEST).is_err()
        );

        let mut bad = valid;
        bad.abi_digest.lo ^= 1;
        assert!(
            validate_descriptor_fields(&bad, PLUGIN_KIND_UI_CHROME, UI_CHROME_ABI_DIGEST).is_err()
        );

        let mut bad = valid;
        bad.abi_digest.hi ^= 1;
        assert!(
            validate_descriptor_fields(&bad, PLUGIN_KIND_UI_CHROME, UI_CHROME_ABI_DIGEST).is_err()
        );

        let mut bad = valid;
        bad.name_ptr = core::ptr::null();
        assert!(
            validate_descriptor_fields(&bad, PLUGIN_KIND_UI_CHROME, UI_CHROME_ABI_DIGEST).is_err()
        );
    }
}
