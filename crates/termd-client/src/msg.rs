//! JSON control payload types for `g3d-termd` wire protocol 1.9.
//!
//! Both peers ignore unknown fields (`serde`'s default) so future 1.x minor versions remain
//! wire-compatible without breaking older clients. Adapted from `g3d-wire` (MIT, same owner).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Protocol `[major, minor]` spoken by this client: what its `HELLO` says. Any `WELCOME` of
/// the same major is accepted, older minors included.
pub const PROTO: [u32; 2] = [1, 9];

/// Wire error codes returned in `REPLY.error`, `ERROR` frames, and `error` events.
pub mod code {
    pub const BAD_REQUEST: &str = "bad_request";
    pub const UNKNOWN_OP: &str = "unknown_op";
    pub const UNSUPPORTED: &str = "unsupported";
    pub const NO_TERMINAL: &str = "no_terminal";
    pub const EXISTS: &str = "exists";
    pub const NOT_SUBSCRIBED: &str = "not_subscribed";
    pub const ALREADY_SUBSCRIBED: &str = "already_subscribed";
    pub const READ_ONLY: &str = "read_only";
    pub const NOT_OWNER: &str = "not_owner";
    pub const ALT_SCREEN: &str = "alt_screen";
    pub const SPAWN_FAILED: &str = "spawn_failed";
    pub const TOO_LARGE: &str = "too_large";
    pub const TOO_MANY: &str = "too_many";
    pub const BUSY: &str = "busy";
    pub const UNSAFE_PASTE: &str = "unsafe_paste";
    pub const PASTE_TIMEOUT: &str = "paste_timeout";
    /// (1.7) The terminal's engine refused a read the op needed (a grid `capture`).
    pub const ENGINE_FAILED: &str = "engine_failed";
    /// (1.9, feature `take_if_vacant`) `subscribe` (as `own`) or `take` with `if_vacant: true`
    /// while another connection owns the terminal; `error.owner` names it and the size did not change.
    pub const OWNED: &str = "owned";
    /// (1.9, feature `lease_recall`) `take` with `recall: true` when no matching same-generation
    /// `last_lease` exists; size, ownership, and events are untouched.
    pub const NO_LEASE: &str = "no_lease";

    // Connection-closing `ERROR` codes.
    pub const BAD_FRAME: &str = "bad_frame";
    pub const VERSION: &str = "version";
    pub const AUTH: &str = "auth";
    pub const RESTART: &str = "restart";
    pub const BRAIN_FAILED: &str = "brain_failed";
    /// (1.6) The namespace is leaving on purpose (`stop`, the holder's `SIGTERM`, the idle
    /// exit): its terminals are ended and nothing will listen there. The opposite of
    /// [`RESTART`]: don't reconnect.
    pub const EXITING: &str = "exiting";
    /// (1.6) Daemon hit its open-file limit and could not accept another connection.
    pub const NO_DESCRIPTORS: &str = "no_descriptors";
    /// Remote bridge / screen relay could not reach the target host or handle is not live.
    pub const UNAVAILABLE: &str = "unavailable";
    /// Remote bridge / screen relay hit a transient failure on a live handle (retry or resubscribe).
    pub const FAILED: &str = "failed";
    /// Mux bridge target host is not linked on the bus.
    pub const NO_HOST: &str = "no_host";
    /// Remote host refused to serve the requested namespace.
    pub const REFUSED: &str = "refused";
    /// Client-side structured disconnect code when reconnect received a different `WELCOME.instance`.
    pub const NAMESPACE_RESET: &str = "namespace_reset";
    /// Client-side structured disconnect code when `ENOENT`/`ECONNREFUSED` proved no holder listens.
    pub const HOLDER_LOST: &str = "holder_lost";

    // Terminal `error` event codes.
    pub const INPUT_FULL: &str = "input_full";
    pub const PANIC: &str = "panic";
}

/// `HELLO`, the first frame sent by a client upon connecting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub proto: [u32; 2],
    pub client: String,
}

/// `WELCOME`, the daemon's answer to `HELLO`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub proto: [u32; 2],
    pub daemon: String,
    #[serde(default)]
    pub engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ns: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub features: Vec<String>,
    pub max_frame: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<HolderInfo>,
}

impl Welcome {
    /// Reports whether the daemon advertised `feature` in `WELCOME.features`.
    pub fn has_feature(&self, feature: &str) -> bool {
        self.features.iter().any(|item| item == feature)
    }
}

