//! Port of `wall/contextMenu.js`: decides who owns a right-click or context-menu
//! event (`context_policy`), what counts as a secondary press (`is_secondary_press`),
//! custom and configured terminal size parsing (`MAX_CELLS`, `check_size`,
//! `parse_sizes`), which verb-backed rows appear on a terminal, group header or
//! canvas menu (`menu_items`), and where the menu box sits inside the viewport
//! (`place_menu`).
//!
//! Every menu row dispatches a wall verb; the menu holds no imperative
//! behaviour of its own. The event policy preserves native context menus on
//! editable fields, DOM/UI chrome, Shift+right-click, and a second right-click
//! while the wall's own menu is open, while handing right-clicks on the focused
//! mouse-reporting terminal's body to that program unless Shift bypasses capture.

use crate::chord::{chord_label, copy_label, paste_label};
use crate::geom::Point;
use crate::input::{Button, Mods, Platform};

/// Who a context-menu event belongs to (`Verdict` in `wall/contextMenu.js`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Verdict {
    /// Open the wall's own context menu.
    Ours,
    /// Leave the event to the native/OS/UI-chrome menu (and close ours if open).
    Native,
    /// Suppress menus because the focused terminal's mouse-reporting program owns the click.
    Program,
}

/// Which part of a terminal window was targeted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TerminalPart {
    Body,
    Title,
    Edge,
    /// Not its window: its row in the sidebar's list (2026-11-27). The one
    /// part a hidden terminal has.
    Row,
}

/// What sits under the pointer as the menu reads it (`MenuTarget` in `wall/contextMenu.js`).
#[derive(Clone, Debug, PartialEq)]
pub enum MenuTarget {
    Terminal {
        id: String,
        part: TerminalPart,
    },
    Group {
        id: String,
    },
    Canvas {
        world: Option<Point>,
    },
    /// An agent's row in the sidebar's list, by its `name` or `name@host`
    /// (2026-11-27): an agent no terminal's row shows.
    Agent {
        target: String,
    },
}

/// Event facts inspected by [`context_policy`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContextEvent {
    pub shift_key: bool,
    /// Target is a text input or editable field.
    pub editable: bool,
    /// Target is UI chrome outside the wall's canvas, map labels, and bar buttons.
    pub chrome: bool,
    /// Whether the wall's own menu is already open.
    pub menu_open: bool,
    /// Raised by the keyboard ContextMenu / Shift+F10 shortcut.
    pub keyboard: bool,
    pub target: Option<MenuTarget>,
    /// Whether the targeted terminal's program enabled DECSET mouse reporting.
    pub mouse_reporting: bool,
    /// Whether the targeted terminal is currently focused (`focusedId`).
    pub focused: bool,
}

/// Outcome of [`context_policy`]: who gets the event and a short diagnostic reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextDecision {
    pub verdict: Verdict,
    pub why: &'static str,
}

/// Decide who owns a context-menu event (`contextPolicy` in `wall/contextMenu.js`).
pub fn context_policy(event: &ContextEvent) -> ContextDecision {
    if event.keyboard {
        return ContextDecision {
            verdict: Verdict::Ours,
            why: "the menu key opened ours",
        };
    }
    if event.editable {
        return ContextDecision {
            verdict: Verdict::Native,
            why: "a text field keeps its own menu",
        };
    }
    if event.menu_open {
        return ContextDecision {
            verdict: Verdict::Native,
            why: "right-click again: the browser menu",
        };
    }
    let Some(target) = &event.target else {
        return ContextDecision {
            verdict: Verdict::Native,
            why: "DOM chrome keeps its own menu",
        };
    };
    if event.chrome {
        return ContextDecision {
            verdict: Verdict::Native,
            why: "DOM chrome keeps its own menu",
        };
    }

    let reported = matches!(
        target,
        MenuTarget::Terminal {
            part: TerminalPart::Body,
            ..
        }
    ) && event.mouse_reporting
        && event.focused;
    if reported {
        return if event.shift_key {
            ContextDecision {
                verdict: Verdict::Ours,
                why: "Shift bypasses the program's mouse capture",
            }
        } else {
            ContextDecision {
                verdict: Verdict::Program,
                why: "the program reports the mouse",
            }
        };
    }

    if event.shift_key {
        return ContextDecision {
            verdict: Verdict::Native,
            why: "Shift+right-click is the browser menu",
        };
    }

    let why = match target {
        MenuTarget::Terminal { .. } => "over terminal",
        MenuTarget::Group { .. } => "over group",
        MenuTarget::Canvas { .. } => "over canvas",
        MenuTarget::Agent { .. } => "over agent row",
    };
    ContextDecision {
        verdict: Verdict::Ours,
        why,
    }
}

/// Whether a pointer press is a secondary click: right button anywhere, or
/// Ctrl+left-click, the Mac's rule on every platform (`isSecondaryPress` in
/// `wall/contextMenu.js`).
///
/// A secondary press does not dismiss an already-open wall menu on `pointerdown`
/// so the `contextmenu` event that follows can act as "right-click again".
pub fn is_secondary_press(button: Button, mods: Mods) -> bool {
    button == Button::Right || (button == Button::Left && mods.ctrl)
}

/// Maximum columns or rows a terminal can have (`termd` carries dimensions as `u16`).
pub const MAX_CELLS: u32 = 65535;

/// Terminal dimensions in character cells (`cols` × `rows`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CellSize {
    pub cols: u32,
    pub rows: u32,
}

impl CellSize {
    pub const fn new(cols: u32, rows: u32) -> Self {
        Self { cols, rows }
    }
}

/// Validate a custom terminal size typed into the menu's `cols` × `rows` fields:
/// two whole numbers in `1..=MAX_CELLS`, returning a short human-facing refusal
/// reason otherwise (`checkSize` in `wall/contextMenu.js`).
pub fn check_size(cols: &str, rows: &str) -> Result<CellSize, String> {
    fn check_one(raw: &str, what: &str) -> Result<u32, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(format!("{what}: a whole number, please"));
        }
        if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("{what}: '{trimmed}' isn't a whole number"));
        }
        if trimmed.bytes().all(|b| b == b'0') {
            return Err(format!("{what}: at least 1"));
        }
        match trimmed.parse::<u32>() {
            Ok(value) if value <= MAX_CELLS => Ok(value),
            _ => Err(format!("{what}: at most {MAX_CELLS} (termd's limit)")),
        }
    }

    Ok(CellSize {
        cols: check_one(cols, "cols")?,
        rows: check_one(rows, "rows")?,
    })
}

/// Parse one terminal size written `COLSxROWS` (or `COLS×ROWS`), each side a
/// whole number in `1..=MAX_CELLS`: the `newTerminalSize` knob's form
/// (2026-11-27). The refusal names what was wrong with it.
pub fn parse_size(input: &str) -> Result<CellSize, String> {
    let trimmed = input.trim();
    let Some((cols, rows)) = trimmed.split_once(['x', 'X', '×']) else {
        return Err(format!(
            "a size is COLSxROWS (like \"100x30\"), not '{trimmed}'"
        ));
    };
    check_size(cols, rows)
}

/// Parse the `menuSizes` knob: space-separated `COLSxROWS` (or `COLS×ROWS`)
/// entries (`parseSizes` in `wall/contextMenu.js`).
pub fn parse_sizes(input: &str) -> Result<Vec<CellSize>, String> {
    let mut out = Vec::new();
    for tok in input.split_whitespace() {
        let parsed = tok.split_once(['x', '×']).and_then(|(c_str, r_str)| {
            if c_str.is_empty()
                || r_str.is_empty()
                || !c_str.bytes().all(|b| b.is_ascii_digit())
                || !r_str.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let cols = c_str.parse::<u32>().ok()?;
            let rows = r_str.parse::<u32>().ok()?;
            if cols < 1 || rows < 1 {
                return None;
            }
            Some(CellSize { cols, rows })
        });
        match parsed {
            Some(size) => out.push(size),
            None => {
                return Err(format!(
                    "sizes are COLSxROWS, space-separated (like \"80x24 120x36\"), not '{tok}'"
                ));
            }
        }
    }
    Ok(out)
}

/// Values accepted by `wall.config optionAsAlt`, unified with [`crate::config::OptionAsAlt`].
pub use crate::config::OptionAsAlt;

const OPTION_AS_ALT_CHOICES: [(OptionAsAlt, &str); 3] = [
    (OptionAsAlt::Auto, "auto"),
    (OptionAsAlt::True, "on"),
    (OptionAsAlt::False, "off"),
];

/// Side of a terminal an Agent View attaches to (unified with [`crate::config::AgentSide`]).
pub use crate::config::AgentSide;

/// Offered Agent View sides in menu order.
pub const AGENT_SIDES: [AgentSide; 4] = [
    AgentSide::Right,
    AgentSide::Left,
    AgentSide::Top,
    AgentSide::Bottom,
];

/// Group arrangement mode (unified with [`crate::config::GroupLayout`]).
pub use crate::config::GroupLayout;

/// A terminal's attached Agent View state as exposed in `snapshot()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalAgentView {
    pub open: bool,
    pub side: AgentSide,
}

/// Per-terminal snapshot fields read by [`menu_items`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuTerminal {
    pub id: String,
    pub name: String,
    pub named: bool,
    pub cols: u32,
    pub rows: u32,
    pub hidden: bool,
    pub group: Option<String>,
    /// Whether the terminal currently has a text selection (`copy` row).
    pub selected: bool,
    pub agent_view: Option<TerminalAgentView>,
    /// The units beside this terminal on its row (strips), left and right, when it
    /// is a unit of its own on one: what "join … on the left/right" joins.
    pub beside: [Option<String>; 2],
}

/// Per-group snapshot fields read by [`menu_items`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuGroup {
    pub id: String,
    pub name: String,
    pub named: bool,
    pub layout: GroupLayout,
    pub columns: u32,
    pub bars: bool,
    pub members: Vec<String>,
}

/// Configuration knobs read when building context menus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuConfig {
    pub option_as_alt: OptionAsAlt,
    pub menu_sizes: String,
    pub snap: bool,
    pub grid_show: bool,
    /// The wall lays its units out in rows (`strips`): the menus offer the strip verbs.
    pub strips: bool,
}

impl Default for MenuConfig {
    fn default() -> Self {
        Self {
            option_as_alt: OptionAsAlt::Auto,
            menu_sizes: "80x24 120x36 160x48".to_string(),
            snap: true,
            grid_show: true,
            strips: false,
        }
    }
}

