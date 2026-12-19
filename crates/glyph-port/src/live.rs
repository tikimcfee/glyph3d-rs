//! The `live` command family of the ControlPort: guest modules of a Stage that runs as a Relax
//! live session.
//!
//! A guest is one plain safe `.rs` file written against `glyph-live-api`. Stage loads it as a
//! sandboxed run-time module, calls the hooks it exports, and answers each command with a
//! verdict. This file holds the commands only. The verdicts on the wire are what the host's
//! runtime types serialize to, so each type has one definition, in the crate that produces it.
//!
//! Running and kept are two independent facts about a guest. [`LiveCommand::Load`] and
//! [`LiveCommand::Unload`] change what runs; [`LiveCommand::Keep`] and [`LiveCommand::Drop`]
//! change what the next boot reads from the live directory.
//!
//! [`LiveCommand::Patch`] and [`LiveCommand::Revert`] are the other door: they change Stage's
//! own source in the running process, with the file left alone unless the patch is kept.

use serde::{Deserialize, Serialize};

/// Largest guest source text one command carries (`960 KiB`): the inline-shader bound, which
/// leaves room for the JSON envelope under the 1 MiB request line cap.
pub const MAX_LIVE_SOURCE_BYTES: usize = 960 * 1024;

/// Longest guest name, in bytes.
pub const MAX_LIVE_NAME_BYTES: usize = 32;

/// Longest source path a patch names, in bytes.
pub const MAX_LIVE_PATH_BYTES: usize = 1024;

/// Longest payload a `call` or `send` hands a guest, in bytes.
pub const MAX_LIVE_CALL_BYTES: usize = 4096;

/// Longest IPC topic a `send` carries, in bytes.
pub const MAX_LIVE_TOPIC_BYTES: usize = 64;

/// Canonical hook names recognized by [`validate_live_hook`].
pub const VALID_LIVE_HOOKS: &[&str] = &[
    "event",
    "on_event",
    "tick",
    "on_tick",
    "command",
    "cmd",
    "on_command",
    "arrange",
    "world",
    "hud",
];

/// One `live` command (`ControlCommand::Live`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verb", rename_all = "snake_case")]
pub enum LiveCommand {
    /// Load `name` from `source`, or replace it when it is loaded. With `keep`, a successful
    /// load also writes the source to the live directory.
    Load {
        name: String,
        source: String,
        #[serde(default)]
        keep: bool,
    },
    /// Feed the whole text so far (not a delta). Each complete top-level item applies on its
    /// own; `done` says this is the final text.
    Stream {
        name: String,
        text: String,
        #[serde(default)]
        done: bool,
    },
    /// Take `name` out of the running Stage. Its kept file, if any, stays.
    Unload { name: String },
    /// Write the running generation's source of `name` to the live directory.
    Keep { name: String },
    /// Remove `name` from the live directory. A loaded guest keeps running until it is
    /// unloaded or Stage restarts.
    Drop { name: String },
    /// What is loaded, what is kept, and the last tree-patch verdicts.
    List,
    /// Give the running Stage a new text for one of its own source files. `path` is relative
    /// to the source tree. The file is not touched unless `keep`: then a text that lands is
    /// also written to it.
    Patch {
        path: String,
        text: String,
        #[serde(default)]
        keep: bool,
    },
    /// Put a source file's own text back into the running Stage, undoing every patch of it
    /// that was not kept.
    Revert { path: String },
    /// Hand `payload` to the `on_command` (or fallback `on_event`) hook of guest `name`.
    /// The guest's reply text comes back, and the effects it asks for are reconciled immediately.
    Call {
        name: String,
        #[serde(default)]
        payload: String,
    },
    /// Resume a suspended resident program, or unmute one hook on it (preserving `Inst` state).
    Enable {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hook: Option<String>,
    },
    /// Suspend a resident program, or mute one hook on it (preserving `Inst` state, with
    /// immediate 0-frame teardown of withdrawn outputs).
    Disable {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hook: Option<String>,
    },
    /// One-shot sandboxed Rust REPL evaluation over `Host<LiveCtx>`: compiles and runs once,
    /// reconciles any emitted `LiveEffect`s immediately via Phase 2, and unloads cleanly.
    Eval { source: String },
    /// Inject a 0-frame in-memory IPC message (`EVENT_IPC`) to resident program `name` and run
    /// Phase 2 immediate reconciliation.
    Send {
        name: String,
        topic: String,
        #[serde(default)]
        payload: String,
    },
}