/// `WELCOME.holder`: identity of the holder process keeping PTYs alive across brain restarts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HolderInfo {
    pub pid: u32,
    pub version: String,
}

/// (1.9, feature `owner_meta`) Current owner of a terminal (carried on `code: "owned"` replies,
/// `EVENT owner`, `list`, and `status`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OwnerInfo {
    pub conn: u64,
    pub client: String,
    pub transient: bool,
}

/// (1.9, feature `writer_meta`) Connection that most recently wrote interactive input to a
/// terminal (carried on `EVENT writer` and `status`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WriterInfo {
    pub conn: u64,
    pub client: String,
}

/// (1.9) Terminal or viewer size in columns and rows (`release.restore`, `subscribe.viewport`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

/// Structured error returned by `g3d-termd` in a failed `REPLY` or connection-level `ERROR` frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireError {
    pub code: String,
    pub message: String,
    /// (1.9, feature `take_if_vacant`) With `code: "owned"`: the current owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<OwnerInfo>,
}

impl WireError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            owner: None,
        }
    }

    pub fn owned(message: impl Into<String>, owner: OwnerInfo) -> Self {
        Self {
            code: code::OWNED.to_owned(),
            message: message.into(),
            owner: Some(owner),
        }
    }
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for WireError {}

/// Options for the `create` request.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Create {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    pub cols: u16,
    pub rows: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Variables added to (or, with `None`, removed from) the program's environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, Option<String>>>,
    /// Caller's base environment. When `None`, `g3d-termd` uses the desktop session's environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_base: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_exists: Option<IfExists>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrollback_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colors: Option<Colors>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_px: Option<[u32; 2]>,
}

/// Behaviour when `create` names an `id` that already exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IfExists {
    Error,
    Adopt,
}

/// Default terminal colours (`#rrggbb`) reported to programs querying `OSC 10`/`11`/`12`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Colors {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// Reply returned by `create`.
///
/// Protocol 1.5's `create` reply carries `created` and `login` and omits `list`'s `title`, `alt`,
/// `seq`, `created_at` and `subscribers`, so it is distinct from [`TermInfo`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateReply {
    pub id: String,
    pub handle: u32,
    pub pid: u32,
    pub created: bool,
    pub cols: u16,
    pub rows: u16,
    pub argv: Vec<String>,
    pub login: bool,
    pub cwd: String,
}

/// One live terminal entry returned by `list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermInfo {
    pub id: String,
    pub handle: u32,
    pub pid: u32,
    pub argv: Vec<String>,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub title: String,
    pub alt: bool,
    pub seq: u64,
    pub created_at: u64,
    pub subscribers: SubscriberCounts,
    /// (1.9, feature `owner_meta`) Current owner of the terminal, absent when vacant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<OwnerInfo>,
}

/// Active subscriber counts per role on a [`TermInfo`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriberCounts {
    pub own: u32,
    pub attach: u32,
    pub watch: u32,
}

/// One terminal entry returned by stream-0 remote `list` on a multiplexed bridge
/// (`{"op":"list","host":"...","ns":"..."}` — agreed v1 mux protocol).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTermInfo {
    pub ns: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle_hint: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub cols: u16,
    pub rows: u16,
    #[serde(default)]
    pub exited: bool,
}

/// Output delivery mode of a subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Raw,
    None,
    Cells,
}

/// Subscription role governing write and resize rights.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Read-only observer.
    Watch,
    /// May send input, keys, pastes and mouse events; may not resize.
    Attach,
    /// Single size owner; may send input and resize.
    Own,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Watch => "watch",
            Role::Attach => "attach",
            Role::Own => "own",
        }
    }
}

/// Backpressure policy for a subscription queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Flow {
    Lossy,
    Block,
}

/// Full options for `subscribe` when overriding mode, flow control, or 1.9 ownership/viewport.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscribe {
    pub id: String,
    pub mode: Mode,
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_rows: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<Flow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    /// (1.9, feature `take_if_vacant`) With `role: "own"`: refuse (`owned`) if another
    /// connection owns the terminal, without touching the PTY size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_vacant: Option<bool>,
    /// (1.9, feature `transient_take`) With `role: "own"`: take a timerless transient lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transient: Option<bool>,
    /// (1.9, feature `transient_take`) Same-generation recall token from an earlier transient lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<String>,
    /// (1.9, feature `viewport`) Initial advisory viewer dimensions (never resizes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport: Option<Size>,
}

