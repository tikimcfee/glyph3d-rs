//! A terminal emulator behind one seam: a terminal's bytes in, a
//! [`term_cells::Screen`] out.
//!
//! `g3d-termd` owns each PTY, keeps scrollback, encodes input, and answers
//! terminal queries itself. [`Vt`] is the passive viewer on the app side: it
//! streams `REPAINT` and `OUTPUT` byte slices of arbitrary chunking through
//! upstream `g3d-vt` (see `NOTICE`), discards any emulator query replies as
//! they arrive, buffers host side-channel events in a small bounded ring
//! ([`Vt::take_events`] / [`Vt::drain_events`]), keeps only the visible screen
//! (`max_scrollback = 0`), and resolves packed 8-byte cells via
//! [`g3d_vt::RowView`] into final sRGB colours on a [`term_cells::Screen`],
//! touching only rows that changed.

pub use g3d_vt::cell_width;

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::BuildHasher;

use g3d_vt::{
    default_palette, ActiveScreen, CursorStyle, Mode, MouseFormat as VtMouseFormat,
    MouseTracking as VtMouseTracking, Rgb, RowView, Stream, Style, StyleColor, StyleFlags,
    TermEvent, Terminal, Underline,
};
use term_cells::{
    attrs, diff_row_against_blank, diff_row_span, rgb, union_col_span, Cell, ColorSpec, Cursor,
    CursorShape, LinkSpan, Modes, MouseFormat, MouseTracking, Screen, SemanticStyle, StyleEntry,
    StyleResolver, CLUSTER_BASE,
};

// Pin `g3d_vt::StyleFlags`, `g3d_vt::Underline`, and `g3d_vt::CLUSTER_BASE`
// bit-for-bit against `term_cells::attrs` so `Style::wire_attrs()` can be used
// directly without per-bit remapping.
const _: () = {
    assert!(StyleFlags::BOLD == attrs::BOLD);
    assert!(StyleFlags::FAINT == attrs::DIM);
    assert!(StyleFlags::ITALIC == attrs::ITALIC);
    assert!(StyleFlags::BLINK == attrs::BLINK);
    assert!(StyleFlags::INVERSE == attrs::INVERSE);
    assert!(StyleFlags::INVISIBLE == attrs::CONCEAL);
    assert!(StyleFlags::STRIKETHROUGH == attrs::STRIKE);
    assert!(StyleFlags::OVERLINE == attrs::OVERLINE);
    assert!(StyleFlags::UNDERLINE_SHIFT == attrs::UNDERLINE_SHIFT);
    assert!(StyleFlags::UNDERLINE_MASK == attrs::UNDERLINE_MASK);
    assert!(StyleFlags::UNDERLINE_COLOR == attrs::UNDERLINE_COLOR);
    assert!(Underline::None as u16 == attrs::UNDERLINE_NONE);
    assert!(Underline::Single as u16 == attrs::UNDERLINE_SINGLE);
    assert!(Underline::Double as u16 == attrs::UNDERLINE_DOUBLE);
    assert!(Underline::Curly as u16 == attrs::UNDERLINE_CURLY);
    assert!(Underline::Dotted as u16 == attrs::UNDERLINE_DOTTED);
    assert!(Underline::Dashed as u16 == attrs::UNDERLINE_DASHED);
    assert!(g3d_vt::CLUSTER_BASE == CLUSTER_BASE);
};

/// Upper bound on distinct multi-codepoint grapheme clusters interned per
/// [`Vt`] instance (matching `core/cellClusters.js`'s `CLUSTER_LIMIT_DEFAULT`).
/// Past this limit a cluster degrades gracefully to its base scalar rather than
/// growing `Screen::clusters` without bound, until the next [`Vt::fill`], which
/// starts the table again from the clusters then on screen.
const CLUSTER_LIMIT: usize = 65_536;

/// Threshold at which [`Vt::fill`] compacts unreferenced entries out of
/// [`Screen::styles`], remapping [`Screen::cells`] in place.
const STYLE_COMPACT_MIN: usize = 4096;

/// Hash-bucket index into an external `Vec<String>` that avoids duplicating
/// string keys on the heap. Lookups verify exact string equality against the
/// backing slice, with an overflow list for rare 64-bit hash collisions.
#[derive(Default)]
struct StrIndex {
    hasher: RandomState,
    primary: HashMap<u64, u32>,
    collisions: Vec<(u64, u32)>,
}

impl StrIndex {
    #[inline]
    fn hash_str(&self, s: &str) -> u64 {
        self.hasher.hash_one(s)
    }

    #[inline]
    fn get_with_hash(&self, table: &[String], hash: u64, s: &str) -> Option<u32> {
        let &first = self.primary.get(&hash)?;
        if table.get(first as usize).is_some_and(|t| t == s) {
            return Some(first);
        }
        for &(h, idx) in &self.collisions {
            if h == hash && table.get(idx as usize).is_some_and(|t| t == s) {
                return Some(idx);
            }
        }
        None
    }

    #[inline]
    fn insert_hash(&mut self, hash: u64, idx: u32) {
        if let std::collections::hash_map::Entry::Vacant(v) = self.primary.entry(hash) {
            v.insert(idx);
        } else {
            self.collisions.push((hash, idx));
        }
    }

    fn clear(&mut self) {
        self.primary.clear();
        self.collisions.clear();
    }
}

/// Host-facing side-channel events produced by the terminal stream.
///
/// Buffered in a bounded ring inside [`Vt`] (evicting the oldest unread entry
/// past 256 events, so a caller that ignores events never grows memory).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VtEvent {
    /// `BEL` (`0x07`).
    Bell,
    /// `OSC 52` clipboard write (`ESC ] 52 ; selection ; <base64> ST`),
    /// decoded as UTF-8. `selection` is the target byte (`b'c'` clipboard,
    /// `b'p'` primary, etc.).
    ClipboardWrite { selection: u8, text: String },
    /// `OSC 52` clipboard read request (`ESC ] 52 ; selection ; ? ST`).
    ClipboardRead { selection: u8 },
    /// `OSC 7` working-directory report (`ESC ] 7 ; <url> ST`).
    PwdChanged(String),
    /// `OSC 0` / `OSC 2` window title update.
    TitleChanged(String),
    /// `OSC 9` / `OSC 777` desktop notification.
    Notification { title: String, body: String },
}

impl VtEvent {
    fn from_term_event(event: TermEvent) -> Option<Self> {
        match event {
            TermEvent::Bell => Some(Self::Bell),
            TermEvent::ClipboardSet { kind, text } => Some(Self::ClipboardWrite {
                selection: kind,
                text,
            }),
            TermEvent::ClipboardRead { kind } => Some(Self::ClipboardRead { selection: kind }),
            TermEvent::PwdChanged(url) => Some(Self::PwdChanged(url)),
            TermEvent::TitleChanged(title) => Some(Self::TitleChanged(title)),
            TermEvent::Notification { title, body } => Some(Self::Notification { title, body }),
            TermEvent::Reset => None,
        }
    }
}

