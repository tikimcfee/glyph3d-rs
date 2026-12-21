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
        None => {
            #[cfg(test)]
            if op == TEST_PANIC_OP {
                panic!("deliberate test panic inside glyph-ui-live");
            }
            return Err((RC_BAD_OP, format!("unknown UI plugin op {op}")));
        }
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
/// Never spawns threads and never retains `in_ptr`, `out_ctx` or `err_ctx` past return. Every
/// step, including input validation and error formatting, runs inside one
/// `catch_unwind(AssertUnwindSafe(..))`, so no Rust panic crosses `extern "C"`.
///
/// # Safety
///
/// `in_ptr` must be valid for reads of `in_len` bytes whenever `in_len > 0` (a null `in_ptr`
/// with a non-zero `in_len` is detected and rejected with [`RC_DECODE_ERR`]). `out_cb` and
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
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        if in_len > MAX_PLUGIN_INPUT_BYTES {
            let msg =
                format!("plugin input length {in_len} exceeds limit {MAX_PLUGIN_INPUT_BYTES}");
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
        match dispatch_ui_op(op, input) {
            Ok(bytes) => {
                if write_to_host_cb(out_ctx, out_cb, &bytes) {
                    RC_OK
                } else {
                    let _ =
                        write_to_host_cb(err_ctx, err_cb, b"host output callback rejected buffer");
                    RC_WRITE_ERR
                }
            }
            Err((code, msg)) => {
                let _ = write_to_host_cb(err_ctx, err_cb, msg.as_bytes());
                code
            }
        }
    }));
    match outcome {
        Ok(rc) => rc,
        Err(_) => {
            // Host sink is `extern "C"` (guaranteed panic-free by host contract); write static
            // error bytes and return RC_PANIC without unwinding across FFI.
            let _ = write_to_host_cb(err_ctx, err_cb, b"panic caught inside glyph-ui-live");
            RC_PANIC
        }
    }
}

