//! Reusable single-line UTF-8 text input state with character-indexed caret editing.
//!
//! Shared across Stage's Command Palette, Fleet Spawn modal, and Settings search/inline editors.

/// Single-line UTF-8 text buffer paired with a Unicode-scalar caret index (`0..=len_chars`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextInputState {
    text: String,
    cursor_chars: usize,
    max_chars: Option<usize>,
}

impl TextInputState {
    /// Create an empty unbounded text input.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            text: String::new(),
            cursor_chars: 0,
            max_chars: None,
        }
    }

    /// Create an empty text input capped at `max_chars` Unicode scalar values.
    #[must_use]
    pub const fn with_max_chars(max_chars: usize) -> Self {
        Self {
            text: String::new(),
            cursor_chars: 0,
            max_chars: Some(max_chars),
        }
    }

    /// Create a text input initialized with `text` and caret placed at the end.
    #[must_use]
    pub fn with_text(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor_chars = text.chars().count();
        Self {
            text,
            cursor_chars,
            max_chars: None,
        }
    }

    /// Current text slice.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether the text buffer is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Number of Unicode scalar values (`char`s) currently in the buffer.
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

    /// UTF-8 byte offset corresponding to [`Self::cursor_chars`].
    #[must_use]
    pub fn cursor_byte_idx(&self) -> usize {
        char_to_byte_idx(&self.text, self.cursor_chars)
    }

    /// Replace the buffer contents (respecting any `max_chars` cap) and place the caret at end.
    pub fn set_text(&mut self, value: impl Into<String>) {
        let mut s = value.into();
        if let Some(cap) = self.max_chars {
            if let Some((byte_idx, _)) = s.char_indices().nth(cap) {
                s.truncate(byte_idx);
            }
        }
        self.cursor_chars = s.chars().count();
        self.text = s;
    }

    /// Move the caret to `pos` (clamped to `0..=len_chars()`). Returns `true` if it moved.
    pub fn set_cursor_chars(&mut self, pos: usize) -> bool {
        let clamped = pos.min(self.len_chars());
        let cur = self.cursor_chars();
        self.cursor_chars = clamped;
        clamped != cur
    }

    /// Clear all text and reset caret to `0`. Returns `true` if the buffer was non-empty.
    pub fn clear(&mut self) -> bool {
        if self.text.is_empty() && self.cursor_chars == 0 {
            return false;
        }
        self.text.clear();
        self.cursor_chars = 0;
        true
    }

    /// Insert all non-control characters from `s` at the caret (respecting `max_chars`).
    /// Returns `true` when at least one character was inserted.
    pub fn insert_str(&mut self, s: &str) -> bool {
        self.insert_filtered(s, |_| true)
    }

    /// Insert non-control characters from `s` satisfying `allow(ch)` at the caret (respecting
    /// `max_chars`). Returns `true` when at least one character was inserted.
    pub fn insert_filtered(&mut self, s: &str, mut allow: impl FnMut(char) -> bool) -> bool {
        let mut cur_len = self.len_chars();
        let mut filtered = String::new();
        let mut added = 0usize;
        for ch in s.chars() {
            if ch.is_control() || !allow(ch) {
                continue;
            }
            if let Some(cap) = self.max_chars {
                if cur_len >= cap {
                    break;
                }
            }
            filtered.push(ch);
            cur_len += 1;
            added += 1;
        }
        if added == 0 {
            return false;
        }
        let cur = self.cursor_chars();
        let byte_idx = char_to_byte_idx(&self.text, cur);
        self.text.insert_str(byte_idx, &filtered);
        self.cursor_chars = cur + added;
        true
    }

    /// Delete one character immediately before the caret (`Backspace`). Returns `true` on change.
    pub fn backspace(&mut self) -> bool {
        let cur = self.cursor_chars();
        if cur == 0 {
            return false;
        }
        let start_b = char_to_byte_idx(&self.text, cur - 1);
        let end_b = char_to_byte_idx(&self.text, cur);
        self.text.replace_range(start_b..end_b, "");
        self.cursor_chars = cur - 1;
        true
    }

    /// Delete one character immediately after the caret (`Delete`). Returns `true` on change.
    pub fn delete_forward(&mut self) -> bool {
        let len = self.len_chars();
        let cur = self.cursor_chars();
        if cur >= len {
            return false;
        }
        let start_b = char_to_byte_idx(&self.text, cur);
        let end_b = char_to_byte_idx(&self.text, cur + 1);
        self.text.replace_range(start_b..end_b, "");
        self.cursor_chars = cur;
        true
    }

    /// Delete the word immediately before the caret (`Ctrl+W`): skips trailing whitespace, then
    /// removes one contiguous non-whitespace word. Returns `true` on change.
    pub fn delete_prev_word(&mut self) -> bool {
        let cur = self.cursor_chars();
        if cur == 0 {
            return false;
        }
        let end_b = char_to_byte_idx(&self.text, cur);
        let prefix = &self.text[..end_b];
        let mut new_cur = cur;
        let mut start_b = end_b;
        let mut seen_word = false;
        for (byte_idx, ch) in prefix.char_indices().rev() {
            if !seen_word {
                if ch.is_whitespace() {
                    new_cur -= 1;
                    start_b = byte_idx;
                } else {
                    seen_word = true;
                    new_cur -= 1;
                    start_b = byte_idx;
                }
            } else if !ch.is_whitespace() {
                new_cur -= 1;
                start_b = byte_idx;
            } else {
                break;
            }
        }
        if start_b == end_b {
            return false;
        }
        self.text.replace_range(start_b..end_b, "");
        self.cursor_chars = new_cur;
        true
    }

    /// Move the caret one character left (`ArrowLeft`). Returns `true` if it moved.
    pub fn move_left(&mut self) -> bool {
        let cur = self.cursor_chars();
        if cur == 0 {
            return false;
        }
        self.cursor_chars = cur - 1;
        true
    }

    /// Move the caret one character right (`ArrowRight`). Returns `true` if it moved.
    pub fn move_right(&mut self) -> bool {
        let len = self.len_chars();
        let cur = self.cursor_chars();
        if cur >= len {
            return false;
        }
        self.cursor_chars = cur + 1;
        true
    }

    /// Move the caret to the start of the buffer (`Home`). Returns `true` if it moved.
    pub fn move_home(&mut self) -> bool {
        let cur = self.cursor_chars();
        if cur == 0 {
            return false;
        }
        self.cursor_chars = 0;
        true
    }

    /// Move the caret to the end of the buffer (`End`). Returns `true` if it moved.
    pub fn move_end(&mut self) -> bool {
        let len = self.len_chars();
        let cur = self.cursor_chars();
        if cur == len {
            return false;
        }
        self.cursor_chars = len;
        true
    }
}

