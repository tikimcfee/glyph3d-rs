//! Synthetic input over the ControlPort: what a hand does to Stage's window, as JSON.
//!
//! [`InputEvent`] is one pointer move, button, wheel, key or committed text. Stage feeds it to
//! the entry its window events arrive at, so it takes the route a real event takes; nothing is
//! called "by action". A pointer event names where it goes as a point (`x`, `y`, logical pixels
//! of the output, top-left origin) or as the `id` of an element of
//! [`ControlCommand::ListElements`](crate::ControlCommand::ListElements), which Stage resolves
//! against the newest element table when it runs the event; with neither, the pointer stays
//! where it is.
//!
//! The `kind` tags and field names of `pointer_move`, `pointer_down`, `pointer_up`, `scroll`,
//! `text` and `key` are those of `glyph_ui::inspect::UiEvent`, so a `UiTape` event of those
//! kinds is a valid [`InputEvent`] as it is serialized (`glyph-port` does not depend on
//! `glyph-ui`; `glyph-host` holds the test).
//!
//! Stage refuses every [`InputEvent`] unless it was started with
//! `--stage-allow-input-injection`: a synthetic key reaches the focused terminal as a typed one
//! does.

use serde::{Deserialize, Serialize};

/// The start flag that lets a Stage take [`InputEvent`]s.
pub const INPUT_INJECTION_FLAG: &str = "--stage-allow-input-injection";

/// Longest text one [`InputEvent::Text`] may commit, in bytes.
pub const MAX_INPUT_TEXT_BYTES: usize = 64 * 1024;

/// Most presses one [`InputEvent::Click`] may make.
pub const MAX_INPUT_CLICK_COUNT: u8 = 3;

/// `Shift` in [`InputEvent::Key`]'s `mods`.
pub const INPUT_MOD_SHIFT: u8 = 1;
/// `Ctrl` in [`InputEvent::Key`]'s `mods`.
pub const INPUT_MOD_CTRL: u8 = 2;
/// `Alt` in [`InputEvent::Key`]'s `mods`.
pub const INPUT_MOD_ALT: u8 = 4;
/// `Super` in [`InputEvent::Key`]'s `mods`.
pub const INPUT_MOD_SUPER: u8 = 8;

/// A pointer button.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputButton {
    #[default]
    Left,
    Right,
    Middle,
}

impl InputButton {
    /// Parse `left`, `right` or `middle`, ignoring case.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "middle" => Ok(Self::Middle),
            _ => Err(format!(
                "invalid button '{raw}' (expected left|right|middle)"
            )),
        }
    }
}

/// What a wheel delta counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollUnit {
    /// Wheel notches.
    #[default]
    Lines,
    /// Logical pixels, as a touchpad reports them.
    Pixels,
}

/// Which half of a key stroke [`InputEvent::Key`] makes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyAction {
    /// Press and release: modifiers down, the key down and up, modifiers up.
    #[default]
    Tap,
    /// Modifiers down and the key down, all left held.
    Press,
    /// The key up and the modifiers up.
    Release,
}

const fn one() -> u8 {
    1
}

const fn is_one(n: &u8) -> bool {
    *n == 1
}

const fn is_zero(n: &u8) -> bool {
    *n == 0
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// One synthetic input event. A field an event does not have is an error, not a field
/// ignored: `{"kind":"click","idd":"x"}` must not click wherever the pointer happens to be.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum InputEvent {
    /// Move the pointer to a point or onto an element.
    PointerMove {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Press a button, after moving the pointer when a place is given.
    PointerDown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "is_default")]
        button: InputButton,
    },
    /// Release a button, after moving the pointer when a place is given.
    PointerUp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "is_default")]
        button: InputButton,
    },
    /// Move, then press and release `count` times.
    Click {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "is_default")]
        button: InputButton,
        #[serde(default = "one", skip_serializing_if = "is_one")]
        count: u8,
    },
    /// Turn the wheel by (`dx`, `dy`) with winit's signs: a positive `dy` is the wheel turned
    /// away from the hand, which moves content toward its start.
    Scroll {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        dx: f32,
        dy: f32,
        #[serde(default, skip_serializing_if = "is_default")]
        unit: ScrollUnit,
    },
    /// A key stroke. `key` is a chord as stage.json writes keybindings (`"K"`, `"Down"`,
    /// `"Escape"`, `"Ctrl+Shift+P"`), with `Mod` for the Stage's own WM modifier, or modifiers
    /// alone (`"Shift"`) to hold them over other events. `mods` adds modifiers as bits
    /// ([`INPUT_MOD_SHIFT`], [`INPUT_MOD_CTRL`], [`INPUT_MOD_ALT`], [`INPUT_MOD_SUPER`]).
    Key {
        key: String,
        #[serde(default, skip_serializing_if = "is_zero")]
        mods: u8,
        #[serde(default, skip_serializing_if = "is_default")]
        action: KeyAction,
    },
    /// Text committed whole, as an input method commits it.
    Text { text: String },
}

