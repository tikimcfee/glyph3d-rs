//! Scene manipulation verbs, library verb commands, and their text parser.

use crate::config::{Form, Sort, Stack};

/// A paging request (`pageTo` / `scroll`: clamped at both ends, no wrap).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Next,
    Prev,
    First,
    Last,
    To(usize),
}

/// A form request for the volumes in scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormCmd {
    Set(Form),
    Toggle,
}

/// One runtime control, as `--verb` spells it (and the windowed keys build).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryVerb {
    Page(Page),
    Form(FormCmd),
    Stack(Stack),
    /// The sort and whether it is reversed.
    Sort(Sort, bool),
}

impl LibraryVerb {
    /// `word` is the verb's first token, `args` the rest.
    pub fn parse(word: &str, args: &[&str]) -> Result<Self, String> {
        let arg = |i: usize, what: &str| {
            args.get(i)
                .copied()
                .ok_or_else(|| format!("{word}: missing {what}"))
        };
        Ok(match word {
            "page-next" => LibraryVerb::Page(Page::Next),
            "page-prev" => LibraryVerb::Page(Page::Prev),
            "page-first" => LibraryVerb::Page(Page::First),
            "page-last" => LibraryVerb::Page(Page::Last),
            "page-to" => {
                let n: usize = arg(0, "page number (1-based)")?
                    .parse()
                    .map_err(|_| format!("{word}: page number must be a positive integer"))?;
                if n == 0 {
                    return Err(format!("{word}: pages count from 1"));
                }
                LibraryVerb::Page(Page::To(n - 1))
            }
            "form" => LibraryVerb::Form(match arg(0, "deck|splay|toggle")? {
                "deck" => FormCmd::Set(Form::Deck),
                "splay" => FormCmd::Set(Form::Splay),
                "toggle" => FormCmd::Toggle,
                other => return Err(format!("{word}: {other:?} is not deck|splay|toggle")),
            }),
            "library-stack" => LibraryVerb::Stack(match arg(0, "x|y|z")? {
                "x" => Stack::X,
                "y" => Stack::Y,
                "z" => Stack::Z,
                other => return Err(format!("{word}: {other:?} is not x|y|z")),
            }),
            "library-sort" => {
                let sort = match arg(0, "name|size|ext")? {
                    "name" => Sort::Name,
                    "size" => Sort::Size,
                    "ext" => Sort::Ext,
                    other => return Err(format!("{word}: {other:?} is not name|size|ext")),
                };
                let reverse = match args.get(1).copied() {
                    None => false,
                    Some("reverse") => true,
                    Some(other) => return Err(format!("{word}: {other:?} is not 'reverse'")),
                };
                LibraryVerb::Sort(sort, reverse)
            }
            other => return Err(format!("{other:?} is not a library verb")),
        })
    }
}

/// A manipulation verb, applied to the current pick. Instance verbs need a
/// glyph pick; group verbs need at least a file pick.
#[derive(Clone, Debug)]
pub enum Verb {
    /// Recolor the picked glyph (packed sRGB rgb, alpha kept 255). None =
    /// `[verbs] recolor_glyph`, resolved when applied — the verb parser runs
    /// inside clap, before the launch config's settings are installed.
    RecolorGlyph(Option<[u8; 3]>),
    /// Recolor every glyph on the picked glyph's folded row ("highlight
    /// line"). None = `[verbs] recolor_line`, resolved when applied.
    RecolorLine(Option<[u8; 3]>),
    /// Offset the picked glyph's local position (plumbing demo).
    NudgeGlyph([f32; 3]),
    /// Scale the picked glyph's quad (advance & height; plumbing demo).
    ScaleGlyph(f32),
    /// Move the picked file's group offset (world units).
    MoveGroup([f32; 3]),
    /// Multiply the picked file's group scale (uniform xyz).
    ScaleGroup(f32),
    /// Set the picked file's group color tint (sRGB floats).
    TintGroup([f32; 3]),
    /// Cycle the picked file through the per-directory tint palette.
    TintCycle,
    SetHidden(bool),
    ToggleHidden,
    /// Set a per-glyph background color (RGBA) by allocating/repointing its group.
    SetGlyphBackground([f32; 4]),
    /// Set a per-glyph transform (translation, rotation quat, scale) by repointing its group.
    SetGlyphTransform([f32; 3], [f32; 4], [f32; 3]),
    /// Reset a glyph's group back to its original file group.
    ResetGlyphGroup,
    /// `--layout-mode library` controls (page, form, stack, sort): they need
    /// no pick (paging and form address the picked file's volume when there
    /// is one, else every volume) and only retarget — the frames ease.
    Library(LibraryVerb),
}