/// Colour policy for a [`Vt`] terminal: 16-colour ANSI palette, default
/// foreground, background, and cursor colours, plus standard-palette bold
/// brightening.
///
/// Every colour uses [`term_cells::rgba`] packing (`0xAABBGGRR`, opaque alpha
/// `0xff`, as produced by [`term_cells::rgb`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theme {
    /// ANSI 16-colour palette (`0..8` standard, `8..16` bright).
    pub palette: [u32; 16],
    /// Default text colour when a cell names no foreground.
    pub fg: u32,
    /// Default panel colour behind cells with no explicit fill.
    pub bg: u32,
    /// Default cursor colour (before any `OSC 12` override).
    pub cursor: u32,
    /// When `true`, `SGR 1` (`BOLD`) on standard palette indices `0..8`
    /// resolves to bright indices `8..16` (defaults to `false`, matching the JS
    /// wall's `BOLD_IS_BRIGHT_DEFAULT`).
    pub bold_is_bright: bool,
}

impl Default for Theme {
    fn default() -> Self {
        // Matches the browser wall's terminal theme:
        // - 16 ANSI colours: `packages/glyph3d-core/src/collections/terminalPalette.js` (`ANSI_16`)
        // - Default foreground (`#cccccc`): `terminalPalette.js` (`RESET_FG = {0.8, 0.8, 0.8}`)
        // - Default background (`#0a0a1e`): `collections/TerminalGrid.js` (`backgroundColor ?? 0x0a0a1e`)
        // - Default cursor (`#6ee7a0`): `collections/TerminalGrid.js` (`TERMINAL_CURSOR_DEFAULTS.color`)
        // - `bold_is_bright` (`false`): `collections/TerminalEmulator.js` (`BOLD_IS_BRIGHT_DEFAULT`)
        Self {
            palette: [
                rgb(0x00, 0x00, 0x00), // 0: black
                rgb(0xb3, 0x1a, 0x1a), // 1: red
                rgb(0x1a, 0xb3, 0x1a), // 2: green
                rgb(0xb3, 0xb3, 0x1a), // 3: yellow
                rgb(0x1a, 0x1a, 0xe6), // 4: blue
                rgb(0xb3, 0x1a, 0xb3), // 5: magenta
                rgb(0x1a, 0xb3, 0xb3), // 6: cyan
                rgb(0xbf, 0xbf, 0xbf), // 7: white (light grey)
                rgb(0x66, 0x66, 0x66), // 8: bright black (dark grey)
                rgb(0xff, 0x4d, 0x4d), // 9: bright red
                rgb(0x4d, 0xff, 0x4d), // 10: bright green
                rgb(0xff, 0xff, 0x4d), // 11: bright yellow
                rgb(0x66, 0x66, 0xff), // 12: bright blue
                rgb(0xff, 0x4d, 0xff), // 13: bright magenta
                rgb(0x4d, 0xff, 0xff), // 14: bright cyan
                rgb(0xff, 0xff, 0xff), // 15: bright white
            ],
            fg: rgb(0xcc, 0xcc, 0xcc),
            bg: rgb(0x0a, 0x0a, 0x1e),
            cursor: rgb(0x6e, 0xe7, 0xa0),
            bold_is_bright: false,
        }
    }
}

/// Scope of vertical scrolling recorded between two [`Vt::fill`] calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrollScope {
    /// No vertical scroll occurred since the previous fill.
    #[default]
    None,
    /// Every scroll since the previous fill covered the whole screen
    /// (`0..rows`, full width), shifting all rows upward by
    /// [`FillDelta::scrolled_top`].
    FullScreen,
    /// Scrolling occurred within margins (`DECSTBM` / `DECSLRM`), downward
    /// (`RI` / `CSI T` / `CSI L`), or via `CSI M` line deletion, so the screen
    /// as a whole did not shift uniformly upward.
    Margins,
}

/// Per-fill delta describing how [`Vt::fill`] moved or rewrote cells since the
/// previous fill of the same [`Screen`].
///
/// Borrowed without allocation via [`Vt::last_fill_delta`] after [`Vt::fill`],
/// or directly via [`Vt::fill_delta`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FillDelta {
    /// Whether anything on [`Screen`] changed (the boolean [`Vt::fill`] returns).
    pub changed: bool,
    /// Whether the grid resized since the previous fill.
    pub resized: bool,
    /// Number of rows scrolled off row `0` (the top of the screen) since the
    /// previous fill.
    pub scrolled_top: u32,
    /// Whether scrolling since the previous fill covered the whole screen or
    /// was confined to margins.
    pub scroll_scope: ScrollScope,
    rewritten_cols: Vec<(u16, u16)>,
}

impl FillDelta {
    /// True when scrolling since the previous fill was confined to margins
    /// (`scroll_scope == ScrollScope::Margins`).
    pub fn within_margins(&self) -> bool {
        self.scroll_scope == ScrollScope::Margins
    }

    /// Per-row half-open column ranges `(lo, hi)` (`0..rows`) of cells that
    /// were rewritten in place (text, attributes, or colour) rather than
    /// carried unchanged by a whole-screen scroll. `(0, 0)` (or `lo >= hi`)
    /// means no cell on that row was rewritten in place.
    pub fn rewritten_cols(&self) -> &[(u16, u16)] {
        &self.rewritten_cols
    }

    /// Half-open column range `(lo, hi)` rewritten in place on `row`
    /// (`(0, 0)` when unchanged or out of bounds).
    pub fn row_rewritten_cols(&self, row: u16) -> (u16, u16) {
        self.rewritten_cols
            .get(usize::from(row))
            .copied()
            .unwrap_or((0, 0))
    }
}

/// Passive VT emulator turning a byte stream into a [`term_cells::Screen`].
pub struct Vt {
    stream: Stream,
    terminal: Terminal,
    bold_is_bright: bool,
    resolver: StyleResolver,
    style_ids: HashMap<SemanticStyle, u16>,
    old_styles_scratch: Vec<StyleEntry>,
    clusters: Vec<String>,
    cluster_ids: StrIndex,
    row_scratch: Vec<Cell>,
    link_spans_scratch: Vec<LinkSpan>,
    link_uris_scratch: Vec<String>,
    link_remap_scratch: Vec<u32>,
    /// Per-active-row `(row_id, row_gen)` stamps observed on the most recent
    /// [`Vt::fill`] call, used to skip unchanged rows in O(1) without mutating
    /// `g3d_vt::Screen`.
    last_row_stamps: Vec<(u64, u64)>,
    /// `(screen.cells.as_ptr() as usize, screen.generation, screen.styles_gen,
    /// screen.styles.len())` produced by the most recent [`Vt::fill`] call on this
    /// instance, enabling both an O(1) idle fast path and safe per-row dirty skipping
    /// when filling the same [`Screen`] incrementally.
    last_filled: Option<(usize, u64, u64, usize)>,
    last_delta: FillDelta,
    last_delta_has_rewrites: bool,
    reported_parse_errors: u64,
}

impl Vt {
    /// Create a passive emulator of `cols` by `rows` cells (each clamped to at
    /// least `1`) with zero scrollback and `theme` as its colour baseline.
    pub fn new(cols: u16, rows: u16, theme: &Theme) -> Self {
        let cols_usize = usize::from(cols.max(1));
        let rows_usize = usize::from(rows.max(1));
        let mut terminal = Terminal::with_scrollback(cols_usize, rows_usize, 0);
        terminal.passive = true;
        apply_theme_baseline(&mut terminal, theme, true);
        let resolver = build_terminal_resolver(&terminal, theme.bold_is_bright);
        let mut style_ids = HashMap::new();
        style_ids.insert(SemanticStyle::BLANK, 0);
        Self {
            stream: Stream::new(),
            terminal,
            bold_is_bright: theme.bold_is_bright,
            resolver,
            style_ids,
            old_styles_scratch: Vec::new(),
            clusters: Vec::new(),
            cluster_ids: StrIndex::default(),
            row_scratch: Vec::with_capacity(cols_usize),
            link_spans_scratch: Vec::new(),
            link_uris_scratch: Vec::new(),
            link_remap_scratch: Vec::new(),
            last_row_stamps: vec![(0, 0); rows_usize],
            last_filled: None,
            last_delta: FillDelta {
                rewritten_cols: vec![(0, 0); rows_usize],
                ..FillDelta::default()
            },
            last_delta_has_rewrites: false,
            reported_parse_errors: 0,
        }
    }

