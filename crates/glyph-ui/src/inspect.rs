//! Deterministic headless UI replay tape and harness.
//!
//! Adapted from `anomalyco/blood` (`pkg/ui/inspect/tape.blood`, MIT License — see `NOTICE`): lets any pure
//! `glyph-ui` surface model be driven frame-by-frame across a serializable [`UiTape`] of resize,
//! pointer, scroll, keyboard, and timer events while running [`audit_draw_list`] on every emitted
//! [`UiDrawList`] without opening an OS window or GPU device.

use serde::{Deserialize, Serialize};

use crate::audit::{audit_draw_list, AuditConfig, AuditWarning};
use crate::draw::UiDrawList;

/// Pointer button identifier for [`UiEvent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerButton {
    Left,
    Right,
    Middle,
}

/// One deterministic headless input or timing step recorded on a [`UiTape`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiEvent {
    Resize {
        width: f32,
        height: f32,
    },
    PointerMove {
        x: f32,
        y: f32,
    },
    PointerDown {
        x: f32,
        y: f32,
        button: PointerButton,
    },
    PointerUp {
        x: f32,
        y: f32,
        button: PointerButton,
    },
    Scroll {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    Text {
        text: String,
    },
    Key {
        key: String,
        mods: u8,
    },
    Tick {
        dt_secs: f32,
    },
}

/// Serializable, replayable sequence of [`UiEvent`] steps for deterministic UI testing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiTape {
    pub events: Vec<UiEvent>,
}

impl UiTape {
    #[must_use]
    pub const fn new() -> Self {
        Self { events: Vec::new() }
    }

    pub fn push(&mut self, event: UiEvent) -> &mut Self {
        self.events.push(event);
        self
    }

    pub fn resize(&mut self, width: f32, height: f32) -> &mut Self {
        self.push(UiEvent::Resize { width, height })
    }

    pub fn move_to(&mut self, x: f32, y: f32) -> &mut Self {
        self.push(UiEvent::PointerMove { x, y })
    }

    /// Record a left-button press followed by a matching release at `(x, y)`.
    pub fn click(&mut self, x: f32, y: f32) -> &mut Self {
        self.push(UiEvent::PointerDown {
            x,
            y,
            button: PointerButton::Left,
        })
        .push(UiEvent::PointerUp {
            x,
            y,
            button: PointerButton::Left,
        })
    }

    pub fn scroll(&mut self, x: f32, y: f32, dx: f32, dy: f32) -> &mut Self {
        self.push(UiEvent::Scroll { x, y, dx, dy })
    }

    pub fn type_text(&mut self, text: impl Into<String>) -> &mut Self {
        self.push(UiEvent::Text { text: text.into() })
    }

    pub fn key(&mut self, key: impl Into<String>, mods: u8) -> &mut Self {
        self.push(UiEvent::Key {
            key: key.into(),
            mods,
        })
    }

    pub fn tick(&mut self, dt_secs: f32) -> &mut Self {
        self.push(UiEvent::Tick { dt_secs })
    }
}

/// Summary of one stepped frame produced by [`UiHarness`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameReport {
    pub step: usize,
    pub size: (f32, f32),
    pub rects: usize,
    pub texts: usize,
    pub hit_boxes: usize,
    pub clips: usize,
    pub top_hit: Option<String>,
    pub warnings: Vec<AuditWarning>,
}

/// Headless driver stepping a UI state machine over a [`UiTape`] and auditing every emitted
/// [`UiDrawList`].
pub struct UiHarness<S> {
    pub state: S,
    pub audit_config: AuditConfig,
    pub reports: Vec<FrameReport>,
    pub last_draw_list: Option<UiDrawList>,
    pointer: (f32, f32),
}

impl<S> UiHarness<S> {
    /// Construct a new headless harness around initial state `state`.
    #[must_use]
    pub fn new(state: S, audit_config: AuditConfig) -> Self {
        Self {
            state,
            audit_config,
            reports: Vec::new(),
            last_draw_list: None,
            pointer: (0.0, 0.0),
        }
    }

