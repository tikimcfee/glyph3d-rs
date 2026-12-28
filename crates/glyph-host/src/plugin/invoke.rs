//! Plugin ABI invocation, draw-list validation, canned smoke checks, and lazy built-in fallback.

use glyph_plugin_abi::{ByteSlicePlugin, UiPluginOp};
use glyph_ui::{
    validate_draw_list, MinimapInputRef, MinimapModel, MinimapWindow, MinimapWorkspace,
    PerfHudInputRef, PerfHudModel, ThemeTokens, TitleBarInputRef, TitleBarModel, UiDrawList,
};

use super::types::MAX_CHROME_OUTPUT_BYTES;

/// Lazily evaluates the compiled-in `glyph-ui` builder at most once so fallback checks and
/// rollback retries never compute the built-in draw list twice.
pub(super) struct LazyBuiltinFallback<F> {
    builder: Option<F>,
    cached: Option<UiDrawList>,
}

impl<F: FnOnce() -> UiDrawList> LazyBuiltinFallback<F> {
    pub(super) fn new(builder: F) -> Self {
        Self {
            builder: Some(builder),
            cached: None,
        }
    }

    fn get_or_build(&mut self) -> &UiDrawList {
        let builder = &mut self.builder;
        self.cached
            .get_or_insert_with(|| builder.take().expect("builtin called at most once")())
    }

    /// True when the built-in draw list itself exceeds draw-list validation or output size caps.
    pub(super) fn exceeds_caps(&mut self) -> bool {
        let fallback = self.get_or_build();
        validate_draw_list(fallback).is_err()
            || serde_json::to_vec(fallback).is_ok_and(|b| b.len() > MAX_CHROME_OUTPUT_BYTES)
    }

    pub(super) fn into_draw_list(mut self) -> UiDrawList {
        if let Some(fb) = self.cached.take() {
            fb
        } else {
            self.builder.take().expect("builtin available")()
        }
    }
}

/// Invoke `op`, decode the returned `UiDrawList`, and validate it.
pub(super) fn call_plugin(
    backend: &dyn ByteSlicePlugin,
    op: UiPluginOp,
    input: &[u8],
) -> Result<UiDrawList, String> {
    let bytes = backend
        .invoke(op.as_u32(), input)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_CHROME_OUTPUT_BYTES {
        return Err(format!(
            "{} output length {} exceeds cap {MAX_CHROME_OUTPUT_BYTES}",
            op.as_str(),
            bytes.len()
        ));
    }
    let dl: UiDrawList = serde_json::from_slice(&bytes)
        .map_err(|e| format!("{} output is not a UiDrawList: {e}", op.as_str()))?;
    validate_draw_list(&dl).map_err(|e| format!("{} output rejected: {e}", op.as_str()))?;
    Ok(dl)
}

/// Run the three canned smoke invocations a candidate must pass before it is installed.
pub(super) fn smoke_test(backend: &dyn ByteSlicePlugin) -> Result<(), String> {
    let theme = ThemeTokens::default();
    let title = TitleBarModel {
        window_id: 1,
        title: "smoke tab".into(),
        app_id: "smoke".into(),
        focused: true,
        urgent: false,
        tabs: vec![(1, "smoke tab".into(), true), (2, "other".into(), false)],
        status_badge: Some(("3".into(), [0.9, 0.5, 0.1, 1.0])),
        leading_inset: 0.0,
        ..TitleBarModel::default()
    };
    let minimap = MinimapModel {
        workspaces: vec![MinimapWorkspace {
            workspace_id: 1,
            name: "smoke".into(),
            active: true,
            view_offset: 0.0,
            view_width: 1280.0,
            view_height: 800.0,
            grid_row: 0,
            grid_col: 0,
            windows: vec![MinimapWindow {
                window_id: 1,
                rect: [0.0, 0.0, 640.0, 480.0],
                focused: true,
                urgent: false,
                floating: false,
            }],
        }],
        hovered_workspace: None,
    };
    let perf = PerfHudModel {
        fps: 60.0,
        frame_max_ms: 16.0,
        wake_hz: 60.0,
        phase_ms: vec![("layout".into(), 0.5)],
        gpu_passes_ms: vec![("cells".into(), 1.0)],
        rss_mib: 128.0,
        window_count: 2,
        ..PerfHudModel::default()
    };
    let cases: [(UiPluginOp, serde_json::Result<Vec<u8>>); 3] = [
        (
            UiPluginOp::TitleBar,
            serde_json::to_vec(&TitleBarInputRef {
                model: &title,
                width: 640.0,
                theme: &theme,
            }),
        ),
        (
            UiPluginOp::Minimap,
            serde_json::to_vec(&MinimapInputRef {
                model: &minimap,
                size: (240.0, 96.0),
                theme: &theme,
            }),
        ),
        (
            UiPluginOp::PerfHud,
            serde_json::to_vec(&PerfHudInputRef {
                model: &perf,
                output_size: (1280.0, 800.0),
                theme: &theme,
            }),
        ),
    ];
    for (op, input) in cases {
        let input = input.map_err(|e| format!("encoding smoke {} input: {e}", op.as_str()))?;
        let dl = call_plugin(backend, op, &input).map_err(|e| format!("smoke {e}"))?;
        if dl.size.0 > 0.0 && dl.size.1 > 0.0 && dl.rects.is_empty() {
            return Err(format!(
                "smoke {} drew no rects on a {}x{} canvas",
                op.as_str(),
                dl.size.0,
                dl.size.1
            ));
        }
    }
    Ok(())
}
