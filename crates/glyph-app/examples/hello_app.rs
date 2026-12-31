//! Canonical standalone starter template for `glyph-app` + `glyph_ui::kit`.
//!
//! Demonstrates `HostCliArgs`, `GlyphApp`, `RowCursor`, `ConfirmButton`, `TextInput`, draggable
//! `Slider` (with `Shift` fine-adjust and double-click reset), bottom-anchored `ScrollBox`,
//! `SettingsModal` (`,`), headless `--capture`, and `AppTestHarness` testing.

use clap::Parser;
use glyph_app::{
    DragEvent, DragPhase, GlyphApp, HostCliArgs, HostCtx, KeyMods, KeyOutcome, ScrollInput,
};
use glyph_ui::kit::{
    apply_ime_commit, apply_text_edit, build_settings_modal, parse_settings_hit,
    slider_norm_from_x, translate_text_edit_key, z, BuiltFrame, ButtonTone, Canvas, ConfirmOutcome,
    ConfirmState, FocusManager, FrameCtx, KeyInput, LogicalKey, NamedKey, RowCursor, ScrollMetrics,
    SemanticColors, SettingsModalView, ShortcutEntry, ThemePatch, ThemePreference,
};
use glyph_ui::layout::{find_rect, solve_layout, Align, Edges, Flow, LayoutNode, Size, Walk};
use glyph_ui::{Color, ScrollAnchor, ScrollState, TextInputState};

const DEFAULT_GAIN: f32 = 0.65;
const SHORTCUTS: &[ShortcutEntry] = &[
    ShortcutEntry {
        key: ",",
        desc: "Toggle Settings",
    },
    ShortcutEntry {
        key: "Shift+Drag",
        desc: "Fine-adjust slider",
    },
    ShortcutEntry {
        key: "2xClick",
        desc: "Reset slider",
    },
    ShortcutEntry {
        key: "Ctrl+Q",
        desc: "Quit",
    },
];

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    host: HostCliArgs,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Filter,
}

#[derive(Default)]
struct Layout {
    slider_rect: [f32; 4],
    log_scroll: ScrollMetrics,
}

struct HelloApp {
    focus: FocusManager<Field>,
    filter: TextInputState,
    confirm_clear: ConfirmState<()>,
    gain: f32,
    slider_rect: [f32; 4],
    dragging_gain: bool,
    log_scroll: ScrollState,
    logs: Vec<String>,
    settings_open: bool,
}

impl HelloApp {
    fn new() -> Self {
        let logs = (1..=40)
            .map(|i| format!("event #{i:02} · compositor frame ready (0 Hz idle)"))
            .collect();
        Self {
            focus: FocusManager::default(),
            filter: TextInputState::new(),
            confirm_clear: ConfirmState::default(),
            gain: DEFAULT_GAIN,
            slider_rect: [0.0; 4],
            dragging_gain: false,
            log_scroll: ScrollState::new_anchored(ScrollAnchor::Bottom),
            logs,
            settings_open: false,
        }
    }
}

impl GlyphApp for HelloApp {
    type Event = ();
    type Layout = Layout;

    fn title(&self) -> &str {
        "Hello Glyph App"
    }
    fn app_id(&self) -> &str {
        "hello-app"
    }
    fn default_size(&self) -> (u32, u32) {
        (1040, 680)
    }
    fn default_theme_preference(&self) -> ThemePreference {
        ThemePreference::FollowWithPatch {
            patch: ThemePatch::accent(Color::rgb_hex(0x34d399, 1.0)),
        }
    }

    fn is_text_input_focused(&self) -> bool {
        !self.settings_open && self.focus.is_focused()
    }
    fn is_animating(&self) -> bool {
        self.log_scroll.is_animating()
    }
    fn step_animations(&mut self, dt: f32) -> bool {
        self.log_scroll.step(dt)
    }
    fn sync_layout(&mut self, l: &Layout) {
        self.slider_rect = l.slider_rect;
        l.log_scroll.sync(&mut self.log_scroll);
    }
    fn on_background_click(&mut self, _: &mut HostCtx<()>) -> bool {
        self.confirm_clear.clear() | self.focus.blur().is_some()
    }
    fn on_ime_commit(&mut self, t: String, _: &mut HostCtx<()>) -> bool {
        apply_ime_commit(&mut self.filter, &t)
    }

    fn on_click(&mut self, id: &str, _: bool, is_double: bool, host: &mut HostCtx<()>) -> bool {
        if let Some(act) = parse_settings_hit(id) {
            host.handle_settings_action(act, &mut self.settings_open);
            return true;
        }
        self.focus
            .route_click(Some(id), |h| (h == "input:filter").then_some(Field::Filter));
        if id == "btn:settings" {
            self.focus.blur();
            self.settings_open = true;
        } else if id == "slider:gain" && is_double {
            self.gain = DEFAULT_GAIN;
            self.logs
                .push(format!("gain reset -> {:.0}%", self.gain * 100.0));
        } else if matches!(
            self.confirm_clear.handle_hit(id, "btn:clear", ()),
            ConfirmOutcome::Confirmed(())
        ) {
            self.logs.clear();
        }
        true
    }