    /// Update the colour theme baseline while preserving any active `OSC`
    /// dynamic overrides (`OSC 4/10/11/12`) set by the running program.
    pub fn set_theme(&mut self, theme: &Theme) {
        apply_theme_baseline(&mut self.terminal, theme, false);
        self.bold_is_bright = theme.bold_is_bright;
    }

    /// Current grid width in columns.
    pub fn cols(&self) -> u16 {
        self.terminal.cols() as u16
    }

    /// Current grid height in rows.
    pub fn rows(&self) -> u16 {
        self.terminal.rows() as u16
    }

    /// Resolved cursor colour (`OSC 12` override if active, else `theme.cursor`
    /// when its alpha is non-zero, else `0` meaning none was named so the host
    /// draws its own; also written into [`Screen::cursor_color`] by [`Vt::fill`]).
    pub fn cursor_color(&self) -> u32 {
        match self.terminal.cursor_color.or(self.terminal.base_cursor) {
            Some(color) => pack_rgb(color),
            None => 0,
        }
    }

    /// Latest working directory reported by the shell via `OSC 7` (empty if
    /// none has been reported, or after `RIS` `ESC c`).
    pub fn pwd(&self) -> &str {
        &self.terminal.pwd
    }

    /// `OSC 8` hyperlink URI under cell `(col, row)` on the active screen, if
    /// any. Landing on the right half of a wide character resolves its head.
    pub fn hyperlink(&self, col: u16, row: u16) -> Option<&str> {
        self.terminal
            .cell_hyperlink(usize::from(col), usize::from(row))
    }

    /// Current live [`term_cells::Modes`] of the emulator (callable immediately
    /// after [`Vt::feed`] before [`Vt::fill`] runs).
    pub fn modes(&self) -> Modes {
        Modes {
            alt_screen: self.terminal.active == ActiveScreen::Alternate,
            mouse: to_mouse_tracking(self.terminal.mouse_tracking),
            mouse_format: to_mouse_format(self.terminal.mouse_format),
            bracketed_paste: self.terminal.modes.get(Mode::BracketedPaste),
            app_cursor: self.terminal.modes.get(Mode::CursorKeys),
            focus_events: self.terminal.modes.get(Mode::FocusEvent),
            kitty_keyboard: self.terminal.kitty_flags(),
            synchronized_output: self.terminal.modes.get(Mode::SynchronizedOutput),
        }
    }

    /// Whether synchronized output (`DECSET ?2026`) is currently open, asking
    /// the host to hold frame presentation until `?2026l` (or a timeout/resize).
    pub fn synchronized_output(&self) -> bool {
        self.terminal.modes.get(Mode::SynchronizedOutput)
    }

    /// Active mouse coordinate encoding format (`DECSET 1005/1006/1015/1016`).
    pub fn mouse_format(&self) -> MouseFormat {
        to_mouse_format(self.terminal.mouse_format)
    }

    /// Whether focus-in / focus-out reporting (`DECSET ?1004`) is active.
    pub fn focus_events(&self) -> bool {
        self.terminal.modes.get(Mode::FocusEvent)
    }

    /// Active screen's current Kitty keyboard protocol flags (`0..=31`).
    pub fn kitty_keyboard(&self) -> u8 {
        self.terminal.kitty_flags()
    }

    /// Active xterm `modifyOtherKeys` level (`0..=2`, `CSI > 4 ; Pv m`).
    pub fn modify_other_keys(&self) -> u8 {
        self.terminal.modify_other_keys
    }

    /// Whether any host side-channel events ([`VtEvent`]) are queued.
    pub fn has_events(&self) -> bool {
        self.terminal
            .events
            .iter()
            .any(|e| !matches!(e, TermEvent::Reset))
    }

