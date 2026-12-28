//! Reusable multiline UTF-8 text editor state with soft word-wrapping, selection,
//! word navigation, bounded undo/redo coalescing, and internal vertical scroll state.
//!
//! Designed for Stage's Agent Chat composer and other multiline GPU-rendered text inputs.

use std::collections::VecDeque;

use crate::display_width::grapheme_clusters;
use crate::text_input::char_to_byte_idx;

/// Maximum number of undo/redo snapshots retained by [`MultilineTextInput`].
const MAX_UNDO_SNAPSHOTS: usize = 128;

/// One visual wrapped line inside a [`MultilineTextInput`].
///
/// Indices cover a lossless partition of each logical paragraph in the backing UTF-8 buffer:
/// soft-wrapped lines satisfy `lines[i].end_char == lines[i + 1].start_char` (`hard_break == false`),
/// while explicit `'\n'` breaks satisfy `lines[i].end_char + 1 == lines[i + 1].start_char`
/// (`hard_break == true`). The final visual line at EOF has `hard_break == false`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrappedEditorLine {
    /// Inclusive starting Unicode scalar (`char`) index in the editor buffer.
    pub start_char: usize,
    /// Exclusive ending Unicode scalar (`char`) index in the editor buffer (excludes trailing `\n`).
    pub end_char: usize,
    /// Inclusive starting UTF-8 byte offset in the editor buffer.
    pub start_byte: usize,
    /// Exclusive ending UTF-8 byte offset in the editor buffer (excludes trailing `\n`).
    pub end_byte: usize,
    /// `true` when this visual line is immediately followed by an explicit `'\n'` in the buffer.
    pub hard_break: bool,
}

impl WrappedEditorLine {
    /// Borrow the UTF-8 text slice covered by this visual line from `full`.
    #[inline]
    #[must_use]
    pub fn slice<'a>(&self, full: &'a str) -> &'a str {
        &full[self.start_byte..self.end_byte]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EditorSnapshot {
    text: String,
    cursor_chars: usize,
    selection_anchor: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Newline,
    Whitespace,
    Word,
    Punct,
}