impl Subscribe {
    /// Convenience constructor for a `raw` subscription with no optional 1.9 overrides.
    pub fn raw(id: impl Into<String>, role: Role) -> Self {
        Self {
            id: id.into(),
            mode: Mode::Raw,
            role,
            history_rows: None,
            flow: None,
            cols: None,
            rows: None,
            if_vacant: None,
            transient: None,
            lease: None,
            viewport: None,
        }
    }
}

/// Active subscription details returned by `subscribe`.
///
/// When subscribing through a mux bridge while the remote host is offline, `seq`, `cols` and
/// `rows` are omitted (defaulting to `0`) until the host reconnects and pushes `EVENT link`
/// (`live`) + `REPAINT`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    pub handle: u32,
    pub role: Role,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub cols: u16,
    #[serde(default)]
    pub rows: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    /// (1.9, feature `transient_take`) With `role: "own"`: whether ownership is a transient lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transient: Option<bool>,
    /// (1.9, feature `transient_take`) With a transient lease: its random hex recall token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<String>,
}

/// Options for [`crate::TermdHandle::take_with`] (protocol 1.9).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TakeOptions {
    /// Optional `(cols, rows)` resized atomically with `take`.
    pub size: Option<(u16, u16)>,
    /// (1.9, feature `take_if_vacant`) Refuse with `code::OWNED` (and `error.owner`) without
    /// touching PTY size when another connection owns the terminal.
    pub if_vacant: bool,
    /// (1.9, feature `transient_take`) Take a timerless transient lease instead of durable
    /// ownership.
    pub transient: bool,
    /// (1.9, feature `transient_take`) Same-generation recall token from an earlier transient
    /// lease.
    pub lease: Option<String>,
    /// (1.9, feature `lease_recall`) Re-grant only if `lease` matches the saved same-generation
    /// `last_lease`; refuse with `code::NO_LEASE` otherwise. Requires `transient: true` and `lease`.
    pub recall: bool,
}

/// Reply returned by [`crate::TermdHandle::take_with`] (protocol 1.9; 1.8 omits the extra fields).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeReply {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transient: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<String>,
}

/// Reply returned by [`crate::TermdHandle::release`] (protocol 1.9, feature `release`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseReply {
    pub role: Role,
    /// Present on `g3d-termd` 1.9 and live mux handles; omitted when releasing an offline mux handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
}

/// Reply returned by [`crate::TermdHandle::sync`] (protocol 1.9, feature `sync`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReply {
    pub seq: u64,
}

/// Process exit status carried inside `EVENT link` when `state == "ended"`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkExit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
}

/// Connection state carried by a per-handle `EVENT link` frame (e.g. from the bus `mux.sock`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LinkState {
    Live {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
    },
    Reconnecting {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Lost {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    Ended {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ended_at_ms: Option<u64>,
        #[serde(default)]
        ended_at_approx: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit: Option<LinkExit>,
    },
}

/// Payload of a per-handle `EVENT link` frame emitted by remote terminal bridges.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ns: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    #[serde(flatten)]
    pub state: LinkState,
}

/// Output format for [`Capture`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureFormat {
    /// Plain text, trailing spaces trimmed.
    #[default]
    Plain,
    /// Text with SGR colour and attribute sequences.
    Vt,
}

/// Options for the `capture` request (`PROTOCOL.md` "capture").
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capture {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<CaptureFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_rows: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unwrap: Option<bool>,
}

/// Reply returned by `capture`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureReply {
    pub text: String,
    pub rows: u64,
}

/// Scrollback view movement for [`crate::TermdHandle::view`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    /// Scroll by `delta` rows (`> 0` back into history, `< 0` forward toward live).
    Delta(i64),
    /// Return immediately to the live screen (`offset` 0).
    Live,
}

/// Reply to a `view` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewReply {
    /// Rows back from live (`0` means live).
    pub offset: u64,
    /// Deepest scrollback offset currently available.
    pub max: u64,
}

/// One key event with W3C `KeyboardEvent` semantics, encoded by `g3d-termd` against the
/// terminal's live keyboard modes (Kitty flags, `modifyOtherKeys`, `DECCKM`, `DECKPAM`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    /// Physical key (`KeyboardEvent.code`, e.g. `"KeyA"`, `"Enter"`, `"ArrowLeft"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub code: String,
    /// Logical key (`KeyboardEvent.key`, e.g. `"a"`, `"A"`, `"Enter"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    /// Active modifier names (`"Shift"`, `"Control"`, `"Alt"`, `"Meta"`, `"CapsLock"`, `"NumLock"`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mods: Vec<String>,
    /// Text produced by the key in the OS keyboard layout; empty when it typed nothing.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Press, repeat or release (`None` defaults to `"press"` on the wire).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<KeyAction>,
    /// macOS Option-as-Alt handling (protocol 1.3).
    #[serde(default, skip_serializing_if = "OptionAsAlt::is_auto")]
    pub option_as_alt: OptionAsAlt,
}

