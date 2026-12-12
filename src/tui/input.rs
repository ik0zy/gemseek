//! Single-line UTF-8 text input state for the TUI (search box, settings fields, path modals).
//! Supports horizontal scrolling, bracketed paste, masked secret display, and mouse cursor placement.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Result of handling a keyboard event on a [`TextInput`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEdit {
    Changed,
    CursorMoved,
    Ignored,
}

/// Pure, allocation-light UTF-8 text input buffer.
#[derive(Debug, Clone, Default)]
pub struct TextInput {
    value: String,
    cursor: usize,
    masked: bool,
    reveal: bool,
}

impl TextInput {
    pub fn new(initial: impl Into<String>) -> Self {
        let value = initial.into();
        let cursor = value.chars().count();
        Self {
            value,
            cursor,
            masked: false,
            reveal: false,
        }
    }

    pub fn masked() -> Self {
        Self {
            value: String::new(),
            cursor: 0,
            masked: true,
            reveal: false,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.value
    }

    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_masked_hidden(&self) -> bool {
        self.masked && !self.reveal
    }

    pub fn toggle_reveal(&mut self) {
        if self.masked {
            self.reveal = !self.reveal;
        }
    }

    pub fn set(&mut self, value: impl Into<String>) {
        self.value = value.into();
        self.cursor = self.value.chars().count();
    }

    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    fn byte_idx(&self, char_idx: usize) -> usize {
        self.value
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.value.len())
    }

    pub fn insert_char(&mut self, c: char) {
        let b = self.byte_idx(self.cursor);
        self.value.insert(b, c);
        self.cursor += 1;
    }

    /// Inserts a pasted string, stripping control characters and newlines.
    pub fn insert_str(&mut self, raw: &str) -> bool {
        let clean: String = raw
            .chars()
            .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
            .collect();
        if clean.is_empty() {
            return false;
        }
        let b = self.byte_idx(self.cursor);
        self.value.insert_str(b, &clean);
        self.cursor += clean.chars().count();
        true
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let b = self.byte_idx(self.cursor - 1);
        self.value.remove(b);
        self.cursor -= 1;
        true
    }

    pub fn delete(&mut self) -> bool {
        let len = self.value.chars().count();
        if self.cursor >= len {
            return false;
        }
        let b = self.byte_idx(self.cursor);
        self.value.remove(b);
        true
    }

    pub fn delete_word_back(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let chars: Vec<char> = self.value.chars().collect();
        let mut i = self.cursor.min(chars.len());
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        let rebuilt: String = chars[..i]
            .iter()
            .chain(chars[self.cursor..].iter())
            .collect();
        self.value = rebuilt;
        self.cursor = i;
        true
    }

    pub fn delete_to_end(&mut self) -> bool {
        let len = self.value.chars().count();
        if self.cursor >= len {
            return false;
        }
        let b = self.byte_idx(self.cursor);
        self.value.truncate(b);
        true
    }

    pub fn move_word_left(&mut self) {
        let chars: Vec<char> = self.value.chars().collect();
        let mut i = self.cursor.min(chars.len());
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        self.cursor = i;
    }

    pub fn move_word_right(&mut self) {
        let chars: Vec<char> = self.value.chars().collect();
        let len = chars.len();
        let mut i = self.cursor.min(len);
        while i < len && !chars[i].is_whitespace() {
            i += 1;
        }
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        self.cursor = i;
    }

    /// Places the cursor based on a mouse click column relative to the start of the text viewport.
    pub fn click_at(&mut self, col_in_field: usize, max_width: usize) {
        let (_, _, scroll) = self.visible_window(max_width);
        let len = self.value.chars().count();
        self.cursor = (scroll + col_in_field).min(len);
    }

    /// Computes the visible display slice (masked if secret), cursor column inside the viewport,
    /// and horizontal character scroll offset for a viewport of `max_width` columns.
    pub fn visible_window(&self, max_width: usize) -> (String, usize, usize) {
        let width = max_width.max(1);
        let chars: Vec<char> = if self.is_masked_hidden() {
            vec!['•'; self.value.chars().count()]
        } else {
            self.value.chars().collect()
        };
        let len = chars.len();
        let cur = self.cursor.min(len);

        let scroll = if cur >= width {
            cur + 1 - width
        } else {
            0
        };
        let end = (scroll + width).min(len);
        let slice: String = chars[scroll..end].iter().collect();
        (slice, cur.saturating_sub(scroll), scroll)
    }