fn char_class(ch: char) -> CharClass {
    if ch == '\n' {
        CharClass::Newline
    } else if ch.is_whitespace() {
        CharClass::Whitespace
    } else if ch.is_alphanumeric() || ch == '_' {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

/// Reusable multiline UTF-8 text editor state with character-indexed caret, selection,
/// soft-wrap layout queries, bounded undo/redo, and vertical scroll clamping.
#[derive(Clone, Debug)]
pub struct MultilineTextInput {
    text: String,
    cursor_chars: usize,
    selection_anchor: Option<usize>,
    preferred_visual_col: Option<usize>,
    /// When `true` and `cursor_chars` lies exactly on a soft-wrap boundary between line `i`
    /// and line `i + 1`, place the visual caret at the end of line `i` instead of col `0` of
    /// line `i + 1` (e.g. after `End` or clicking past the end of a soft-wrapped line).
    wrap_end_affinity: bool,
    undo_stack: VecDeque<EditorSnapshot>,
    redo_stack: VecDeque<EditorSnapshot>,
    coalescing_insert: bool,
    scroll_px: f32,
}

impl Default for MultilineTextInput {
    fn default() -> Self {
        Self::new()
    }
}

impl MultilineTextInput {
    /// Create an empty multiline editor.
    #[must_use]
    pub fn new() -> Self {
        Self {
            text: String::new(),
            cursor_chars: 0,
            selection_anchor: None,
            preferred_visual_col: None,
            wrap_end_affinity: false,
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            coalescing_insert: false,
            scroll_px: 0.0,
        }
    }

    // -------------------------------------------------------------------------
    // Selection & inspection
    // -------------------------------------------------------------------------

    /// Current buffer text slice.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether the buffer is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Total number of Unicode scalar values (`char`s) in the buffer.
    #[inline]
    #[must_use]
    pub fn len_chars(&self) -> usize {
        self.text.chars().count()
    }

    /// Current caret position in Unicode scalar indices (`0..=self.len_chars()`).
    #[inline]
    #[must_use]
    pub fn cursor_chars(&self) -> usize {
        self.cursor_chars.min(self.len_chars())
    }

    /// Active non-empty selection range `(lo, hi)` in Unicode scalar indices, or `None`.
    #[must_use]
    pub fn selection_range(&self) -> Option<(usize, usize)> {
        let len = self.len_chars();
        let cur = self.cursor_chars.min(len);
        let anchor = self.selection_anchor?.min(len);
        if anchor < cur {
            Some((anchor, cur))
        } else if cur < anchor {
            Some((cur, anchor))
        } else {
            None
        }
    }

    /// Borrow the currently selected text slice, or `None` when there is no active selection.
    #[must_use]
    pub fn selected_text(&self) -> Option<&str> {
        let (lo, hi) = self.selection_range()?;
        let start_b = char_to_byte_idx(&self.text, lo);
        let end_b = char_to_byte_idx(&self.text, hi);
        Some(&self.text[start_b..end_b])
    }

    /// Whether a non-empty text selection is active.
    #[inline]
    #[must_use]
    pub fn has_selection(&self) -> bool {
        self.selection_range().is_some()
    }

    /// Clear any active selection without moving the caret.
    pub fn clear_selection(&mut self) {
        self.selection_anchor = None;
    }

    /// Reset the buffer, caret, selection, scroll offset, and undo/redo history to empty.
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor_chars = 0;
        self.selection_anchor = None;
        self.preferred_visual_col = None;
        self.wrap_end_affinity = false;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.coalescing_insert = false;
        self.scroll_px = 0.0;
    }

    /// Replace the entire buffer contents, normalizing `\r\n` / `\r` to `\n`, moving the caret
    /// to the end, and clearing selection, scroll offset, and undo/redo history.
    pub fn set_text(&mut self, value: impl Into<String>) {
        let raw = value.into();
        let normalized = normalize_line_endings(&raw);
        self.cursor_chars = normalized.chars().count();
        self.text = normalized;
        self.selection_anchor = None;
        self.preferred_visual_col = None;
        self.wrap_end_affinity = false;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.coalescing_insert = false;
        self.scroll_px = 0.0;
    }

    // -------------------------------------------------------------------------
    // Soft-wrapping & visual coordinate mapping
    // -------------------------------------------------------------------------

    /// Whether the caret is currently bound to the end of a soft-wrapped visual line (`End` /
    /// click-past-end disambiguation at soft-wrap seams).
    #[inline]
    #[must_use]
    pub const fn wrap_end_affinity(&self) -> bool {
        self.wrap_end_affinity
    }

    /// Split on `'\n'` and soft word-wrap each logical paragraph to `max_cols.max(1)` display
    /// columns without dropping or duplicating any character. Always returns at least one line.
    #[must_use]
    pub fn wrap_lines(&self, max_cols: usize) -> Vec<WrappedEditorLine> {
        wrap_editor_text(&self.text, max_cols)
    }

    /// Compute the caret's `(visual_line_idx, visual_display_col)` at `max_cols`.
    #[must_use]
    pub fn caret_visual_pos(&self, max_cols: usize) -> (usize, usize) {
        let lines = self.wrap_lines(max_cols);
        self.caret_visual_pos_in(&lines)
    }

    /// Map a visual `(visual_line, visual_col)` hit coordinate to the nearest Unicode scalar
    /// index in the buffer (clicks at or past a cluster's midpoint land after the cluster;
    /// out-of-bounds lines and columns clamp cleanly).
    #[must_use]
    pub fn char_idx_at_visual(
        &self,
        max_cols: usize,
        visual_line: usize,
        visual_col: f32,
    ) -> usize {
        let lines = self.wrap_lines(max_cols);
        self.char_idx_at_visual_in(&lines, visual_line, visual_col)
    }

    fn caret_visual_pos_in(&self, lines: &[WrappedEditorLine]) -> (usize, usize) {
        caret_visual_pos_for_lines(
            &self.text,
            lines,
            self.cursor_chars(),
            self.wrap_end_affinity,
        )
    }

    fn char_idx_at_visual_in(
        &self,
        lines: &[WrappedEditorLine],
        visual_line: usize,
        visual_col: f32,
    ) -> usize {
        let line_idx = visual_line.min(lines.len().saturating_sub(1));
        let line = &lines[line_idx];
        if !visual_col.is_finite() || visual_col <= 0.0 {
            return line.start_char;
        }
        let slice = line.slice(&self.text);
        let mut cur_col = 0usize;
        let mut cur_char = line.start_char;

        for (cluster, width) in grapheme_clusters(slice) {
            let cluster_chars = cluster.chars().count();
            if width > 0 {
                let start_col = cur_col as f32;
                let end_col = (cur_col + width) as f32;
                let mid = start_col + (width as f32) * 0.5;
                if visual_col < mid {
                    return cur_char;
                }
                if visual_col <= end_col {
                    return cur_char + cluster_chars;
                }
            }
            cur_col += width;
            cur_char += cluster_chars;
        }

        line.end_char
    }

    // -------------------------------------------------------------------------
    // Navigation
    // -------------------------------------------------------------------------

    /// Move caret one character left (or collapse active selection to its start when
    /// `extend_sel == false`). Returns `true` if caret or selection changed.
    pub fn move_left(&mut self, extend_sel: bool) -> bool {
        self.preferred_visual_col = None;
        if !extend_sel {
            if let Some((lo, _)) = self.selection_range() {
                self.cursor_chars = lo;
                self.selection_anchor = None;
                self.wrap_end_affinity = false;
                self.coalescing_insert = false;
                return true;
            }
            self.selection_anchor = None;
            let cur = self.cursor_chars();
            if cur == 0 {
                return false;
            }
            self.cursor_chars = cur - 1;
            self.wrap_end_affinity = false;
            self.coalescing_insert = false;
            return true;
        }

        let cur = self.cursor_chars();
        if cur == 0 {
            return false;
        }
        if self.selection_anchor.is_none() {
            self.selection_anchor = Some(cur);
        }
        self.cursor_chars = cur - 1;
        self.wrap_end_affinity = false;
        self.coalescing_insert = false;
        true
    }

    /// Move caret one character right (or collapse active selection to its end when
    /// `extend_sel == false`). Returns `true` if caret or selection changed.
    pub fn move_right(&mut self, extend_sel: bool) -> bool {
        self.preferred_visual_col = None;
        if !extend_sel {
            if let Some((_, hi)) = self.selection_range() {
                self.cursor_chars = hi;
                self.selection_anchor = None;
                self.wrap_end_affinity = false;
                self.coalescing_insert = false;
                return true;
            }
            self.selection_anchor = None;
            let len = self.len_chars();
            let cur = self.cursor_chars();
            if cur >= len {
                return false;
            }
            self.cursor_chars = cur + 1;
            self.wrap_end_affinity = false;
            self.coalescing_insert = false;
            return true;
        }

        let len = self.len_chars();
        let cur = self.cursor_chars();
        if cur >= len {
            return false;
        }
        if self.selection_anchor.is_none() {
            self.selection_anchor = Some(cur);
        }
        self.cursor_chars = cur + 1;
        self.wrap_end_affinity = false;
        self.coalescing_insert = false;
        true
    }

    /// Move caret to the previous word boundary. Returns `true` if caret or selection changed.
    pub fn move_word_left(&mut self, extend_sel: bool) -> bool {
        self.preferred_visual_col = None;
        let cur = self.cursor_chars();
        let target = prev_word_boundary(&self.text, cur);
        self.apply_cursor_move(target, false, extend_sel)
    }

    /// Move caret to the next word boundary. Returns `true` if caret or selection changed.
    pub fn move_word_right(&mut self, extend_sel: bool) -> bool {
        self.preferred_visual_col = None;
        let cur = self.cursor_chars();
        let target = next_word_boundary(&self.text, cur);
        self.apply_cursor_move(target, false, extend_sel)
    }

    /// Move caret up one visual line, preserving a sticky visual column across consecutive
    /// vertical moves. Collapses an active selection to its start before moving when
    /// `extend_sel == false`. Returns `true` if caret or selection changed.
    pub fn move_up(&mut self, max_cols: usize, extend_sel: bool) -> bool {
        let mut collapsed = false;
        if !extend_sel {
            if let Some((lo, _)) = self.selection_range() {
                self.cursor_chars = lo;
                self.selection_anchor = None;
                self.wrap_end_affinity = false;
                self.preferred_visual_col = None;
                self.coalescing_insert = false;
                collapsed = true;
            } else {
                self.selection_anchor = None;
            }
        }

        let lines = self.wrap_lines(max_cols);
        let (cur_line, cur_col) = self.caret_visual_pos_in(&lines);
        if cur_line == 0 {
            return collapsed;
        }

        let target_col = self.preferred_visual_col.unwrap_or(cur_col);
        self.preferred_visual_col = Some(target_col);

        if extend_sel && self.selection_anchor.is_none() {
            self.selection_anchor = Some(self.cursor_chars());
        }

        let target_line = cur_line - 1;
        let target_char = self.char_idx_at_visual_in(&lines, target_line, target_col as f32);
        let target_affinity = is_soft_wrap_line_end(&lines, target_line, target_char);

        let moved = self.cursor_chars() != target_char || self.wrap_end_affinity != target_affinity;
        self.cursor_chars = target_char;
        self.wrap_end_affinity = target_affinity;
        self.coalescing_insert = false;
        collapsed || moved
    }

    /// Move caret down one visual line, preserving a sticky visual column across consecutive
    /// vertical moves. Collapses an active selection to its end before moving when
    /// `extend_sel == false`. Returns `true` if caret or selection changed.
    pub fn move_down(&mut self, max_cols: usize, extend_sel: bool) -> bool {
        let mut collapsed = false;
        if !extend_sel {
            if let Some((_, hi)) = self.selection_range() {
                self.cursor_chars = hi;
                self.selection_anchor = None;
                self.wrap_end_affinity = false;
                self.preferred_visual_col = None;
                self.coalescing_insert = false;
                collapsed = true;
            } else {
                self.selection_anchor = None;
            }
        }

        let lines = self.wrap_lines(max_cols);
        let (cur_line, cur_col) = self.caret_visual_pos_in(&lines);
        if cur_line + 1 >= lines.len() {
            return collapsed;
        }

        let target_col = self.preferred_visual_col.unwrap_or(cur_col);
        self.preferred_visual_col = Some(target_col);

        if extend_sel && self.selection_anchor.is_none() {
            self.selection_anchor = Some(self.cursor_chars());
        }

        let target_line = cur_line + 1;
        let target_char = self.char_idx_at_visual_in(&lines, target_line, target_col as f32);
        let target_affinity = is_soft_wrap_line_end(&lines, target_line, target_char);

        let moved = self.cursor_chars() != target_char || self.wrap_end_affinity != target_affinity;
        self.cursor_chars = target_char;
        self.wrap_end_affinity = target_affinity;
        self.coalescing_insert = false;
        collapsed || moved
    }

    /// Move caret to the start of the current visual line (`Home`).
    pub fn move_line_start(&mut self, max_cols: usize, extend_sel: bool) -> bool {
        self.preferred_visual_col = None;
        let lines = self.wrap_lines(max_cols);
        let (cur_line, _) = self.caret_visual_pos_in(&lines);
        let target = lines[cur_line].start_char;
        self.apply_cursor_move(target, false, extend_sel)
    }

    /// Move caret to the end of the current visual line (`End`).
    pub fn move_line_end(&mut self, max_cols: usize, extend_sel: bool) -> bool {
        self.preferred_visual_col = None;
        let lines = self.wrap_lines(max_cols);
        let (cur_line, _) = self.caret_visual_pos_in(&lines);
        let target = lines[cur_line].end_char;
        let target_affinity = is_soft_wrap_line_end(&lines, cur_line, target);
        self.apply_cursor_move(target, target_affinity, extend_sel)
    }

    /// Move caret to the beginning of the document.
    pub fn move_doc_start(&mut self, extend_sel: bool) -> bool {
        self.preferred_visual_col = None;
        self.apply_cursor_move(0, false, extend_sel)
    }

    /// Move caret to the end of the document.
    pub fn move_doc_end(&mut self, extend_sel: bool) -> bool {
        self.preferred_visual_col = None;
        let len = self.len_chars();
        self.apply_cursor_move(len, false, extend_sel)
    }

    /// Select the entire buffer contents. Returns `true` if the selection changed.
    pub fn select_all(&mut self) -> bool {
        self.preferred_visual_col = None;
        self.wrap_end_affinity = false;
        let len = self.len_chars();
        if len == 0 {
            return false;
        }
        if self.selection_range() == Some((0, len)) && self.cursor_chars() == len {
            return false;
        }
        self.selection_anchor = Some(0);
        self.cursor_chars = len;
        self.coalescing_insert = false;
        true
    }

    /// Select the word (or contiguous punctuation/whitespace run) containing `char_idx`
    /// (double-click behavior). Returns `true` if caret or selection changed.
    pub fn select_word_at(&mut self, char_idx: usize) -> bool {
        self.preferred_visual_col = None;
        self.wrap_end_affinity = false;
        self.coalescing_insert = false;

        let chars: Vec<char> = self.text.chars().collect();
        if chars.is_empty() {
            return false;
        }

        let mut probe = char_idx.min(chars.len().saturating_sub(1));
        if chars[probe] == '\n' && probe > 0 && chars[probe - 1] != '\n' {
            probe -= 1;
        }
        if chars[probe] == '\n' {
            let changed = self.cursor_chars() != probe || self.has_selection();
            self.selection_anchor = None;
            self.cursor_chars = probe;
            return changed;
        }

        let cls = char_class(chars[probe]);
        let mut lo = probe;
        while lo > 0 && char_class(chars[lo - 1]) == cls {
            lo -= 1;
        }
        let mut hi = probe + 1;
        while hi < chars.len() && char_class(chars[hi]) == cls {
            hi += 1;
        }

        let changed = self.selection_anchor != Some(lo) || self.cursor_chars() != hi;
        self.selection_anchor = Some(lo);
        self.cursor_chars = hi;
        changed
    }

    /// Select the entire logical line (between `'\n'` boundaries) containing `char_idx`
    /// (triple-click behavior). Returns `true` if caret or selection changed.
    pub fn select_line_at(&mut self, char_idx: usize) -> bool {
        self.preferred_visual_col = None;
        self.wrap_end_affinity = false;
        self.coalescing_insert = false;

        let len = self.len_chars();
        if len == 0 {
            return false;
        }
        let pos = char_idx.min(len);
        let (lo, hi) = logical_line_bounds(&self.text, pos);
        if lo == hi {
            let changed = self.cursor_chars() != lo || self.has_selection();
            self.selection_anchor = None;
            self.cursor_chars = lo;
            return changed;
        }

        let changed = self.selection_anchor != Some(lo) || self.cursor_chars() != hi;
        self.selection_anchor = Some(lo);
        self.cursor_chars = hi;
        changed
    }

    /// Place (or shift-extend) the caret from a pointer click at `(visual_line, visual_col)`.
    pub fn set_cursor_from_click(
        &mut self,
        max_cols: usize,
        visual_line: usize,
        visual_col: f32,
        extend_sel: bool,
    ) -> bool {
        self.preferred_visual_col = None;
        let lines = self.wrap_lines(max_cols);
        let line_idx = visual_line.min(lines.len().saturating_sub(1));
        let target = self.char_idx_at_visual_in(&lines, line_idx, visual_col);
        let target_affinity = is_soft_wrap_line_end(&lines, line_idx, target);
        self.apply_cursor_move(target, target_affinity, extend_sel)
    }

    fn apply_cursor_move(
        &mut self,
        target: usize,
        target_affinity: bool,
        extend_sel: bool,
    ) -> bool {
        let len = self.len_chars();
        let target = target.min(len);
        let cur = self.cursor_chars();
        let had_sel = self.has_selection();

        if extend_sel {
            if cur == target && self.wrap_end_affinity == target_affinity {
                return false;
            }
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(cur);
            }
            self.cursor_chars = target;
            self.wrap_end_affinity = target_affinity;
            self.coalescing_insert = false;
            true
        } else {
            let changed = cur != target || had_sel || self.wrap_end_affinity != target_affinity;
            self.selection_anchor = None;
            self.cursor_chars = target;
            self.wrap_end_affinity = target_affinity;
            self.coalescing_insert = false;
            changed
        }
    }

    // -------------------------------------------------------------------------
    // Editing
    // -------------------------------------------------------------------------

    /// Insert `s` at the caret (replacing any active selection). Normalizes `\r\n` and `\r` to
    /// `\n`, expands `\t` to 4 spaces, and drops other control characters. Returns `true` if the
    /// buffer changed.
    pub fn insert_str(&mut self, s: &str) -> bool {
        let sanitized = sanitize_insert_text(s);
        if sanitized.is_empty() {
            return false;
        }

        let sel = self.selection_range();
        let added_chars = sanitized.chars().count();
        let single_coalescable_char = sel.is_none()
            && added_chars == 1
            && sanitized
                .chars()
                .next()
                .is_some_and(|ch| ch != '\n' && !ch.is_whitespace());

        if single_coalescable_char && self.coalescing_insert {
            // Continue the active single-char typing undo group.
            self.redo_stack.clear();
        } else {
            self.push_undo_snapshot();
            self.coalescing_insert = single_coalescable_char;
        }

        let (lo, hi) = sel.unwrap_or_else(|| {
            let cur = self.cursor_chars();
            (cur, cur)
        });
        let start_b = char_to_byte_idx(&self.text, lo);
        let end_b = char_to_byte_idx(&self.text, hi);
        self.text.replace_range(start_b..end_b, &sanitized);
        self.cursor_chars = lo + added_chars;
        self.selection_anchor = None;
        self.preferred_visual_col = None;
        self.wrap_end_affinity = false;
        true
    }

    /// Insert a newline (`'\n'`) at the caret (replacing any active selection).
    pub fn insert_newline(&mut self) -> bool {
        self.insert_str("\n")
    }

    /// Delete the active selection, or one character immediately before the caret (`Backspace`).
    pub fn backspace(&mut self) -> bool {
        if let Some((lo, hi)) = self.selection_range() {
            return self.delete_char_range(lo, hi);
        }
        let cur = self.cursor_chars();
        if cur == 0 {
            return false;
        }
        self.delete_char_range(cur - 1, cur)
    }

    /// Delete the active selection, or one character immediately after the caret (`Delete`).
    pub fn delete_forward(&mut self) -> bool {
        if let Some((lo, hi)) = self.selection_range() {
            return self.delete_char_range(lo, hi);
        }
        let len = self.len_chars();
        let cur = self.cursor_chars();
        if cur >= len {
            return false;
        }
        self.delete_char_range(cur, cur + 1)
    }

    /// Delete the active selection, or from the previous word boundary to the caret.
    pub fn delete_word_backward(&mut self) -> bool {
        if let Some((lo, hi)) = self.selection_range() {
            return self.delete_char_range(lo, hi);
        }
        let cur = self.cursor_chars();
        let start = prev_word_boundary(&self.text, cur);
        if start == cur {
            return false;
        }
        self.delete_char_range(start, cur)
    }

    /// Delete the active selection, or from the caret to the next word boundary.
    pub fn delete_word_forward(&mut self) -> bool {
        if let Some((lo, hi)) = self.selection_range() {
            return self.delete_char_range(lo, hi);
        }
        let cur = self.cursor_chars();
        let end = next_word_boundary(&self.text, cur);
        if end == cur {
            return false;
        }
        self.delete_char_range(cur, end)
    }

    /// Delete the active selection, or from the current visual (or logical, if already at a
    /// soft-wrap start) line start to the caret.
    pub fn delete_to_line_start(&mut self, max_cols: usize) -> bool {
        if let Some((lo, hi)) = self.selection_range() {
            return self.delete_char_range(lo, hi);
        }
        let cur = self.cursor_chars();
        let lines = self.wrap_lines(max_cols);
        let (cur_line, _) = self.caret_visual_pos_in(&lines);
        let visual_start = lines[cur_line].start_char;
        let start = if cur > visual_start {
            visual_start
        } else {
            logical_line_bounds(&self.text, cur).0
        };
        if start >= cur {
            return false;
        }
        self.delete_char_range(start, cur)
    }

    /// Delete the active selection, or from the caret to the current visual line end. If the
    /// caret is already at the end of a line and immediately followed by `'\n'`, deletes the
    /// `'\n'`.
    pub fn delete_to_line_end(&mut self, max_cols: usize) -> bool {
        if let Some((lo, hi)) = self.selection_range() {
            return self.delete_char_range(lo, hi);
        }
        let cur = self.cursor_chars();
        let len = self.len_chars();
        if cur >= len {
            return false;
        }
        let lines = self.wrap_lines(max_cols);
        let (cur_line, _) = self.caret_visual_pos_in(&lines);
        let line = &lines[cur_line];
        let end = if cur < line.end_char {
            line.end_char
        } else if line.hard_break {
            (cur + 1).min(len)
        } else if cur_line + 1 < lines.len() {
            let next_line = &lines[cur_line + 1];
            if cur < next_line.end_char {
                next_line.end_char
            } else if next_line.hard_break {
                (cur + 1).min(len)
            } else {
                cur
            }
        } else {
            cur
        };
        if end <= cur {
            return false;
        }
        self.delete_char_range(cur, end)
    }

    /// Remove and return the active selection, or `None` when nothing is selected.
    pub fn cut_selection(&mut self) -> Option<String> {
        let (lo, hi) = self.selection_range()?;
        let start_b = char_to_byte_idx(&self.text, lo);
        let end_b = char_to_byte_idx(&self.text, hi);
        let cut = self.text[start_b..end_b].to_owned();
        let _ = self.delete_char_range(lo, hi);
        Some(cut)
    }

    fn delete_char_range(&mut self, lo: usize, hi: usize) -> bool {
        let len = self.len_chars();
        let lo = lo.min(len);
        let hi = hi.min(len);
        if lo >= hi {
            return false;
        }
        self.push_undo_snapshot();
        self.coalescing_insert = false;
        let start_b = char_to_byte_idx(&self.text, lo);
        let end_b = char_to_byte_idx(&self.text, hi);
        self.text.replace_range(start_b..end_b, "");
        self.cursor_chars = lo;
        self.selection_anchor = None;
        self.preferred_visual_col = None;
        self.wrap_end_affinity = false;
        true
    }

    // -------------------------------------------------------------------------
    // Undo / Redo
    // -------------------------------------------------------------------------

    /// Undo the previous edit group. Returns `true` if a snapshot was restored.
    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop_back() else {
            return false;
        };
        if self.redo_stack.len() >= MAX_UNDO_SNAPSHOTS {
            self.redo_stack.pop_front();
        }
        self.redo_stack.push_back(self.snapshot());
        self.restore_snapshot(prev);
        true
    }

    /// Redo the last undone edit group. Returns `true` if a snapshot was restored.
    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop_back() else {
            return false;
        };
        if self.undo_stack.len() >= MAX_UNDO_SNAPSHOTS {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(self.snapshot());
        self.restore_snapshot(next);
        true
    }

    /// Whether at least one undo snapshot is available.
    #[inline]
    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    /// Whether at least one redo snapshot is available.
    #[inline]
    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    fn snapshot(&self) -> EditorSnapshot {
        EditorSnapshot {
            text: self.text.clone(),
            cursor_chars: self.cursor_chars(),
            selection_anchor: self.selection_anchor,
        }
    }

    fn push_undo_snapshot(&mut self) {
        self.redo_stack.clear();
        if self.undo_stack.len() >= MAX_UNDO_SNAPSHOTS {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(self.snapshot());
    }

    fn restore_snapshot(&mut self, snap: EditorSnapshot) {
        self.text = snap.text;
        let len = self.len_chars();
        self.cursor_chars = snap.cursor_chars.min(len);
        self.selection_anchor = snap.selection_anchor.map(|a| a.min(len));
        self.preferred_visual_col = None;
        self.wrap_end_affinity = false;
        self.coalescing_insert = false;
    }

    // -------------------------------------------------------------------------
    // Internal vertical scroll state
    // -------------------------------------------------------------------------

    /// Current vertical scroll offset in logical pixels (`>= 0.0`).
    #[inline]
    #[must_use]
    pub fn scroll_px(&self) -> f32 {
        self.scroll_px
    }

    /// Set the vertical scroll offset clamped to `0.0..=(content_h - viewport_h).max(0.0)`.
    /// Returns `true` if the offset changed.
    pub fn set_scroll_px(&mut self, y: f32, content_h: f32, viewport_h: f32) -> bool {
        let max_y = max_scroll(content_h, viewport_h);
        let next = if y.is_finite() {
            y.clamp(0.0, max_y)
        } else {
            self.scroll_px.clamp(0.0, max_y)
        };
        let changed = (next - self.scroll_px).abs() > 1e-4;
        self.scroll_px = next;
        changed
    }

    /// Adjust the vertical scroll offset by `delta_px`, clamped to content bounds.
    /// Returns `true` if the offset changed.
    pub fn scroll_by(&mut self, delta_px: f32, content_h: f32, viewport_h: f32) -> bool {
        if !delta_px.is_finite() {
            return self.set_scroll_px(self.scroll_px, content_h, viewport_h);
        }
        self.set_scroll_px(self.scroll_px + delta_px, content_h, viewport_h)
    }

    /// Scroll minimally so the caret's visual line `[caret_top, caret_bottom]` is visible inside
    /// `viewport_h`, clamping to content bounds. Returns `true` if the offset changed.
    pub fn ensure_caret_visible(&mut self, max_cols: usize, line_h: f32, viewport_h: f32) -> bool {
        if !line_h.is_finite() || line_h <= 0.0 || !viewport_h.is_finite() || viewport_h <= 0.0 {
            return self.set_scroll_px(0.0, 0.0, 0.0);
        }
        let lines = self.wrap_lines(max_cols);
        let content_h = (lines.len() as f32) * line_h;
        let max_y = max_scroll(content_h, viewport_h);
        let (caret_line, _) = self.caret_visual_pos_in(&lines);
        let caret_top = (caret_line as f32) * line_h;
        let caret_bottom = caret_top + line_h;

        let mut next = self.scroll_px.clamp(0.0, max_y);
        if caret_top < next {
            next = caret_top;
        } else if caret_bottom > next + viewport_h {
            next = (caret_bottom - viewport_h).max(0.0);
        }
        self.set_scroll_px(next, content_h, viewport_h)
    }
}