/// Key transition kind for [`Key`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyAction {
    #[default]
    Press,
    Repeat,
    Release,
}

/// `key.option_as_alt` on the wire: `"auto"` (default), `true` or `false`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OptionAsAlt {
    #[default]
    Auto,
    True,
    False,
}

impl OptionAsAlt {
    pub fn is_auto(&self) -> bool {
        *self == OptionAsAlt::Auto
    }
}

impl std::fmt::Display for OptionAsAlt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            OptionAsAlt::Auto => "auto",
            OptionAsAlt::True => "true",
            OptionAsAlt::False => "false",
        })
    }
}

impl std::str::FromStr for OptionAsAlt {
    type Err = String;

    fn from_str(input: &str) -> Result<Self, String> {
        match input {
            "auto" => Ok(OptionAsAlt::Auto),
            "true" => Ok(OptionAsAlt::True),
            "false" => Ok(OptionAsAlt::False),
            _ => Err(format!(
                "option_as_alt must be auto, true or false, not {input:?}"
            )),
        }
    }
}

impl Serialize for OptionAsAlt {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            OptionAsAlt::Auto => serializer.serialize_str("auto"),
            OptionAsAlt::True => serializer.serialize_bool(true),
            OptionAsAlt::False => serializer.serialize_bool(false),
        }
    }
}

impl<'de> Deserialize<'de> for OptionAsAlt {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OptionVisitor;
        impl serde::de::Visitor<'_> for OptionVisitor {
            type Value = OptionAsAlt;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(r#""auto", true or false"#)
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<OptionAsAlt, E> {
                Ok(if value {
                    OptionAsAlt::True
                } else {
                    OptionAsAlt::False
                })
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<OptionAsAlt, E> {
                match value {
                    "auto" => Ok(OptionAsAlt::Auto),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Str(value), &self)),
                }
            }
        }
        deserializer.deserialize_any(OptionVisitor)
    }
}

/// One pointer event on a terminal's cell grid (protocol 1.4).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Mouse {
    #[serde(default)]
    pub action: MouseAction,
    pub button: MouseButton,
    /// Column from the left edge, 0-based (fractional part feeds SGR-pixels mode 1016).
    pub col: f64,
    /// Row from the top edge, 0-based (fractional part feeds SGR-pixels mode 1016).
    pub row: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mods: Vec<String>,
}

/// Pointer transition kind for [`Mouse`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseAction {
    #[default]
    Press,
    Release,
    Move,
}

/// Pointer button for [`Mouse`]: named buttons 1-7 or `"none"`, or `8..=11` as integers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    #[default]
    None,
    WheelUp,
    WheelDown,
    WheelLeft,
    WheelRight,
    /// X11 extra buttons `8..=11` (8 back, 9 forward).
    Extra(u8),
}

impl MouseButton {
    const NAMES: &'static str =
        "left, middle, right, none, wheel-up, wheel-down, wheel-left, wheel-right or 8..11";

    pub fn is_wheel(self) -> bool {
        matches!(
            self,
            MouseButton::WheelUp
                | MouseButton::WheelDown
                | MouseButton::WheelLeft
                | MouseButton::WheelRight
        )
    }

    fn extra(number: u64) -> Result<Self, String> {
        match number {
            8..=11 => Ok(MouseButton::Extra(number as u8)),
            1..=7 => Err(format!(
                "button {number} goes by its name ({})",
                Self::NAMES
            )),
            _ => Err(format!("button is {}, not {number}", Self::NAMES)),
        }
    }
}

impl std::fmt::Display for MouseButton {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MouseButton::Left => f.write_str("left"),
            MouseButton::Middle => f.write_str("middle"),
            MouseButton::Right => f.write_str("right"),
            MouseButton::None => f.write_str("none"),
            MouseButton::WheelUp => f.write_str("wheel-up"),
            MouseButton::WheelDown => f.write_str("wheel-down"),
            MouseButton::WheelLeft => f.write_str("wheel-left"),
            MouseButton::WheelRight => f.write_str("wheel-right"),
            MouseButton::Extra(number) => write!(f, "{number}"),
        }
    }
}

impl std::str::FromStr for MouseButton {
    type Err = String;