    fn on_drag(&mut self, drag: &DragEvent, _: &mut HostCtx<()>) -> bool {
        if drag.hit_id != "slider:gain" {
            return false;
        }
        self.dragging_gain = drag.phase != DragPhase::End;
        if drag.phase != DragPhase::End {
            if drag.mods.shift {
                let track_w = (self.slider_rect[2] - 16.0).max(60.0);
                self.gain = (self.gain + drag.delta.0 / (track_w * 5.0)).clamp(0.0, 1.0);
            } else {
                self.gain = slider_norm_from_x(self.slider_rect, drag.pos.0);
            }
        } else {
            self.logs
                .push(format!("gain adjusted -> {:.0}%", self.gain * 100.0));
        }
        true
    }

    fn on_key(&mut self, key: &KeyInput, _: &mut HostCtx<()>) -> KeyOutcome {
        if self.is_text_input_focused() {
            if key.logical_key == LogicalKey::Named(NamedKey::Escape) {
                self.focus.blur();
                return KeyOutcome::Handled;
            }
            return if translate_text_edit_key(key)
                .is_some_and(|a| apply_text_edit(&mut self.filter, a))
            {
                KeyOutcome::Handled
            } else {
                KeyOutcome::Ignored
            };
        }
        match &key.logical_key {
            LogicalKey::Named(NamedKey::Escape) if self.settings_open => {
                self.settings_open = false;
                KeyOutcome::Handled
            }
            LogicalKey::Character(c) if c == "," => {
                self.focus.blur();
                self.settings_open = !self.settings_open;
                KeyOutcome::Handled
            }
            _ => KeyOutcome::Ignored,
        }
    }

    fn on_scroll(
        &mut self,
        pos: (f32, f32),
        _: Option<&str>,
        _: KeyMods,
        l: Option<&Layout>,
        d: ScrollInput,
        _: &mut HostCtx<()>,
    ) -> bool {
        if self.settings_open || l.is_none_or(|x| !x.log_scroll.contains(pos.0, pos.1)) {
            return false;
        }
        d.apply_to(&mut self.log_scroll)
    }

    fn build_frame(&self, ctx: &FrameCtx<'_>) -> BuiltFrame<Layout> {
        let mut c = Canvas::from_ctx(ctx);
        let sem = SemanticColors::from_theme(ctx.theme);
        c.flat(
            [0.0, 0.0, ctx.viewport.0, ctx.viewport.1],
            Color(ctx.clear_color),
            0.0,
            z::BG,
        );

        let root = LayoutNode::new("root")
            .with_flow(Flow::Column)
            .with_align(Align::Stretch)
            .with_padding(Edges::all(12.0))
            .with_gap(8.0)
            .with_walk(Walk::fixed(ctx.viewport.0, ctx.viewport.1))
            .with_children(vec![
                LayoutNode::new("hdr").with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fixed(46.0),
                    ..Walk::default()
                }),
                LayoutNode::new("ctrl").with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fixed(58.0),
                    ..Walk::default()
                }),
                LayoutNode::new("body").with_walk(Walk::fill()),
            ]);
        let solved = solve_layout(&root, ctx.viewport);
        let mut layout = Layout::default();

        if let Some(r) = find_rect(&solved, "hdr") {
            let mut row = RowCursor::new(c.card(r, None, None), 10.0);
            if let Some(b) = row.take_right(80.0, 28.0, 6.0) {
                c.button(
                    b,
                    Some("btn:settings"),
                    "Settings",
                    ButtonTone::Subtle,
                    false,
                );
            }
            c.confirm_button(
                &mut row,
                "btn:clear",
                "Clear",
                "Confirm Clear",
                self.confirm_clear.is_pending(&()),
                6.0,
            );
            if let Some(inp) = row.take_remaining(28.0) {
                c.text_input(
                    inp,
                    "input:filter",
                    &self.filter,
                    "Filter logs…",
                    self.focus.is(&Field::Filter),
                );
            }
        }

        let q = self.filter.as_str().to_lowercase();
        let vis: Vec<&str> = self
            .logs
            .iter()
            .map(String::as_str)
            .filter(|l| q.is_empty() || l.to_lowercase().contains(&q))
            .collect();

        if let Some(r) = find_rect(&solved, "ctrl") {
            let mut row = RowCursor::new(c.card(r, None, Some(ctx.theme.accent)), 10.0);
            let badge = format!("{} events", vis.len());
            if let Some(br) = row.take_right(96.0, 24.0, 10.0) {
                c.status_badge(br, &badge, sem.success, true);
            }
            if let Some(sr) = row.take_remaining(42.0) {
                let val = format!("{:.0}% · Shift=fine · 2xClick=reset", self.gain * 100.0);
                if let Some(drawn) = c.slider(
                    sr,
                    "slider:gain",
                    "Output Gain",
                    self.gain,
                    &val,
                    self.dragging_gain,
                ) {
                    layout.slider_rect = drawn;
                }
            }
        }

        if let Some(r) = find_rect(&solved, "body") {
            let inner = c.card(r, Some("ACTIVITY LOG"), None);
            layout.log_scroll = c.scroll_box(
                inner,
                vis.len() as f32 * 20.0 + 8.0,
                &self.log_scroll,
                |c, sv| {
                    for (i, line) in vis.iter().enumerate() {
                        let y = sv.y_origin + 4.0 + i as f32 * 20.0;
                        if sv.is_visible(y, 20.0) {
                            c.text(
                                [sv.content_rect[0] + 10.0, y],
                                line,
                                ctx.theme.text_primary,
                                c.small_px,
                                sv.content_rect[2] - 20.0,
                                z::CONTENT,
                            );
                        }
                    }
                },
            );
        }

        let modal = self.settings_open.then(|| {
            build_settings_modal(
                &SettingsModalView::from_ctx("Hello App", ctx, &[], SHORTCUTS),
                ctx.theme,
                ctx.viewport,
            )
        });
        BuiltFrame {
            main: c.finish(),
            modal,
            layout,
        }
    }
}