fn max_scroll(content_h: f32, viewport_h: f32) -> f32 {
    let ch = if content_h.is_finite() {
        content_h.max(0.0)
    } else {
        0.0
    };
    let vh = if viewport_h.is_finite() {
        viewport_h.max(0.0)
    } else {
        0.0
    };
    (ch - vh).max(0.0)
}

fn is_soft_wrap_line_end(lines: &[WrappedEditorLine], line_idx: usize, char_idx: usize) -> bool {
    let Some(line) = lines.get(line_idx) else {
        return false;
    };
    !line.hard_break
        && line_idx + 1 < lines.len()
        && char_idx == line.end_char
        && lines[line_idx + 1].start_char == char_idx
}

struct ClusterSpan {
    start_char: usize,
    end_char: usize,
    start_byte: usize,
    end_byte: usize,
    width: usize,
    is_ws: bool,
}

/// Split on `'\n'` and soft word-wrap each logical paragraph to `max_cols.max(1)` display
/// columns without dropping or duplicating any character. Always returns at least one line.
/// Shared single-source-of-truth mapping from scalar cursor + soft-wrap affinity to
/// `(visual_line_idx, display_col)` inside `lines`.
pub(crate) fn caret_visual_pos_for_lines(
    text: &str,
    lines: &[WrappedEditorLine],
    cursor_chars: usize,
    wrap_end_affinity: bool,
) -> (usize, usize) {
    if lines.is_empty() {
        return (0, 0);
    }
    let cursor = cursor_chars.min(text.chars().count());
    let mut chosen_idx = lines.len().saturating_sub(1);

    for (i, line) in lines.iter().enumerate() {
        if cursor < line.start_char {
            chosen_idx = i.saturating_sub(1);
            break;
        }
        if cursor < line.end_char {
            chosen_idx = i;
            break;
        }
        if cursor == line.end_char {
            let is_soft_seam =
                !line.hard_break && i + 1 < lines.len() && lines[i + 1].start_char == cursor;
            if !is_soft_seam || wrap_end_affinity {
                chosen_idx = i;
                break;
            }
        }
    }

    let line = &lines[chosen_idx];
    let col = visual_col_for_char_in_line(text, line, cursor);
    (chosen_idx, col)
}