/// Where a pointer event goes.
#[derive(Clone, Debug, PartialEq)]
pub enum InputAt<'a> {
    /// Where the pointer already is.
    Pointer,
    /// A point of the output, in logical pixels.
    Point { x: f32, y: f32 },
    /// The element with this id in Stage's element table.
    Element { id: &'a str },
}

impl InputEvent {
    /// Move the pointer to (`x`, `y`).
    #[must_use]
    pub const fn move_to(x: f32, y: f32) -> Self {
        Self::PointerMove {
            x: Some(x),
            y: Some(y),
            id: None,
        }
    }

    /// Move the pointer onto the element `id`.
    #[must_use]
    pub fn move_to_id(id: impl Into<String>) -> Self {
        Self::PointerMove {
            x: None,
            y: None,
            id: Some(id.into()),
        }
    }

    /// A left click on the element `id`.
    #[must_use]
    pub fn click_id(id: impl Into<String>) -> Self {
        Self::Click {
            x: None,
            y: None,
            id: Some(id.into()),
            button: InputButton::Left,
            count: 1,
        }
    }

    /// A left click at (`x`, `y`).
    #[must_use]
    pub const fn click_at(x: f32, y: f32) -> Self {
        Self::Click {
            x: Some(x),
            y: Some(y),
            id: None,
            button: InputButton::Left,
            count: 1,
        }
    }

    /// Press and release the chord `key`.
    #[must_use]
    pub fn key(key: impl Into<String>) -> Self {
        Self::Key {
            key: key.into(),
            mods: 0,
            action: KeyAction::Tap,
        }
    }