    /// Drain all queued [`VtEvent`]s in arrival order without allocating a `Vec`.
    pub fn drain_events(&mut self) -> impl Iterator<Item = VtEvent> + '_ {
        self.terminal
            .events
            .drain(..)
            .filter_map(VtEvent::from_term_event)
    }

    /// Take all queued [`VtEvent`]s in arrival order.
    pub fn take_events(&mut self) -> Vec<VtEvent> {
        self.drain_events().collect()
    }

    /// Feed raw terminal bytes (`REPAINT` or `OUTPUT`) in order. Escape and
    /// UTF-8 sequences split across calls are reassembled seamlessly.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.stream.process(bytes, &mut self.terminal);
        self.terminal.outbound.clear();
    }

    /// Cumulative malformed UTF-8 and malformed/aborted VT escape sequence
    /// errors observed by this [`Vt`] instance since creation.
    pub fn parse_errors(&self) -> u64 {
        self.stream.errors()
    }

    /// Drains the count of malformed UTF-8 and malformed/aborted VT escape
    /// sequence errors observed since the previous call (or [`Vt::new`]),
    /// while keeping [`Self::parse_errors`] cumulative.
    pub fn take_parse_errors(&mut self) -> u64 {
        let total = self.stream.errors();
        let delta = total.saturating_sub(self.reported_parse_errors);
        self.reported_parse_errors = total;
        delta
    }

    /// Resize the visible grid to `cols` by `rows` (each clamped to at least
    /// `1`), reflowing soft-wrapped lines on the primary screen and clamping on
    /// the alternate screen.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.terminal
            .resize(usize::from(cols.max(1)), usize::from(rows.max(1)));
        self.terminal.outbound.clear();
    }

    /// Delta recorded by the most recent [`Vt::fill`] call (scrolled rows,
    /// whole-screen vs margin scope, resize flag, and per-row in-place
    /// rewritten column spans).
    pub fn last_fill_delta(&self) -> &FillDelta {
        &self.last_delta
    }

    /// Run [`Vt::fill`] and borrow the resulting [`FillDelta`] directly.
    pub fn fill_delta(&mut self, screen: &mut Screen) -> &FillDelta {
        self.fill(screen);
        &self.last_delta
    }

    /// Bring `screen` up to date, rewriting and touching ([`Screen::touch_row`])
    /// only the rows whose resolved cells or soft-wrap flag changed since what
    /// `screen` already holds. Returns `true` iff anything on `screen` changed.
    pub fn fill(&mut self, screen: &mut Screen) -> bool {
        let cols = self.cols();
        let rows = self.rows();
        let screen_key = (
            screen.cells.as_ptr() as usize,
            screen.generation,
            screen.styles_gen,
            screen.styles.len(),
        );

        if !self.terminal.dirty
            && !self.terminal.resized_since_fill
            && !self.terminal.screen_switched_since_fill
            && self.last_filled == Some(screen_key)
            && screen.cols == cols
            && screen.rows == rows
        {
            self.last_delta.changed = false;
            self.last_delta.resized = false;
            self.last_delta.scrolled_top = 0;
            self.last_delta.scroll_scope = ScrollScope::None;
            if self.last_delta_has_rewrites {
                self.last_delta.rewritten_cols.fill((0, 0));
                self.last_delta_has_rewrites = false;
            }
            return false;
        }

        // A full cluster table starts again from what is on screen now: every row is converted
        // again below, which interns the clusters still shown and leaves a row whose cells come
        // out the same untouched. Without this a terminal that had shown `CLUSTER_LIMIT` distinct
        // clusters over its life drew every new one as its first scalar for good.
        if self.clusters.len() >= CLUSTER_LIMIT {
            self.clusters.clear();
            self.cluster_ids.clear();
            self.terminal.all_rows_dirty = true;
        }

        let mut any_changed = false;
        let mut generation_bumped = false;
        let mut same_screen = self.last_filled == Some(screen_key);
        let size_mismatch = screen.cols != cols || screen.rows != rows;
        let resized = self.terminal.resized_since_fill || size_mismatch;
        let screen_switched = self.terminal.screen_switched_since_fill;

        if size_mismatch {
            screen.resize(cols, rows);
            any_changed = true;
            generation_bumped = true;
            same_screen = false;
        } else if resized {
            any_changed = true;
        }

        let rows_usize = usize::from(rows);
        let cols_usize = usize::from(cols);
        if self.last_delta_has_rewrites {
            self.last_delta.rewritten_cols.fill((0, 0));
        }
        if self.last_delta.rewritten_cols.len() != rows_usize {
            self.last_delta.rewritten_cols.resize(rows_usize, (0, 0));
        }
        let mut any_rewrites = false;

        let (scrolled_top, scroll_scope) = if resized || screen_switched {
            (0u32, ScrollScope::None)
        } else {
            let ps = &self.terminal.screen().pending_scroll;
            let scope = if ps.saw_margin_scroll {
                ScrollScope::Margins
            } else if ps.saw_full_screen_up && ps.scrolled_top > 0 {
                ScrollScope::FullScreen
            } else {
                ScrollScope::None
            };
            (ps.scrolled_top, scope)
        };

        if screen_switched && cols > 0 {
            self.last_delta.rewritten_cols.fill((0, cols));
            any_rewrites = rows > 0;
        } else if scroll_scope == ScrollScope::Margins {
            let moved = &self.terminal.screen().pending_scroll.margin_moved_cols;
            for (y, &span) in moved.iter().take(rows_usize).enumerate() {
                if span.0 < span.1 {
                    self.last_delta.rewritten_cols[y] = span;
                    any_rewrites = true;
                }
            }
        }

        self.terminal.primary.pending_scroll.reset();
        self.terminal.alternate.pending_scroll.reset();
        self.terminal.resized_since_fill = false;
        self.terminal.screen_switched_since_fill = false;

        // Build current StyleResolver (honouring OSC 4/10/11/12, theme, bold_is_bright, DECSCNM).
        let next_resolver = build_terminal_resolver(&self.terminal, self.bold_is_bright);
        let resolver_changed = next_resolver != self.resolver;
        self.resolver = next_resolver;
        let panel_fg = self.resolver.panel_fg;
        let panel_bg = self.resolver.panel_bg;
        let old_panel_fg = screen.default_fg;

        // Keep `screen.styles` synchronized with `self.style_ids` and `self.resolver`:
        // - Same screen: re-resolve existing entries in place if the resolver changed.
        // - Fresh / external / resized screen: snapshot previous styles for exact diffing, then
        //   start a clean table `[SemanticStyle::BLANK]` on `screen.styles`.
        let mut styles_mutated_existing = false;
        if same_screen
            && !screen.styles.is_empty()
            && screen.styles[0].semantic == SemanticStyle::BLANK
        {
            if resolver_changed {
                self.old_styles_scratch.clear();
                self.old_styles_scratch.extend_from_slice(&screen.styles);
                self.resolver.resolve_styles(&mut screen.styles);
                if screen.styles != self.old_styles_scratch {
                    screen.styles_gen = screen.styles_gen.wrapping_add(1);
                    styles_mutated_existing = true;
                }
            }
        } else {
            self.old_styles_scratch.clear();
            self.old_styles_scratch.extend_from_slice(&screen.styles);
            let blank_entry = self.resolver.resolve(SemanticStyle::BLANK);
            let reset_changes = screen.styles.len() != 1 || screen.styles[0] != blank_entry;
            screen.styles.clear();
            screen.styles.push(blank_entry);
            if reset_changes {
                screen.styles_gen = screen.styles_gen.wrapping_add(1);
            }
            self.style_ids.clear();
            self.style_ids.insert(SemanticStyle::BLANK, 0);
            styles_mutated_existing = reset_changes;
        }

        let incremental_rows = same_screen
            && !self.terminal.all_rows_dirty
            && !styles_mutated_existing
            && scrolled_top == 0
            && scroll_scope == ScrollScope::None;

        let full_scroll_shift =
            if same_screen && !resized && scroll_scope == ScrollScope::FullScreen {
                Some(scrolled_top as usize)
            } else {
                None
            };

        if self.last_row_stamps.len() != rows_usize {
            self.last_row_stamps.resize(rows_usize, (0, 0));
        }

        let mut compaction_exhausted = false;
        for row_idx in 0..rows {
            let y = usize::from(row_idx);
            let stamp = {
                let active = self.terminal.screen();
                (active.row_id(y), active.row_gen(y))
            };
            if incremental_rows && self.last_row_stamps[y] == stamp {
                continue;
            }

            // Compact before `u16::MAX` saturation so a long-running or style-heavy screen can
            // always intern new styles when older ones are dead. Latch exhaustion for the rest of
            // this fill so a genuinely >65k-live-style frame does not rescan on every row.
            if !compaction_exhausted
                && screen.styles.len().saturating_add(cols_usize) >= usize::from(u16::MAX)
            {
                let scan_rows = if incremental_rows {
                    rows
                } else {
                    if !styles_mutated_existing {
                        self.old_styles_scratch.clear();
                        self.old_styles_scratch.extend_from_slice(&screen.styles);
                        styles_mutated_existing = true;
                    }
                    row_idx
                };
                let before_len = screen.styles.len();
                if compact_screen_styles(
                    screen,
                    &mut self.style_ids,
                    scan_rows,
                    true,
                    &mut self.last_delta.rewritten_cols,
                    &mut any_rewrites,
                ) {
                    any_changed = true;
                    generation_bumped = true;
                }
                if screen.styles.len() >= before_len {
                    compaction_exhausted = true;
                }
            }

            let wrapped = self.terminal.screen().viewport_row(y).wrapped();
            self.resolve_row(y, cols_usize, screen);
            self.last_row_stamps[y] = stamp;

            let (in_place_span, row_differs) = if screen_switched {
                let differs = if styles_mutated_existing {
                    let s = diff_row_span_resolved(
                        &self.row_scratch,
                        screen.row(row_idx),
                        &screen.styles,
                        &self.old_styles_scratch,
                        panel_fg,
                        old_panel_fg,
                        wrapped,
                        screen.wrapped[y],
                    );
                    s.0 < s.1
                } else {
                    self.row_scratch.as_slice() != screen.row(row_idx)
                        || screen.wrapped[y] != wrapped
                };
                ((0, cols), differs)
            } else if let Some(k) = full_scroll_shift {
                let span = if k < rows_usize && y + k < rows_usize {
                    let src_row = (y + k) as u16;
                    if styles_mutated_existing {
                        diff_row_span_resolved(
                            &self.row_scratch,
                            screen.row(src_row),
                            &screen.styles,
                            &self.old_styles_scratch,
                            panel_fg,
                            old_panel_fg,
                            wrapped,
                            screen.wrapped[y + k],
                        )
                    } else {
                        diff_row_span(
                            &self.row_scratch,
                            screen.row(src_row),
                            wrapped,
                            screen.wrapped[y + k],
                        )
                    }
                } else {
                    diff_row_against_blank(&self.row_scratch, Cell::BLANK, wrapped)
                };
                let differs = if styles_mutated_existing {
                    let s = diff_row_span_resolved(
                        &self.row_scratch,
                        screen.row(row_idx),
                        &screen.styles,
                        &self.old_styles_scratch,
                        panel_fg,
                        old_panel_fg,
                        wrapped,
                        screen.wrapped[y],
                    );
                    s.0 < s.1
                } else {
                    self.row_scratch.as_slice() != screen.row(row_idx)
                        || screen.wrapped[y] != wrapped
                };
                (span, differs)
            } else if styles_mutated_existing {
                let span = diff_row_span_resolved(
                    &self.row_scratch,
                    screen.row(row_idx),
                    &screen.styles,
                    &self.old_styles_scratch,
                    panel_fg,
                    old_panel_fg,
                    wrapped,
                    screen.wrapped[y],
                );
                (span, span.0 < span.1)
            } else {
                let span = diff_row_span(
                    &self.row_scratch,
                    screen.row(row_idx),
                    wrapped,
                    screen.wrapped[y],
                );
                (span, span.0 < span.1)
            };

            if in_place_span.0 < in_place_span.1 {
                let merged = union_col_span(self.last_delta.rewritten_cols[y], in_place_span);
                self.last_delta.rewritten_cols[y] = merged;
                any_rewrites = true;
            }

            if row_differs {
                screen.row_mut(row_idx).copy_from_slice(&self.row_scratch);
                screen.wrapped[y] = wrapped;
                screen.touch_row(row_idx);
                any_changed = true;
                generation_bumped = true;
            }
        }

        // Compact unused styles once the table grows to `STYLE_COMPACT_MIN` and over half are dead.
        if !compaction_exhausted
            && screen.styles.len() >= STYLE_COMPACT_MIN
            && compact_screen_styles(
                screen,
                &mut self.style_ids,
                rows,
                false,
                &mut self.last_delta.rewritten_cols,
                &mut any_rewrites,
            )
        {
            any_changed = true;
            generation_bumped = true;
        }

        // Sync interned multi-codepoint clusters into `screen.clusters` with
        // stable `CLUSTER_BASE + index` handles so unchanged rows never renumber.
        self.sync_clusters(&mut screen.clusters);

        // Sync visible OSC 8 hyperlink runs into `screen.hyperlinks` / `screen.link_spans`
        // (O(1) no-op on screens without links).
        if self.sync_hyperlinks(screen) {
            any_changed = true;
        }

        if screen.default_fg != panel_fg {
            screen.default_fg = panel_fg;
            any_changed = true;
        }
        if screen.default_bg != panel_bg {
            screen.default_bg = panel_bg;
            any_changed = true;
        }

        let next_cursor_color = self.resolver.cursor_color;
        if screen.cursor_color != next_cursor_color {
            screen.cursor_color = next_cursor_color;
            any_changed = true;
        }

        let active_screen = self.terminal.screen();
        let cursor_col = active_screen.cursor.x.min(cols_usize.saturating_sub(1));
        let cursor_row = active_screen.cursor.y.min(rows_usize.saturating_sub(1));
        let cursor_wide_tail = active_screen
            .viewport_row(cursor_row)
            .cells()
            .get(cursor_col)
            .is_some_and(|c| c.is_wide_tail());
        let next_cursor = Cursor {
            col: cursor_col as u16,
            row: cursor_row as u16,
            visible: self.terminal.modes.get(Mode::CursorVisible),
            shape: match self.terminal.cursor_style {
                CursorStyle::Default | CursorStyle::BlinkingBlock | CursorStyle::SteadyBlock => {
                    CursorShape::Block
                }
                CursorStyle::BlinkingBar | CursorStyle::SteadyBar => CursorShape::Bar,
                CursorStyle::BlinkingUnderline | CursorStyle::SteadyUnderline => {
                    CursorShape::Underline
                }
            },
            blink: self.terminal.modes.get(Mode::CursorBlinking),
            wide_tail: cursor_wide_tail,
        };
        if screen.cursor != next_cursor {
            screen.cursor = next_cursor;
            any_changed = true;
        }

        let next_modes = self.modes();
        if screen.modes != next_modes {
            screen.modes = next_modes;
            any_changed = true;
        }

        if screen.title != self.terminal.title {
            screen.title.clear();
            screen.title.push_str(&self.terminal.title);
            any_changed = true;
        }

        if any_changed && !generation_bumped {
            screen.generation += 1;
        }

        self.terminal.dirty = false;
        self.terminal.all_rows_dirty = false;
        self.last_delta.changed = any_changed;
        self.last_delta.resized = resized;
        self.last_delta.scrolled_top = scrolled_top;
        self.last_delta.scroll_scope = scroll_scope;
        self.last_delta_has_rewrites = any_rewrites;
        self.last_filled = Some((
            screen.cells.as_ptr() as usize,
            screen.generation,
            screen.styles_gen,
            screen.styles.len(),
        ));
        any_changed
    }

    /// Extract the stream text between two cell boundaries `(col0, row0)` and
    /// `(col1, row1)` (`col` in `0..=cols`, end-exclusive in reading order,
    /// matching `collections/terminalSelection.js`).
    ///
    /// Endpoints may be passed in either order; a boundary that lands inside a
    /// wide character widens to include the whole character. Rows whose selected
    /// span reaches `cols` and whose soft-wrap flag is set join directly onto
    /// the next row without a newline or trailing-space trim; hard line breaks
    /// trim trailing spaces/tabs and emit `'\n'`.
    pub fn text(&self, col0: u16, row0: u16, col1: u16, row1: u16) -> String {
        let active = self.terminal.screen();
        let cols = active.cols;
        let rows = active.rows;
        if cols == 0 || rows == 0 {
            return String::new();
        }

        let clamp_row = |r: u16| usize::from(r).min(rows - 1);
        let clamp_col = |c: u16| usize::from(c).min(cols);

        let mut start_row = clamp_row(row0);
        let mut start_col = clamp_col(col0);
        let mut end_row = clamp_row(row1);
        let mut end_col = clamp_col(col1);

        if start_row > end_row || (start_row == end_row && start_col > end_col) {
            std::mem::swap(&mut start_row, &mut end_row);
            std::mem::swap(&mut start_col, &mut end_col);
        }

        if start_row == end_row && start_col >= end_col {
            return String::new();
        }

        // Widen boundaries so a wide character is never split in half.
        if start_col > 0
            && start_col < cols
            && active
                .viewport_row(start_row)
                .cells()
                .get(start_col)
                .is_some_and(|c| c.is_wide_tail())
        {
            start_col -= 1;
        }
        if end_col > 0
            && end_col < cols
            && active
                .viewport_row(end_row)
                .cells()
                .get(end_col - 1)
                .is_some_and(|c| c.is_wide_head())
        {
            end_col += 1;
        }

        let mut out = String::new();
        let mut row_buf = String::new();
        let mut line_start = 0usize;
        for y in start_row..=end_row {
            let lo = if y == start_row { start_col } else { 0 };
            let hi = if y == end_row { end_col } else { cols };
            row_buf.clear();
            let row = active.viewport_row(y);
            push_row_slice(row, lo, hi, &mut row_buf);
            out.push_str(&row_buf);

            let joined = y < end_row && hi >= cols && row.wrapped();
            if !joined {
                let trimmed_len =
                    line_start + out[line_start..].trim_end_matches([' ', '\t']).len();
                out.truncate(trimmed_len);
                if y < end_row {
                    out.push('\n');
                    line_start = out.len();
                }
            }
        }
        out
    }

    /// Extract rectangular (block) selection text across columns
    /// `min(col0, col1)..max(col0, col1)` and rows `min(row0, row1)..=max(row0, row1)`,
    /// trimming trailing whitespace on each row and joining rows with `'\n'`.
    pub fn block_text(&self, col0: u16, row0: u16, col1: u16, row1: u16) -> String {
        let active = self.terminal.screen();
        let cols = active.cols;
        let rows = active.rows;
        if cols == 0 || rows == 0 {
            return String::new();
        }

        let start_row = usize::from(row0.min(row1)).min(rows - 1);
        let end_row = usize::from(row0.max(row1)).min(rows - 1);
        let lo = usize::from(col0.min(col1)).min(cols);
        let hi = usize::from(col0.max(col1)).min(cols);
        if lo >= hi {
            return String::new();
        }

        let mut out = String::new();
        let mut row_buf = String::new();
        for y in start_row..=end_row {
            row_buf.clear();
            let row = active.viewport_row(y);
            let row_lo =
                if lo > 0 && lo < cols && row.cells().get(lo).is_some_and(|c| c.is_wide_tail()) {
                    lo - 1
                } else {
                    lo
                };
            push_row_slice(row, row_lo, hi, &mut row_buf);
            out.push_str(row_buf.trim_end());
            if y < end_row {
                out.push('\n');
            }
        }
        out
    }

    /// Extract a single visual row (`0..cols`) with trailing spaces trimmed,
    /// without joining across soft wraps.
    pub fn row_text(&self, row: u16) -> String {
        let active = self.terminal.screen();
        let y = usize::from(row);
        if y >= active.rows {
            return String::new();
        }
        let mut out = String::new();
        push_row_slice(active.viewport_row(y), 0, active.cols, &mut out);
        let trimmed_len = out.trim_end_matches([' ', '\t']).len();
        out.truncate(trimmed_len);
        out
    }

    fn resolve_row(&mut self, y: usize, cols_usize: usize, screen: &mut Screen) {
        let Self {
            terminal,
            resolver,
            style_ids,
            clusters,
            cluster_ids,
            row_scratch,
            ..
        } = self;

        row_scratch.clear();
        let active = match terminal.active {
            ActiveScreen::Primary => &terminal.primary,
            ActiveScreen::Alternate => &terminal.alternate,
        };
        let rv = active.viewport_row(y);
        if rv.is_blank() {
            debug_assert!(rv.cells().iter().all(|c| c.is_default()));
            row_scratch.resize(cols_usize, Cell::BLANK);
            return;
        }

        let row_cells = rv.cells();
        let stored_len = row_cells.len().min(cols_usize);

        // Fast path: unstyled row without clusters (all cells carry default style 0).
        if !rv.has_styles() && !rv.has_clusters() {
            for &src in &row_cells[..stored_len] {
                debug_assert!(src.style_id == 0 && !src.is_cluster());
                row_scratch.push(Cell {
                    content: src.content,
                    style: 0,
                    width: src.width(),
                    _pad: 0,
                });
            }
            if stored_len < cols_usize {
                row_scratch.resize(cols_usize, Cell::BLANK);
            }
            return;
        }

        let mut has_wide_tail = false;
        let mut last_src_sid = 0u16;
        let mut last_dst_sid = 0u16;
        let mut last_conceal = false;

        for &src in &row_cells[..stored_len] {
            let (style, conceal) = if src.style_id == last_src_sid {
                (last_dst_sid, last_conceal)
            } else if src.style_id == 0 {
                last_src_sid = 0;
                last_dst_sid = 0;
                last_conceal = false;
                (0, false)
            } else {
                let semantic = to_semantic_style(rv.style(src.style_id));
                let dst_sid = intern_style(
                    &mut screen.styles,
                    &mut screen.styles_gen,
                    style_ids,
                    resolver,
                    semantic,
                );
                let c = semantic.attrs & attrs::CONCEAL != 0;
                last_src_sid = src.style_id;
                last_dst_sid = dst_sid;
                last_conceal = c;
                (dst_sid, c)
            };

            let width = src.width();
            let content = if width == 0 {
                has_wide_tail = true;
                0
            } else if src.is_cluster() {
                if conceal {
                    0
                } else {
                    match rv.cluster(src.content) {
                        Some(text) => {
                            let mut chars = text.chars();
                            match chars.next() {
                                None => 0,
                                Some(first) if chars.next().is_none() => first as u32,
                                Some(first) => {
                                    intern_cluster(clusters, cluster_ids, text, first as u32)
                                }
                            }
                        }
                        None => 0,
                    }
                }
            } else if conceal {
                0
            } else {
                src.content
            };

            row_scratch.push(Cell {
                content,
                style,
                width,
                _pad: 0,
            });
        }

        if stored_len < cols_usize {
            row_scratch.resize(cols_usize, Cell::BLANK);
        }

        if has_wide_tail {
            for x in 1..cols_usize {
                if row_scratch[x].width == 0 && row_scratch[x - 1].width == 2 {
                    let head = row_scratch[x - 1];
                    row_scratch[x] = Cell {
                        content: 0,
                        width: 0,
                        ..head
                    };
                }
            }
        }
    }

    fn sync_clusters(&self, dst: &mut Vec<String>) {
        if dst.len() > self.clusters.len() || !self.clusters.starts_with(dst.as_slice()) {
            dst.clear();
        }
        if dst.len() < self.clusters.len() {
            dst.extend(self.clusters[dst.len()..].iter().cloned());
        }
    }

    fn sync_hyperlinks(&mut self, screen: &mut Screen) -> bool {
        if self.terminal.hyperlinks.is_empty()
            && screen.link_spans.is_empty()
            && screen.hyperlinks.is_empty()
        {
            return false;
        }

        self.link_spans_scratch.clear();
        self.link_uris_scratch.clear();

        let term_links = &self.terminal.hyperlinks;
        if !term_links.is_empty() {
            self.link_remap_scratch.clear();
            self.link_remap_scratch.resize(term_links.len(), u32::MAX);

            let active = match self.terminal.active {
                ActiveScreen::Primary => &self.terminal.primary,
                ActiveScreen::Alternate => &self.terminal.alternate,
            };
            let rows_usize = active.rows.min(usize::from(screen.rows));
            let cols_usize = active.cols.min(usize::from(screen.cols));

            for y in 0..rows_usize {
                let rv = active.viewport_row(y);
                if !rv.has_hyperlinks() {
                    continue;
                }
                let row_cells = rv.cells();
                let stored_len = row_cells.len().min(cols_usize);
                let mut open: Option<(u16, u16, u32)> = None;

                for (x, &cell) in row_cells[..stored_len].iter().enumerate() {
                    let raw_id = if cell.has_hyperlink() || cell.is_wide_tail() {
                        rv.hyperlink_id(x)
                    } else {
                        0
                    };

                    let mapped = if raw_id != 0 {
                        let idx = (raw_id - 1) as usize;
                        if idx < term_links.len() {
                            let existing = self.link_remap_scratch[idx];
                            if existing != u32::MAX {
                                Some(existing)
                            } else {
                                let next_id = self.link_uris_scratch.len() as u32;
                                self.link_uris_scratch.push(term_links[idx].clone());
                                self.link_remap_scratch[idx] = next_id;
                                Some(next_id)
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    let col = x as u16;
                    match (open, mapped) {
                        (Some((start, end, id)), Some(next_id)) if id == next_id && end == col => {
                            open = Some((start, col + 1, id));
                        }
                        (prev, Some(next_id)) => {
                            if let Some((start, end, id)) = prev {
                                self.link_spans_scratch.push(LinkSpan {
                                    row: y as u16,
                                    start_col: start,
                                    end_col: end,
                                    link_id: id,
                                });
                            }
                            open = Some((col, col + 1, next_id));
                        }
                        (Some((start, end, id)), None) => {
                            self.link_spans_scratch.push(LinkSpan {
                                row: y as u16,
                                start_col: start,
                                end_col: end,
                                link_id: id,
                            });
                            open = None;
                        }
                        (None, None) => {}
                    }
                }

                if let Some((start, end, id)) = open {
                    self.link_spans_scratch.push(LinkSpan {
                        row: y as u16,
                        start_col: start,
                        end_col: end,
                        link_id: id,
                    });
                }
            }
        }

        if screen.hyperlinks == self.link_uris_scratch
            && screen.link_spans == self.link_spans_scratch
        {
            return false;
        }
        screen.hyperlinks.clone_from(&self.link_uris_scratch);
        screen.link_spans.clone_from(&self.link_spans_scratch);
        true
    }
}

#[inline]
const fn to_mouse_tracking(tracking: VtMouseTracking) -> MouseTracking {
    match tracking {
        VtMouseTracking::Off => MouseTracking::Off,
        VtMouseTracking::X10 => MouseTracking::X10,
        VtMouseTracking::Normal => MouseTracking::Normal,
        VtMouseTracking::Button => MouseTracking::Button,
        VtMouseTracking::Any => MouseTracking::Any,
    }
}

#[inline]
const fn to_mouse_format(format: VtMouseFormat) -> MouseFormat {
    match format {
        VtMouseFormat::X10 => MouseFormat::X10,
        VtMouseFormat::Utf8 => MouseFormat::Utf8,
        VtMouseFormat::Sgr => MouseFormat::Sgr,
        VtMouseFormat::Urxvt => MouseFormat::Urxvt,
        VtMouseFormat::SgrPixels => MouseFormat::SgrPixels,
    }
}

#[inline]
fn style_color_to_spec(color: StyleColor) -> ColorSpec {
    match color {
        StyleColor::None => ColorSpec::Default,
        StyleColor::Palette(idx) => ColorSpec::Palette(idx),
        StyleColor::Rgb(c) => ColorSpec::Rgb(c.r, c.g, c.b),
    }
}

#[inline]
fn to_semantic_style(style: Style) -> SemanticStyle {
    let has_ul = style.flags.underline() != Underline::None;
    let (ul, attrs_word) = if has_ul {
        (
            style_color_to_spec(style.underline_color),
            style.wire_attrs(),
        )
    } else {
        (
            ColorSpec::Default,
            style.wire_attrs() & !attrs::UNDERLINE_COLOR,
        )
    };
    SemanticStyle {
        fg: style_color_to_spec(style.fg_color),
        bg: style_color_to_spec(style.bg_color),
        ul,
        attrs: attrs_word,
    }
}

#[inline]
fn intern_style(
    styles: &mut Vec<StyleEntry>,
    styles_gen: &mut u64,
    style_ids: &mut HashMap<SemanticStyle, u16>,
    resolver: &StyleResolver,
    semantic: SemanticStyle,
) -> u16 {
    if semantic == SemanticStyle::BLANK {
        return 0;
    }
    if let Some(&idx) = style_ids.get(&semantic) {
        return idx;
    }
    if styles.len() >= usize::from(u16::MAX) {
        return 0;
    }
    let idx = styles.len() as u16;
    styles.push(resolver.resolve(semantic));
    *styles_gen = styles_gen.wrapping_add(1);
    style_ids.insert(semantic, idx);
    idx
}

#[inline]
fn style_resolved_eq(a: StyleEntry, b: StyleEntry) -> bool {
    a.fg == b.fg && a.bg == b.bg && a.ul == b.ul && a.attrs == b.attrs
}

#[inline]
fn style_at(styles: &[StyleEntry], idx: u16, fallback_fg: u32) -> StyleEntry {
    styles
        .get(usize::from(idx))
        .copied()
        .unwrap_or_else(|| StyleEntry::blank(fallback_fg))
}

#[expect(
    clippy::too_many_arguments,
    reason = "compares next vs prev row across differing style tables"
)]
fn diff_row_span_resolved(
    next: &[Cell],
    prev: &[Cell],
    new_styles: &[StyleEntry],
    old_styles: &[StyleEntry],
    new_fg: u32,
    old_fg: u32,
    next_wrapped: bool,
    prev_wrapped: bool,
) -> (u16, u16) {
    let cols = next.len();
    debug_assert_eq!(cols, prev.len());
    let differs = |x: usize| -> bool {
        let a = next[x];
        let b = prev[x];
        a != b
            || !style_resolved_eq(
                style_at(new_styles, a.style, new_fg),
                style_at(old_styles, b.style, old_fg),
            )
    };
    let mut span = (0u16, 0u16);
    if let Some(lo) = (0..cols).find(|&x| differs(x)) {
        let hi_inclusive = (lo..cols).rev().find(|&x| differs(x)).unwrap_or(lo);
        let mut hi = hi_inclusive + 1;
        if hi < cols && (next[hi_inclusive].width == 2 || prev[hi_inclusive].width == 2) {
            hi += 1;
        }
        span = (lo as u16, hi as u16);
    }
    if next_wrapped != prev_wrapped && cols > 0 {
        span = union_col_span(span, ((cols - 1) as u16, cols as u16));
    }
    span
}