#[cfg(test)]
const TEST_PANIC_OP: u32 = 0xFFFF_FFFE;

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_plugin_abi::{validate_descriptor_fields, UiPluginOp, OP_UI_PALETTE};
    use glyph_ui::{
        MinimapModel, MinimapWindow, MinimapWorkspace, PaletteModel, PerfHudModel, StatusBarModel,
        ThemeTokens, TitleBarModel, UiDrawList,
    };

    fn status_model() -> StatusBarModel {
        StatusBarModel {
            output_name: "out-1".into(),
            workspaces: vec![(1, "main".into(), true), (2, "logs".into(), false)],
            focused_title: "shell — editor".into(),
            projection_label: "ortho".into(),
            overview: false,
            window_count: 3,
            notice: Some(("reloaded".into(), [0.2, 0.8, 0.3, 1.0])),
        }
    }

    fn title_model() -> TitleBarModel {
        TitleBarModel {
            window_id: 7,
            title: "build".into(),
            app_id: "term".into(),
            focused: true,
            urgent: false,
            tabs: vec![(7, "build".into(), true), (8, "test".into(), false)],
            status_badge: Some(("2".into(), [0.9, 0.4, 0.1, 1.0])),
            leading_inset: 0.0,
        }
    }

    fn minimap_model() -> MinimapModel {
        MinimapModel {
            workspaces: vec![MinimapWorkspace {
                workspace_id: 1,
                name: "main".into(),
                active: true,
                view_offset: 0.0,
                view_width: 1600.0,
                windows: vec![MinimapWindow {
                    window_id: 7,
                    rect: [0.0, 0.0, 800.0, 600.0],
                    focused: true,
                    urgent: false,
                }],
            }],
        }
    }

    fn palette_model() -> PaletteModel {
        PaletteModel {
            query: "re".into(),
            entries: vec![
                glyph_ui::PaletteEntry::Item {
                    index: 0,
                    label: "reload".into(),
                    category: "Apps & Stage".into(),
                    shortcut: "Reload plugin".into(),
                },
                glyph_ui::PaletteEntry::Item {
                    index: 1,
                    label: "reset".into(),
                    category: "Apps & Stage".into(),
                    shortcut: "Reset to built-in".into(),
                },
            ],
            selected: 1,
            filtered_count: 2,
            total_count: 2,
            show_category_tags: true,
            ..PaletteModel::default()
        }
    }

    fn perf_model() -> PerfHudModel {
        PerfHudModel {
            fps: 120.0,
            frame_max_ms: 9.5,
            wake_hz: 60.0,
            phase_ms: vec![("layout".into(), 0.4), ("encode".into(), 1.1)],
            gpu_passes_ms: vec![("cells".into(), 0.7)],
            rss_mib: 210.0,
            window_count: 3,
            notices: vec![("plugin gen 2".into(), [0.5, 0.5, 1.0, 1.0])],
            ..PerfHudModel::default()
        }
    }

    /// Every op's canned input bytes paired with the built-in `glyph-ui` result.
    fn cases() -> Vec<(UiPluginOp, Vec<u8>, UiDrawList)> {
        let theme = ThemeTokens::default();
        vec![
            (
                UiPluginOp::StatusBar,
                serde_json::to_vec(&StatusBarInput {
                    model: status_model(),
                    width: 1600.0,
                    theme: theme.clone(),
                })
                .unwrap(),
                glyph_ui::build_status_bar(&status_model(), 1600.0, &theme),
            ),
            (
                UiPluginOp::TitleBar,
                serde_json::to_vec(&TitleBarInput {
                    model: title_model(),
                    width: 800.0,
                    theme: theme.clone(),
                })
                .unwrap(),
                glyph_ui::build_title_bar(&title_model(), 800.0, &theme),
            ),
            (
                UiPluginOp::Minimap,
                serde_json::to_vec(&MinimapInput {
                    model: minimap_model(),
                    size: (240.0, 120.0),
                    theme: theme.clone(),
                })
                .unwrap(),
                glyph_ui::build_minimap(&minimap_model(), (240.0, 120.0), &theme),
            ),
            (
                UiPluginOp::Palette,
                serde_json::to_vec(&PaletteInput {
                    model: palette_model(),
                    size: (600.0, 400.0),
                    theme: theme.clone(),
                })
                .unwrap(),
                glyph_ui::build_palette(&palette_model(), (600.0, 400.0), &theme),
            ),
            (
                UiPluginOp::PerfHud,
                serde_json::to_vec(&PerfHudInput {
                    model: perf_model(),
                    output_size: (1600.0, 1000.0),
                    theme: theme.clone(),
                })
                .unwrap(),
                glyph_ui::build_perf_hud(&perf_model(), (1600.0, 1000.0), &theme),
            ),
            (
                UiPluginOp::WindowFrame,
                serde_json::to_vec(&WindowFrameInput {
                    width: 800.0,
                    height: 600.0,
                    focused: true,
                    urgent: true,
                    theme: theme.clone(),
                })
                .unwrap(),
                glyph_ui::build_window_frame(800.0, 600.0, true, true, &theme),
            ),
        ]
    }

    #[derive(Default)]
    struct Sink {
        bytes: Vec<u8>,
        calls: usize,
    }

    extern "C" fn sink_accept(ctx: *mut c_void, ptr: *const u8, len: usize) -> i32 {
        // SAFETY: tests pass `&mut Sink` as `ctx`, live for the whole call.
        let sink = unsafe { &mut *ctx.cast::<Sink>() };
        sink.calls += 1;
        // SAFETY: the plugin passes a readable `ptr[..len]` (dangling-but-aligned when
        // `len == 0`, which `from_raw_parts` permits).
        let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
        sink.bytes.extend_from_slice(bytes);
        RC_OK
    }

    extern "C" fn sink_reject(ctx: *mut c_void, _ptr: *const u8, _len: usize) -> i32 {
        // SAFETY: tests pass `&mut Sink` as `ctx`.
        let sink = unsafe { &mut *ctx.cast::<Sink>() };
        sink.calls += 1;
        7
    }

    /// Call the exported C entrypoint exactly as a host would.
    fn call(op: u32, ptr: *const u8, len: usize, out_cb: HostWriteFn) -> (i32, Sink, String) {
        let mut out = Sink::default();
        let mut err = Sink::default();
        // SAFETY: `ptr[..len]` is valid whenever the test claims so; null/oversized cases are
        // rejected before any read.
        let rc = unsafe {
            glyph_plugin_invoke(
                op,
                ptr,
                len,
                (&mut out as *mut Sink).cast(),
                out_cb,
                (&mut err as *mut Sink).cast(),
                sink_accept,
            )
        };
        (rc, out, String::from_utf8(err.bytes).unwrap())
    }

    #[test]
    fn dispatch_matches_builtin_for_all_six_ops() {
        let cases = cases();
        assert_eq!(cases.len(), 6);
        for (op, input, expected) in cases {
            assert!(
                !expected.rects.is_empty(),
                "{} builtin drew nothing",
                op.as_str()
            );
            let bytes = dispatch_ui_op(op.as_u32(), &input).unwrap();
            let got: UiDrawList = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(got, expected, "{} differs from glyph-ui", op.as_str());
            glyph_ui::validate_draw_list(&got).unwrap();
        }
    }

    #[test]
    fn dispatch_rejects_unknown_op_and_bad_json() {
        assert_eq!(dispatch_ui_op(0, b"{}").unwrap_err().0, RC_BAD_OP);
        assert_eq!(dispatch_ui_op(99, b"{}").unwrap_err().0, RC_BAD_OP);
        for op in 1..=6 {
            assert_eq!(
                dispatch_ui_op(op, b"{not json").unwrap_err().0,
                RC_DECODE_ERR
            );
            assert_eq!(dispatch_ui_op(op, b"").unwrap_err().0, RC_DECODE_ERR);
        }
    }

    #[test]
    fn exported_descriptor_validates() {
        let desc = glyph_plugin_descriptor();
        validate_descriptor_fields(&desc, PLUGIN_KIND_UI_CHROME, UI_CHROME_SCHEMA_HASH).unwrap();
        // SAFETY: the descriptor points at the `'static` `PLUGIN_NAME` bytes.
        let name = unsafe { core::slice::from_raw_parts(desc.name_ptr, desc.name_len) };
        assert_eq!(name, b"glyph-ui-live");
    }

    #[test]
    fn c_abi_roundtrip_matches_builtin_for_all_six_ops() {
        for (op, input, expected) in cases() {
            let (rc, out, err) = call(op.as_u32(), input.as_ptr(), input.len(), sink_accept);
            assert_eq!(rc, RC_OK, "{}: {err}", op.as_str());
            assert!(err.is_empty());
            assert_eq!(out.calls, 1);
            let got: UiDrawList = serde_json::from_slice(&out.bytes).unwrap();
            assert_eq!(got, expected, "{}", op.as_str());
        }
    }

    #[test]
    fn c_abi_unknown_op_is_bad_op() {
        let (rc, out, err) = call(42, b"{}".as_ptr(), 2, sink_accept);
        assert_eq!(rc, RC_BAD_OP);
        assert_eq!(out.calls, 0);
        assert!(err.contains("unknown UI plugin op 42"), "{err}");
    }

    #[test]
    fn c_abi_bad_json_is_decode_err() {
        let bad = b"{\"model\": 5}";
        let (rc, out, err) = call(OP_UI_PALETTE, bad.as_ptr(), bad.len(), sink_accept);
        assert_eq!(rc, RC_DECODE_ERR);
        assert_eq!(out.calls, 0);
        assert!(err.starts_with("palette decode"), "{err}");
    }

    #[test]
    fn c_abi_oversized_input_is_decode_err() {
        let big = vec![b' '; MAX_PLUGIN_INPUT_BYTES + 1];
        let (rc, out, err) = call(OP_UI_PALETTE, big.as_ptr(), big.len(), sink_accept);
        assert_eq!(rc, RC_DECODE_ERR);
        assert_eq!(out.calls, 0);
        assert!(err.contains("exceeds limit"), "{err}");
    }

    #[test]
    fn c_abi_null_pointer_with_len_is_decode_err() {
        let (rc, out, err) = call(OP_UI_PALETTE, core::ptr::null(), 16, sink_accept);
        assert_eq!(rc, RC_DECODE_ERR);
        assert_eq!(out.calls, 0);
        assert!(err.contains("null input pointer"), "{err}");
        // A null pointer with zero length is an empty (and so undecodable) input, not a fault.
        let (rc, _, err) = call(OP_UI_PALETTE, core::ptr::null(), 0, sink_accept);
        assert_eq!(rc, RC_DECODE_ERR);
        assert!(err.starts_with("palette decode"), "{err}");
    }

    #[test]
    fn c_abi_rejecting_out_cb_is_write_err() {
        let (op, input, _) = cases().remove(0);
        let (rc, out, err) = call(op.as_u32(), input.as_ptr(), input.len(), sink_reject);
        assert_eq!(rc, RC_WRITE_ERR);
        assert_eq!(out.calls, 1);
        assert!(err.contains("rejected"), "{err}");
    }

    #[test]
    fn c_abi_catches_panic_and_returns_rc_panic() {
        let (rc, out, err) = call(
            TEST_PANIC_OP,
            core::ptr::NonNull::<u8>::dangling().as_ptr(),
            0,
            sink_accept,
        );
        assert_eq!(rc, RC_PANIC);
        assert_eq!(out.calls, 0);
        assert!(err.contains("panic caught"), "{err}");
    }
}