pub(crate) fn wrap_editor_text(text: &str, max_cols: usize) -> Vec<WrappedEditorLine> {
    let limit = max_cols.max(1);
    let mut out = Vec::new();
    let mut para_start_byte = 0usize;
    let mut para_start_char = 0usize;

    for (byte_idx, ch) in text.char_indices() {
        if ch == '\n' {
            wrap_paragraph_into(
                &text[para_start_byte..byte_idx],
                para_start_char,
                para_start_byte,
                true,
                limit,
                &mut out,
            );
            let para_chars = text[para_start_byte..byte_idx].chars().count();
            para_start_char += para_chars + 1;
            para_start_byte = byte_idx + 1;
        }
    }

    wrap_paragraph_into(
        &text[para_start_byte..],
        para_start_char,
        para_start_byte,
        false,
        limit,
        &mut out,
    );

    debug_assert!(!out.is_empty());
    out
}

fn wrap_paragraph_into(
    para: &str,
    para_start_char: usize,
    para_start_byte: usize,
    has_trailing_newline: bool,
    limit: usize,
    out: &mut Vec<WrappedEditorLine>,
) {
    if para.is_empty() {
        out.push(WrappedEditorLine {
            start_char: para_start_char,
            end_char: para_start_char,
            start_byte: para_start_byte,
            end_byte: para_start_byte,
            hard_break: has_trailing_newline,
        });
        return;
    }

    let mut clusters: Vec<ClusterSpan> = Vec::new();
    let mut cur_char = para_start_char;
    let mut cur_byte = para_start_byte;
    for (cluster, width) in grapheme_clusters(para) {
        let c_chars = cluster.chars().count();
        let c_bytes = cluster.len();
        clusters.push(ClusterSpan {
            start_char: cur_char,
            end_char: cur_char + c_chars,
            start_byte: cur_byte,
            end_byte: cur_byte + c_bytes,
            width,
            is_ws: cluster.chars().all(char::is_whitespace),
        });
        cur_char += c_chars;
        cur_byte += c_bytes;
    }

    let mut line_start = 0usize;
    let mut line_cols = 0usize;
    let mut last_ws_break: Option<usize> = None;

    for i in 0..clusters.len() {
        let w = clusters[i].width;
        if w > 0 && line_cols > 0 && line_cols + w > limit {
            if let Some(brk) = last_ws_break {
                if brk > line_start {
                    emit_cluster_line(&clusters, line_start, brk, false, out);
                    line_start = brk;
                    last_ws_break = None;
                    line_cols = clusters[line_start..i].iter().map(|c| c.width).sum();
                }
            }
            if line_cols > 0 && line_cols + w > limit {
                emit_cluster_line(&clusters, line_start, i, false, out);
                line_start = i;
                last_ws_break = None;
                line_cols = 0;
            }
        }
        line_cols += w;
        if clusters[i].is_ws {
            last_ws_break = Some(i + 1);
        }
    }

    emit_cluster_line(
        &clusters,
        line_start,
        clusters.len(),
        has_trailing_newline,
        out,
    );
}