    /// Commit `text`.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// The `kind` tag this event serializes with.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::PointerMove { .. } => "pointer_move",
            Self::PointerDown { .. } => "pointer_down",
            Self::PointerUp { .. } => "pointer_up",
            Self::Click { .. } => "click",
            Self::Scroll { .. } => "scroll",
            Self::Key { .. } => "key",
            Self::Text { .. } => "text",
        }
    }

    /// Where a pointer event goes; `None` for a key or text. An event that names both a point
    /// and an element, half a point, or a point that is not finite is refused, and so is a
    /// `pointer_move` that names no place.
    pub fn at(&self) -> Result<Option<InputAt<'_>>, String> {
        let (x, y, id) = match self {
            Self::PointerMove { x, y, id }
            | Self::PointerDown { x, y, id, .. }
            | Self::PointerUp { x, y, id, .. }
            | Self::Click { x, y, id, .. }
            | Self::Scroll { x, y, id, .. } => (*x, *y, id.as_deref()),
            Self::Key { .. } | Self::Text { .. } => return Ok(None),
        };
        let kind = self.kind();
        let at = match (x, y, id) {
            (None, None, None) => InputAt::Pointer,
            (Some(x), Some(y), None) => {
                if !x.is_finite() || !y.is_finite() {
                    return Err(format!("{kind}: x and y must be finite"));
                }
                InputAt::Point { x, y }
            }
            (None, None, Some(id)) => {
                if id.trim().is_empty() {
                    return Err(format!("{kind}: id must not be empty"));
                }
                InputAt::Element { id }
            }
            (Some(_), Some(_), Some(_)) => {
                return Err(format!("{kind}: give a point (x, y) or an id, not both"));
            }
            _ => return Err(format!("{kind}: x and y go together")),
        };
        if matches!(self, Self::PointerMove { .. }) && at == InputAt::Pointer {
            return Err("pointer_move: give a point (x, y) or an id".to_owned());
        }
        Ok(Some(at))
    }

    /// Whether the event is one Stage can run: [`Self::at`], and the limits on what it carries.
    pub fn validate(&self) -> Result<(), String> {
        self.at()?;
        match self {
            Self::Click { count, .. } if *count == 0 || *count > MAX_INPUT_CLICK_COUNT => Err(
                format!("click: count must be 1 to {MAX_INPUT_CLICK_COUNT} (got {count})"),
            ),
            Self::Scroll { dx, dy, .. } if !dx.is_finite() || !dy.is_finite() => {
                Err("scroll: dx and dy must be finite".to_owned())
            }
            Self::Key { key, .. } if key.trim().is_empty() => {
                Err("key: the chord must not be empty".to_owned())
            }
            Self::Key { mods, .. }
                if mods & !(INPUT_MOD_SHIFT | INPUT_MOD_CTRL | INPUT_MOD_ALT | INPUT_MOD_SUPER)
                    != 0 =>
            {
                Err(format!("key: unknown bits in mods ({mods})"))
            }
            Self::Text { text } if text.is_empty() => {
                Err("text: the text must not be empty".to_owned())
            }
            Self::Text { text } if text.len() > MAX_INPUT_TEXT_BYTES => Err(format!(
                "text: {} bytes is over the limit of {MAX_INPUT_TEXT_BYTES}",
                text.len()
            )),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(event: &InputEvent) -> String {
        serde_json::to_string(event).expect("serialize")
    }

    fn parse(raw: &str) -> InputEvent {
        serde_json::from_str(raw).expect("deserialize")
    }

    #[test]
    fn every_event_round_trips_and_defaults_stay_off_the_wire() {
        let cases = [
            (
                InputEvent::move_to(10.0, 20.5),
                r#"{"kind":"pointer_move","x":10.0,"y":20.5}"#,
            ),
            (
                InputEvent::move_to_id("dock:toggle_settings"),
                r#"{"kind":"pointer_move","id":"dock:toggle_settings"}"#,
            ),
            (
                InputEvent::PointerDown {
                    x: None,
                    y: None,
                    id: None,
                    button: InputButton::Right,
                },
                r#"{"kind":"pointer_down","button":"right"}"#,
            ),
            (
                InputEvent::PointerUp {
                    x: None,
                    y: None,
                    id: None,
                    button: InputButton::Left,
                },
                r#"{"kind":"pointer_up"}"#,
            ),
            (
                InputEvent::click_id("dock:spawn_agent"),
                r#"{"kind":"click","id":"dock:spawn_agent"}"#,
            ),
            (
                InputEvent::Click {
                    x: Some(4.0),
                    y: Some(8.0),
                    id: None,
                    button: InputButton::Middle,
                    count: 2,
                },
                r#"{"kind":"click","x":4.0,"y":8.0,"button":"middle","count":2}"#,
            ),
            (
                InputEvent::Scroll {
                    x: None,
                    y: None,
                    id: Some("palette:scroll_area".to_owned()),
                    dx: 0.0,
                    dy: -3.0,
                    unit: ScrollUnit::Lines,
                },
                r#"{"kind":"scroll","id":"palette:scroll_area","dx":0.0,"dy":-3.0}"#,
            ),
            (
                InputEvent::Scroll {
                    x: Some(1.0),
                    y: Some(2.0),
                    id: None,
                    dx: 0.0,
                    dy: 40.0,
                    unit: ScrollUnit::Pixels,
                },
                r#"{"kind":"scroll","x":1.0,"y":2.0,"dx":0.0,"dy":40.0,"unit":"pixels"}"#,
            ),
            (InputEvent::key("Mod+K"), r#"{"kind":"key","key":"Mod+K"}"#),
            (
                InputEvent::Key {
                    key: "P".to_owned(),
                    mods: INPUT_MOD_CTRL | INPUT_MOD_SHIFT,
                    action: KeyAction::Press,
                },
                r#"{"kind":"key","key":"P","mods":3,"action":"press"}"#,
            ),
            (
                InputEvent::text("spawn"),
                r#"{"kind":"text","text":"spawn"}"#,
            ),
        ];
        for (event, want) in cases {
            assert_eq!(json(&event), want);
            assert_eq!(parse(want), event);
            assert_eq!(event.validate(), Ok(()), "{want}");
            assert!(want.contains(&format!(r#""kind":"{}""#, event.kind())));
        }
    }

    #[test]
    fn a_pointer_event_goes_to_a_point_an_element_or_stays() {
        assert_eq!(
            InputEvent::move_to(1.0, 2.0).at(),
            Ok(Some(InputAt::Point { x: 1.0, y: 2.0 }))
        );
        assert_eq!(
            InputEvent::click_id("a:b").at(),
            Ok(Some(InputAt::Element { id: "a:b" }))
        );
        assert_eq!(
            parse(r#"{"kind":"pointer_down"}"#).at(),
            Ok(Some(InputAt::Pointer))
        );
        assert_eq!(InputEvent::key("A").at(), Ok(None));
        assert_eq!(InputEvent::text("a").at(), Ok(None));
    }

    #[test]
    fn events_stage_cannot_run_are_refused_with_the_reason() {
        let bad = [
            (r#"{"kind":"pointer_move"}"#, "give a point"),
            (r#"{"kind":"pointer_move","x":1.0}"#, "go together"),
            (r#"{"kind":"click","y":1.0}"#, "go together"),
            (r#"{"kind":"click","x":1.0,"y":2.0,"id":"a"}"#, "not both"),
            (r#"{"kind":"click","id":" "}"#, "must not be empty"),
            (r#"{"kind":"click","count":0}"#, "count must be"),
            (r#"{"kind":"click","count":4}"#, "count must be"),
            (r#"{"kind":"key","key":""}"#, "must not be empty"),
            (r#"{"kind":"key","key":"A","mods":16}"#, "unknown bits"),
            (r#"{"kind":"text","text":""}"#, "must not be empty"),
        ];
        for (raw, why) in bad {
            let err = parse(raw).validate().expect_err(raw);
            assert!(err.contains(why), "{raw}: {err}");
        }
        let not_finite = InputEvent::Scroll {
            x: None,
            y: None,
            id: None,
            dx: f32::NAN,
            dy: 0.0,
            unit: ScrollUnit::Lines,
        };
        assert!(not_finite.validate().unwrap_err().contains("finite"));
        assert!(InputEvent::move_to(f32::INFINITY, 0.0)
            .validate()
            .unwrap_err()
            .contains("finite"));
        let long = InputEvent::text("x".repeat(MAX_INPUT_TEXT_BYTES + 1));
        assert!(long.validate().unwrap_err().contains("over the limit"));
        assert_eq!(
            InputEvent::text("x".repeat(MAX_INPUT_TEXT_BYTES)).validate(),
            Ok(())
        );
    }

    #[test]
    fn an_unknown_kind_or_a_missing_field_does_not_parse() {
        for raw in [
            r#"{"kind":"tick","dt_secs":0.1}"#,
            r#"{"kind":"scroll","dx":1.0}"#,
            r#"{"kind":"key"}"#,
            r#"{"kind":"click","button":"side"}"#,
            r#"{"x":1.0,"y":2.0}"#,
        ] {
            assert!(serde_json::from_str::<InputEvent>(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn a_field_an_event_does_not_have_is_refused() {
        for raw in [
            // A misspelt `id` would otherwise click where the pointer is.
            r#"{"kind":"click","idd":"dock:toggle_settings"}"#,
            r#"{"kind":"pointer_move","x":1.0,"y":2.0,"z":3.0}"#,
            r#"{"kind":"pointer_down","buton":"right"}"#,
            r#"{"kind":"scroll","dx":0.0,"dy":1.0,"lines":true}"#,
            r#"{"kind":"key","key":"A","repeat":true}"#,
            r#"{"kind":"text","text":"a","id":"palette:query"}"#,
            // A field of another kind is unknown to this one.
            r#"{"kind":"pointer_move","x":1.0,"y":2.0,"button":"left"}"#,
            r#"{"kind":"key","key":"A","x":1.0}"#,
        ] {
            let err = serde_json::from_str::<InputEvent>(raw).expect_err(raw);
            assert!(err.to_string().contains("unknown field"), "{raw}: {err}");
        }
    }

    #[test]
    fn buttons_parse_by_name() {
        assert_eq!(InputButton::parse("Left"), Ok(InputButton::Left));
        assert_eq!(InputButton::parse(" right "), Ok(InputButton::Right));
        assert_eq!(InputButton::parse("middle"), Ok(InputButton::Middle));
        assert!(InputButton::parse("side").is_err());
    }
}
