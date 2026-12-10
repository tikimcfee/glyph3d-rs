//! The primitives a view is made of. Plain data, each serialisable, so a backend draws them
//! and a script can read them (`wallctl` prints a view as JSON).

use serde::Serialize;

/// What a click asks for: a wall verb line, as tokens (`["wall.attach", "lead"]`). A backend
/// reports it; the wall runs it. Text fields append what was typed as one more token.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Intent(pub Vec<String>);

impl Intent {
    /// An intent from verb tokens.
    pub fn verb<I, S>(parts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self(parts.into_iter().map(Into::into).collect())
    }

    /// This intent with `extra` appended as one more token.
    #[must_use]
    pub fn with(&self, extra: impl Into<String>) -> Self {
        let mut parts = self.0.clone();
        parts.push(extra.into());
        Self(parts)
    }
}

/// What a dot, badge or callout says about state. Colour means state and nothing else.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum Tone {
    #[default]
    Neutral,
    Accent,
    /// Working.
    Info,
    /// Needs a person.
    Warn,
    Error,
    Ok,
    /// At rest.
    Idle,
}

/// The icons the shell uses. Each backend draws them its own way.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Icon {
    /// What is on the wall.
    Wall,
    Agents,
    Terminals,
    Tasks,
    Decisions,
    Sessions,
    Friction,
    Practice,
    History,
    Data,
    Usage,
    Settings,
    Help,
    Search,
    Add,
    Back,
    Close,
    More,
    Attach,
    Reveal,
    Check,
    Cross,
    Bus,
    Mode,
    Bell,
}

/// A short label in a tone (a count, a status word).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Badge {
    pub text: String,
    pub tone: Tone,
}

impl Badge {
    pub fn new(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
        }
    }
}

/// Something a person can do: a button in a detail page or toolbar, or a row's hover action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Action {
    pub id: String,
    pub label: String,
    pub icon: Option<Icon>,
    pub tone: Tone,
    /// Drawn filled: the one thing this place is mostly for.
    pub primary: bool,
    pub intent: Intent,
}

impl Action {
    pub fn new(id: impl Into<String>, label: impl Into<String>, intent: Intent) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            tone: Tone::Neutral,
            primary: false,
            intent,
        }
    }

    #[must_use]
    pub const fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }

    #[must_use]
    pub const fn tone(mut self, tone: Tone) -> Self {
        self.tone = tone;
        self
    }

    #[must_use]
    pub const fn primary(mut self) -> Self {
        self.primary = true;
        self
    }
}

/// One line of a list: what it is (title), what it's doing (subtitle), and one dot for its
/// state. Its actions show while it is hovered or selected; a click runs `open`. Its title
/// and subtitle wrap, and the row grows to hold them, unless it is `one_line`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Row {
    pub id: String,
    pub dot: Option<Tone>,
    pub icon: Option<Icon>,
    pub title: String,
    /// Draw the title in the monospace face (an id, a path).
    pub mono_title: bool,
    pub subtitle: Option<String>,
    /// Muted text at the right edge (an age, a host).
    pub meta: Option<String>,
    pub badge: Option<Badge>,
    pub actions: Vec<Action>,
    pub open: Option<Intent>,
    pub selected: bool,
    /// Indent level, for nested rows.
    pub depth: u8,
    /// One line each for the title and the subtitle, cut with `…` (the whole text shows on
    /// hover): for a list whose rows are its layout, where a wrapped row would read worse.
    pub one_line: bool,
    /// A fill bar under the text (a quota's use).
    pub meter: Option<Meter>,
}

/// How full something is, as a bar in a tone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Meter {
    /// Per mille: 0 empty, 1000 full; over 1000 is over its limit (drawn full).
    pub permille: u32,
    pub tone: Tone,
}

impl Meter {
    /// A meter `share` full (`1.0` is full), clamped at zero.
    pub fn of(share: f32, tone: Tone) -> Self {
        let permille = if share.is_finite() {
            (share.max(0.0) * 1000.0).round().min(u32::MAX as f32) as u32
        } else {
            0
        };
        Self { permille, tone }
    }
}

/// One option of a segmented toggle (a sort order, a filter).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Choice {
    pub id: String,
    pub label: String,
    pub on: bool,
    pub intent: Intent,
}

/// A search or filter field. Each edit runs `intent` with the text appended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SearchField {
    pub id: String,
    pub value: String,
    pub placeholder: String,
    pub intent: Intent,
}

/// What sits above a list: a search field, a segmented toggle, a few actions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Toolbar {
    pub search: Option<SearchField>,
    pub segments: Vec<Choice>,
    pub actions: Vec<Action>,
}

/// A titled group of rows that folds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Section {
    pub id: String,
    pub title: String,
    pub count: Option<usize>,
    pub collapsed: bool,
    /// What clicking the header asks for (fold or unfold); `None`: it doesn't fold.
    pub toggle: Option<Intent>,
    pub rows: Vec<Row>,
    /// Shown when the section has no rows.
    pub empty: Option<String>,
}

/// Sections of rows under a toolbar.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ListView {
    pub toolbar: Toolbar,
    pub sections: Vec<Section>,
    /// Shown when there are no sections.
    pub empty: Option<String>,
}