fn emit_cluster_line(
    clusters: &[ClusterSpan],
    start_idx: usize,
    end_idx: usize,
    hard_break: bool,
    out: &mut Vec<WrappedEditorLine>,
) {
    debug_assert!(start_idx < end_idx);
    let first = &clusters[start_idx];
    let last = &clusters[end_idx - 1];
    out.push(WrappedEditorLine {
        start_char: first.start_char,
        end_char: last.end_char,
        start_byte: first.start_byte,
        end_byte: last.end_byte,
        hard_break,
    });
}

fn visual_col_for_char_in_line(full: &str, line: &WrappedEditorLine, target_char: usize) -> usize {
    if target_char <= line.start_char {
        return 0;
    }
    let slice = line.slice(full);
    let mut cur_col = 0usize;
    let mut cur_char = line.start_char;
    for (cluster, width) in grapheme_clusters(slice) {
        let cluster_chars = cluster.chars().count();
        if target_char <= cur_char {
            return cur_col;
        }
        if target_char < cur_char + cluster_chars {
            // Caret sits inside a multi-scalar grapheme cluster; anchor cleanly at cluster start.
            return cur_col;
        }
        cur_col += width;
        cur_char += cluster_chars;
    }
    cur_col
}

fn normalize_line_endings(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

fn sanitize_insert_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                out.push('\n');
            }
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn logical_line_bounds(text: &str, char_idx: usize) -> (usize, usize) {
    let chars: Vec<char> = text.chars().collect();
    let pos = char_idx.min(chars.len());
    let mut lo = pos;
    while lo > 0 && chars[lo - 1] != '\n' {
        lo -= 1;
    }
    let mut hi = pos;
    while hi < chars.len() && chars[hi] != '\n' {
        hi += 1;
    }
    (lo, hi)
}