/// Compact unused entries from `screen.styles` keeping index 0 (`SemanticStyle::BLANK`) and every
/// style referenced in rows `0..scan_rows`, remapping `screen.cells` in `0..scan_rows` in place.
/// Returns `true` iff any row was touched (cells remapped).
fn compact_screen_styles(
    screen: &mut Screen,
    style_ids: &mut HashMap<SemanticStyle, u16>,
    scan_rows: u16,
    force: bool,
    rewritten_cols: &mut [(u16, u16)],
    any_rewrites: &mut bool,
) -> bool {
    let n = screen.styles.len();
    if n <= 1 {
        return false;
    }
    let cols = usize::from(screen.cols);
    let scan_cells = usize::from(scan_rows) * cols;
    let mut remap = vec![u16::MAX; n];
    remap[0] = 0;
    let mut live = 1usize;
    for cell in &screen.cells[..scan_cells] {
        let idx = usize::from(cell.style);
        if idx < n && remap[idx] == u16::MAX {
            remap[idx] = 0;
            live += 1;
        }
    }
    if live == n || (!force && n <= live.saturating_mul(2)) {
        return false;
    }
    let mut next_styles = Vec::with_capacity(live);
    next_styles.push(screen.styles[0]);
    for (i, slot) in remap.iter_mut().enumerate().skip(1) {
        if *slot == 0 {
            *slot = next_styles.len() as u16;
            next_styles.push(screen.styles[i]);
        }
    }
    screen.styles = next_styles;
    screen.styles_gen = screen.styles_gen.wrapping_add(1);
    style_ids.clear();
    for (i, entry) in screen.styles.iter().enumerate() {
        style_ids.entry(entry.semantic).or_insert(i as u16);
    }

    let mut any_touched = false;
    for r in 0..scan_rows {
        let base = usize::from(r) * cols;
        let row = &mut screen.cells[base..base + cols];
        let mut min_x: Option<usize> = None;
        let mut max_x = 0usize;
        for (x, cell) in row.iter_mut().enumerate() {
            let idx = usize::from(cell.style);
            let mapped = if idx < n { remap[idx] } else { 0 };
            let mapped = if mapped == u16::MAX { 0 } else { mapped };
            if cell.style != mapped {
                cell.style = mapped;
                if min_x.is_none() {
                    min_x = Some(x);
                }
                max_x = x;
            }
        }
        if let Some(lo) = min_x {
            let mut hi = max_x + 1;
            if hi < cols && screen.cells[base + max_x].width == 2 {
                hi += 1;
            }
            screen.touch_row(r);
            let y = usize::from(r);
            if let Some(slot) = rewritten_cols.get_mut(y) {
                *slot = union_col_span(*slot, (lo as u16, hi as u16));
                *any_rewrites = true;
            }
            any_touched = true;
        }
    }
    any_touched
}