/// The clip under a canvas menu's point, as the menu lists it (`wall.clip.*`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuClip {
    pub id: String,
    pub pinned: bool,
    /// The wires it holds, each as its two nodes.
    pub wires: Vec<(String, String)>,
}

/// What the menu of an agent's row reads about the agent
/// ([`crate::sidebar::menu_agents`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuAgent {
    /// Its `name` or `name@host`: what `wall.attach` takes.
    pub target: String,
    pub name: String,
    /// Whether it has a live session a terminal can attach to.
    pub attachable: bool,
    /// The terminal on the wall that shows it, if one does.
    pub on_wall: Option<String>,
    /// Its status word (`idle`, `processing`, `waiting`, `ended`, ...): what
    /// its management rows offer ([`agent_manage_items`]).
    pub status: String,
    /// Tool currently awaiting permission approval (passed as `--expect` on approve/deny).
    pub tool: String,
    /// Manager-computed action offers (when present, governs which actions are offered).
    pub offers: Option<crate::fleet::AgentOffers>,
}

/// Wall snapshot state read by [`menu_items`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuState {
    pub focused_id: Option<String>,
    pub selection: Vec<String>,
    /// Currently fullscreen terminal id or group id, if any.
    pub fullscreen: Option<String>,
    pub sidebar_open: bool,
    pub status_window_open: bool,
    pub settings_panel_open: bool,
    pub config: MenuConfig,
    pub terminals: Vec<MenuTerminal>,
    pub groups: Vec<MenuGroup>,
    /// The agents the sidebar lists, for the menu of an agent's row.
    pub agents: Vec<MenuAgent>,
    /// The clip under the canvas menu's point, if any.
    pub clip_here: Option<MenuClip>,
    /// Whether the bus starts agents for the wall (it serves a roster): the menus then offer
    /// a new agent.
    pub starts_agents: bool,
    /// The new-agent form's rows, when the menu shows the form ([`Wall::agent_form_items`]).
    ///
    /// [`Wall::agent_form_items`]: crate::wall::Wall::agent_form_items
    pub agent_form: Option<Vec<MenuItem>>,
}

/// One option chip inside a [`MenuItem::Choice`] row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceOption {
    pub id: String,
    pub label: String,
    pub verb: Option<Vec<String>>,
    pub on: bool,
    pub custom: bool,
}

/// Inline size editor specification attached to the terminal `size` choice row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizeEdit {
    pub verb: Vec<String>,
    pub cols: u32,
    pub rows: u32,
}

/// One row of the context menu (`MenuItem` in `wall/contextMenu.js`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuItem {
    Action {
        id: String,
        label: String,
        verb: Vec<String>,
        detail: Option<String>,
    },
    Hold {
        id: String,
        label: String,
        verb: Vec<String>,
        detail: Option<String>,
    },
    Rename {
        id: String,
        label: String,
        verb: Vec<String>,
        value: String,
        placeholder: String,
    },
    Choice {
        id: String,
        label: String,
        detail: Option<String>,
        options: Vec<ChoiceOption>,
        edit: Option<SizeEdit>,
    },
    /// A labelled text field that is always open (the new-agent form's name, folder, …):
    /// each edit dispatches `verb` with the field's text appended, and Enter dispatches
    /// `submit`.
    Field {
        id: String,
        label: String,
        value: String,
        placeholder: String,
        verb: Vec<String>,
        submit: Vec<String>,
    },
    Sep {
        id: String,
    },
}

impl MenuItem {
    /// Stable item identifier (`"paste"`, `"size"`, `"s0"`, ...).
    pub fn id(&self) -> &str {
        match self {
            Self::Action { id, .. }
            | Self::Hold { id, .. }
            | Self::Rename { id, .. }
            | Self::Choice { id, .. }
            | Self::Field { id, .. }
            | Self::Sep { id } => id,
        }
    }

    /// Whether this item is a visual section separator.
    pub const fn is_sep(&self) -> bool {
        matches!(self, Self::Sep { .. })
    }
}

/// Whether a row's verb leaves the menu open once dispatched: the new-agent form's verbs
/// (opening it, changing a field, starting) belong to the menu itself; the wall closes it
/// when a start succeeds.
pub fn keeps_menu_open(verb: &[String]) -> bool {
    verb.first().is_some_and(|v| v == "wall.agent.form")
}

fn curly_quote(text: &str) -> String {
    format!("“{text}”")
}

fn verb<const N: usize>(parts: [&str; N]) -> Vec<String> {
    parts.into_iter().map(str::to_owned).collect()
}

fn action(
    id: &str,
    label: impl Into<String>,
    cmd: Vec<String>,
    detail: Option<String>,
) -> MenuItem {
    MenuItem::Action {
        id: id.to_owned(),
        label: label.into(),
        verb: cmd,
        detail,
    }
}

fn sep(id: &str) -> MenuItem {
    MenuItem::Sep { id: id.to_owned() }
}

/// Build the menu rows for `target` from `state` and `config` (`menuItems` in `wall/contextMenu.js`).
pub fn menu_items(
    target: &MenuTarget,
    state: &MenuState,
    config: &MenuConfig,
    platform: Platform,
) -> Vec<MenuItem> {
    if let Some(form) = &state.agent_form {
        return form.clone();
    }
    match target {
        MenuTarget::Terminal {
            id,
            part: TerminalPart::Row,
        } => row_items(id, state, config, platform),
        MenuTarget::Terminal { id, .. } => terminal_items(id, state, config, platform),
        MenuTarget::Group { id } => group_items(id, state, platform),
        MenuTarget::Canvas { world } => canvas_items(world.unwrap_or(Point::new(0.0, 0.0)), state),
        MenuTarget::Agent { target } => agent_items(target, state),
    }
}

/// The menu of a terminal's row in the sidebar. For a terminal on the
/// canvas it IS the terminal's own menu ([`terminal_items`]: what a
/// right-click on its body or title bar gives), which already frames it,
/// takes it out of its group, hides and closes it. A hidden terminal has no
/// window to right-click, so its row is the one place it has a menu: show
/// it, rename it, take it out of its group, close it.
fn row_items(
    id: &str,
    state: &MenuState,
    config: &MenuConfig,
    platform: Platform,
) -> Vec<MenuItem> {
    let Some(term) = state.terminals.iter().find(|t| t.id == id) else {
        return Vec::new();
    };
    if !term.hidden {
        return terminal_items(id, state, config, platform);
    }
    let mut items = vec![
        action(
            "show",
            "show",
            verb(["wall.show", id]),
            Some("at its own spot".to_owned()),
        ),
        rename_item(term),
    ];
    if let Some(grp) = group_of(term, state) {
        items.push(leave_item(id, grp));
    }
    if let Some(agent) = agent_on(id, state) {
        items.push(sep("s-agent"));
        items.extend(agent_manage_items(agent));
    }
    items.push(sep("s3"));
    items.push(close_item(id));
    items
}

/// The menu of an agent's row: an agent no terminal's row shows. One a
/// terminal can attach to offers that, alone or with its Agent View; one
/// already shown by a terminal on the wall (hidden, say) offers that
/// terminal and its Agent View. An agent that is neither has no menu.
fn agent_items(target: &str, state: &MenuState) -> Vec<MenuItem> {
    let Some(agent) = state.agents.iter().find(|a| a.target == target) else {
        return Vec::new();
    };
    let mut items = agent_view_items(target, agent);
    if !items.is_empty() {
        items.push(sep("s-agent"));
    }
    items.extend(agent_manage_items(agent));
    items
}

/// The agent shown by terminal `id`, if the list knows one.
fn agent_on<'a>(id: &str, state: &'a MenuState) -> Option<&'a MenuAgent> {
    state
        .agents
        .iter()
        .find(|a| a.on_wall.as_deref() == Some(id))
}

/// What managing an agent offers, by its manager offers (falling back to status
/// when offers were not projected), each run as a first-class `wall.agent.<action> <target>`
/// verb: a prompt it waits on answered yes or no, an ended one revived (on its
/// conversation, re-briefed) or resumed, and any eligible one cleaned up (stopped,
/// its record deleted), held like a close.
pub fn agent_manage_items(agent: &MenuAgent) -> Vec<MenuItem> {
    let action_verb = |what: &str| {
        let mut v = vec![format!("wall.agent.{what}"), agent.target.clone()];
        if matches!(what, "approve" | "deny") && !agent.tool.is_empty() {
            v.push("--expect".to_string());
            v.push(agent.tool.clone());
        }
        v
    };
    let chip = |what: &str, label: &str| ChoiceOption {
        id: what.to_owned(),
        label: label.to_owned(),
        verb: Some(action_verb(what)),
        on: false,
        custom: false,
    };
    let mut items = Vec::new();
    let mut options = Vec::new();
    let cleanup_ready = match &agent.offers {
        Some(offers) => {
            // Never offer unguarded approve/deny when the waiting prompt's tool is unknown.
            if !agent.tool.is_empty() {
                if offers.approve.ready {
                    options.push(chip("approve", "approve"));
                }
                if offers.deny.ready {
                    options.push(chip("deny", "deny"));
                }
            }
            if offers.revive.ready {
                options.push(chip("revive", "revive"));
            }
            if offers.resume.ready {
                options.push(chip("resume", "resume"));
            }
            offers.cleanup.ready
        }
        None => {
            match agent.status.as_str() {
                "waiting" if !agent.tool.is_empty() => {
                    options.push(chip("approve", "approve"));
                    options.push(chip("deny", "deny"));
                }
                "ended" => {
                    options.push(chip("revive", "revive"));
                    options.push(chip("resume", "resume"));
                }
                _ => {}
            }
            true
        }
    };
    if !options.is_empty() {
        items.push(MenuItem::Choice {
            id: "agent-manage".to_owned(),
            label: "agent".to_owned(),
            detail: Some(agent.status.clone()),
            options,
            edit: None,
        });
    }
    if cleanup_ready {
        items.push(MenuItem::Hold {
            id: "agent-cleanup".to_owned(),
            label: format!("clean up {}", curly_quote(&agent.name)),
            verb: action_verb("cleanup"),
            detail: Some(if agent.status == "ended" {
                "hold · deletes its record".to_owned()
            } else {
                "hold · stops it, deletes its record".to_owned()
            }),
        });
    }
    items
}