fn prev_word_boundary(text: &str, cursor_chars: usize) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let mut i = cursor_chars.min(chars.len());
    if i == 0 {
        return 0;
    }
    if chars[i - 1] == '\n' {
        return i - 1;
    }
    while i > 0 && char_class(chars[i - 1]) == CharClass::Whitespace {
        i -= 1;
    }
    if i == 0 || chars[i - 1] == '\n' {
        return i;
    }
    let cls = char_class(chars[i - 1]);
    while i > 0 && char_class(chars[i - 1]) == cls {
        i -= 1;
    }
    i
}

fn next_word_boundary(text: &str, cursor_chars: usize) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut i = cursor_chars.min(len);
    if i >= len {
        return len;
    }
    if chars[i] == '\n' {
        return i + 1;
    }
    while i < len && char_class(chars[i]) == CharClass::Whitespace {
        i += 1;
    }
    if i >= len || chars[i] == '\n' {
        return i;
    }
    let cls = char_class(chars[i]);
    while i < len && char_class(chars[i]) == cls {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display_width::display_width;

    #[test]
    fn wrap_lines_empty_trailing_newline_and_lossless_partition() {
        let mut ed = MultilineTextInput::new();
        let empty_lines = ed.wrap_lines(10);
        assert_eq!(empty_lines.len(), 1);
        assert_eq!(empty_lines[0].slice(ed.as_str()), "");
        assert_eq!(empty_lines[0].start_char, 0);
        assert_eq!(empty_lines[0].end_char, 0);
        assert!(!empty_lines[0].hard_break);

        ed.set_text("abc\n");
        let lines = ed.wrap_lines(10);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].slice(ed.as_str()), "abc");
        assert_eq!((lines[0].start_char, lines[0].end_char), (0, 3));
        assert!(lines[0].hard_break);
        assert_eq!(lines[1].slice(ed.as_str()), "");
        assert_eq!((lines[1].start_char, lines[1].end_char), (4, 4));
        assert!(!lines[1].hard_break);

        // Soft word-wrap + hard-break overlong token: zero dropped/duplicated chars.
        let sample = "hello world\nfoo superlongword bar\n\nend";
        ed.set_text(sample);
        let wrapped = ed.wrap_lines(8);
        let reconstructed: String = wrapped
            .iter()
            .map(|l| {
                let mut s = l.slice(ed.as_str()).to_owned();
                if l.hard_break {
                    s.push('\n');
                }
                s
            })
            .collect();
        assert_eq!(reconstructed, sample);
        let texts: Vec<&str> = wrapped.iter().map(|l| l.slice(ed.as_str())).collect();
        assert_eq!(
            texts,
            vec!["hello ", "world", "foo ", "superlon", "gword ", "bar", "", "end"]
        );
        for line in &wrapped {
            assert!(display_width(line.slice(ed.as_str())) <= 8);
        }
    }

    #[test]
    fn wrap_lines_and_caret_handle_cjk_zwj_emoji_and_narrow_widths() {
        let mut ed = MultilineTextInput::new();
        // Mix wide CJK (width 2), ZWJ family emoji (5 scalars, width 2), and ASCII.
        ed.set_text("a 漢👨‍👩‍👧b");
        // Widths: a(1) ' '(1) 漢(2) family(2) b(1)
        let lines = ed.wrap_lines(4);
        let texts: Vec<&str> = lines.iter().map(|l| l.slice(ed.as_str())).collect();
        assert_eq!(texts, vec!["a ", "漢👨‍👩‍👧", "b"]);

        // Narrow max_cols=1 still places wide chars cleanly without panic or loss.
        let narrow = ed.wrap_lines(1);
        let joined: String = narrow.iter().map(|l| l.slice(ed.as_str())).collect();
        assert_eq!(joined, "a 漢👨‍👩‍👧b");

        // Half-cell hit testing on wide CJK and multi-scalar ZWJ cluster.
        ed.set_text("漢👨‍👩‍👧x");
        assert_eq!(ed.char_idx_at_visual(20, 0, 0.0), 0);
        assert_eq!(ed.char_idx_at_visual(20, 0, 0.9), 0);
        assert_eq!(ed.char_idx_at_visual(20, 0, 1.0), 1); // past half of '漢'
        assert_eq!(ed.char_idx_at_visual(20, 0, 2.9), 1); // before half of family emoji
        assert_eq!(ed.char_idx_at_visual(20, 0, 3.0), 6); // after all 5 scalars of family emoji
        assert_eq!(ed.char_idx_at_visual(20, 0, 4.4), 6); // before half of 'x'
        assert_eq!(ed.char_idx_at_visual(20, 0, 4.5), 7); // after 'x'
        assert_eq!(ed.char_idx_at_visual(20, 99, 99.0), 7); // clamped out-of-bounds
        assert_eq!(ed.char_idx_at_visual(20, 0, f32::NAN), 0);

        // Moving one char at a time through multi-scalar ZWJ never panics in caret_visual_pos.
        ed.move_doc_start(false);
        for _ in 0..=ed.len_chars() {
            let _ = ed.caret_visual_pos(4);
            let _ = ed.move_right(false);
        }
    }

    #[test]
    fn navigation_sticky_column_and_soft_wrap_seam_disambiguation() {
        let mut ed = MultilineTextInput::new();
        ed.set_text("abcdef\nx\n123456");
        // Caret starts at end of line 2: (2, 6). Move left once -> (2, 5).
        assert!(ed.move_left(false));
        assert_eq!(ed.caret_visual_pos(20), (2, 5));

        // Up across shorter line preserves sticky column 5 -> lands at (1, 1) then (0, 5).
        assert!(ed.move_up(20, false));
        assert_eq!(ed.caret_visual_pos(20), (1, 1));
        assert!(ed.move_up(20, false));
        assert_eq!(ed.caret_visual_pos(20), (0, 5));
        assert!(!ed.move_up(20, false)); // already on top line

        // Down preserves sticky column back to (2, 5).
        assert!(ed.move_down(20, false));
        assert_eq!(ed.caret_visual_pos(20), (1, 1));
        assert!(ed.move_down(20, false));
        assert_eq!(ed.caret_visual_pos(20), (2, 5));
        assert!(!ed.move_down(20, false)); // already on bottom line

        // Soft-wrap seam disambiguation ("hello " on line 0, "world" on line 1 at max_cols=6).
        ed.set_text("hello world");
        assert!(ed.move_doc_start(false));
        assert_eq!(ed.caret_visual_pos(6), (0, 0));

        // End on line 0 puts caret visually at end of line 0 (0, 6), not (1, 0).
        assert!(ed.move_line_end(6, false));
        assert_eq!(ed.cursor_chars(), 6);
        assert_eq!(ed.caret_visual_pos(6), (0, 6));

        // Home on line 0 goes back to (0, 0).
        assert!(ed.move_line_start(6, false));
        assert_eq!(ed.caret_visual_pos(6), (0, 0));

        // Down from (0, 0) lands cleanly at (1, 0) (char 6).
        assert!(ed.move_down(6, false));
        assert_eq!(ed.cursor_chars(), 6);
        assert_eq!(ed.caret_visual_pos(6), (1, 0));

        // Click at end of line 0 vs start of line 1 disambiguates cleanly.
        assert!(ed.set_cursor_from_click(6, 0, 10.0, false));
        assert_eq!(ed.caret_visual_pos(6), (0, 6));
        assert!(ed.set_cursor_from_click(6, 1, 0.0, false));
        assert_eq!(ed.caret_visual_pos(6), (1, 0));
    }

    #[test]
    fn selection_collapse_word_and_line_clicks_and_cut() {
        let mut ed = MultilineTextInput::new();
        ed.set_text("alpha beta_2\nsecond line");

        // Double-click selects word; triple-click selects logical line.
        assert!(ed.select_word_at(7)); // inside "beta_2"
        assert_eq!(ed.selected_text(), Some("beta_2"));
        assert_eq!(ed.selection_range(), Some((6, 12)));

        // Non-extending move_left collapses to lo; move_right collapses to hi.
        assert!(ed.move_left(false));
        assert!(!ed.has_selection());
        assert_eq!(ed.cursor_chars(), 6);

        assert!(ed.select_word_at(7));
        assert!(ed.move_right(false));
        assert!(!ed.has_selection());
        assert_eq!(ed.cursor_chars(), 12);

        // Select second line via select_line_at, then move_up collapses to lo and moves up.
        assert!(ed.select_line_at(15));
        assert_eq!(ed.selected_text(), Some("second line"));
        assert!(ed.move_up(40, false));
        assert!(!ed.has_selection());
        assert_eq!(ed.caret_visual_pos(40), (0, 0));

        // Select first line and move_down collapses to hi and moves down.
        assert!(ed.select_line_at(2));
        assert_eq!(ed.selected_text(), Some("alpha beta_2"));
        assert!(ed.move_down(40, false));
        assert!(!ed.has_selection());
        assert_eq!(ed.caret_visual_pos(40).0, 1);

        // Select all & cut
        assert!(ed.select_all());
        assert_eq!(ed.selected_text(), Some("alpha beta_2\nsecond line"));
        assert_eq!(
            ed.cut_selection().as_deref(),
            Some("alpha beta_2\nsecond line")
        );
        assert!(ed.is_empty());
        assert_eq!(ed.cut_selection(), None);

        // Undo restores the cut text with its selection.
        assert!(ed.undo());
        assert_eq!(ed.as_str(), "alpha beta_2\nsecond line");
        assert_eq!(ed.selected_text(), Some("alpha beta_2\nsecond line"));
    }

    #[test]
    fn editing_sanitization_word_jumps_and_line_deletes() {
        let mut ed = MultilineTextInput::new();
        assert!(!ed.insert_str("\x00\x1b"));
        assert!(ed.insert_str("a\r\nb\rc\td\x07"));
        assert_eq!(ed.as_str(), "a\nb\nc    d");

        // Word jumps and word deletes.
        ed.set_text("alpha beta   gamma");
        assert!(ed.move_word_left(false));
        assert_eq!(ed.cursor_chars(), 13);
        assert!(ed.move_word_left(false));
        assert_eq!(ed.cursor_chars(), 6);
        assert!(ed.move_word_right(false));
        assert_eq!(ed.cursor_chars(), 10);

        assert!(ed.move_doc_end(false));
        assert!(ed.delete_word_backward());
        assert_eq!(ed.as_str(), "alpha beta   ");
        assert!(ed.delete_word_backward());
        assert_eq!(ed.as_str(), "alpha ");
        assert!(ed.move_doc_start(false));
        assert!(ed.delete_word_forward());
        assert_eq!(ed.as_str(), " ");
        assert!(ed.delete_word_forward());
        assert_eq!(ed.as_str(), "");

        // delete_to_line_start & delete_to_line_end (including deleting trailing '\n').
        ed.set_text("hello world\nsecond");
        assert!(ed.set_cursor_from_click(80, 0, 5.0, false)); // "hello| world"
        assert!(ed.delete_to_line_end(80));
        assert_eq!(ed.as_str(), "hello\nsecond");
        // Now at end of line 0 before '\n': deletes '\n'.
        assert!(ed.delete_to_line_end(80));
        assert_eq!(ed.as_str(), "hellosecond");
        // Delete to line start removes "hello".
        assert!(ed.delete_to_line_start(80));
        assert_eq!(ed.as_str(), "second");
        assert!(!ed.delete_to_line_start(80)); // already at start
    }

    #[test]
    fn undo_redo_coalescing_and_128_snapshot_bound() {
        let mut ed = MultilineTextInput::new();
        assert!(!ed.can_undo());
        assert!(!ed.can_redo());

        // Single-char non-ws inserts coalesce into one undo step.
        for ch in ["h", "e", "l", "l", "o"] {
            assert!(ed.insert_str(ch));
        }
        assert_eq!(ed.as_str(), "hello");
        assert!(ed.can_undo());
        assert!(ed.undo());
        assert_eq!(ed.as_str(), "");
        assert!(!ed.can_undo());
        assert!(ed.can_redo());
        assert!(ed.redo());
        assert_eq!(ed.as_str(), "hello");

        // Whitespace, newline, paste (>1 char), cursor jump, and delete break coalescing.
        assert!(ed.insert_str(" ")); // new group
        assert!(ed.insert_str("w"));
        assert!(ed.insert_str("o")); // coalesces with 'w'
        assert!(ed.insert_newline()); // new group
        assert!(ed.insert_str("pasted")); // new group (>1 char)
        assert!(ed.insert_str("!")); // fresh group after paste
        assert_eq!(ed.as_str(), "hello wo\npasted!");

        assert!(ed.undo());
        assert_eq!(ed.as_str(), "hello wo\npasted");
        assert!(ed.undo());
        assert_eq!(ed.as_str(), "hello wo\n");
        assert!(ed.undo());
        assert_eq!(ed.as_str(), "hello wo");
        assert!(ed.undo());
        assert_eq!(ed.as_str(), "hello ");
        assert!(ed.undo());
        assert_eq!(ed.as_str(), "hello");

        // Any edit clears redo stack.
        assert!(ed.can_redo());
        assert!(ed.backspace());
        assert!(!ed.can_redo());
        assert_eq!(ed.as_str(), "hell");

        // Undo stack is bounded to 128 snapshots.
        ed.clear();
        for i in 0..160 {
            let chunk = format!("{i} ");
            assert!(ed.insert_str(&chunk));
        }
        let mut undone = 0usize;
        while ed.undo() {
            undone += 1;
        }
        assert_eq!(undone, MAX_UNDO_SNAPSHOTS);
    }

    #[test]
    fn internal_scroll_clamping_and_ensure_caret_visible() {
        let mut ed = MultilineTextInput::new();
        ed.set_text("l0\nl1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9");
        // 10 lines * 20px = 200px content, 60px viewport -> max scroll = 140px.
        assert_eq!(ed.scroll_px(), 0.0);
        assert!(ed.set_scroll_px(500.0, 200.0, 60.0));
        assert_eq!(ed.scroll_px(), 140.0);
        assert!(!ed.set_scroll_px(500.0, 200.0, 60.0));
        assert!(ed.scroll_by(-40.0, 200.0, 60.0));
        assert_eq!(ed.scroll_px(), 100.0);
        assert!(ed.scroll_by(-500.0, 200.0, 60.0));
        assert_eq!(ed.scroll_px(), 0.0);
        assert!(!ed.set_scroll_px(f32::NAN, 200.0, 60.0));

        // Caret is on line 9 (180..200) -> ensure_caret_visible scrolls to 140.0.
        assert!(ed.ensure_caret_visible(40, 20.0, 60.0));
        assert_eq!(ed.scroll_px(), 140.0);
        assert!(!ed.ensure_caret_visible(40, 20.0, 60.0));

        // Move caret up to line 6 (120..140) -> scrolls up to 120.0.
        for _ in 0..3 {
            assert!(ed.move_up(40, false));
        }
        assert_eq!(ed.caret_visual_pos(40).0, 6);
        assert!(ed.ensure_caret_visible(40, 20.0, 60.0));
        assert_eq!(ed.scroll_px(), 120.0);

        // Move to doc start (line 0) -> scrolls to 0.0.
        assert!(ed.move_doc_start(false));
        assert!(ed.ensure_caret_visible(40, 20.0, 60.0));
        assert_eq!(ed.scroll_px(), 0.0);

        // Shrink content below viewport -> scroll clamps back to 0.0.
        assert!(ed.set_scroll_px(100.0, 200.0, 60.0));
        ed.set_text("short");
        assert_eq!(ed.scroll_px(), 0.0);
    }

    #[test]
    fn extend_selection_navigation_and_selection_replacement_utf8() {
        let mut ed = MultilineTextInput::new();
        ed.set_text("αβ γδ\nεζ ηθ");

        // Shift+Left / Shift+WordLeft / Shift+Home / Shift+DocStart
        assert!(ed.move_left(true));
        assert_eq!(ed.selected_text(), Some("θ"));
        assert!(ed.move_word_left(true));
        assert_eq!(ed.selected_text(), Some("ηθ"));
        assert!(ed.move_line_start(40, true));
        assert_eq!(ed.selected_text(), Some("εζ ηθ"));
        assert!(ed.move_doc_start(true));
        assert_eq!(ed.selected_text(), Some("αβ γδ\nεζ ηθ"));

        // Clear selection leaves caret where it is; Shift+DocEnd selects forward.
        ed.clear_selection();
        assert!(!ed.has_selection());
        assert_eq!(ed.cursor_chars(), 0);
        assert!(ed.move_doc_end(true));
        assert_eq!(ed.selected_text(), Some("αβ γδ\nεζ ηθ"));

        // Typing replaces selection cleanly; backspace/delete_forward delete selection.
        assert!(ed.insert_str("🔥ok"));
        assert_eq!(ed.as_str(), "🔥ok");
        assert!(!ed.has_selection());
        assert!(ed.move_left(true));
        assert!(ed.move_left(true));
        assert_eq!(ed.selected_text(), Some("ok"));
        assert!(ed.delete_forward());
        assert_eq!(ed.as_str(), "🔥");
        assert!(ed.backspace());
        assert!(ed.is_empty());

        // Shift-click extends selection from anchor cleanly.
        ed.set_text("hello world");
        assert!(ed.set_cursor_from_click(6, 0, 2.0, false)); // "he|llo "
        assert!(ed.set_cursor_from_click(6, 1, 3.0, true)); // "wor|ld"
        assert_eq!(ed.selected_text(), Some("llo wor"));
    }

    #[test]
    fn delete_to_line_start_and_end_on_soft_wrapped_lines() {
        let mut ed = MultilineTextInput::new();
        ed.set_text("hello world");
        // Wrapped at max_cols=6: line 0 = "hello " (0..6), line 1 = "world" (6..11).
        assert!(ed.set_cursor_from_click(6, 1, 3.0, false)); // "wor|ld"
        assert!(ed.delete_to_line_start(6));
        assert_eq!(ed.as_str(), "hello ld");
        assert_eq!(ed.cursor_chars(), 6);

        // At start of soft-wrapped continuation ("|ld"), falls back to logical line start.
        assert!(ed.delete_to_line_start(6));
        assert_eq!(ed.as_str(), "ld");
        assert_eq!(ed.cursor_chars(), 0);
    }
}