/// A labelled value in a detail page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Fact {
    pub label: String,
    pub value: String,
    pub mono: bool,
    pub tone: Option<Tone>,
    /// The value is a link to this.
    pub link: Option<Intent>,
}

impl Fact {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            mono: false,
            tone: None,
            link: None,
        }
    }

    #[must_use]
    pub const fn mono(mut self) -> Self {
        self.mono = true;
        self
    }
}

/// One part of a detail page or modal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum Block {
    /// A two-column grid of labelled values.
    Facts(Vec<Fact>),
    /// Something that wants attention, with what to do about it.
    Callout {
        tone: Tone,
        title: String,
        body: Option<String>,
        /// The body is output or an id (monospace), not prose.
        mono: bool,
        actions: Vec<Action>,
    },
    /// Prose, or monospace output.
    Text {
        title: Option<String>,
        body: String,
        mono: bool,
    },
    /// A titled list of rows (an agent's tasks, its helpers).
    Rows {
        title: String,
        rows: Vec<Row>,
        empty: Option<String>,
    },
    /// A text a person types (an answer, a note). The view holds its value; each edit runs
    /// `intent` with the text appended, as a search field does.
    Field(FieldBlock),
    /// A file a person edits: monospace, as many lines as it has (Tab indents), wrapping at
    /// the page's width like every text. The view holds its value; each edit runs `intent`
    /// with the whole text appended.
    Editor(EditorBlock),
}

/// A file's text being edited in a detail page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EditorBlock {
    pub id: String,
    pub title: Option<String>,
    pub value: String,
    pub intent: Intent,
}

/// A text field in a detail page or dialog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FieldBlock {
    pub id: String,
    pub title: Option<String>,
    pub value: String,
    pub placeholder: String,
    /// Several lines (Enter starts a new one).
    pub multiline: bool,
    pub intent: Intent,
}

/// One thing, in full: a header, its actions, then blocks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Detail {
    /// Back to the list it was opened from.
    pub back: Option<Intent>,
    pub title: String,
    pub subtitle: Option<String>,
    pub dot: Option<Tone>,
    pub badge: Option<Badge>,
    pub actions: Vec<Action>,
    pub blocks: Vec<Block>,
}

/// What a side panel shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum PanelBody {
    List(ListView),
    Detail(Detail),
}

/// The narrowest a person can drag the side panel, in px.
pub const PANEL_MIN_WIDTH: u32 = 240;
/// The widest, in px (a backend keeps some of the canvas besides).
pub const PANEL_MAX_WIDTH: u32 = 1600;

/// The side panel: the open view's title, its actions, and a list or a detail page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Panel {
    pub id: String,
    pub title: String,
    pub actions: Vec<Action>,
    pub body: PanelBody,
    /// Drawn at the detail width (a detail page needs the room).
    pub wide: bool,
    /// The width in px a person dragged it to; `None`: the theme's (the detail width when
    /// `wide`).
    pub width: Option<u32>,
    /// What its edge's drag sends, with the new width in px appended (`default` on a double
    /// click); `None`: it doesn't resize.
    pub resize: Option<Intent>,
}

/// One view in the activity bar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ActivityItem {
    pub id: String,
    pub icon: Icon,
    pub label: String,
    pub badge: Option<Badge>,
    pub active: bool,
    pub intent: Intent,
}

/// The rail of views at the shell's edge: views at the top, settings and help at the bottom.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ActivityBar {
    pub top: Vec<ActivityItem>,
    pub bottom: Vec<ActivityItem>,
    /// Each view's name beside its icon (`false`: icons only).
    pub wide: bool,
    /// What widens or narrows it; `None`: it doesn't.
    pub toggle: Option<Intent>,
}

/// One entry of a click menu.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MenuEntry {
    pub label: String,
    pub detail: Option<String>,
    pub tone: Tone,
    pub intent: Intent,
}

/// One item of the status bar: a click runs `intent`, or opens `menu` when it has one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct StatusItem {
    pub id: String,
    pub icon: Option<Icon>,
    pub dot: Option<Tone>,
    pub text: String,
    pub tooltip: Option<String>,
    pub intent: Option<Intent>,
    pub menu: Vec<MenuEntry>,
}

/// The bar along the shell's bottom edge.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct StatusBar {
    pub left: Vec<StatusItem>,
    pub right: Vec<StatusItem>,
}

/// A floating note: an error or an alert, with what to do about it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Toast {
    pub id: String,
    pub tone: Tone,
    pub title: String,
    pub body: Option<String>,
    pub actions: Vec<Action>,
}

/// A dialog over a dimmed canvas.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Modal {
    pub id: String,
    pub title: String,
    pub blocks: Vec<Block>,
    pub actions: Vec<Action>,
    /// Escape, the close button and a click on the scrim.
    pub dismiss: Intent,
}

/// Everything the shell draws over the canvas.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Shell {
    pub activity: ActivityBar,
    pub panel: Option<Panel>,
    pub status: StatusBar,
    pub toasts: Vec<Toast>,
    pub modal: Option<Modal>,
}