/// Convert a Unicode scalar index `char_idx` into a UTF-8 byte offset in `s`.
#[inline]
pub(crate) fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    if char_idx == 0 {
        0
    } else {
        s.char_indices().nth(char_idx).map_or(s.len(), |(i, _)| i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_move_backspace_and_delete_forward_utf8_safe() {
        let mut inp = TextInputState::new();
        assert!(inp.insert_str("αβ🔥"));
        assert_eq!(inp.as_str(), "αβ🔥");
        assert_eq!(inp.cursor_chars(), 3);
        assert_eq!(inp.cursor_byte_idx(), inp.as_str().len());

        assert!(inp.move_left());
        assert!(inp.insert_str("漢"));
        assert_eq!(inp.as_str(), "αβ漢🔥");
        assert_eq!(inp.cursor_chars(), 3);

        assert!(inp.backspace());
        assert_eq!(inp.as_str(), "αβ🔥");
        assert_eq!(inp.cursor_chars(), 2);

        assert!(inp.delete_forward());
        assert_eq!(inp.as_str(), "αβ");
        assert!(!inp.delete_forward());

        assert!(inp.move_home());
        assert_eq!(inp.cursor_chars(), 0);
        assert!(!inp.move_left());
        assert!(inp.move_end());
        assert_eq!(inp.cursor_chars(), 2);
        assert!(!inp.move_right());
    }

    #[test]
    fn delete_prev_word_handles_spaces_and_mid_line_caret() {
        let mut inp = TextInputState::with_text("alpha beta   gamma");
        assert!(inp.delete_prev_word());
        assert_eq!(inp.as_str(), "alpha beta   ");
        assert!(inp.delete_prev_word());
        assert_eq!(inp.as_str(), "alpha ");
        assert!(inp.move_home());
        assert!(!inp.delete_prev_word());
        assert!(inp.move_end());
        assert!(inp.delete_prev_word());
        assert_eq!(inp.as_str(), "");
        assert!(!inp.delete_prev_word());
    }

    #[test]
    fn max_chars_and_filtered_insertion_strip_control_chars() {
        let mut inp = TextInputState::with_max_chars(7);
        assert!(inp.insert_filtered("#3a\nF\t9!zz", |c| c == '#' || c.is_ascii_hexdigit()));
        assert_eq!(inp.as_str(), "#3aF9");
        assert!(inp.insert_filtered("12345", |c| c.is_ascii_hexdigit()));
        assert_eq!(inp.as_str(), "#3aF912");
        assert!(!inp.insert_str("x"));
        assert!(inp.clear());
        assert!(!inp.clear());
    }

    #[test]
    fn set_text_truncates_at_max_chars_and_places_caret_at_end() {
        let mut inp = TextInputState::with_max_chars(4);
        inp.set_text("αβγδε");
        assert_eq!(inp.as_str(), "αβγδ");
        assert_eq!(inp.cursor_chars(), 4);
        assert!(inp.set_cursor_chars(2));
        assert!(!inp.set_cursor_chars(2));
        assert_eq!(inp.cursor_chars(), 2);
    }
}