impl LiveCommand {
    /// The guest this command names; `None` for [`LiveCommand::List`], `Patch`, `Revert`, `Eval`.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Load { name, .. }
            | Self::Stream { name, .. }
            | Self::Unload { name }
            | Self::Keep { name }
            | Self::Drop { name }
            | Self::Call { name, .. }
            | Self::Enable { name, .. }
            | Self::Disable { name, .. }
            | Self::Send { name, .. } => Some(name),
            Self::List | Self::Patch { .. } | Self::Revert { .. } | Self::Eval { .. } => None,
        }
    }

    /// The hook name targeted by `Enable` or `Disable`, if any.
    #[must_use]
    pub fn hook(&self) -> Option<&str> {
        match self {
            Self::Enable { hook, .. } | Self::Disable { hook, .. } => hook.as_deref(),
            _ => None,
        }
    }

    /// The source file of Stage's own tree this command names, if any.
    #[must_use]
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::Patch { path, .. } | Self::Revert { path } => Some(path),
            Self::Load { .. }
            | Self::Stream { .. }
            | Self::Unload { .. }
            | Self::Keep { .. }
            | Self::Drop { .. }
            | Self::Call { .. }
            | Self::Enable { .. }
            | Self::Disable { .. }
            | Self::Eval { .. }
            | Self::Send { .. }
            | Self::List => None,
        }
    }

    /// The source text this command carries, if any.
    #[must_use]
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Load { source, .. } | Self::Eval { source } => Some(source),
            Self::Stream { text, .. } | Self::Patch { text, .. } => Some(text),
            Self::Unload { .. }
            | Self::Keep { .. }
            | Self::Drop { .. }
            | Self::List
            | Self::Call { .. }
            | Self::Enable { .. }
            | Self::Disable { .. }
            | Self::Send { .. }
            | Self::Revert { .. } => None,
        }
    }

    /// Whether the command only reads state, so its reply needs no redraw.
    #[must_use]
    pub const fn is_query(&self) -> bool {
        matches!(self, Self::List)
    }

    /// Check the command's name, hook, topic, and text bounds. Both ends of the socket call
    /// this: the CLI before it sends, the host before it acts.
    ///
    /// # Errors
    /// A sentence naming the bound the command breaks.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(name) = self.name() {
            validate_live_name(name)?;
        }
        if let Some(hook) = self.hook() {
            validate_live_hook(hook)?;
        }
        if let Some(path) = self.path() {
            validate_live_path(path)?;
        }
        if let Some(text) = self.text() {
            if text.len() > MAX_LIVE_SOURCE_BYTES {
                return Err(format!(
                    "live source is {} bytes; the limit is {MAX_LIVE_SOURCE_BYTES}",
                    text.len()
                ));
            }
        }
        match self {
            Self::Call { payload, .. } => {
                if payload.len() > MAX_LIVE_CALL_BYTES {
                    return Err(format!(
                        "call payload is {} bytes; the limit is {MAX_LIVE_CALL_BYTES}",
                        payload.len()
                    ));
                }
            }
            Self::Eval { source } => {
                if source.trim().is_empty() {
                    return Err("eval snippet must not be empty".to_owned());
                }
            }
            Self::Send { topic, payload, .. } => {
                validate_live_topic(topic)?;
                if payload.len() > MAX_LIVE_CALL_BYTES {
                    return Err(format!(
                        "send payload is {} bytes; the limit is {MAX_LIVE_CALL_BYTES}",
                        payload.len()
                    ));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Check a guest name: a lowercase ASCII letter, then lowercase letters, digits or `_`, at most
/// [`MAX_LIVE_NAME_BYTES`] bytes. The name becomes a crate name and a file name, so nothing
/// else is let through.
///
/// # Errors
/// A sentence naming the rule.
pub fn validate_live_name(name: &str) -> Result<(), String> {
    let rule = "a live name is a lowercase letter followed by lowercase letters, digits or '_'";
    let mut bytes = name.bytes();
    match bytes.next() {
        None => return Err(format!("empty live name ({rule})")),
        Some(first) if !first.is_ascii_lowercase() => {
            return Err(format!("invalid live name '{}' ({rule})", shown(name)));
        }
        Some(_) => {}
    }
    if !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
        return Err(format!("invalid live name '{}' ({rule})", shown(name)));
    }
    if name.len() > MAX_LIVE_NAME_BYTES {
        return Err(format!(
            "live name '{}' is longer than {MAX_LIVE_NAME_BYTES} bytes",
            shown(name)
        ));
    }
    Ok(())
}

/// Check the shape of a patch's source path: not empty, at most [`MAX_LIVE_PATH_BYTES`] bytes,
/// no control characters. Whether it names a source file of the running Stage is the host's
/// to say, against its own tree.
///
/// # Errors
/// A sentence naming the rule.
pub fn validate_live_path(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("empty source path".to_owned());
    }
    if path.len() > MAX_LIVE_PATH_BYTES {
        return Err(format!(
            "source path is longer than {MAX_LIVE_PATH_BYTES} bytes"
        ));
    }
    if path.chars().any(char::is_control) {
        return Err(format!(
            "source path '{}' holds a control character",
            shown(path)
        ));
    }
    Ok(())
}

/// Check a hook name for `enable --hook` / `disable --hook` (matches `glyph_live_api::HookKind::parse`).
///
/// # Errors
/// A sentence naming the valid hook identifiers.
pub fn validate_live_hook(hook: &str) -> Result<(), String> {
    let trimmed = hook.trim();
    if VALID_LIVE_HOOKS.contains(&trimmed) {
        return Ok(());
    }
    Err(format!(
        "unknown live hook '{}' (expected event|on_event|tick|on_tick|command|cmd|on_command|arrange|world|hud)",
        shown(hook)
    ))
}

/// Check an IPC topic for `live send`: non-empty, at most [`MAX_LIVE_TOPIC_BYTES`] bytes, and
/// free of control characters.
///
/// # Errors
/// A sentence naming the rule.
pub fn validate_live_topic(topic: &str) -> Result<(), String> {
    if topic.trim().is_empty() {
        return Err("empty IPC topic".to_owned());
    }
    if topic.len() > MAX_LIVE_TOPIC_BYTES {
        return Err(format!(
            "IPC topic is {} bytes; the limit is {MAX_LIVE_TOPIC_BYTES}",
            topic.len()
        ));
    }
    if topic.chars().any(char::is_control) {
        return Err(format!(
            "IPC topic '{}' holds a control character",
            shown(topic)
        ));
    }
    Ok(())
}

/// `name` as an error may print it: bounded, with nothing a terminal would interpret.
fn shown(name: &str) -> String {
    name.chars()
        .take(48)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_request, encode_line, ControlCommand, ControlRequest};

    #[test]
    fn names_follow_the_rule() {
        for good in ["a", "clock", "arc_2", "a_", "z9_9", &"a".repeat(32)] {
            assert_eq!(validate_live_name(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "Clock",
            "2fast",
            "_x",
            "a-b",
            "a b",
            "a.rs",
            "../etc",
            "a/b",
            "é",
            "a\n",
            &"a".repeat(33),
        ] {
            assert!(validate_live_name(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn an_error_never_echoes_control_bytes() {
        let err = validate_live_name("a\u{1b}[2J").unwrap_err();
        assert!(!err.contains('\u{1b}'), "{err:?}");
    }

    #[test]
    fn a_load_is_this_json_on_the_socket() {
        let req = ControlRequest {
            id: 7,
            command: ControlCommand::Live {
                command: LiveCommand::Load {
                    name: "clock".to_owned(),
                    source: "pub fn hud() {}".to_owned(),
                    keep: false,
                },
            },
        };
        let line = encode_line(&req).expect("encode");
        assert_eq!(
            line.trim_end(),
            r#"{"id":7,"command":{"type":"live","command":{"verb":"load","name":"clock","source":"pub fn hud() {}","keep":false}}}"#
        );
        assert_eq!(decode_request(&line).expect("decode"), req);
    }

    #[test]
    fn optional_flags_default_to_false() {
        let line = r#"{"id":1,"command":{"type":"live","command":{"verb":"stream","name":"a","text":"x"}}}"#;
        let req = decode_request(line).expect("decode");
        assert_eq!(
            req.command,
            ControlCommand::Live {
                command: LiveCommand::Stream {
                    name: "a".to_owned(),
                    text: "x".to_owned(),
                    done: false,
                },
            }
        );
        let list = r#"{"id":2,"command":{"type":"live","command":{"verb":"list"}}}"#;
        assert_eq!(
            decode_request(list).expect("decode").command,
            ControlCommand::Live {
                command: LiveCommand::List
            }
        );
    }

    #[test]
    fn validate_checks_the_name_and_the_text_bound() {
        let ok = LiveCommand::Keep {
            name: "clock".to_owned(),
        };
        assert_eq!(ok.validate(), Ok(()));
        assert_eq!(LiveCommand::List.validate(), Ok(()));
        let bad_name = LiveCommand::Drop {
            name: "../x".to_owned(),
        };
        assert!(bad_name.validate().is_err());
        let at_limit = LiveCommand::Load {
            name: "big".to_owned(),
            source: "x".repeat(MAX_LIVE_SOURCE_BYTES),
            keep: true,
        };
        assert_eq!(at_limit.validate(), Ok(()));
        let over = LiveCommand::Stream {
            name: "big".to_owned(),
            text: "x".repeat(MAX_LIVE_SOURCE_BYTES + 1),
            done: true,
        };
        let err = over.validate().unwrap_err();
        assert!(err.contains("the limit is"), "{err}");
    }

    #[test]
    fn a_patch_names_a_path_not_a_guest() {
        let patch = LiveCommand::Patch {
            path: "crates/glyph-ui/src/theme.rs".to_owned(),
            text: "pub fn x() {}".to_owned(),
            keep: false,
        };
        assert_eq!(patch.name(), None);
        assert_eq!(patch.path(), Some("crates/glyph-ui/src/theme.rs"));
        assert_eq!(patch.text(), Some("pub fn x() {}"));
        assert_eq!(patch.validate(), Ok(()));
        let line = encode_line(&ControlRequest {
            id: 3,
            command: ControlCommand::Live { command: patch },
        })
        .expect("encode");
        assert_eq!(
            line.trim_end(),
            r#"{"id":3,"command":{"type":"live","command":{"verb":"patch","path":"crates/glyph-ui/src/theme.rs","text":"pub fn x() {}","keep":false}}}"#
        );
        let revert = LiveCommand::Revert {
            path: "crates/glyph-ui/src/theme.rs".to_owned(),
        };
        assert_eq!(revert.text(), None);
        assert_eq!(revert.validate(), Ok(()));
        for bad in ["", "   ", "a\nb.rs", &"p".repeat(MAX_LIVE_PATH_BYTES + 1)] {
            let cmd = LiveCommand::Revert {
                path: bad.to_owned(),
            };
            assert!(cmd.validate().is_err(), "{bad:?} was accepted");
        }
        let over = LiveCommand::Patch {
            path: "a.rs".to_owned(),
            text: "x".repeat(MAX_LIVE_SOURCE_BYTES + 1),
            keep: true,
        };
        assert!(over.validate().is_err());
    }

    #[test]
    fn a_call_names_a_guest_and_carries_a_bounded_payload() {
        let line = r#"{"id":4,"command":{"type":"live","command":{"verb":"call","name":"arc"}}}"#;
        let call = LiveCommand::Call {
            name: "arc".to_owned(),
            payload: String::new(),
        };
        assert_eq!(
            decode_request(line).expect("decode").command,
            ControlCommand::Live {
                command: call.clone()
            }
        );
        assert_eq!(call.name(), Some("arc"));
        assert_eq!(call.text(), None);
        assert_eq!(call.validate(), Ok(()));
        let at_limit = LiveCommand::Call {
            name: "arc".to_owned(),
            payload: "x".repeat(MAX_LIVE_CALL_BYTES),
        };
        assert_eq!(at_limit.validate(), Ok(()));
        let over = LiveCommand::Call {
            name: "arc".to_owned(),
            payload: "x".repeat(MAX_LIVE_CALL_BYTES + 1),
        };
        assert!(over.validate().is_err());
        let bad_name = LiveCommand::Call {
            name: "Arc".to_owned(),
            payload: String::new(),
        };
        assert!(bad_name.validate().is_err());
    }

    #[test]
    fn only_list_is_a_query() {
        assert!(LiveCommand::List.is_query());
        for cmd in [
            LiveCommand::Unload {
                name: "a".to_owned(),
            },
            LiveCommand::Enable {
                name: "a".to_owned(),
                hook: None,
            },
            LiveCommand::Disable {
                name: "a".to_owned(),
                hook: Some("hud".to_owned()),
            },
            LiveCommand::Eval {
                source: "live::reply(h, \"ok\");".to_owned(),
            },
            LiveCommand::Send {
                name: "a".to_owned(),
                topic: "ping".to_owned(),
                payload: String::new(),
            },
        ] {
            assert!(!cmd.is_query(), "{cmd:?} should not be a query");
        }
    }

    #[test]
    fn enable_and_disable_roundtrip_and_validate_hook() {
        let cases = [
            (
                LiveCommand::Enable {
                    name: "arc_stage".to_owned(),
                    hook: None,
                },
                r#"{"id":10,"command":{"type":"live","command":{"verb":"enable","name":"arc_stage"}}}"#,
            ),
            (
                LiveCommand::Enable {
                    name: "arc_stage".to_owned(),
                    hook: Some("arrange".to_owned()),
                },
                r#"{"id":10,"command":{"type":"live","command":{"verb":"enable","name":"arc_stage","hook":"arrange"}}}"#,
            ),
            (
                LiveCommand::Disable {
                    name: "arc_stage".to_owned(),
                    hook: None,
                },
                r#"{"id":10,"command":{"type":"live","command":{"verb":"disable","name":"arc_stage"}}}"#,
            ),
            (
                LiveCommand::Disable {
                    name: "arc_stage".to_owned(),
                    hook: Some("on_event".to_owned()),
                },
                r#"{"id":10,"command":{"type":"live","command":{"verb":"disable","name":"arc_stage","hook":"on_event"}}}"#,
            ),
        ];
        for (cmd, expected) in cases {
            assert_eq!(cmd.validate(), Ok(()));
            let req = ControlRequest {
                id: 10,
                command: ControlCommand::Live {
                    command: cmd.clone(),
                },
            };
            let line = encode_line(&req).expect("encode");
            assert_eq!(line.trim_end(), expected);
            assert_eq!(decode_request(&line).expect("decode"), req);
        }

        for good in VALID_LIVE_HOOKS {
            assert_eq!(validate_live_hook(good), Ok(()), "{good}");
        }
        for bad in ["", "   ", "HUD", "render", "on_hud", "world\u{1b}[0m"] {
            let err = validate_live_hook(bad).unwrap_err();
            assert!(!err.contains('\u{1b}'), "{err:?}");
        }
        assert!(LiveCommand::Disable {
            name: "BadName".to_owned(),
            hook: None,
        }
        .validate()
        .is_err());
        assert!(LiveCommand::Enable {
            name: "arc".to_owned(),
            hook: Some("bogus".to_owned()),
        }
        .validate()
        .is_err());
    }

    #[test]
    fn eval_roundtrips_and_enforces_non_empty_and_size_bounds() {
        let cmd = LiveCommand::Eval {
            source: "live::reply(h, \"hi\");".to_owned(),
        };
        assert_eq!(cmd.name(), None);
        assert_eq!(cmd.text(), Some("live::reply(h, \"hi\");"));
        assert_eq!(cmd.validate(), Ok(()));
        let req = ControlRequest {
            id: 11,
            command: ControlCommand::Live { command: cmd },
        };
        let line = encode_line(&req).expect("encode");
        assert_eq!(
            line.trim_end(),
            r#"{"id":11,"command":{"type":"live","command":{"verb":"eval","source":"live::reply(h, \"hi\");"}}}"#
        );
        assert_eq!(decode_request(&line).expect("decode"), req);

        assert!(LiveCommand::Eval {
            source: "   \n\t ".to_owned()
        }
        .validate()
        .is_err());
        assert!(LiveCommand::Eval {
            source: "x".repeat(MAX_LIVE_SOURCE_BYTES + 1)
        }
        .validate()
        .is_err());
    }

    #[test]
    fn send_roundtrips_and_validates_name_topic_and_payload() {
        let minimal = r#"{"id":12,"command":{"type":"live","command":{"verb":"send","name":"os_procman","topic":"ping"}}}"#;
        let expected = LiveCommand::Send {
            name: "os_procman".to_owned(),
            topic: "ping".to_owned(),
            payload: String::new(),
        };
        assert_eq!(
            decode_request(minimal).expect("decode").command,
            ControlCommand::Live {
                command: expected.clone(),
            }
        );
        assert_eq!(expected.name(), Some("os_procman"));
        assert_eq!(expected.validate(), Ok(()));

        let with_payload = LiveCommand::Send {
            name: "os_procman".to_owned(),
            topic: "term.spawned".to_owned(),
            payload: "id=t3 label=build".to_owned(),
        };
        assert_eq!(with_payload.validate(), Ok(()));
        let req = ControlRequest {
            id: 13,
            command: ControlCommand::Live {
                command: with_payload,
            },
        };
        let line = encode_line(&req).expect("encode");
        assert_eq!(decode_request(&line).expect("decode"), req);

        for bad_topic in [
            "",
            "  ",
            "bad\ntopic",
            "esc\u{1b}[31m",
            &"t".repeat(MAX_LIVE_TOPIC_BYTES + 1),
        ] {
            let err = validate_live_topic(bad_topic).unwrap_err();
            assert!(!err.contains('\u{1b}'), "{err:?}");
            assert!(LiveCommand::Send {
                name: "os_procman".to_owned(),
                topic: bad_topic.to_owned(),
                payload: String::new(),
            }
            .validate()
            .is_err());
        }
        assert!(LiveCommand::Send {
            name: "os_procman".to_owned(),
            topic: "ping".to_owned(),
            payload: "x".repeat(MAX_LIVE_CALL_BYTES + 1),
        }
        .validate()
        .is_err());
    }
}