    /// Step a single [`UiEvent`] through `step_fn`, audit the returned [`UiDrawList`], and record
    /// a [`FrameReport`].
    pub fn step_event<F>(&mut self, event: &UiEvent, mut step_fn: F) -> &FrameReport
    where
        F: FnMut(&mut S, &UiEvent, Option<&UiDrawList>) -> UiDrawList,
    {
        match *event {
            UiEvent::PointerMove { x, y }
            | UiEvent::PointerDown { x, y, .. }
            | UiEvent::PointerUp { x, y, .. }
            | UiEvent::Scroll { x, y, .. } => {
                self.pointer = (x, y);
            }
            UiEvent::Resize { .. }
            | UiEvent::Text { .. }
            | UiEvent::Key { .. }
            | UiEvent::Tick { .. } => {}
        }

        let dl = step_fn(&mut self.state, event, self.last_draw_list.as_ref());
        let mut warnings = Vec::new();
        audit_draw_list(&dl, &self.audit_config, &mut warnings);
        let top_hit = dl
            .hit_test(self.pointer.0, self.pointer.1)
            .map(str::to_owned);
        let report = FrameReport {
            step: self.reports.len(),
            size: dl.size,
            rects: dl.rects.len(),
            texts: dl.texts.len(),
            hit_boxes: dl.hit_boxes.len(),
            clips: dl.clips.len(),
            top_hit,
            warnings,
        };
        self.last_draw_list = Some(dl);
        self.reports.push(report);
        self.reports.last().expect("just pushed")
    }

    /// Replay every event on `tape` in order through `step_fn`.
    pub fn replay<F>(&mut self, tape: &UiTape, mut step_fn: F)
    where
        F: FnMut(&mut S, &UiEvent, Option<&UiDrawList>) -> UiDrawList,
    {
        for ev in &tape.events {
            self.step_event(ev, &mut step_fn);
        }
    }

    /// Total number of [`AuditWarning`]s collected across all replayed frames.
    #[must_use]
    pub fn total_warnings(&self) -> usize {
        self.reports.iter().map(|r| r.warnings.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::{build_palette, PaletteEntry, PaletteModel};
    use crate::scroll::ScrollState;
    use crate::text_input::TextInputState;
    use crate::theme::ThemeTokens;

    #[test]
    fn tape_replays_palette_interaction_deterministically_with_zero_warnings() {
        // Place click directly inside the first visible palette item row (top-anchored card at
        // ~14.5% of 800 = 116 px, header ~48 px -> first item row around y = 180..205 px).
        let mut tape = UiTape::new();
        tape.resize(1280.0, 800.0)
            .type_text("term")
            .scroll(640.0, 220.0, 0.0, 2.0)
            .tick(1.0 / 60.0)
            .tick(1.0 / 60.0)
            .click(640.0, 185.0);

        // Tape round-trips cleanly through JSON for reproducible failure artifacts.
        let json = serde_json::to_string(&tape).expect("serialize tape");
        let parsed: UiTape = serde_json::from_str(&json).expect("deserialize tape");
        assert_eq!(parsed, tape);

        #[derive(Default)]
        struct PaletteState {
            vp: (f32, f32),
            input: TextInputState,
            scroll: ScrollState,
            clicks: usize,
        }

        let run_once = || {
            let mut h = UiHarness::new(PaletteState::default(), AuditConfig::default());
            let theme = ThemeTokens::dark();
            h.replay(&parsed, |st, ev, prev_dl| {
                match ev {
                    UiEvent::Resize { width, height } => st.vp = (*width, *height),
                    UiEvent::Text { text } => {
                        let _ = st.input.insert_str(text);
                    }
                    UiEvent::Scroll { dy, .. } => {
                        st.scroll.on_pixel_delta(*dy * 24.0);
                    }
                    UiEvent::Tick { dt_secs } => {
                        st.scroll.step(*dt_secs);
                    }
                    UiEvent::PointerDown { x, y, .. }
                        if prev_dl.and_then(|d| d.hit_test(*x, *y)).is_some() =>
                    {
                        st.clicks += 1;
                    }
                    _ => {}
                }
                let entries: Vec<PaletteEntry> = (0..12)
                    .map(|i| PaletteEntry::Item {
                        index: i,
                        label: format!("Terminal command {i}"),
                        shortcut: "Mod+T".to_owned(),
                        category: "Terminals".to_owned(),
                        glyph: String::new(),
                    })
                    .collect();
                st.scroll.set_bounds(12.0 * 32.0, 200.0);
                let model = PaletteModel {
                    query: st.input.as_str().to_owned(),
                    query_cursor: Some(st.input.cursor_chars()),
                    entries,
                    selected: 0,
                    scroll_px: st.scroll.offset_px(),
                    ..PaletteModel::default()
                };
                build_palette(&model, st.vp, &theme)
            });
            (h.reports, h.state.clicks, h.state.input.as_str().to_owned())
        };

        let (r1, c1, q1) = run_once();
        let (r2, c2, q2) = run_once();
        assert_eq!(r1, r2, "replay must be bit-for-bit deterministic");
        assert!(
            c1 >= 1,
            "expected click to hit a live palette row; clicks={c1}"
        );
        assert_eq!(c1, c2);
        assert_eq!(q1, "term");
        assert_eq!(q1, q2);
        assert!(
            r1.iter().all(|r| r.warnings.is_empty()),
            "expected zero audit warnings across palette replay: {r1:?}"
        );
    }
}