/// An agent's row's view rows: its terminal, or attaching one.
fn agent_view_items(target: &str, agent: &MenuAgent) -> Vec<MenuItem> {
    match &agent.on_wall {
        Some(id) => vec![
            action(
                "frame",
                "frame its terminal",
                verb(["wall.reveal", id]),
                None,
            ),
            action(
                "agent-view",
                "agent view",
                verb(["wall.agent", id, "toggle"]),
                None,
            ),
        ],
        None if agent.attachable => vec![
            action(
                "attach",
                "attach",
                verb(["wall.attach", target]),
                Some("opens its terminal".to_owned()),
            ),
            action(
                "attach-view",
                "attach with agent view",
                verb(["wall.attach", target, "view"]),
                None,
            ),
        ],
        None => Vec::new(),
    }
}

/// The group `term` is in, if it is in one the state knows.
fn group_of<'a>(term: &MenuTerminal, state: &'a MenuState) -> Option<&'a MenuGroup> {
    term.group
        .as_deref()
        .and_then(|gid| state.groups.iter().find(|g| g.id == gid))
}

fn rename_item(term: &MenuTerminal) -> MenuItem {
    MenuItem::Rename {
        id: "rename".to_owned(),
        label: "rename…".to_owned(),
        verb: verb(["wall.rename", &term.id]),
        value: if term.named {
            term.name.clone()
        } else {
            String::new()
        },
        placeholder: term.name.clone(),
    }
}

fn leave_item(id: &str, group: &MenuGroup) -> MenuItem {
    action(
        "leave",
        format!("take out of {}", curly_quote(&group.name)),
        verb(["wall.group.remove", id]),
        None,
    )
}

/// "join … on the left/right" for a terminal on a row of its own: into the column
/// beside it, or a new column with the terminal beside it (`wall.strip.consume`,
/// the counterpart of taking a member out of its column, which puts it right of it).
fn join_items(term: &MenuTerminal, state: &MenuState, platform: Platform) -> Vec<MenuItem> {
    let sides = [("left", "["), ("right", "]")];
    sides
        .iter()
        .zip(&term.beside)
        .filter_map(|(&(side, key), beside)| {
            let next = beside.as_deref()?;
            let label = match state.groups.iter().find(|g| g.id == next) {
                Some(column) => format!("join {} on the {side}", curly_quote(&column.name)),
                None => format!("make a column with the one on the {side}"),
            };
            Some(action(
                &format!("join-{side}"),
                label,
                verb(["wall.strip.consume", side, &term.id]),
                Some(chord_label(platform, &[key], false)),
            ))
        })
        .collect()
}

fn close_item(id: &str) -> MenuItem {
    MenuItem::Hold {
        id: "close".to_owned(),
        label: "close".to_owned(),
        verb: verb(["wall.close", id]),
        detail: Some("hold · kills the shell".to_owned()),
    }
}

fn terminal_items(
    id: &str,
    state: &MenuState,
    config: &MenuConfig,
    platform: Platform,
) -> Vec<MenuItem> {
    let Some(term) = state.terminals.iter().find(|t| t.id == id) else {
        return Vec::new();
    };
    if term.hidden {
        return Vec::new();
    }

    let group = group_of(term, state);
    let in_selection = state.selection.iter().any(|sel| sel == id);
    let others: Vec<&str> = state
        .selection
        .iter()
        .map(String::as_str)
        .filter(|&sel| sel != id)
        .collect();
    let active_agent_side = term.agent_view.filter(|av| av.open).map(|av| av.side);

    let is_solo_fs = state.fullscreen.as_deref() == Some(id);
    let is_group_fs = group.is_some_and(|g| state.fullscreen.as_deref() == Some(g.id.as_str()));
    let is_fs = is_solo_fs || is_group_fs;

    let mut items = Vec::new();
    if term.selected {
        items.push(action(
            "copy",
            "copy",
            verb(["wall.copy", id]),
            Some(copy_label(platform).to_owned()),
        ));
    }
    items.push(action(
        "paste",
        "paste",
        verb(["wall.paste", id]),
        Some(paste_label(platform).to_owned()),
    ));
    items.push(sep("s0"));

    if is_fs {
        items.push(action(
            "fullscreen-off",
            "exit fullscreen",
            verb(["wall.fullscreen", "off"]),
            Some(chord_label(platform, &["↵"], false)),
        ));
    } else {
        items.push(action("frame", "frame", verb(["wall.reveal", id]), None));
    }
    if is_group_fs {
        items.push(action(
            "fullscreen-pane",
            "fullscreen",
            verb(["wall.fullscreen", "on", id]),
            Some(chord_label(platform, &["↵"], false)),
        ));
    }
    if state.focused_id.as_deref() != Some(id) {
        items.push(action("focus", "focus", verb(["terminal.focus", id]), None));
    }
    if config.strips {
        items.push(action(
            "strip-float",
            "float, or back on its row",
            verb(["wall.strip.float", "toggle", id]),
            None,
        ));
        if group.is_none() {
            items.extend(join_items(term, state, platform));
        }
    }

    items.push(rename_item(term));

    let mut agent_options = Vec::with_capacity(1 + AGENT_SIDES.len());
    agent_options.push(ChoiceOption {
        id: "off".to_owned(),
        label: "off".to_owned(),
        verb: Some(verb(["wall.agent", id, "close"])),
        on: active_agent_side.is_none(),
        custom: false,
    });
    for side in AGENT_SIDES {
        let side_str = side.as_str();
        agent_options.push(ChoiceOption {
            id: side_str.to_owned(),
            label: side_str.to_owned(),
            verb: Some(verb(["wall.agent.side", id, side_str])),
            on: active_agent_side == Some(side),
            custom: false,
        });
    }
    items.push(MenuItem::Choice {
        id: "agent-view".to_owned(),
        label: "agent view".to_owned(),
        detail: None,
        options: agent_options,
        edit: None,
    });

    items.push(sep("s1"));
    items.push(action(
        "select",
        if in_selection {
            "take out of the selection"
        } else {
            "add to the selection"
        },
        verb(["wall.select.toggle", id]),
        None,
    ));

    if let Some(grp) = group {
        items.push(leave_item(id, grp));
    } else {
        if !others.is_empty() {
            let mut group_verb = vec!["wall.group".to_owned()];
            for other in &others {
                if !group_verb[1..].iter().any(|seen| seen == other) {
                    group_verb.push((*other).to_owned());
                }
            }
            group_verb.push(id.to_owned());
            items.push(action(
                "group",
                format!("group with the selection ({})", others.len() + 1),
                group_verb,
                None,
            ));
        } else {
            items.push(action("group", "new group", verb(["wall.group", id]), None));
        }
        if !state.groups.is_empty() {
            let options = state
                .groups
                .iter()
                .map(|g| ChoiceOption {
                    id: g.id.clone(),
                    label: g.name.clone(),
                    verb: Some(verb(["wall.group.add", &g.id, id])),
                    on: false,
                    custom: false,
                })
                .collect();
            items.push(MenuItem::Choice {
                id: "add-to".to_owned(),
                label: "add to".to_owned(),
                detail: None,
                options,
                edit: None,
            });
        }
    }

    items.push(sep("s2"));
    items.push(action(
        "split-down",
        "new terminal below",
        verb(["wall.split", "down", id]),
        Some(chord_label(platform, &["D"], false)),
    ));
    items.push(action(
        "split-right",
        "new column to the right",
        verb(["wall.split", "right", id]),
        Some(chord_label(platform, &["D"], true)),
    ));
    if state.starts_agents {
        items.push(action(
            "new-agent",
            "new agent in this folder…",
            verb(["wall.agent.form", "open", "beside", id]),
            None,
        ));
    }

    // A column member's size is its column's; fullscreen's is fullscreen's.
    let size_owned_elsewhere = group.is_some() || is_solo_fs || is_group_fs;
    if !size_owned_elsewhere {
        items.push(size_item(id, term, config));
    }
    if let Some(agent) = agent_on(id, state) {
        items.push(sep("s-agent"));
        items.extend(agent_manage_items(agent));
    }
    append_tail(&mut items, id, config);
    items
}

/// The size row: the configured sizes, `custom…`, and the current size when
/// it is none of them.
fn size_item(id: &str, term: &MenuTerminal, config: &MenuConfig) -> MenuItem {
    let parsed_sizes = parse_sizes(&config.menu_sizes)
        .expect("MenuConfig.menu_sizes must hold valid COLSxROWS entries");
    let mut size_options: Vec<ChoiceOption> = parsed_sizes
        .into_iter()
        .map(|z| ChoiceOption {
            id: format!("{}x{}", z.cols, z.rows),
            label: format!("{}×{}", z.cols, z.rows),
            verb: Some(vec![
                "terminal.resize".to_owned(),
                id.to_owned(),
                z.cols.to_string(),
                z.rows.to_string(),
            ]),
            on: z.cols == term.cols && z.rows == term.rows,
            custom: false,
        })
        .collect();
    let matches_offer = size_options.iter().any(|opt| opt.on);
    size_options.push(ChoiceOption {
        id: "custom".to_owned(),
        label: "custom…".to_owned(),
        verb: None,
        on: false,
        custom: true,
    });
    MenuItem::Choice {
        id: "size".to_owned(),
        label: "size".to_owned(),
        detail: if matches_offer {
            None
        } else {
            Some(format!("{}×{}", term.cols, term.rows))
        },
        options: size_options,
        edit: Some(SizeEdit {
            verb: verb(["terminal.resize", id]),
            cols: term.cols,
            rows: term.rows,
        }),
    }
}

fn append_tail(items: &mut Vec<MenuItem>, id: &str, config: &MenuConfig) {
    items.push(action(
        "redraw",
        "redraw",
        verb(["terminal.refresh", id]),
        None,
    ));
    let alt_options = OPTION_AS_ALT_CHOICES
        .into_iter()
        .map(|(val, label)| {
            let raw = val.as_str();
            ChoiceOption {
                id: raw.to_owned(),
                label: label.to_owned(),
                verb: Some(verb(["wall.config", "optionAsAlt", raw])),
                on: config.option_as_alt == val,
                custom: false,
            }
        })
        .collect();
    items.push(MenuItem::Choice {
        id: "option-as-alt".to_owned(),
        label: "Option as Alt".to_owned(),
        detail: Some("every terminal".to_owned()),
        options: alt_options,
        edit: None,
    });
    items.push(sep("s3"));
    items.push(action(
        "hide",
        "hide",
        verb(["wall.hide", id]),
        Some("keeps running".to_owned()),
    ));
    items.push(close_item(id));
}