    fn from_str(input: &str) -> Result<Self, String> {
        match input {
            "left" => Ok(MouseButton::Left),
            "middle" => Ok(MouseButton::Middle),
            "right" => Ok(MouseButton::Right),
            "none" => Ok(MouseButton::None),
            "wheel-up" => Ok(MouseButton::WheelUp),
            "wheel-down" => Ok(MouseButton::WheelDown),
            "wheel-left" => Ok(MouseButton::WheelLeft),
            "wheel-right" => Ok(MouseButton::WheelRight),
            other => match other.parse::<u64>() {
                Ok(number) => Self::extra(number),
                Err(_) => Err(format!("button is {}, not {input:?}", Self::NAMES)),
            },
        }
    }
}

impl Serialize for MouseButton {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            MouseButton::Extra(number) => serializer.serialize_u8(*number),
            named => serializer.serialize_str(&named.to_string()),
        }
    }
}

impl<'de> Deserialize<'de> for MouseButton {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ButtonVisitor;
        impl serde::de::Visitor<'_> for ButtonVisitor {
            type Value = MouseButton;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(MouseButton::NAMES)
            }

            fn visit_u64<E: serde::de::Error>(self, number: u64) -> Result<MouseButton, E> {
                MouseButton::extra(number).map_err(E::custom)
            }

            fn visit_i64<E: serde::de::Error>(self, number: i64) -> Result<MouseButton, E> {
                MouseButton::extra(u64::try_from(number).unwrap_or(0)).map_err(E::custom)
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<MouseButton, E> {
                match value.parse::<MouseButton>() {
                    Ok(MouseButton::Extra(_)) | Err(_) => Err(E::custom(format!(
                        "button is {}, not {value:?}",
                        MouseButton::NAMES
                    ))),
                    Ok(button) => Ok(button),
                }
            }
        }
        deserializer.deserialize_any(ButtonVisitor)
    }
}

// ── Internal wire request/reply envelopes ────────────────────────────────────