fn build_terminal_resolver(terminal: &Terminal, bold_is_bright: bool) -> StyleResolver {
    let reverse_screen = terminal.modes.get(Mode::ReverseColors);
    let (panel_fg, panel_bg) = if reverse_screen {
        (pack_rgb(terminal.default_bg), pack_rgb(terminal.default_fg))
    } else {
        (pack_rgb(terminal.default_fg), pack_rgb(terminal.default_bg))
    };
    let mut palette = [0u32; 256];
    for (dst, &src) in palette.iter_mut().zip(terminal.palette.iter()) {
        *dst = pack_rgb(src);
    }
    let cursor_color = match terminal.cursor_color.or(terminal.base_cursor) {
        Some(color) => pack_rgb(color),
        None => 0,
    };
    StyleResolver {
        palette,
        panel_fg,
        panel_bg,
        cursor_color,
        bold_is_bright,
    }
}

fn intern_cluster(
    clusters: &mut Vec<String>,
    cluster_ids: &mut StrIndex,
    cluster_scratch: &str,
    fallback_cp: u32,
) -> u32 {
    let hash = cluster_ids.hash_str(cluster_scratch);
    if let Some(idx) = cluster_ids.get_with_hash(clusters, hash, cluster_scratch) {
        return CLUSTER_BASE + idx;
    }
    if clusters.len() >= CLUSTER_LIMIT {
        return fallback_cp;
    }
    let idx = clusters.len() as u32;
    clusters.push(cluster_scratch.to_owned());
    cluster_ids.insert_hash(hash, idx);
    CLUSTER_BASE + idx
}