fn main() -> anyhow::Result<()> {
    glyph_app::run(HelloApp::new(), &Cli::parse().host)
}

#[cfg(test)]
mod tests {
    use glyph_app::AppTestHarness;
    use glyph_ui::{SurfaceButton, SurfaceEvent, UiTape};

    use super::*;

    #[test]
    fn hello_app_passes_strict_and_contrast_across_all_12_themes() {
        let mut h = AppTestHarness::new(HelloApp::new(), (960.0, 640.0)).with_contrast_audit();
        let mut tape = UiTape::new();
        tape.resize(960.0, 640.0)
            .scroll(300.0, 320.0, 0.0, -8.0)
            .scroll(300.0, 320.0, 0.0, 12.0)
            .key(",", 0)
            .key("Escape", 0);
        h.replay(&tape);
        let _ = h.settle(240, 1.0 / 60.0);
        assert!(
            h.app().log_scroll.is_at_bottom(),
            "scrolling down must return to newest line"
        );
        h.assert_idle();

        h.sweep_all_themes(&[(720.0, 500.0), (960.0, 640.0), (1160.0, 800.0)]);
        h.assert_clean();
    }

    #[test]
    fn slider_supports_drag_shift_fine_adjust_and_double_click_reset() {
        let mut h = AppTestHarness::new(HelloApp::new(), (960.0, 640.0)).with_contrast_audit();
        let sr = h.surface().last_layout().unwrap().slider_rect;
        let initial = h.app().gain;
        let cx = sr[0] + 8.0 + (sr[2] - 16.0) * initial;
        let cy = sr[1] + sr[3] * 0.5;

        // Coarse drag right.
        let _ = h.deliver(SurfaceEvent::PointerButton {
            button: SurfaceButton::Left,
            pressed: true,
            x: cx,
            y: cy,
            hit_id: Some("slider:gain".into()),
            click_count: 1,
            frame_seq: 1,
            mods: KeyMods::default(),
        });
        let _ = h.deliver(SurfaceEvent::PointerMove {
            x: cx + 80.0,
            y: cy,
            hit_id: Some("slider:gain".into()),
            frame_seq: 2,
            mods: KeyMods::default(),
        });
        let after_coarse = h.app().gain;
        assert!(
            after_coarse > initial,
            "coarse drag right should increase gain"
        );

        // Shift fine drag right changes by ~0.2x compared to coarse drag for same travel.
        let _ = h.deliver(SurfaceEvent::PointerMove {
            x: cx + 160.0,
            y: cy,
            hit_id: Some("slider:gain".into()),
            frame_seq: 3,
            mods: KeyMods {
                shift: true,
                ..KeyMods::default()
            },
        });
        let fine_delta = h.app().gain - after_coarse;
        let coarse_delta = after_coarse - initial;
        assert!(fine_delta > 0.0 && fine_delta < coarse_delta * 0.5);

        let _ = h.deliver(SurfaceEvent::PointerButton {
            button: SurfaceButton::Left,
            pressed: false,
            x: cx + 160.0,
            y: cy,
            hit_id: Some("slider:gain".into()),
            click_count: 0,
            frame_seq: 4,
            mods: KeyMods::default(),
        });

        // Double-click resets back to DEFAULT_GAIN.
        let _ = h.deliver(SurfaceEvent::PointerButton {
            button: SurfaceButton::Left,
            pressed: true,
            x: cx,
            y: cy,
            hit_id: Some("slider:gain".into()),
            click_count: 2,
            frame_seq: 5,
            mods: KeyMods::default(),
        });
        assert!((h.app().gain - DEFAULT_GAIN).abs() < 1e-5);
        h.assert_clean();
    }
}