    /// Handles standard text-editing keys (`Char`, `Backspace`, `Delete`, arrows, `Home`/`End`,
    /// `Ctrl+W`, `Ctrl+U`, `Ctrl+K`, `Ctrl+A`, `Ctrl+E`, `Ctrl+Left/Right`).
    pub fn handle_key(&mut self, key: KeyEvent) -> TextEdit {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        match key.code {
            KeyCode::Char('w') if ctrl => {
                if self.delete_word_back() {
                    TextEdit::Changed
                } else {
                    TextEdit::Ignored
                }
            }
            KeyCode::Char('u') if ctrl => {
                if self.value.is_empty() {
                    TextEdit::Ignored
                } else {
                    self.clear();
                    TextEdit::Changed
                }
            }
            KeyCode::Char('k') if ctrl => {
                if self.delete_to_end() {
                    TextEdit::Changed
                } else {
                    TextEdit::Ignored
                }
            }
            KeyCode::Char('a') if ctrl => {
                self.cursor = 0;
                TextEdit::CursorMoved
            }
            KeyCode::Char('e') if ctrl => {
                self.cursor = self.value.chars().count();
                TextEdit::CursorMoved
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.insert_char(c);
                TextEdit::Changed
            }
            KeyCode::Backspace => {
                if self.backspace() {
                    TextEdit::Changed
                } else {
                    TextEdit::Ignored
                }
            }
            KeyCode::Delete => {
                if self.delete() {
                    TextEdit::Changed
                } else {
                    TextEdit::Ignored
                }
            }
            KeyCode::Left if ctrl => {
                self.move_word_left();
                TextEdit::CursorMoved
            }
            KeyCode::Right if ctrl => {
                self.move_word_right();
                TextEdit::CursorMoved
            }
            KeyCode::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                TextEdit::CursorMoved
            }
            KeyCode::Right => {
                self.cursor = (self.cursor + 1).min(self.value.chars().count());
                TextEdit::CursorMoved
            }
            KeyCode::Home => {
                self.cursor = 0;
                TextEdit::CursorMoved
            }
            KeyCode::End => {
                self.cursor = self.value.chars().count();
                TextEdit::CursorMoved
            }
            _ => TextEdit::Ignored,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn utf8_editing_and_word_delete() {
        let mut inp = TextInput::new("");
        assert_eq!(inp.handle_key(k(KeyCode::Char('c'))), TextEdit::Changed);
        inp.handle_key(k(KeyCode::Char('é')));
        inp.handle_key(k(KeyCode::Char('x')));
        assert_eq!(inp.as_str(), "céx");
        inp.handle_key(k(KeyCode::Left));
        inp.handle_key(k(KeyCode::Backspace));
        assert_eq!(inp.as_str(), "cx");
        assert_eq!(inp.cursor(), 1);
        inp.handle_key(k(KeyCode::Delete));
        assert_eq!(inp.as_str(), "c");

        inp.set("alpha beta gamma");
        inp.handle_key(ctrl('w'));
        assert_eq!(inp.as_str(), "alpha beta ");
        inp.handle_key(ctrl('u'));
        assert!(inp.is_empty());
    }

    #[test]
    fn paste_strips_newlines_and_masked_window_scrolls() {
        let mut inp = TextInput::masked();
        assert!(inp.insert_str("secret\nkey\r123456"));
        assert_eq!(inp.as_str(), "secretkey123456");
        let (vis, cur, scroll) = inp.visible_window(6);
        assert_eq!(vis, "•••••");
        assert_eq!(cur, 5);
        assert_eq!(scroll, 10);

        inp.toggle_reveal();
        let (vis2, _, _) = inp.visible_window(6);
        assert_eq!(vis2, "23456");
    }
}
