//! Opt-in dev-only hot-reloadable `cdylib` wrapping `glyph-ui` chrome builders behind the
//! zero-shared-ABI [`glyph_plugin_abi`] callback-writer contract.
//!
//! This crate intentionally sits outside `glyph3d-native`'s dependency graph so default builds
//! stay unaffected while `cargo build --profile hotreload -p glyph-ui-live` produces a compact
//! `.so`/`.dylib` in sub-second incremental turnaround.

use core::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};

use glyph_plugin_abi::{
    write_to_host_cb, HostWriteFn, PluginDescriptor, MAX_PLUGIN_INPUT_BYTES, PLUGIN_ABI_MAGIC,
    PLUGIN_ABI_VERSION, PLUGIN_KIND_UI_CHROME, RC_BAD_OP, RC_DECODE_ERR, RC_OK, RC_PANIC,
    RC_WRITE_ERR, UI_CHROME_SCHEMA_HASH,
};
use glyph_ui::plugin_wire::{
    MinimapInput, PaletteInput, PerfHudInput, StatusBarInput, TitleBarInput, WindowFrameInput,
};

const PLUGIN_NAME: &[u8] = b"glyph-ui-live";

/// Pure Rust dispatch helper invoked by [`glyph_plugin_invoke`] and unit tests.
pub fn dispatch_ui_op(op: u32, input: &[u8]) -> Result<Vec<u8>, (i32, String)> {
    let dl = match glyph_plugin_abi::UiPluginOp::from_u32(op) {
        Some(glyph_plugin_abi::UiPluginOp::StatusBar) => {
            let req: StatusBarInput = serde_json::from_slice(input)
                .map_err(|e| (RC_DECODE_ERR, format!("status_bar decode: {e}")))?;
            glyph_ui::build_status_bar(&req.model, req.width, &req.theme)
        }
        Some(glyph_plugin_abi::UiPluginOp::TitleBar) => {
            let req: TitleBarInput = serde_json::from_slice(input)
                .map_err(|e| (RC_DECODE_ERR, format!("title_bar decode: {e}")))?;
            glyph_ui::build_title_bar(&req.model, req.width, &req.theme)
        }
        Some(glyph_plugin_abi::UiPluginOp::Minimap) => {
            let req: MinimapInput = serde_json::from_slice(input)
                .map_err(|e| (RC_DECODE_ERR, format!("minimap decode: {e}")))?;
            glyph_ui::build_minimap(&req.model, req.size, &req.theme)
        }
        Some(glyph_plugin_abi::UiPluginOp::Palette) => {
            let req: PaletteInput = serde_json::from_slice(input)
                .map_err(|e| (RC_DECODE_ERR, format!("palette decode: {e}")))?;
            glyph_ui::build_palette(&req.model, req.size, &req.theme)
        }
        Some(glyph_plugin_abi::UiPluginOp::PerfHud) => {
            let req: PerfHudInput = serde_json::from_slice(input)
                .map_err(|e| (RC_DECODE_ERR, format!("perf_hud decode: {e}")))?;
            glyph_ui::build_perf_hud(&req.model, req.output_size, &req.theme)
        }
        Some(glyph_plugin_abi::UiPluginOp::WindowFrame) => {
            let req: WindowFrameInput = serde_json::from_slice(input)
                .map_err(|e| (RC_DECODE_ERR, format!("window_frame decode: {e}")))?;
            glyph_ui::build_window_frame(req.width, req.height, req.focused, req.urgent, &req.theme)
        }
        None => return Err((RC_BAD_OP, format!("unknown UI plugin op {op}"))),
    };
    serde_json::to_vec(&dl).map_err(|e| {
        (
            glyph_plugin_abi::RC_PLUGIN_ERR,
            format!("encode UiDrawList: {e}"),
        )
    })
}

/// Exported C-ABI descriptor queried by the Stage host immediately after `dlopen`.
#[no_mangle]
pub extern "C" fn glyph_plugin_descriptor() -> PluginDescriptor {
    PluginDescriptor {
        magic: PLUGIN_ABI_MAGIC,
        abi_version: PLUGIN_ABI_VERSION,
        kind: PLUGIN_KIND_UI_CHROME,
        _reserved: 0,
        schema_hash: UI_CHROME_SCHEMA_HASH,
        name_ptr: PLUGIN_NAME.as_ptr(),
        name_len: PLUGIN_NAME.len(),
    }
}

/// Exported C-ABI invocation entrypoint. Catches all panics and writes output/errors strictly
/// through the host-provided [`HostWriteFn`] sinks.
///
/// # Safety
///
/// `in_ptr` must be valid for reads of `in_len` bytes whenever `in_len > 0`. `out_cb` and
/// `err_cb` must be valid host callbacks accepting their paired opaque context pointers.
#[no_mangle]
pub unsafe extern "C" fn glyph_plugin_invoke(
    op: u32,
    in_ptr: *const u8,
    in_len: usize,
    out_ctx: *mut c_void,
    out_cb: HostWriteFn,
    err_ctx: *mut c_void,
    err_cb: HostWriteFn,
) -> i32 {
    if in_len > MAX_PLUGIN_INPUT_BYTES {
        let msg = format!("plugin input length {in_len} exceeds limit {MAX_PLUGIN_INPUT_BYTES}");
        let _ = write_to_host_cb(err_ctx, err_cb, msg.as_bytes());
        return RC_DECODE_ERR;
    }
    if in_len > 0 && in_ptr.is_null() {
        let _ = write_to_host_cb(err_ctx, err_cb, b"null input pointer with non-zero length");
        return RC_DECODE_ERR;
    }
    let input = if in_len == 0 {
        &[][..]
    } else {
        // SAFETY: Caller guarantees `in_ptr` is valid for reads of `in_len` bytes for the
        // duration of this call; non-null and length bounds were checked above.
        unsafe { core::slice::from_raw_parts(in_ptr, in_len) }
    };

    let outcome = catch_unwind(AssertUnwindSafe(|| dispatch_ui_op(op, input)));
    match outcome {
        Ok(Ok(bytes)) => {
            if write_to_host_cb(out_ctx, out_cb, &bytes) {
                RC_OK
            } else {
                let _ = write_to_host_cb(err_ctx, err_cb, b"host output callback rejected buffer");
                RC_WRITE_ERR
            }
        }
        Ok(Err((code, msg))) => {
            let _ = write_to_host_cb(err_ctx, err_cb, msg.as_bytes());
            code
        }
        Err(_) => {
            let _ = write_to_host_cb(err_ctx, err_cb, b"panic caught inside glyph-ui-live");
            RC_PANIC
        }
    }
}