#[derive(Serialize)]
pub(crate) struct WireRequest<'a> {
    pub req: u64,
    #[serde(flatten)]
    pub op: WireOp<'a>,
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum WireOp<'a> {
    List {
        #[serde(skip_serializing_if = "Option::is_none")]
        host: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        ns: Option<&'a str>,
    },
    Create(&'a Create),
    Subscribe(&'a Subscribe),
    Unsubscribe {
        handle: u32,
    },
    Take {
        handle: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        cols: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        rows: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        if_vacant: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        transient: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        lease: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        recall: Option<bool>,
    },
    Release {
        handle: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        restore: Option<Size>,
    },
    Viewport {
        handle: u32,
        cols: u16,
        rows: u16,
    },
    Sync {
        handle: u32,
    },
    Resize {
        handle: u32,
        cols: u16,
        rows: u16,
    },
    Repaint {
        handle: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        history_rows: Option<u32>,
    },
    Capture(&'a Capture),
    View {
        handle: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        delta: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        live: Option<bool>,
    },
    Key {
        handle: u32,
        #[serde(flatten)]
        key: &'a Key,
    },
    Paste {
        handle: u32,
        text: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        allow_unsafe: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        more: Option<bool>,
    },
    Mouse {
        handle: u32,
        #[serde(flatten)]
        mouse: &'a Mouse,
    },
    Kill {
        id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        signal: Option<&'a str>,
    },
    Status,
    StatusFollow {
        #[serde(skip_serializing_if = "Option::is_none")]
        interval_ms: Option<u64>,
    },
    StatusUnfollow,
    Ping,
    Probe {
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<&'a str>,
    },
    Stop,
    Upgrade {
        #[serde(skip_serializing_if = "Option::is_none")]
        binary: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        holder: Option<bool>,
    },
}

impl WireOp<'_> {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            WireOp::List { .. } => "list",
            WireOp::Create(_) => "create",
            WireOp::Subscribe(_) => "subscribe",
            WireOp::Unsubscribe { .. } => "unsubscribe",
            WireOp::Take { .. } => "take",
            WireOp::Release { .. } => "release",
            WireOp::Viewport { .. } => "viewport",
            WireOp::Sync { .. } => "sync",
            WireOp::Resize { .. } => "resize",
            WireOp::Repaint { .. } => "repaint",
            WireOp::Capture(_) => "capture",
            WireOp::View { .. } => "view",
            WireOp::Key { .. } => "key",
            WireOp::Paste { .. } => "paste",
            WireOp::Mouse { .. } => "mouse",
            WireOp::Kill { .. } => "kill",
            WireOp::Status => "status",
            WireOp::StatusFollow { .. } => "status_follow",
            WireOp::StatusUnfollow => "status_unfollow",
            WireOp::Ping => "ping",
            WireOp::Probe { .. } => "probe",
            WireOp::Stop => "stop",
            WireOp::Upgrade { .. } => "upgrade",
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct ReplyHead {
    pub req: u64,
    pub ok: bool,
    #[serde(default)]
    pub error: Option<WireError>,
}

#[derive(Deserialize)]
pub(crate) struct ListReply {
    pub terminals: Vec<TermInfo>,
}

#[derive(Deserialize)]
pub(crate) struct RemoteListReply {
    pub terminals: Vec<RemoteTermInfo>,
}

#[derive(Deserialize)]
pub(crate) struct WrittenReply {
    #[serde(rename = "written")]
    pub _written: u64,
}

#[derive(Deserialize)]
pub(crate) struct StatusFollowReply {
    pub interval_ms: u64,
}

#[derive(Deserialize)]
pub(crate) struct StatusReply {
    pub status: serde_json::Value,
}

#[derive(Deserialize)]
pub(crate) struct UpgradeReply {
    pub generation: u64,
}

#[derive(Deserialize)]
pub(crate) struct EmptyReply {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn option_as_alt_serializes_and_parses_wire_forms() {
        let auto_key = Key::default();
        assert_eq!(serde_json::to_string(&auto_key).unwrap(), "{}");

        let forced_true = Key {
            option_as_alt: OptionAsAlt::True,
            ..Key::default()
        };
        assert_eq!(
            serde_json::to_string(&forced_true).unwrap(),
            r#"{"option_as_alt":true}"#
        );

        let parsed: Key =
            serde_json::from_str(r#"{"option_as_alt":false,"future_field":1}"#).unwrap();
        assert_eq!(parsed.option_as_alt, OptionAsAlt::False);

        let parsed_auto: Key = serde_json::from_str(r#"{"option_as_alt":"auto"}"#).unwrap();
        assert_eq!(parsed_auto.option_as_alt, OptionAsAlt::Auto);

        assert!(serde_json::from_str::<Key>(r#"{"option_as_alt":"left"}"#).is_err());
    }

    #[test]
    fn mouse_button_serializes_names_and_extra_numbers() {
        assert_eq!(
            serde_json::to_string(&MouseButton::Left).unwrap(),
            r#""left""#
        );
        assert_eq!(
            serde_json::to_string(&MouseButton::WheelUp).unwrap(),
            r#""wheel-up""#
        );
        assert_eq!(serde_json::to_string(&MouseButton::Extra(9)).unwrap(), "9");

        assert_eq!(
            serde_json::from_str::<MouseButton>(r#""right""#).unwrap(),
            MouseButton::Right
        );
        assert_eq!(
            serde_json::from_str::<MouseButton>("8").unwrap(),
            MouseButton::Extra(8)
        );
        assert!(serde_json::from_str::<MouseButton>("4").is_err());
        assert!(serde_json::from_str::<MouseButton>(r#""8""#).is_err());
    }

    #[test]
    fn wire_request_flattens_handle_with_key_and_mouse() {
        let key = Key {
            code: "Enter".into(),
            key: "Enter".into(),
            ..Key::default()
        };
        let req = WireRequest {
            req: 17,
            op: WireOp::Key {
                handle: 7,
                key: &key,
            },
        };
        let val = serde_json::to_value(&req).unwrap();
        assert_eq!(
            val,
            serde_json::json!({
                "req": 17,
                "op": "key",
                "handle": 7,
                "code": "Enter",
                "key": "Enter",
            })
        );
    }

    #[test]
    fn link_event_parses_all_four_wire_states_and_minimal_forms() {
        let live: LinkEvent = serde_json::from_str(
            r#"{"ev":"link","state":"live","host":"peer-a","ns":"rs-wall","terminal":"t1","instance":"8c1f","generation":2}"#,
        )
        .unwrap();
        assert_eq!(
            live,
            LinkEvent {
                host: Some("peer-a".into()),
                ns: Some("rs-wall".into()),
                terminal: Some("t1".into()),
                state: LinkState::Live {
                    instance: Some("8c1f".into()),
                    generation: Some(2),
                },
            }
        );

        let reconnecting: LinkEvent = serde_json::from_str(
            r#"{"ev":"link","state":"reconnecting","host":"peer-a","ns":"rs-wall","terminal":"t1","reason":"host_offline"}"#,
        )
        .unwrap();
        assert_eq!(
            reconnecting,
            LinkEvent {
                host: Some("peer-a".into()),
                ns: Some("rs-wall".into()),
                terminal: Some("t1".into()),
                state: LinkState::Reconnecting {
                    reason: Some("host_offline".into()),
                },
            }
        );

        let lost: LinkEvent = serde_json::from_str(
            r#"{"ev":"link","state":"lost","host":"peer-a","ns":"rs-wall","terminal":"t1","reason":"brain_failed","message":"engine down"}"#,
        )
        .unwrap();
        assert_eq!(
            lost,
            LinkEvent {
                host: Some("peer-a".into()),
                ns: Some("rs-wall".into()),
                terminal: Some("t1".into()),
                state: LinkState::Lost {
                    reason: Some("brain_failed".into()),
                    message: Some("engine down".into()),
                },
            }
        );

        let ended: LinkEvent = serde_json::from_str(
            r#"{"ev":"link","state":"ended","host":"peer-a","ns":"rs-wall","terminal":"t1","ended_at_ms":1796662800000,"ended_at_approx":false,"exit":{"code":0}}"#,
        )
        .unwrap();
        assert_eq!(
            ended,
            LinkEvent {
                host: Some("peer-a".into()),
                ns: Some("rs-wall".into()),
                terminal: Some("t1".into()),
                state: LinkState::Ended {
                    ended_at_ms: Some(1_796_662_800_000),
                    ended_at_approx: false,
                    exit: Some(LinkExit {
                        code: Some(0),
                        signal: None,
                    }),
                },
            }
        );

        // Minimal offline-discovered ended event without `exit` and minimal live without instance.
        let ended_min: LinkEvent =
            serde_json::from_str(r#"{"ev":"link","state":"ended","ended_at_approx":true}"#)
                .unwrap();
        assert_eq!(
            ended_min.state,
            LinkState::Ended {
                ended_at_ms: None,
                ended_at_approx: true,
                exit: None,
            }
        );

        let live_min: LinkEvent = serde_json::from_str(r#"{"ev":"link","state":"live"}"#).unwrap();
        assert_eq!(
            live_min.state,
            LinkState::Live {
                instance: None,
                generation: None,
            }
        );
    }

    #[test]
    fn subscription_reply_accepts_offline_mux_without_dims_and_with_instance_generation() {
        let offline: Subscription =
            serde_json::from_str(r#"{"req":1,"ok":true,"handle":5,"role":"attach"}"#).unwrap();
        assert_eq!(
            offline,
            Subscription {
                handle: 5,
                role: Role::Attach,
                seq: 0,
                cols: 0,
                rows: 0,
                instance: None,
                generation: None,
                transient: None,
                lease: None,
            }
        );

        let online: Subscription = serde_json::from_str(
            r#"{"req":2,"ok":true,"handle":6,"role":"attach","seq":42,"cols":120,"rows":40,"instance":"inst-9","generation":3}"#,
        )
        .unwrap();
        assert_eq!(online.instance.as_deref(), Some("inst-9"));
        assert_eq!(online.generation, Some(3));
        assert_eq!((online.cols, online.rows, online.seq), (120, 40, 42));
    }

    #[test]
    fn probe_request_serializes_optional_reason() {
        let wake = serde_json::to_value(WireRequest {
            req: 9,
            op: WireOp::Probe {
                reason: Some("wake"),
            },
        })
        .unwrap();
        assert_eq!(
            wake,
            serde_json::json!({"req": 9, "op": "probe", "reason": "wake"})
        );

        let bare = serde_json::to_value(WireRequest {
            req: 10,
            op: WireOp::Probe { reason: None },
        })
        .unwrap();
        assert_eq!(bare, serde_json::json!({"req": 10, "op": "probe"}));
    }

    #[test]
    fn list_request_serializes_local_bare_and_remote_with_host_ns() {
        let local = serde_json::to_value(WireRequest {
            req: 1,
            op: WireOp::List {
                host: None,
                ns: None,
            },
        })
        .unwrap();
        assert_eq!(local, serde_json::json!({"req": 1, "op": "list"}));

        let remote = serde_json::to_value(WireRequest {
            req: 2,
            op: WireOp::List {
                host: Some("peer-a"),
                ns: Some("rs-wall"),
            },
        })
        .unwrap();
        assert_eq!(
            remote,
            serde_json::json!({"req": 2, "op": "list", "host": "peer-a", "ns": "rs-wall"})
        );

        let reply: RemoteListReply = serde_json::from_str(
            r#"{"terminals":[{"ns":"rs-wall","id":"t1","title":"zsh","cols":120,"rows":40},{"ns":"agents","id":"agent-lead","handle_hint":3,"cols":80,"rows":24,"exited":true}]}"#,
        )
        .unwrap();
        assert_eq!(reply.terminals.len(), 2);
        assert_eq!(reply.terminals[0].ns, "rs-wall");
        assert_eq!(reply.terminals[0].id, "t1");
        assert_eq!(reply.terminals[0].title.as_deref(), Some("zsh"));
        assert!(!reply.terminals[0].exited);
        assert_eq!(reply.terminals[1].handle_hint, Some(3));
        assert!(reply.terminals[1].exited);
    }

    #[test]
    fn protocol_1_9_requests_replies_and_errors_round_trip() {
        let take_req = serde_json::to_value(WireRequest {
            req: 11,
            op: WireOp::Take {
                handle: 7,
                cols: Some(80),
                rows: Some(24),
                if_vacant: Some(true),
                transient: Some(true),
                lease: Some("deadbeef"),
                recall: Some(true),
            },
        })
        .unwrap();
        assert_eq!(
            take_req,
            serde_json::json!({
                "req": 11,
                "op": "take",
                "handle": 7,
                "cols": 80,
                "rows": 24,
                "if_vacant": true,
                "transient": true,
                "lease": "deadbeef",
                "recall": true
            })
        );

        let release_req = serde_json::to_value(WireRequest {
            req: 12,
            op: WireOp::Release {
                handle: 7,
                restore: Some(Size {
                    cols: 120,
                    rows: 40,
                }),
            },
        })
        .unwrap();
        assert_eq!(
            release_req,
            serde_json::json!({
                "req": 12,
                "op": "release",
                "handle": 7,
                "restore": {"cols": 120, "rows": 40}
            })
        );

        let vp_req = serde_json::to_value(WireRequest {
            req: 13,
            op: WireOp::Viewport {
                handle: 7,
                cols: 60,
                rows: 30,
            },
        })
        .unwrap();
        assert_eq!(
            vp_req,
            serde_json::json!({"req": 13, "op": "viewport", "handle": 7, "cols": 60, "rows": 30})
        );

        let sync_req = serde_json::to_value(WireRequest {
            req: 14,
            op: WireOp::Sync { handle: 7 },
        })
        .unwrap();
        assert_eq!(
            sync_req,
            serde_json::json!({"req": 14, "op": "sync", "handle": 7})
        );

        // 1.8 minimal TakeReply and 1.9 full TakeReply both decode cleanly.
        let take_18: TakeReply =
            serde_json::from_str(r#"{"req":1,"ok":true,"role":"own"}"#).unwrap();
        assert_eq!(
            take_18,
            TakeReply {
                role: Role::Own,
                cols: None,
                rows: None,
                transient: None,
                generation: None,
                lease: None,
            }
        );
        let take_19: TakeReply = serde_json::from_str(
            r#"{"req":1,"ok":true,"role":"own","cols":80,"rows":24,"transient":true,"generation":3,"lease":"abc123"}"#,
        )
        .unwrap();
        assert_eq!(take_19.transient, Some(true));
        assert_eq!(take_19.generation, Some(3));
        assert_eq!(take_19.lease.as_deref(), Some("abc123"));

        // ReleaseReply handles both g3d-termd 1.9 (with cols/rows) and offline mux (omitted dims).
        let rel_full: ReleaseReply =
            serde_json::from_str(r#"{"req":2,"ok":true,"role":"attach","cols":120,"rows":40}"#)
                .unwrap();
        assert_eq!(
            (rel_full.role, rel_full.cols, rel_full.rows),
            (Role::Attach, Some(120), Some(40))
        );
        let rel_min: ReleaseReply =
            serde_json::from_str(r#"{"req":2,"ok":true,"role":"attach"}"#).unwrap();
        assert_eq!(
            (rel_min.role, rel_min.cols, rel_min.rows),
            (Role::Attach, None, None)
        );

        // WireError with code "owned" preserves OwnerInfo.
        let owned: WireError = serde_json::from_str(
            r#"{"code":"owned","message":"owned by peer","owner":{"conn":9,"client":"wall-a","transient":false}}"#,
        )
        .unwrap();
        assert_eq!(owned.code, code::OWNED);
        assert_eq!(
            owned.owner,
            Some(OwnerInfo {
                conn: 9,
                client: "wall-a".into(),
                transient: false,
            })
        );
    }
}
