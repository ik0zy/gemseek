//! Lightweight UTF-8 single-line text buffer and GPUI text-field renderer.

use gpui::{AnyElement, Div, IntoElement, KeyDownEvent, ParentElement, Styled, div, px};

use crate::theme::{
    ACCENT, BG_INPUT, BORDER, FONT_UI, TEXT_MUTED, TEXT_PRIMARY, c,
};

/// Result of feeding a `KeyDownEvent` into a `TextBuffer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEdit {
    None,
    Changed,
    CursorMoved,
}

/// Pure UTF-8 single-line input state with char-index cursor tracking.
#[derive(Debug, Clone, Default)]
pub struct TextBuffer {
    text: String,
    cursor: usize,
    pub masked: bool,
    reveal: bool,
}

impl TextBuffer {
    pub fn new(initial: impl Into<String>) -> Self {
        let text = initial.into();
        let cursor = text.chars().count();
        Self {
            text,
            cursor,
            masked: false,
            reveal: false,
        }
    }

    pub fn masked() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            masked: true,
            reveal: false,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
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
        self.text = value.into();
        self.cursor = self.text.chars().count();
    }

    pub fn clear(&mut self) -> bool {
        if self.text.is_empty() {
            return false;
        }
        self.text.clear();
        self.cursor = 0;
        true
    }

    fn byte_index(&self, char_idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    pub fn insert_str(&mut self, s: &str) -> bool {
        let cleaned: String = s
            .chars()
            .filter(|c| !c.is_control() || *c == ' ')
            .collect();
        if cleaned.is_empty() {
            return false;
        }
        let b = self.byte_index(self.cursor);
        self.text.insert_str(b, &cleaned);
        self.cursor += cleaned.chars().count();
        true
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let b = self.byte_index(self.cursor - 1);
        self.text.remove(b);
        self.cursor -= 1;
        true
    }

    pub fn delete(&mut self) -> bool {
        if self.cursor >= self.text.chars().count() {
            return false;
        }
        let b = self.byte_index(self.cursor);
        self.text.remove(b);
        true
    }

    pub fn delete_to_end(&mut self) -> bool {
        if self.cursor >= self.text.chars().count() {
            return false;
        }
        let b = self.byte_index(self.cursor);
        self.text.truncate(b);
        true
    }

    pub fn delete_word_back(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = self.cursor.min(chars.len());
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        let rebuilt: String = chars[..i].iter().chain(chars[self.cursor..].iter()).collect();
        self.text = rebuilt;
        self.cursor = i;
        true
    }

    pub fn move_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor -= 1;
        true
    }

    pub fn move_right(&mut self) -> bool {
        let len = self.text.chars().count();
        if self.cursor >= len {
            return false;
        }
        self.cursor += 1;
        true
    }

    pub fn move_word_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = self.cursor.min(chars.len());
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        if i == self.cursor {
            return false;
        }
        self.cursor = i;
        true
    }

    pub fn move_word_right(&mut self) -> bool {
        let chars: Vec<char> = self.text.chars().collect();
        let len = chars.len();
        if self.cursor >= len {
            return false;
        }
        let mut i = self.cursor;
        while i < len && !chars[i].is_whitespace() {
            i += 1;
        }
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i == self.cursor {
            return false;
        }
        self.cursor = i;
        true
    }

    pub fn move_home(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = 0;
        true
    }

    pub fn move_end(&mut self) -> bool {
        let len = self.text.chars().count();
        if self.cursor == len {
            return false;
        }
        self.cursor = len;
        true
    }

    /// Handles text-editing keys (`backspace`, `delete`, arrows, `Ctrl+Left/Right`, `home`,
    /// `end`, `Ctrl+W`, `Ctrl+U`, `Ctrl+K`, `Ctrl+V` with clipboard text, and printable chars).
    pub fn handle_key_down(&mut self, ev: &KeyDownEvent, clipboard: Option<&str>) -> InputEdit {
        let ks = &ev.keystroke;
        let ctrl = ks.modifiers.control || ks.modifiers.platform;
        let alt = ks.modifiers.alt;

        if ctrl && !alt {
            match ks.key.as_str() {
                "u" => {
                    return if self.clear() {
                        InputEdit::Changed
                    } else {
                        InputEdit::None
                    };
                }
                "k" => {
                    return if self.delete_to_end() {
                        InputEdit::Changed
                    } else {
                        InputEdit::None
                    };
                }
                "w" | "backspace" => {
                    return if self.delete_word_back() {
                        InputEdit::Changed
                    } else {
                        InputEdit::None
                    };
                }
                "left" => {
                    return if self.move_word_left() {
                        InputEdit::CursorMoved
                    } else {
                        InputEdit::None
                    };
                }
                "right" => {
                    return if self.move_word_right() {
                        InputEdit::CursorMoved
                    } else {
                        InputEdit::None
                    };
                }
                "a" => {
                    return if self.move_home() {
                        InputEdit::CursorMoved
                    } else {
                        InputEdit::None
                    };
                }
                "e" => {
                    return if self.move_end() {
                        InputEdit::CursorMoved
                    } else {
                        InputEdit::None
                    };
                }
                "v" => {
                    if let Some(clip) = clipboard
                        && self.insert_str(clip.trim_end_matches(['\r', '\n']))
                    {
                        return InputEdit::Changed;
                    }
                    return InputEdit::None;
                }
                _ => return InputEdit::None,
            }
        }

        if alt {
            return InputEdit::None;
        }

        match ks.key.as_str() {
            "backspace" => {
                if self.backspace() {
                    InputEdit::Changed
                } else {
                    InputEdit::None
                }
            }
            "delete" => {
                if self.delete() {
                    InputEdit::Changed
                } else {
                    InputEdit::None
                }
            }
            "left" => {
                if self.move_left() {
                    InputEdit::CursorMoved
                } else {
                    InputEdit::None
                }
            }
            "right" => {
                if self.move_right() {
                    InputEdit::CursorMoved
                } else {
                    InputEdit::None
                }
            }
            "home" => {
                if self.move_home() {
                    InputEdit::CursorMoved
                } else {
                    InputEdit::None
                }
            }
            "end" => {
                if self.move_end() {
                    InputEdit::CursorMoved
                } else {
                    InputEdit::None
                }
            }
            "space" => {
                if self.insert_str(" ") {
                    InputEdit::Changed
                } else {
                    InputEdit::None
                }
            }
            _ => {
                if let Some(ch) = ks.key_char.as_deref() {
                    if self.insert_str(ch) {
                        return InputEdit::Changed;
                    }
                } else if ks.key.chars().count() == 1 && self.insert_str(&ks.key) {
                    return InputEdit::Changed;
                }
                InputEdit::None
            }
        }
    }

    /// Splits visible (or masked) text at the cursor into `(before, after)`.
    pub fn split_display(&self) -> (String, String) {
        if self.is_masked_hidden() {
            let total = self.text.chars().count();
            let before = "•".repeat(self.cursor.min(total));
            let after = "•".repeat(total.saturating_sub(self.cursor));
            (before, after)
        } else {
            let b = self.byte_index(self.cursor);
            (self.text[..b].to_string(), self.text[b..].to_string())
        }
    }

    /// Renders an inline text run with an Adwaita Blue 1.5px caret when focused.
    pub fn render_inline(&self, placeholder: &str, focused: bool, font_size: f32) -> AnyElement {
        let caret = || {
            div()
                .w(px(1.5))
                .h(px(font_size + 4.0))
                .bg(c(ACCENT))
                .flex_shrink_0()
        };

        if self.is_empty() {
            return div()
                .flex()
                .flex_row()
                .items_center()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .when_child(focused, caret)
                .child(
                    div()
                        .text_size(px(font_size))
                        .text_color(c(TEXT_MUTED))
                        .whitespace_nowrap()
                        .child(placeholder.to_string()),
                )
                .into_any_element();
        }

        let (before, after) = self.split_display();
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .flex_1()
            .overflow_hidden()
            .text_size(px(font_size))
            .text_color(c(TEXT_PRIMARY))
            .whitespace_nowrap();

        if !before.is_empty() {
            row = row.child(before);
        }
        if focused {
            row = row.child(caret());
        }
        if !after.is_empty() {
            row = row.child(after);
        }
        row.into_any_element()
    }

    /// Renders a clean Libadwaita-style recessed form input box for Settings fields.
    pub fn render_field(&self, placeholder: &str, focused: bool) -> Div {
        div()
            .w_full()
            .h(px(36.0))
            .px(px(12.0))
            .rounded(px(8.0))
            .bg(c(BG_INPUT))
            .border_1()
            .border_color(if focused { c(ACCENT) } else { c(BORDER) })
            .font_family(FONT_UI)
            .flex()
            .items_center()
            .cursor_text()
            .child(self.render_inline(placeholder, focused, 13.5))
    }
}