/// Every `--verb` head `parse_verb` knows, in its usage order. Its usage
/// line is built from this list (byte-identical to the literal it replaced,
/// which `verb_error_messages_survive` reads), so a host listing the verbs
/// (a panel, a palette) lists what the CLI parses.
pub const VERB_HEADS: &[&str] = &[
    "recolor-glyph",
    "recolor-line",
    "nudge-glyph",
    "scale-glyph",
    "move-group",
    "scale-group",
    "tint-group",
    "tint-cycle",
    "hide-group",
    "show-group",
    "toggle-hidden",
    "set-glyph-background",
    "set-glyph-transform",
    "reset-glyph-group",
    "page-next",
    "page-prev",
    "page-first",
    "page-last",
    "page-to",
    "form",
    "library-stack",
    "library-sort",
];

/// Parse a `--verb` string into a Verb (clap `value_parser`). Forms:
///   recolor-glyph `[rrggbb]`      recolor-line `[rrggbb]`
///   nudge-glyph dx dy `[dz]`      scale-glyph f
///   move-group dx dy dz         scale-group s
///   tint-group rrggbb           tint-cycle
///   hide-group | show-group | toggle-hidden
///   set-glyph-background rrggbb`[aa]`   set-glyph-transform tx ty tz `[s]`
///   reset-glyph-group
/// (the last three, 2026-10-10: the group-per-glyph verbs had no CLI form,
/// so nothing scripted could reach them — the M3 witness needs one.)
pub fn parse_verb(s: &str) -> Result<Verb, String> {
    let t: Vec<&str> = s.split_whitespace().collect();
    let usage = format!(
        "unknown/malformed --verb {s:?} — expected {}",
        VERB_HEADS.join("|")
    );
    let f = |i: usize| -> Result<f32, String> {
        t.get(i)
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| format!("--verb {s:?}: bad/missing float at position {i}"))
    };
    let hex = |i: usize| -> Result<[u8; 3], String> {
        let h = t
            .get(i)
            .ok_or_else(|| format!("--verb {s:?}: missing rrggbb at position {i}"))?
            .trim_start_matches('#');
        let v =
            u32::from_str_radix(h, 16).map_err(|_| format!("--verb {s:?}: bad hex color {h:?}"))?;
        Ok([
            ((v >> 16) & 0xFF) as u8,
            ((v >> 8) & 0xFF) as u8,
            (v & 0xFF) as u8,
        ])
    };
    // rrggbb or rrggbbaa (alpha defaults to ff), as sRGB floats.
    let hex_rgba = |i: usize| -> Result<[f32; 4], String> {
        let h = t
            .get(i)
            .ok_or_else(|| format!("--verb {s:?}: missing rrggbb[aa] at position {i}"))?
            .trim_start_matches('#');
        if h.len() != 6 && h.len() != 8 {
            return Err(format!(
                "--verb {s:?}: bad hex color {h:?} (want rrggbb or rrggbbaa)"
            ));
        }
        let v =
            u32::from_str_radix(h, 16).map_err(|_| format!("--verb {s:?}: bad hex color {h:?}"))?;
        let v = if h.len() == 6 { (v << 8) | 0xFF } else { v };
        Ok([
            ((v >> 24) & 0xFF) as f32 / 255.0,
            ((v >> 16) & 0xFF) as f32 / 255.0,
            ((v >> 8) & 0xFF) as f32 / 255.0,
            (v & 0xFF) as f32 / 255.0,
        ])
    };
    Ok(match t.first().copied().unwrap_or("") {
        "recolor-glyph" => Verb::RecolorGlyph(if t.len() > 1 { Some(hex(1)?) } else { None }),
        "recolor-line" => Verb::RecolorLine(if t.len() > 1 { Some(hex(1)?) } else { None }),
        "nudge-glyph" => Verb::NudgeGlyph([f(1)?, f(2)?, if t.len() > 3 { f(3)? } else { 0.0 }]),
        "scale-glyph" => Verb::ScaleGlyph(f(1)?),
        "move-group" => Verb::MoveGroup([f(1)?, f(2)?, f(3)?]),
        "scale-group" => Verb::ScaleGroup(f(1)?),
        "tint-group" => {
            let [r, g, b] = hex(1)?;
            Verb::TintGroup([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0])
        }
        "tint-cycle" => Verb::TintCycle,
        "hide-group" => Verb::SetHidden(true),
        "show-group" => Verb::SetHidden(false),
        "toggle-hidden" => Verb::ToggleHidden,
        "set-glyph-background" => Verb::SetGlyphBackground(hex_rgba(1)?),
        "set-glyph-transform" => {
            // Translation, identity rotation, uniform scale (default 1).
            let sc = if t.len() > 4 { f(4)? } else { 1.0 };
            Verb::SetGlyphTransform([f(1)?, f(2)?, f(3)?], [0.0, 0.0, 0.0, 1.0], [sc, sc, sc])
        }
        "reset-glyph-group" => Verb::ResetGlyphGroup,
        w @ ("page-next" | "page-prev" | "page-first" | "page-last" | "page-to" | "form"
        | "library-stack" | "library-sort") => {
            Verb::Library(LibraryVerb::parse(w, &t[1..]).map_err(|e| format!("--verb {s:?}: {e}"))?)
        }
        _ => return Err(usage),
    })
}