fn group_items(gid: &str, state: &MenuState, platform: Platform) -> Vec<MenuItem> {
    let Some(group) = state.groups.iter().find(|g| g.id == gid) else {
        return Vec::new();
    };
    let shown: Vec<String> = group
        .members
        .iter()
        .filter(|mid| state.terminals.iter().any(|t| t.id == **mid && !t.hidden))
        .cloned()
        .collect();
    let is_fs = state.fullscreen.as_deref() == Some(gid);

    let mut items = Vec::new();
    if is_fs {
        items.push(action(
            "fullscreen-off",
            "exit maximize",
            verb(["wall.maximize", "off"]),
            Some(chord_label(platform, &["↵"], true)),
        ));
    } else {
        items.push(action(
            "frame",
            "frame",
            verb(["wall.group.frame", gid]),
            None,
        ));
        items.push(action(
            "maximize",
            "maximize",
            verb(["wall.maximize", "on", gid]),
            Some(chord_label(platform, &["↵"], true)),
        ));
    }
    if state.config.strips {
        items.push(action(
            "strip-float",
            "float, or back on its row",
            verb(["wall.strip.float", "toggle", gid]),
            None,
        ));
    }

    items.push(MenuItem::Rename {
        id: "rename".to_owned(),
        label: "rename…".to_owned(),
        verb: verb(["wall.group.rename", gid]),
        value: if group.named {
            group.name.clone()
        } else {
            String::new()
        },
        placeholder: group.name.clone(),
    });
    items.push(sep("s1"));

    items.push(MenuItem::Choice {
        id: "layout".to_owned(),
        label: "layout".to_owned(),
        detail: None,
        options: vec![
            ChoiceOption {
                id: "stack".to_owned(),
                label: "stack".to_owned(),
                verb: Some(verb(["wall.group.layout", gid, "stack"])),
                on: group.layout == GroupLayout::Stack,
                custom: false,
            },
            ChoiceOption {
                id: "tabs".to_owned(),
                label: "tabs".to_owned(),
                verb: Some(verb(["wall.group.layout", gid, "tabs"])),
                on: group.layout == GroupLayout::Tabs,
                custom: false,
            },
        ],
        edit: None,
    });

    items.push(sep("s2"));
    if !shown.is_empty() {
        let mut select_verb = vec!["wall.select".to_owned()];
        select_verb.extend(shown.iter().cloned());
        items.push(action("select", "select its terminals", select_verb, None));

        let mut hide_verb = vec!["wall.hide".to_owned()];
        hide_verb.extend(shown);
        items.push(action(
            "hide-all",
            "hide all",
            hide_verb,
            Some("they keep running".to_owned()),
        ));
    }
    items.push(action(
        "ungroup",
        "ungroup",
        verb(["wall.ungroup", gid]),
        Some("members stay put".to_owned()),
    ));

    items
}

fn canvas_items(world: Point, state: &MenuState) -> Vec<MenuItem> {
    let any_shown = state.terminals.iter().any(|t| !t.hidden);
    let mut items = Vec::new();
    // Over a clip: what it holds, each to untie, and the clip itself.
    if let Some(c) = &state.clip_here {
        for (a, b) in &c.wires {
            items.push(action(
                &format!("untie:{a}:{b}"),
                format!("untie {a} — {b}"),
                verb(["wall.clip.untie", &c.id, a, b]),
                Some(c.id.clone()),
            ));
        }
        items.push(action(
            "clip-pin",
            if c.pinned {
                "unpin the clip"
            } else {
                "pin the clip"
            },
            verb(["wall.clip.pin", &c.id, if c.pinned { "off" } else { "on" }]),
            Some("a pinned clip stays when its last wire goes".to_owned()),
        ));
        items.push(action(
            "clip-turn",
            "turn the clip 15°",
            verb(["wall.clip.rotate", &c.id, "+15"]),
            None,
        ));
        items.push(action(
            "clip-remove",
            "remove the clip",
            verb(["wall.clip.remove", &c.id]),
            Some("its wires go back to being bundled".to_owned()),
        ));
        items.push(sep("s-clip"));
    }
    items.push(action(
        "spawn",
        "new terminal here",
        vec![
            "wall.spawn".to_owned(),
            format_hundredths(world.x),
            format_hundredths(world.y),
        ],
        None,
    ));
    if state.starts_agents {
        items.push(MenuItem::Action {
            id: "new-agent".to_owned(),
            label: "new agent here…".to_owned(),
            verb: vec![
                "wall.agent.form".to_owned(),
                "open".to_owned(),
                format_hundredths(world.x),
                format_hundredths(world.y),
            ],
            detail: None,
        });
    }
    if any_shown {
        items.push(action("fit", "fit all", verb(["wall.fit"]), None));
        items.push(action("arrange", "arrange", verb(["wall.arrange"]), None));
        if state.config.strips {
            items.push(action(
                "strip-sort",
                "sort rows by name",
                verb(["wall.strip.sort"]),
                None,
            ));
        }
        items.push(action(
            "select-all",
            "select all",
            verb(["wall.select", "all"]),
            None,
        ));
    }
    items.push(action(
        "tie-wires",
        "tie wires…",
        verb(["wall.clip.draw"]),
        Some("then drag across them (or ⌥⇧-drag)".to_owned()),
    ));
    items.push(sep("s1"));
    items.push(MenuItem::Choice {
        id: "snap".to_owned(),
        label: "snap to grid".to_owned(),
        detail: None,
        options: vec![
            ChoiceOption {
                id: "on".to_owned(),
                label: "on".to_owned(),
                verb: Some(verb(["wall.snap", "on"])),
                on: state.config.snap,
                custom: false,
            },
            ChoiceOption {
                id: "off".to_owned(),
                label: "off".to_owned(),
                verb: Some(verb(["wall.snap", "off"])),
                on: !state.config.snap,
                custom: false,
            },
        ],
        edit: None,
    });
    items.push(MenuItem::Choice {
        id: "grid".to_owned(),
        label: "grid".to_owned(),
        detail: None,
        options: vec![
            ChoiceOption {
                id: "show".to_owned(),
                label: "show".to_owned(),
                verb: Some(verb(["wall.grid", "on"])),
                on: state.config.grid_show,
                custom: false,
            },
            ChoiceOption {
                id: "hide".to_owned(),
                label: "hide".to_owned(),
                verb: Some(verb(["wall.grid", "off"])),
                on: !state.config.grid_show,
                custom: false,
            },
        ],
        edit: None,
    });
    items.push(sep("s2"));
    items.push(action(
        "sidebar",
        if state.sidebar_open {
            "close the sidebar"
        } else {
            "open the sidebar"
        },
        verb([
            "wall.sidebar",
            if state.sidebar_open { "close" } else { "open" },
        ]),
        None,
    ));
    items.push(action(
        "status",
        if state.status_window_open {
            "close the status window"
        } else {
            "open the status window"
        },
        verb([
            "wall.status",
            if state.status_window_open {
                "close"
            } else {
                "open"
            },
        ]),
        None,
    ));
    items.push(action(
        "settings",
        if state.settings_panel_open {
            "close the settings"
        } else {
            "settings…"
        },
        verb([
            "wall.settings",
            if state.settings_panel_open {
                "close"
            } else {
                "open"
            },
        ]),
        None,
    ));

    items
}

/// Round to hundredths with JS `Math.round` tie-toward-+infinity semantics and
/// format without `-0`.
fn format_hundredths(value: f64) -> String {
    let scaled = value * 100.0;
    let rounded_int = if !scaled.is_finite() || scaled == 0.0 {
        scaled
    } else if scaled > 0.0 {
        let floor = scaled.floor();
        if scaled - floor >= 0.5 {
            floor + 1.0
        } else {
            floor
        }
    } else {
        let ceil = scaled.ceil();
        if ceil - scaled > 0.5 {
            ceil - 1.0
        } else {
            ceil
        }
    };
    let hundredths = rounded_int / 100.0;
    let clean = if hundredths == 0.0 { 0.0 } else { hundredths };
    clean.to_string()
}

/// Width and height of a menu box or viewport in CSS pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MenuDimensions {
    pub w: f64,
    pub h: f64,
}

impl MenuDimensions {
    pub const fn new(w: f64, h: f64) -> Self {
        Self { w, h }
    }
}

/// Default viewport edge margin in CSS pixels for [`place_menu`].
pub const DEFAULT_MENU_MARGIN: f64 = 4.0;

/// Place the menu's top-left corner at `at`, flipping before `at` when it would
/// cross the right or bottom edge, and clamping inside [`DEFAULT_MENU_MARGIN`]
/// when neither side fits (`placeMenu` in `wall/contextMenu.js`).
pub fn place_menu(at: Point, size: MenuDimensions, view: MenuDimensions) -> Point {
    place_menu_with_margin(at, size, view, DEFAULT_MENU_MARGIN)
}

