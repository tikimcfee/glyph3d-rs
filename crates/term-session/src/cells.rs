//! Protocol 1.11 `CELLS` (`0x86`) consumer: the style-indexed cell consumer behind a
//! `mode: "cells"` session.
//!
//! `g3d-termd` owns VT parsing; a cells subscription receives its visible grid as `CELLS`
//! frames carrying *semantic* colors (theme default, palette index, or RGB) and style bits.
//! [`CellsState`] writes compact 8-byte [`Cell`]s and [`StyleEntry`] palettes directly into
//! [`Screen`], storing each style's [`SemanticStyle`] alongside its resolved sRGB colours so a
//! local [`Theme`] switch, `bold_is_bright`, an OSC 4/10/11/12 override change (`HAS_COLORS`) or
//! DECSCNM (`REVERSE_VIDEO`) re-resolves [`Screen::styles`] in place in `O(styles.len())` at
//! zero round trips.
//!
//! Resolution is cell-for-cell `glyph-vt`'s (both share [`term_cells::StyleResolver`]):
//! - the 256-color palette is the theme's 16 colors, the xterm 6×6×6 cube and the gray ramp,
//!   overlaid by the program's OSC 4 entries;
//! - panel fg/bg are the OSC 10/11 overrides or the theme's, swapped under DECSCNM;
//! - `fg` Default → panel fg, palette `0..8` brightened under bold when `bold_is_bright`;
//!   `bg` Default → `0` (no fill); `ul` only under an active underline with a named color;
//! - INVERSE swaps after that, CONCEAL blanks the content, a wide tail copies its head's style;
//! - blank and omitted cells are [`Cell::BLANK`] (`style = 0`, `SemanticStyle::BLANK`).
//!
//! Ordering and recovery: deltas must carry `frame_id == last + 1` at the screen's size. A gap,
//! a size mismatch or an undecodable payload logs loudly and asks for exactly one `Op::Repaint`
//! ([`CellsStep::RequestRepaint`]); deltas are then dropped until the next `FULL` frame.

mod apply;
mod intern;
mod state;
mod style;

#[cfg(test)]
pub(crate) mod fuzz;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod verify_cells;

pub(crate) use state::{Applied, CellsState, CellsStep};

#[cfg(doc)]
use glyph_vt::Theme;
#[cfg(doc)]
use term_cells::{Cell, Screen, SemanticStyle, StyleEntry};

#[cfg(test)]
use crate::session::ScreenFillDelta;
#[cfg(test)]
use glyph_vt::Theme;
#[cfg(test)]
use term_cells::{rgb, Cell, Cursor, LinkSpan, Screen, StyleEntry, CLUSTER_BASE};
#[cfg(test)]
use termd_client::cells::{CellsFrame, CELLS_CLUSTER_BASE};