#[inline]
fn pack_rgb(c: Rgb) -> u32 {
    rgb(c.r, c.g, c.b)
}

#[inline]
fn unpack_rgb(packed: u32) -> Rgb {
    Rgb::new(
        (packed & 0xff) as u8,
        ((packed >> 8) & 0xff) as u8,
        ((packed >> 16) & 0xff) as u8,
    )
}

fn apply_theme_baseline(terminal: &mut Terminal, theme: &Theme, reset_overrides: bool) {
    let mut base_palette = default_palette();
    for (idx, &packed) in theme.palette.iter().enumerate() {
        base_palette[idx] = unpack_rgb(packed);
    }
    let fg = unpack_rgb(theme.fg);
    let bg = unpack_rgb(theme.bg);
    let has_theme_cursor = (theme.cursor >> 24) != 0;

    terminal.base_palette = base_palette;
    terminal.base_fg = fg;
    terminal.base_bg = bg;
    terminal.base_cursor = has_theme_cursor.then(|| unpack_rgb(theme.cursor));
    terminal.known_theme_colors.fill(true);
    terminal.known_theme_colors[258] = has_theme_cursor;

    if reset_overrides {
        terminal.palette = base_palette;
        terminal.default_fg = fg;
        terminal.default_bg = bg;
        terminal.cursor_color = None;
        terminal.palette_overrides.fill(false);
        terminal.foreground_override = false;
        terminal.background_override = false;
    } else {
        for (idx, &base_color) in base_palette.iter().enumerate() {
            if !terminal.palette_overrides[idx] {
                terminal.palette[idx] = base_color;
            }
        }
        if !terminal.foreground_override {
            terminal.default_fg = fg;
        }
        if !terminal.background_override {
            terminal.default_bg = bg;
        }
    }
    terminal.dirty = true;
    terminal.all_rows_dirty = true;
}