/// Like [`place_menu`], with an explicit viewport margin in CSS pixels.
pub fn place_menu_with_margin(
    at: Point,
    size: MenuDimensions,
    view: MenuDimensions,
    margin: f64,
) -> Point {
    fn place_axis(point: f64, extent: f64, viewport: f64, margin: f64) -> f64 {
        if point + extent <= viewport - margin {
            return point;
        }
        if point - extent >= margin {
            return point - extent;
        }
        margin.max(viewport - margin - extent)
    }

    Point {
        x: place_axis(at.x, size.w, view.w, margin),
        y: place_axis(at.y, size.h, view.h, margin),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn term_target(part: TerminalPart) -> MenuTarget {
        MenuTarget::Terminal {
            id: "t1".to_owned(),
            part,
        }
    }

    #[test]
    fn with_strips_on_the_menus_offer_sort_and_float() {
        let mut snap = snap_fixture();
        let canvas = MenuTarget::Canvas {
            world: Some(Point::new(0.0, 0.0)),
        };
        let term = MenuTarget::Terminal {
            id: "t1".to_owned(),
            part: TerminalPart::Body,
        };
        let cfg = MenuConfig::default();
        let off_canvas = menu_items(&canvas, &snap, &cfg, Platform::Mac);
        let off_term = menu_items(&term, &snap, &cfg, Platform::Mac);
        assert!(!non_sep_ids(&off_canvas).contains(&"strip-sort"));
        assert!(!non_sep_ids(&off_term).contains(&"strip-float"));
        snap.config.strips = true;
        let cfg = MenuConfig {
            strips: true,
            ..MenuConfig::default()
        };
        let on_canvas = menu_items(&canvas, &snap, &cfg, Platform::Mac);
        let on_term = menu_items(&term, &snap, &cfg, Platform::Mac);
        assert_eq!(verb_of(&on_canvas, "strip-sort"), ["wall.strip.sort"]);
        assert_eq!(
            verb_of(&on_term, "strip-float"),
            ["wall.strip.float", "toggle", "t1"]
        );
        // Beside nothing, there is nothing to join.
        assert!(!non_sep_ids(&on_term).contains(&"join-left"));
        assert!(!non_sep_ids(&on_term).contains(&"join-right"));
        // t1 beside the column g-1 on its left and t2 on its right: join either.
        let gid = snap.groups[0].id.clone();
        snap.terminals[0].beside = [Some(gid.clone()), Some("t2".to_owned())];
        let beside = menu_items(&term, &snap, &cfg, Platform::Mac);
        assert_eq!(
            verb_of(&beside, "join-left"),
            ["wall.strip.consume", "left", "t1"]
        );
        assert_eq!(
            verb_of(&beside, "join-right"),
            ["wall.strip.consume", "right", "t1"]
        );
        let label_of = |items: &[MenuItem], want: &str| {
            items.iter().find_map(|i| match i {
                MenuItem::Action { id, label, .. } if id == want => Some(label.clone()),
                _ => None,
            })
        };
        assert_eq!(
            label_of(&beside, "join-left").as_deref(),
            Some("join \u{201c}group 1\u{201d} on the left")
        );
        assert_eq!(
            label_of(&beside, "join-right").as_deref(),
            Some("make a column with the one on the right")
        );
        // A column's member is taken out instead (it lands right of its column).
        snap.terminals[2].beside = [Some("t1".to_owned()), None];
        let member = MenuTarget::Terminal {
            id: "t3".to_owned(),
            part: TerminalPart::Body,
        };
        let in_column = menu_items(&member, &snap, &cfg, Platform::Mac);
        assert!(!non_sep_ids(&in_column).contains(&"join-left"));
        assert_eq!(verb_of(&in_column, "leave"), ["wall.group.remove", "t3"]);
        let gid = snap.groups[0].id.clone();
        let group = MenuTarget::Group { id: gid.clone() };
        let on_group = menu_items(&group, &snap, &cfg, Platform::Mac);
        assert_eq!(
            verb_of(&on_group, "strip-float"),
            ["wall.strip.float", "toggle", gid.as_str()]
        );
        snap.config.strips = false;
        let off_group = menu_items(&group, &snap, &cfg, Platform::Mac);
        assert!(!non_sep_ids(&off_group).contains(&"strip-float"));
    }

    fn snap_fixture() -> MenuState {
        MenuState {
            focused_id: None,
            selection: vec!["t2".to_owned()],
            fullscreen: None,
            sidebar_open: false,
            status_window_open: true,
            settings_panel_open: false,
            config: MenuConfig {
                snap: true,
                grid_show: false,
                ..MenuConfig::default()
            },
            terminals: vec![
                MenuTerminal {
                    id: "t1".to_owned(),
                    name: "zsh".to_owned(),
                    named: false,
                    cols: 80,
                    rows: 24,
                    hidden: false,
                    group: None,
                    selected: false,
                    agent_view: None,
                    beside: [None, None],
                },
                MenuTerminal {
                    id: "t2".to_owned(),
                    name: "logs".to_owned(),
                    named: true,
                    cols: 120,
                    rows: 36,
                    hidden: false,
                    group: None,
                    selected: true,
                    agent_view: None,
                    beside: [None, None],
                },
                MenuTerminal {
                    id: "t3".to_owned(),
                    name: "build".to_owned(),
                    named: false,
                    cols: 80,
                    rows: 24,
                    hidden: false,
                    group: Some("g-1".to_owned()),
                    selected: false,
                    agent_view: None,
                    beside: [None, None],
                },
                MenuTerminal {
                    id: "t4".to_owned(),
                    name: "old".to_owned(),
                    named: false,
                    cols: 80,
                    rows: 24,
                    hidden: true,
                    group: Some("g-1".to_owned()),
                    selected: false,
                    agent_view: None,
                    beside: [None, None],
                },
            ],
            groups: vec![MenuGroup {
                id: "g-1".to_owned(),
                name: "group 1".to_owned(),
                named: false,
                layout: GroupLayout::Stack,
                columns: 2,
                bars: false,
                members: vec!["t3".to_owned(), "t4".to_owned()],
            }],
            agents: vec![
                MenuAgent {
                    target: "probe@laptop-2".to_owned(),
                    name: "probe".to_owned(),
                    attachable: true,
                    on_wall: None,
                    status: "idle".to_owned(),
                    tool: String::new(),
                    offers: None,
                },
                MenuAgent {
                    target: "lead@laptop-2".to_owned(),
                    name: "lead".to_owned(),
                    attachable: true,
                    on_wall: Some("t4".to_owned()),
                    status: "waiting".to_owned(),
                    tool: "Bash".to_owned(),
                    offers: None,
                },
                MenuAgent {
                    target: "reviewer@laptop-2".to_owned(),
                    name: "reviewer".to_owned(),
                    attachable: false,
                    on_wall: None,
                    status: "ended".to_owned(),
                    tool: String::new(),
                    offers: None,
                },
            ],
            clip_here: None,
            starts_agents: false,
            agent_form: None,
        }
    }

    fn verb_of<'a>(items: &'a [MenuItem], id: &str) -> &'a [String] {
        match items.iter().find(|it| it.id() == id) {
            Some(
                MenuItem::Action { verb, .. }
                | MenuItem::Hold { verb, .. }
                | MenuItem::Rename { verb, .. },
            ) => verb,
            other => panic!("no verb row '{id}': {other:?}"),
        }
    }

    #[test]
    fn a_sidebar_row_has_its_terminals_own_menu_and_a_hidden_terminal_what_still_applies() {
        let state = snap_fixture();
        let row = |id: &str| {
            menu_items(
                &MenuTarget::Terminal {
                    id: id.to_owned(),
                    part: TerminalPart::Row,
                },
                &state,
                &state.config,
                Platform::Mac,
            )
        };
        let window = |id: &str, part| {
            menu_items(
                &MenuTarget::Terminal {
                    id: id.to_owned(),
                    part,
                },
                &state,
                &state.config,
                Platform::Mac,
            )
        };

        // A terminal on the canvas: its row gives the very rows a
        // right-click on its body or its title bar gives.
        for id in ["t1", "t2", "t3"] {
            let from_row = row(id);
            assert!(!from_row.is_empty(), "{id}");
            for part in [TerminalPart::Body, TerminalPart::Title, TerminalPart::Edge] {
                assert_eq!(from_row, window(id, part), "{id} {part:?}");
            }
        }
        // Those rows already do what the row's own tools do: frame it, take
        // it out of its group, hide it, close it.
        let t3 = row("t3");
        assert_eq!(verb_of(&t3, "frame"), ["wall.reveal", "t3"]);
        assert_eq!(verb_of(&t3, "leave"), ["wall.group.remove", "t3"]);
        assert_eq!(verb_of(&t3, "hide"), ["wall.hide", "t3"]);
        assert_eq!(verb_of(&t3, "close"), ["wall.close", "t3"]);

        // A hidden terminal has no window to right-click: its row is where
        // it has a menu, of what still applies to it.
        assert!(window("t4", TerminalPart::Body).is_empty());
        assert!(window("t4", TerminalPart::Title).is_empty());
        let hidden = row("t4");
        let ids: Vec<&str> = hidden.iter().map(MenuItem::id).collect();
        assert_eq!(
            ids,
            [
                "show",
                "rename",
                "leave",
                "s-agent",
                "agent-manage",
                "agent-cleanup",
                "s3",
                "close"
            ]
        );
        assert_eq!(verb_of(&hidden, "show"), ["wall.show", "t4"]);
        assert_eq!(verb_of(&hidden, "rename"), ["wall.rename", "t4"]);
        assert_eq!(verb_of(&hidden, "leave"), ["wall.group.remove", "t4"]);
        assert!(matches!(
            hidden.iter().find(|it| it.id() == "leave"),
            Some(MenuItem::Action { label, .. }) if label == "take out of “group 1”"
        ));
        assert!(matches!(
            hidden.last(),
            Some(MenuItem::Hold { verb, .. }) if verb == &["wall.close", "t4"]
        ));
        // In no group, it has nothing to leave.
        let mut loose = snap_fixture();
        loose.terminals[3].group = None;
        let ids: Vec<String> = menu_items(
            &MenuTarget::Terminal {
                id: "t4".to_owned(),
                part: TerminalPart::Row,
            },
            &loose,
            &loose.config,
            Platform::Mac,
        )
        .iter()
        .map(|it| it.id().to_owned())
        .collect();
        assert_eq!(
            ids,
            [
                "show",
                "rename",
                "s-agent",
                "agent-manage",
                "agent-cleanup",
                "s3",
                "close"
            ]
        );

        // A terminal that is not there has no rows.
        assert!(row("nope").is_empty());
    }

    #[test]
    fn an_agents_row_offers_to_attach_it_or_the_terminal_that_shows_it() {
        let state = snap_fixture();
        let agent = |target: &str| {
            menu_items(
                &MenuTarget::Agent {
                    target: target.to_owned(),
                },
                &state,
                &state.config,
                Platform::Mac,
            )
        };

        // One a terminal can attach to: attach it, alone or with its Agent View.
        let probe = agent("probe@laptop-2");
        let ids: Vec<&str> = probe.iter().map(MenuItem::id).collect();
        assert_eq!(ids, ["attach", "attach-view", "s-agent", "agent-cleanup"]);
        assert_eq!(verb_of(&probe, "attach"), ["wall.attach", "probe@laptop-2"]);
        assert_eq!(
            verb_of(&probe, "attach-view"),
            ["wall.attach", "probe@laptop-2", "view"]
        );

        // One a terminal on the wall shows (a hidden one, here): that
        // terminal, and its Agent View.
        let lead = agent("lead@laptop-2");
        let ids: Vec<&str> = lead.iter().map(MenuItem::id).collect();
        assert_eq!(
            ids,
            [
                "frame",
                "agent-view",
                "s-agent",
                "agent-manage",
                "agent-cleanup"
            ]
        );
        assert_eq!(verb_of(&lead, "frame"), ["wall.reveal", "t4"]);
        assert_eq!(verb_of(&lead, "agent-view"), ["wall.agent", "t4", "toggle"]);

        // One with no session to attach to (ended): managing it alone.
        let reviewer = agent("reviewer@laptop-2");
        let ids: Vec<&str> = reviewer.iter().map(MenuItem::id).collect();
        assert_eq!(ids, ["agent-manage", "agent-cleanup"]);
        // One that is not listed: no rows.
        assert!(agent("nobody@nowhere").is_empty());
    }

    /// Managing an agent offers what its status / manager offers allow, each through
    /// first-class `wall.agent.<action>` verbs: a waiting one's prompt answered, an ended
    /// one revived or resumed, and any eligible one cleaned up, held like a close; a
    /// terminal showing an agent offers the same in its own menu.
    #[test]
    fn an_agent_is_managed_by_what_its_status_allows() {
        let state = snap_fixture();
        let chips = |items: &[MenuItem]| -> Vec<Vec<String>> {
            match items.iter().find(|it| it.id() == "agent-manage") {
                Some(MenuItem::Choice { options, .. }) => options
                    .iter()
                    .map(|o| o.verb.clone().expect("a chip runs a verb"))
                    .collect(),
                None => Vec::new(),
                other => panic!("not a choice row: {other:?}"),
            }
        };
        let of = |target: &str| {
            agent_manage_items(
                state
                    .agents
                    .iter()
                    .find(|a| a.target == target)
                    .expect("listed"),
            )
        };
        let lead = of("lead@laptop-2");
        assert_eq!(
            chips(&lead),
            [
                strs(["wall.agent.approve", "lead@laptop-2", "--expect", "Bash"]),
                strs(["wall.agent.deny", "lead@laptop-2", "--expect", "Bash"]),
            ]
        );
        let reviewer = of("reviewer@laptop-2");
        assert_eq!(
            chips(&reviewer),
            [
                strs(["wall.agent.revive", "reviewer@laptop-2"]),
                strs(["wall.agent.resume", "reviewer@laptop-2"]),
            ]
        );
        assert!(
            chips(&of("probe@laptop-2")).is_empty(),
            "an idle agent has nothing to answer or bring back"
        );
        // V2: a waiting agent with an unknown/empty tool must not offer unguarded approve/deny.
        let unknown_tool_waiting = MenuAgent {
            target: "mystery@laptop-2".to_owned(),
            name: "mystery".to_owned(),
            attachable: true,
            on_wall: None,
            status: "waiting".to_owned(),
            tool: String::new(),
            offers: None,
        };
        assert!(
            chips(&agent_manage_items(&unknown_tool_waiting)).is_empty(),
            "waiting agent with unknown tool must not offer unguarded approve/deny chips"
        );
        for items in [&lead, &reviewer] {
            assert!(matches!(
                items.last(),
                Some(MenuItem::Hold { verb, .. }) if verb[0] == "wall.agent.cleanup"
            ));
        }

        // A terminal on the canvas that shows an agent offers it in its own menu.
        let mut shown = snap_fixture();
        shown.agents[1].on_wall = Some("t1".to_owned());
        let t1 = menu_items(
            &MenuTarget::Terminal {
                id: "t1".to_owned(),
                part: TerminalPart::Body,
            },
            &shown,
            &shown.config,
            Platform::Mac,
        );
        assert_eq!(
            verb_of(&t1, "agent-cleanup"),
            ["wall.agent.cleanup", "lead@laptop-2"]
        );
        assert_eq!(chips(&t1).len(), 2);
        // One that shows no agent offers none.
        let t2 = menu_items(
            &MenuTarget::Terminal {
                id: "t2".to_owned(),
                part: TerminalPart::Body,
            },
            &state,
            &state.config,
            Platform::Mac,
        );
        assert!(t2
            .iter()
            .all(|it| !matches!(it.id(), "agent-manage" | "agent-cleanup" | "s-agent")));
    }

    fn non_sep_ids(items: &[MenuItem]) -> Vec<&str> {
        items
            .iter()
            .filter(|i| !i.is_sep())
            .map(MenuItem::id)
            .collect()
    }

    fn by_id(items: &[MenuItem]) -> HashMap<&str, &MenuItem> {
        items
            .iter()
            .filter(|i| !i.is_sep())
            .map(|i| (i.id(), i))
            .collect()
    }

    fn strs<const N: usize>(arr: [&str; N]) -> Vec<String> {
        arr.into_iter().map(str::to_owned).collect()
    }

    #[test]
    fn event_policy_first_right_click_ours_again_native_shift_native() {
        let base = ContextEvent::default();
        assert_eq!(
            context_policy(&ContextEvent {
                target: Some(term_target(TerminalPart::Body)),
                ..base.clone()
            })
            .verdict,
            Verdict::Ours
        );
        assert_eq!(
            context_policy(&ContextEvent {
                target: Some(term_target(TerminalPart::Title)),
                ..base.clone()
            })
            .verdict,
            Verdict::Ours
        );
        assert_eq!(
            context_policy(&ContextEvent {
                target: Some(MenuTarget::Group {
                    id: "g-1".to_owned()
                }),
                ..base.clone()
            })
            .verdict,
            Verdict::Ours
        );
        assert_eq!(
            context_policy(&ContextEvent {
                target: Some(MenuTarget::Canvas { world: None }),
                ..base.clone()
            })
            .verdict,
            Verdict::Ours
        );
        assert_eq!(
            context_policy(&ContextEvent {
                target: Some(term_target(TerminalPart::Body)),
                menu_open: true,
                ..base.clone()
            })
            .verdict,
            Verdict::Native
        );
        assert_eq!(
            context_policy(&ContextEvent {
                target: Some(MenuTarget::Canvas { world: None }),
                menu_open: true,
                ..base.clone()
            })
            .verdict,
            Verdict::Native
        );
        assert_eq!(
            context_policy(&ContextEvent {
                target: Some(term_target(TerminalPart::Body)),
                shift_key: true,
                ..base.clone()
            })
            .verdict,
            Verdict::Native
        );
        assert_eq!(
            context_policy(&ContextEvent {
                target: Some(MenuTarget::Canvas { world: None }),
                shift_key: true,
                ..base
            })
            .verdict,
            Verdict::Native
        );
    }

    #[test]
    fn event_policy_focused_reporting_body_is_programs_shift_ours_unfocused_ours() {
        let rep = ContextEvent {
            mouse_reporting: true,
            focused: true,
            ..ContextEvent::default()
        };
        assert_eq!(
            context_policy(&ContextEvent {
                target: Some(term_target(TerminalPart::Body)),
                ..rep.clone()
            })
            .verdict,
            Verdict::Program
        );
        assert_eq!(
            context_policy(&ContextEvent {
                target: Some(term_target(TerminalPart::Body)),
                shift_key: true,
                ..rep.clone()
            })
            .verdict,
            Verdict::Ours
        );
        assert_eq!(
            context_policy(&ContextEvent {
                target: Some(term_target(TerminalPart::Title)),
                ..rep.clone()
            })
            .verdict,
            Verdict::Ours
        );
        assert_eq!(
            context_policy(&ContextEvent {
                target: Some(term_target(TerminalPart::Edge)),
                shift_key: true,
                ..rep.clone()
            })
            .verdict,
            Verdict::Native
        );
        assert_eq!(
            context_policy(&ContextEvent {
                focused: false,
                target: Some(term_target(TerminalPart::Body)),
                ..rep.clone()
            })
            .verdict,
            Verdict::Ours
        );
        assert_eq!(
            context_policy(&ContextEvent {
                focused: false,
                target: Some(term_target(TerminalPart::Body)),
                shift_key: true,
                ..rep.clone()
            })
            .verdict,
            Verdict::Native
        );
        assert_eq!(
            context_policy(&ContextEvent {
                target: Some(term_target(TerminalPart::Body)),
                menu_open: true,
                ..rep
            })
            .verdict,
            Verdict::Native
        );
    }

    #[test]
    fn event_policy_inputs_chrome_native_and_menu_key_ours() {
        let base = ContextEvent::default();
        assert_eq!(
            context_policy(&ContextEvent {
                editable: true,
                ..base.clone()
            })
            .verdict,
            Verdict::Native
        );
        assert_eq!(
            context_policy(&ContextEvent {
                chrome: true,
                ..base.clone()
            })
            .verdict,
            Verdict::Native
        );
        assert_eq!(context_policy(&base).verdict, Verdict::Native);
        assert_eq!(
            context_policy(&ContextEvent {
                editable: true,
                menu_open: true,
                ..base.clone()
            })
            .verdict,
            Verdict::Native
        );
        assert_eq!(
            context_policy(&ContextEvent {
                keyboard: true,
                shift_key: true,
                menu_open: true,
                ..base
            })
            .verdict,
            Verdict::Ours
        );
    }

    #[test]
    fn secondary_press_is_right_button_or_ctrl_click() {
        let no_mods = Mods::default();
        let ctrl = Mods {
            ctrl: true,
            ..Mods::default()
        };
        assert!(is_secondary_press(Button::Right, no_mods));
        assert!(is_secondary_press(Button::Left, ctrl));
        assert!(!is_secondary_press(Button::Left, no_mods));
    }

    #[test]
    fn terminal_menu_lists_expected_items_and_verbs() {
        let snap = snap_fixture();
        let cfg = MenuConfig::default();
        let raw = menu_items(
            &MenuTarget::Terminal {
                id: "t1".to_owned(),
                part: TerminalPart::Body,
            },
            &snap,
            &cfg,
            Platform::Mac,
        );
        assert_eq!(
            non_sep_ids(&raw),
            vec![
                "paste",
                "frame",
                "focus",
                "rename",
                "agent-view",
                "select",
                "group",
                "add-to",
                "split-down",
                "split-right",
                "size",
                "redraw",
                "option-as-alt",
                "hide",
                "close",
            ]
        );
        let items = by_id(&raw);

        let MenuItem::Choice {
            options: agent_opts,
            ..
        } = items["agent-view"]
        else {
            panic!("agent-view must be Choice");
        };
        let agent_pairs: Vec<(&str, bool)> =
            agent_opts.iter().map(|o| (o.id.as_str(), o.on)).collect();
        assert_eq!(
            agent_pairs,
            vec![
                ("off", true),
                ("right", false),
                ("left", false),
                ("top", false),
                ("bottom", false),
            ]
        );
        assert_eq!(
            agent_opts[1].verb,
            Some(strs(["wall.agent.side", "t1", "right"]))
        );

        let MenuItem::Action {
            verb: paste_verb, ..
        } = items["paste"]
        else {
            panic!("paste must be Action");
        };
        assert_eq!(paste_verb, &strs(["wall.paste", "t1"]));

        let raw_t2 = menu_items(
            &MenuTarget::Terminal {
                id: "t2".to_owned(),
                part: TerminalPart::Body,
            },
            &snap,
            &cfg,
            Platform::Mac,
        );
        assert_eq!(&non_sep_ids(&raw_t2)[..2], &["copy", "paste"]);
        let t2_items = by_id(&raw_t2);
        let MenuItem::Action {
            verb: copy_verb, ..
        } = t2_items["copy"]
        else {
            panic!("copy must be Action");
        };
        assert_eq!(copy_verb, &strs(["wall.copy", "t2"]));

        let MenuItem::Action {
            verb: frame_verb, ..
        } = items["frame"]
        else {
            panic!("frame must be Action");
        };
        assert_eq!(frame_verb, &strs(["wall.reveal", "t1"]));

        let MenuItem::Action {
            verb: focus_verb, ..
        } = items["focus"]
        else {
            panic!("focus must be Action");
        };
        assert_eq!(focus_verb, &strs(["terminal.focus", "t1"]));

        assert_eq!(
            items["rename"],
            &MenuItem::Rename {
                id: "rename".to_owned(),
                label: "rename…".to_owned(),
                verb: strs(["wall.rename", "t1"]),
                value: String::new(),
                placeholder: "zsh".to_owned(),
            }
        );

        let MenuItem::Action {
            verb: select_verb, ..
        } = items["select"]
        else {
            panic!("select must be Action");
        };
        assert_eq!(select_verb, &strs(["wall.select.toggle", "t1"]));

        let MenuItem::Action {
            verb: group_verb, ..
        } = items["group"]
        else {
            panic!("group must be Action");
        };
        assert_eq!(group_verb, &strs(["wall.group", "t2", "t1"]));

        let MenuItem::Choice {
            options: add_to_opts,
            ..
        } = items["add-to"]
        else {
            panic!("add-to must be Choice");
        };
        assert_eq!(
            add_to_opts[0].verb,
            Some(strs(["wall.group.add", "g-1", "t1"]))
        );

        let MenuItem::Choice {
            detail: size_detail,
            options: size_opts,
            edit: size_edit,
            ..
        } = items["size"]
        else {
            panic!("size must be Choice");
        };
        let size_labels: Vec<(&str, bool)> =
            size_opts.iter().map(|o| (o.label.as_str(), o.on)).collect();
        assert_eq!(
            size_labels,
            vec![
                ("80×24", true),
                ("120×36", false),
                ("160×48", false),
                ("custom…", false),
            ]
        );
        let last_size = size_opts.last().unwrap();
        assert_eq!(last_size.id, "custom");
        assert!(last_size.custom);
        assert_eq!(
            size_edit,
            &Some(SizeEdit {
                verb: strs(["terminal.resize", "t1"]),
                cols: 80,
                rows: 24,
            })
        );
        assert_eq!(
            size_opts[1].verb,
            Some(strs(["terminal.resize", "t1", "120", "36"]))
        );
        assert_eq!(size_detail, &None);

        let mut odd = snap.clone();
        odd.terminals[0].cols = 100;
        odd.terminals[0].rows = 30;
        let odd_raw = menu_items(
            &MenuTarget::Terminal {
                id: "t1".to_owned(),
                part: TerminalPart::Body,
            },
            &odd,
            &cfg,
            Platform::Mac,
        );
        let MenuItem::Choice {
            detail: odd_detail, ..
        } = by_id(&odd_raw)["size"]
        else {
            panic!("size must be Choice");
        };
        assert_eq!(odd_detail.as_deref(), Some("100×30"));

        let MenuItem::Action {
            verb: redraw_verb, ..
        } = items["redraw"]
        else {
            panic!("redraw must be Action");
        };
        assert_eq!(redraw_verb, &strs(["terminal.refresh", "t1"]));

        let MenuItem::Choice {
            options: opt_alt_opts,
            ..
        } = items["option-as-alt"]
        else {
            panic!("option-as-alt must be Choice");
        };
        let alt_pairs: Vec<(&str, bool)> = opt_alt_opts
            .iter()
            .map(|o| (o.verb.as_ref().unwrap().last().unwrap().as_str(), o.on))
            .collect();
        assert_eq!(
            alt_pairs,
            vec![("auto", true), ("true", false), ("false", false)]
        );

        let MenuItem::Action {
            verb: hide_verb, ..
        } = items["hide"]
        else {
            panic!("hide must be Action");
        };
        assert_eq!(hide_verb, &strs(["wall.hide", "t1"]));

        assert_eq!(
            items["close"],
            &MenuItem::Hold {
                id: "close".to_owned(),
                label: "close".to_owned(),
                verb: strs(["wall.close", "t1"]),
                detail: Some("hold · kills the shell".to_owned()),
            }
        );

        let mut grouped_state = snap.clone();
        grouped_state.focused_id = Some("t3".to_owned());
        grouped_state.selection.clear();
        let grouped_raw = menu_items(
            &MenuTarget::Terminal {
                id: "t3".to_owned(),
                part: TerminalPart::Title,
            },
            &grouped_state,
            &cfg,
            Platform::Mac,
        );
        let grouped = by_id(&grouped_raw);
        assert!(!grouped.contains_key("focus"));
        let MenuItem::Action {
            verb: leave_verb,
            label: leave_label,
            ..
        } = grouped["leave"]
        else {
            panic!("leave must be Action");
        };
        assert_eq!(leave_verb, &strs(["wall.group.remove", "t3"]));
        assert_eq!(leave_label, "take out of “group 1”");
        assert!(!grouped.contains_key("group"));
        assert!(!grouped.contains_key("add-to"));

        assert!(menu_items(
            &MenuTarget::Terminal {
                id: "t4".to_owned(),
                part: TerminalPart::Body,
            },
            &snap,
            &cfg,
            Platform::Mac,
        )
        .is_empty());
        assert!(menu_items(
            &MenuTarget::Terminal {
                id: "nope".to_owned(),
                part: TerminalPart::Body,
            },
            &snap,
            &cfg,
            Platform::Mac,
        )
        .is_empty());

        let empty_sizes_cfg = MenuConfig {
            menu_sizes: String::new(),
            ..cfg
        };
        let no_offers_raw = menu_items(
            &MenuTarget::Terminal {
                id: "t1".to_owned(),
                part: TerminalPart::Body,
            },
            &snap,
            &empty_sizes_cfg,
            Platform::Mac,
        );
        let MenuItem::Choice {
            detail: none_detail,
            options: none_opts,
            ..
        } = by_id(&no_offers_raw)["size"]
        else {
            panic!("size must be Choice");
        };
        let none_ids: Vec<&str> = none_opts.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(none_ids, vec!["custom"]);
        assert_eq!(none_detail.as_deref(), Some("80×24"));
    }

    #[test]
    fn group_header_menu_lists_expected_items_and_verbs() {
        let snap = snap_fixture();
        let cfg = MenuConfig::default();
        let raw = menu_items(
            &MenuTarget::Group {
                id: "g-1".to_owned(),
            },
            &snap,
            &cfg,
            Platform::Mac,
        );
        assert_eq!(
            non_sep_ids(&raw),
            vec!["frame", "maximize", "rename", "layout", "select", "hide-all", "ungroup"]
        );
        let items = by_id(&raw);

        let MenuItem::Choice {
            options: layout_opts,
            ..
        } = items["layout"]
        else {
            panic!("layout must be Choice");
        };
        let layout_pairs: Vec<(Vec<String>, bool)> = layout_opts
            .iter()
            .map(|o| (o.verb.clone().unwrap(), o.on))
            .collect();
        assert_eq!(
            layout_pairs,
            vec![
                (strs(["wall.group.layout", "g-1", "stack"]), true),
                (strs(["wall.group.layout", "g-1", "tabs"]), false),
            ]
        );
        let MenuItem::Action {
            verb: max_verb,
            detail: max_detail,
            ..
        } = items["maximize"]
        else {
            panic!("maximize must be Action");
        };
        assert_eq!(max_verb, &strs(["wall.maximize", "on", "g-1"]));
        assert_eq!(max_detail.as_deref(), Some("⌘⇧↵"));

        let MenuItem::Action {
            verb: hide_all_verb,
            ..
        } = items["hide-all"]
        else {
            panic!("hide-all must be Action");
        };
        assert_eq!(hide_all_verb, &strs(["wall.hide", "t3"]));

        let MenuItem::Action {
            verb: ungroup_verb, ..
        } = items["ungroup"]
        else {
            panic!("ungroup must be Action");
        };
        assert_eq!(ungroup_verb, &strs(["wall.ungroup", "g-1"]));

        let mut tabs_state = snap.clone();
        tabs_state.groups[0].layout = GroupLayout::Tabs;
        let tabs_raw = menu_items(
            &MenuTarget::Group {
                id: "g-1".to_owned(),
            },
            &tabs_state,
            &cfg,
            Platform::Mac,
        );
        let MenuItem::Choice { options, .. } = by_id(&tabs_raw)["layout"] else {
            panic!("layout must be Choice");
        };
        assert!(options.iter().any(|o| o.id == "tabs" && o.on));

        assert!(menu_items(
            &MenuTarget::Group {
                id: "g-9".to_owned(),
            },
            &snap,
            &cfg,
            Platform::Mac,
        )
        .is_empty());
    }

    #[test]
    fn a_canvas_menu_over_a_clip_lists_its_wires_to_untie_and_the_clip_itself() {
        let mut snap = snap_fixture();
        snap.clip_here = Some(MenuClip {
            id: "c-2".to_owned(),
            pinned: false,
            wires: vec![("lead@m2".to_owned(), "ui@m2".to_owned())],
        });
        let raw = menu_items(
            &MenuTarget::Canvas {
                world: Some(Point::new(0.0, 0.0)),
            },
            &snap,
            &MenuConfig::default(),
            Platform::Mac,
        );
        let ids = non_sep_ids(&raw);
        assert_eq!(
            &ids[..4],
            [
                "untie:lead@m2:ui@m2",
                "clip-pin",
                "clip-turn",
                "clip-remove"
            ]
        );
        assert_eq!(
            verb_of(&raw, "untie:lead@m2:ui@m2"),
            ["wall.clip.untie", "c-2", "lead@m2", "ui@m2"]
        );
        assert_eq!(verb_of(&raw, "clip-pin"), ["wall.clip.pin", "c-2", "on"]);
        assert_eq!(
            verb_of(&raw, "clip-turn"),
            ["wall.clip.rotate", "c-2", "+15"]
        );
        assert_eq!(verb_of(&raw, "clip-remove"), ["wall.clip.remove", "c-2"]);
    }

    #[test]
    fn canvas_menu_lists_spawn_fit_select_all_snap_grid_and_panels() {
        let snap = snap_fixture();
        let cfg = MenuConfig::default();
        let raw = menu_items(
            &MenuTarget::Canvas {
                world: Some(Point::new(12.3456, -40.0)),
            },
            &snap,
            &cfg,
            Platform::Mac,
        );
        assert_eq!(
            non_sep_ids(&raw),
            vec![
                "spawn",
                "fit",
                "arrange",
                "select-all",
                "tie-wires",
                "snap",
                "grid",
                "sidebar",
                "status",
                "settings"
            ]
        );
        assert_eq!(verb_of(&raw, "tie-wires"), ["wall.clip.draw"]);
        let items = by_id(&raw);

        let MenuItem::Choice {
            options: snap_opts, ..
        } = items["snap"]
        else {
            panic!("snap must be Choice");
        };
        let snap_pairs: Vec<(Vec<String>, bool)> = snap_opts
            .iter()
            .map(|o| (o.verb.clone().unwrap(), o.on))
            .collect();
        assert_eq!(
            snap_pairs,
            vec![
                (strs(["wall.snap", "on"]), true),
                (strs(["wall.snap", "off"]), false),
            ]
        );

        let MenuItem::Choice {
            options: grid_opts, ..
        } = items["grid"]
        else {
            panic!("grid must be Choice");
        };
        let grid_triples: Vec<(&str, Vec<String>, bool)> = grid_opts
            .iter()
            .map(|o| (o.label.as_str(), o.verb.clone().unwrap(), o.on))
            .collect();
        assert_eq!(
            grid_triples,
            vec![
                ("show", strs(["wall.grid", "on"]), false),
                ("hide", strs(["wall.grid", "off"]), true),
            ]
        );

        let MenuItem::Action {
            label: settings_label,
            verb: settings_verb,
            ..
        } = items["settings"]
        else {
            panic!("settings must be Action");
        };
        assert_eq!(settings_label, "settings…");
        assert_eq!(settings_verb, &strs(["wall.settings", "open"]));

        let MenuItem::Action {
            verb: spawn_verb, ..
        } = items["spawn"]
        else {
            panic!("spawn must be Action");
        };
        assert_eq!(spawn_verb, &strs(["wall.spawn", "12.35", "-40"]));

        let MenuItem::Action { verb: fit_verb, .. } = items["fit"] else {
            panic!("fit must be Action");
        };
        assert_eq!(fit_verb, &strs(["wall.fit"]));

        let MenuItem::Action {
            verb: select_all_verb,
            ..
        } = items["select-all"]
        else {
            panic!("select-all must be Action");
        };
        assert_eq!(select_all_verb, &strs(["wall.select", "all"]));

        let MenuItem::Action {
            verb: sidebar_verb, ..
        } = items["sidebar"]
        else {
            panic!("sidebar must be Action");
        };
        assert_eq!(sidebar_verb, &strs(["wall.sidebar", "open"]));

        let MenuItem::Action {
            label: status_label,
            verb: status_verb,
            ..
        } = items["status"]
        else {
            panic!("status must be Action");
        };
        assert_eq!(status_label, "close the status window");
        assert_eq!(status_verb, &strs(["wall.status", "close"]));

        let mut empty_wall = snap;
        empty_wall.terminals.clear();
        let empty_raw = menu_items(
            &MenuTarget::Canvas { world: None },
            &empty_wall,
            &cfg,
            Platform::Mac,
        );
        assert_eq!(
            non_sep_ids(&empty_raw),
            vec![
                "spawn",
                "tie-wires",
                "snap",
                "grid",
                "sidebar",
                "status",
                "settings"
            ]
        );
    }

    #[test]
    fn custom_size_checks_whole_cols_and_rows_up_to_u16() {
        assert_eq!(check_size("100", " 7 "), Ok(CellSize::new(100, 7)));
        assert_eq!(
            check_size("1", &MAX_CELLS.to_string()),
            Ok(CellSize::new(1, MAX_CELLS))
        );
        assert_eq!(check_size("0", "24"), Err("cols: at least 1".to_owned()));
        assert!(check_size("80", "")
            .unwrap_err()
            .starts_with("rows: a whole number"));
        assert_eq!(
            check_size("8x", "24"),
            Err("cols: '8x' isn't a whole number".to_owned())
        );
        assert_eq!(
            check_size("80", "2.5"),
            Err("rows: '2.5' isn't a whole number".to_owned())
        );
        assert!(check_size("-3", "24")
            .unwrap_err()
            .contains("isn't a whole number"));
        assert!(check_size("80", &(MAX_CELLS + 1).to_string())
            .unwrap_err()
            .starts_with("rows: at most 65535"));
    }

    #[test]
    fn parse_sizes_accepts_ascii_and_unicode_cross_and_rejects_bad_tokens() {
        assert_eq!(
            parse_sizes("80x24 100×30"),
            Ok(vec![CellSize::new(80, 24), CellSize::new(100, 30)])
        );
        assert_eq!(parse_sizes(""), Ok(Vec::new()));
        let bad_word = parse_sizes("80x24 big").unwrap_err();
        assert!(bad_word.starts_with("sizes are COLSxROWS"));
        assert!(bad_word.ends_with("not 'big'"));
        assert!(parse_sizes("0x24").unwrap_err().contains("COLSxROWS"));
    }

    #[test]
    fn place_menu_flips_at_right_and_bottom_edges_and_stays_in_view() {
        let view = MenuDimensions::new(800.0, 600.0);
        let size = MenuDimensions::new(200.0, 300.0);
        assert_eq!(
            place_menu(Point::new(100.0, 100.0), size, view),
            Point::new(100.0, 100.0)
        );
        assert_eq!(
            place_menu(Point::new(700.0, 100.0), size, view),
            Point::new(500.0, 100.0)
        );
        assert_eq!(
            place_menu(Point::new(100.0, 500.0), size, view),
            Point::new(100.0, 200.0)
        );
        assert_eq!(
            place_menu(
                Point::new(150.0, 200.0),
                size,
                MenuDimensions::new(300.0, 400.0)
            ),
            Point::new(96.0, 96.0)
        );
        assert_eq!(
            place_menu(
                Point::new(10.0, 10.0),
                MenuDimensions::new(900.0, 100.0),
                view
            ),
            Point::new(4.0, 10.0)
        );
    }

    #[test]
    fn fullscreen_split_bars_and_non_mac_chord_details_match_js_rules() {
        let mut state = snap_fixture();
        state.fullscreen = Some("g-1".to_owned());
        state.terminals[2].selected = true;
        state.terminals[2].agent_view = Some(TerminalAgentView {
            open: true,
            side: AgentSide::Left,
        });
        let cfg = MenuConfig::default();

        // Tile group in fullscreen: exit fullscreen + fullscreen pane, no size row, Linux/Win chord details (Super).
        let raw_term = menu_items(
            &MenuTarget::Terminal {
                id: "t3".to_owned(),
                part: TerminalPart::Body,
            },
            &state,
            &cfg,
            Platform::Other,
        );
        let items = by_id(&raw_term);
        assert!(!items.contains_key("frame"));
        assert!(!items.contains_key("size"));
        let MenuItem::Action {
            detail: copy_detail,
            ..
        } = items["copy"]
        else {
            panic!("copy must be Action");
        };
        assert_eq!(copy_detail.as_deref(), Some("Super+C"));
        let MenuItem::Action {
            detail: fs_off_detail,
            verb: fs_off_verb,
            ..
        } = items["fullscreen-off"]
        else {
            panic!("fullscreen-off must be Action");
        };
        assert_eq!(fs_off_detail.as_deref(), Some("Super+↵"));
        assert_eq!(fs_off_verb, &strs(["wall.fullscreen", "off"]));
        let MenuItem::Action {
            detail: fs_pane_detail,
            verb: fs_pane_verb,
            ..
        } = items["fullscreen-pane"]
        else {
            panic!("fullscreen-pane must be Action");
        };
        assert_eq!(fs_pane_detail.as_deref(), Some("Super+↵"));
        assert_eq!(fs_pane_verb, &strs(["wall.fullscreen", "on", "t3"]));

        // A maximized column's header: exit maximize, its own chord.
        let max_grp = menu_items(
            &MenuTarget::Group {
                id: "g-1".to_owned(),
            },
            &state,
            &cfg,
            Platform::Other,
        );
        let grp_items = by_id(&max_grp);
        let MenuItem::Action {
            detail: max_off_detail,
            verb: max_off_verb,
            ..
        } = grp_items["fullscreen-off"]
        else {
            panic!("fullscreen-off must be Action");
        };
        assert_eq!(max_off_detail.as_deref(), Some("Super+Shift+↵"));
        assert_eq!(max_off_verb, &strs(["wall.maximize", "off"]));
        assert!(!grp_items.contains_key("maximize"));
        assert!(!grp_items.contains_key("bars"), "no split title-bar choice");
    }

    #[test]
    fn a_tile_members_size_is_its_groups_so_its_menu_offers_no_size_row() {
        let state = snap_fixture();
        let cfg = MenuConfig::default();
        let menu = |id: &str| {
            let target = MenuTarget::Terminal {
                id: id.to_owned(),
                part: TerminalPart::Body,
            };
            by_id(&menu_items(&target, &state, &cfg, Platform::Mac)).contains_key("size")
        };
        assert!(!menu("t3"), "t3 fills its tile's cell");
        assert!(menu("t1"), "a loose terminal keeps its size row");
    }
}
