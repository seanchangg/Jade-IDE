//! A text field with one line: the text, the caret, and the keys that change
//! them.
//!
//! GPUI has no text input. The older fields of Jade each have their own copy
//! of this logic (`find`, `dim_input`, `quick_open`). The Instances window has
//! many fields, so its logic is here one time, with no GPUI types.

use crate::panels::terminal_panel::KeyMods;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineEdit {
    text: String,
    /// Byte offset of the caret. It is always between two characters.
    cursor: usize,
}

/// What a key did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKey {
    /// The text changed.
    Edited,
    /// Only the caret moved.
    Moved,
    /// The key is not for a text field.
    Ignored,
}

impl LineEdit {
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        LineEdit {
            cursor: text.len(),
            text,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn set(&mut self, text: impl Into<String>) {
        *self = LineEdit::new(text);
    }

    /// Put `text` at the caret. A line break becomes a space.
    pub fn insert(&mut self, text: &str) {
        let line: String = text
            .trim_end_matches(['\r', '\n'])
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        self.text.insert_str(self.cursor, &line);
        self.cursor += line.len();
    }

    fn left(&self) -> usize {
        self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn right(&self) -> usize {
        self.text[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |c| self.cursor + c.len_utf8())
    }

    /// The start of the word before the caret.
    fn word_left(&self) -> usize {
        let before = self.text[..self.cursor].trim_end();
        before
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(i, c)| i + c.len_utf8())
    }

    /// The end of the word after the caret.
    fn word_right(&self) -> usize {
        let after = &self.text[self.cursor..];
        let skip = after.len() - after.trim_start().len();
        after[skip..]
            .find(char::is_whitespace)
            .map_or(self.text.len(), |i| self.cursor + skip + i)
    }

    /// Apply one key. `key_char` is the text of the key, if it has one.
    pub fn key(&mut self, key: &str, key_char: Option<&str>, mods: KeyMods) -> LineKey {
        let to = match key {
            "left" if mods.platform => 0,
            "left" if mods.alt => self.word_left(),
            "left" => self.left(),
            "right" if mods.platform => self.text.len(),
            "right" if mods.alt => self.word_right(),
            "right" => self.right(),
            "home" => 0,
            "end" => self.text.len(),
            "backspace" => {
                let from = match (mods.platform, mods.alt) {
                    (true, _) => 0,
                    (_, true) => self.word_left(),
                    _ => self.left(),
                };
                self.text.replace_range(from..self.cursor, "");
                self.cursor = from;
                return LineKey::Edited;
            }
            "delete" => {
                let to = self.right();
                self.text.replace_range(self.cursor..to, "");
                return LineKey::Edited;
            }
            _ => {
                let typed = key_char.filter(|c| {
                    !mods.platform && !mods.control && !c.chars().any(char::is_control)
                });
                return match typed {
                    Some(c) if !c.is_empty() => {
                        self.insert(c);
                        LineKey::Edited
                    }
                    _ => LineKey::Ignored,
                };
            }
        };
        self.cursor = to;
        LineKey::Moved
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: KeyMods = KeyMods {
        control: false,
        alt: false,
        shift: false,
        platform: false,
    };
    const ALT: KeyMods = KeyMods { alt: true, ..PLAIN };
    const CMD: KeyMods = KeyMods {
        platform: true,
        ..PLAIN
    };

    fn keys(e: &mut LineEdit, keys: &[(&str, KeyMods)]) {
        for (key, mods) in keys {
            e.key(key, None, *mods);
        }
    }

    #[test]
    fn types_at_the_caret_and_keeps_characters_whole() {
        let mut e = LineEdit::new("aé");
        keys(&mut e, &[("left", PLAIN)]);
        assert_eq!(e.key("x", Some("x"), PLAIN), LineKey::Edited);
        assert_eq!((e.text(), e.cursor()), ("axé", 2));
        keys(
            &mut e,
            &[("right", PLAIN), ("right", PLAIN), ("backspace", PLAIN)],
        );
        assert_eq!((e.text(), e.cursor()), ("ax", 2));
        keys(
            &mut e,
            &[("home", PLAIN), ("delete", PLAIN), ("backspace", PLAIN)],
        );
        assert_eq!((e.text(), e.cursor()), ("x", 0));
    }

    #[test]
    fn moves_and_deletes_by_word_and_by_line() {
        let mut e = LineEdit::new("--name node{i} --rank 0");
        keys(&mut e, &[("backspace", ALT)]);
        assert_eq!(e.text(), "--name node{i} --rank ");
        keys(&mut e, &[("left", ALT), ("left", ALT)]);
        assert_eq!(e.cursor(), "--name ".len());
        keys(&mut e, &[("right", ALT)]);
        assert_eq!(e.cursor(), "--name node{i}".len());
        keys(&mut e, &[("backspace", CMD)]);
        assert_eq!((e.text(), e.cursor()), (" --rank ", 0));
        keys(&mut e, &[("right", CMD)]);
        assert_eq!(e.cursor(), e.text().len());
    }

    #[test]
    fn a_shortcut_types_nothing_and_a_paste_stays_on_one_line() {
        let mut e = LineEdit::default();
        assert_eq!(e.key("r", Some("r"), CMD), LineKey::Ignored);
        assert_eq!(e.key("enter", Some("\n"), PLAIN), LineKey::Ignored);
        assert_eq!(e.text(), "");
        e.insert("--a 1\n--b 2\n");
        assert_eq!(e.text(), "--a 1 --b 2");
    }
}