fn push_row_slice(row: RowView<'_>, lo: usize, hi: usize, out: &mut String) {
    let cells = row.cells();
    for x in lo..hi {
        match cells.get(x) {
            Some(&cell) => row.push_cell_text(cell, out),
            None => out.push(' '),
        }
    }
}

#[cfg(test)]
mod parse_error_tests {
    use super::*;

    #[test]
    fn well_formed_vt_and_utf8_report_zero_parse_errors() {
        let mut vt = Vt::new(80, 24, &Theme::default());
        vt.feed(b"plain ascii\r\n");
        vt.feed("utf-8 café € 𐍈 \u{fffd} 👨‍👩‍👧‍👦\r\n".as_bytes());
        // Split multi-byte UTF-8 and CSI across feed boundaries.
        let emoji = "🚀".as_bytes();
        vt.feed(&emoji[..2]);
        vt.feed(&emoji[2..]);
        vt.feed(b"\x1b[38:2::255:128:0;4:3");
        vt.feed(b"mcolored\x1b[0m\x1b]0;title\x07\x1b]7;file:///tmp\x1b\\\x1b[?2026hhi\x1b[?2026l");
        assert_eq!(vt.parse_errors(), 0);
        assert_eq!(vt.take_parse_errors(), 0);
    }

    #[test]
    fn malformed_utf8_and_vt_sequences_increment_and_drain_parse_errors() {
        let mut vt = Vt::new(80, 24, &Theme::default());
        // Ill-formed UTF-8: lone continuation + truncated 3-byte sequence.
        vt.feed(&[0x80, 0xe2, 0x82, b'x']);
        assert_eq!(vt.parse_errors(), 2);
        assert_eq!(vt.take_parse_errors(), 2);
        assert_eq!(vt.take_parse_errors(), 0);

        // Malformed CSI entering CsiIgnore + colon separator mismatch on non-SGR + truncated CSI.
        vt.feed(b"\x1b[:1m\x1b[1:2H\x1b[31\x1b[0m");
        assert_eq!(vt.take_parse_errors(), 3);
        assert_eq!(vt.parse_errors(), 5);
    }

    #[test]
    fn str_index_resolves_hash_collisions_by_exact_string_equality() {
        let mut table = vec!["first".to_owned(), "second".to_owned(), "third".to_owned()];
        let mut idx = StrIndex::default();
        // Force all three entries into the same hash bucket to exercise the collision list.
        idx.insert_hash(42, 0);
        idx.insert_hash(42, 1);
        idx.insert_hash(42, 2);
        assert_eq!(idx.get_with_hash(&table, 42, "first"), Some(0));
        assert_eq!(idx.get_with_hash(&table, 42, "second"), Some(1));
        assert_eq!(idx.get_with_hash(&table, 42, "third"), Some(2));
        assert_eq!(idx.get_with_hash(&table, 42, "missing"), None);
        table.clear();
        idx.clear();
        assert_eq!(idx.get_with_hash(&table, 42, "first"), None);
    }
}