trait OptionalChild: Sized {
    fn when_child<E: IntoElement>(self, cond: bool, f: impl FnOnce() -> E) -> Self;
}

impl OptionalChild for Div {
    fn when_child<E: IntoElement>(self, cond: bool, f: impl FnOnce() -> E) -> Self {
        if cond { self.child(f()) } else { self }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_editing_and_word_delete_preserve_boundaries() {
        let mut buf = TextBuffer::new("hello");
        assert!(buf.insert_str(" café"));
        assert_eq!(buf.as_str(), "hello café");
        assert!(buf.move_left());
        assert!(buf.backspace());
        assert_eq!(buf.as_str(), "hello caé");
        assert!(buf.move_end());
        assert!(buf.delete_word_back());
        assert_eq!(buf.as_str(), "hello ");
        assert!(buf.move_home());
        assert!(buf.delete());
        assert_eq!(buf.as_str(), "ello ");
        assert!(buf.clear());
        assert!(buf.is_empty());
    }

    #[test]
    fn masked_buffer_hides_and_reveals_secret_characters() {
        let mut buf = TextBuffer::masked();
        buf.insert_str("secret123");
        buf.move_left();
        buf.move_left();
        let (before, after) = buf.split_display();
        assert_eq!(before.chars().count(), 7);
        assert_eq!(after.chars().count(), 2);
        assert!(!before.contains('s'));
        assert!(!after.contains('3'));

        buf.toggle_reveal();
        let (before2, after2) = buf.split_display();
        assert_eq!(before2, "secret1");
        assert_eq!(after2, "23");
    }
}
