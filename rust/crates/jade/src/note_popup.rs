//! The entry field of the project log (⌘L): pure state, no window.
//!
//! Unlike the other popups this is not a captured-keystroke buffer. Text
//! arrives through the system input path (`EntityInputHandler` on the app),
//! because that is the only path macOS Dictation and an IME use. So the
//! state speaks that protocol's language: UTF-16 ranges, a marked
//! (uncommitted) range, replace-in-range. [`NoteState::on_key`] handles only
//! the keys that are not text.

use std::ops::Range;

use jade_log::Kind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteState {
    /// Index into [`Kind::ALL`].
    pub kind: usize,
    /// The user selected the kind (Tab or a click): a draft does not change it.
    pub kind_chosen: bool,
    pub text: String,
    /// Caret, a byte offset into `text`.
    pub cursor: usize,
    /// The text that Dictation or an IME has not committed yet.
    pub marked: Option<Range<usize>>,
}

/// What a non-text key did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteKey {
    /// Not a key of the field: let it bubble.
    Ignored,
    Handled,
    Save,
    Cancel,
    Paste,
}

impl Default for NoteState {
    /// An empty field. The kind is `Note` until the user or a draft says more.
    fn default() -> Self {
        NoteState {
            kind: 1,
            kind_chosen: false,
            text: String::new(),
            cursor: 0,
            marked: None,
        }
    }
}

impl NoteState {
    pub fn kind(&self) -> Kind {
        Kind::ALL[self.kind % Kind::ALL.len()]
    }

    /// Take the kind of a draft, unless the user selected one.
    pub fn suggest_kind(&mut self, kind: Kind) {
        if !self.kind_chosen {
            self.kind = Kind::ALL.iter().position(|k| *k == kind).unwrap_or(self.kind);
        }
    }

    /// The user selected kind `idx`.
    pub fn choose_kind(&mut self, idx: usize) {
        self.kind = idx % Kind::ALL.len();
        self.kind_chosen = true;
    }

    /// Apply one key that is not text input. `platform` is ⌘.
    pub fn on_key(&mut self, key: &str, shift: bool, platform: bool) -> NoteKey {
        match key {
            "escape" => NoteKey::Cancel,
            "enter" if shift => {
                self.replace(None, "\n");
                NoteKey::Handled
            }
            // With no text, Enter sends the draft: the app decides.
            "enter" => NoteKey::Save,
            "tab" => {
                let n = Kind::ALL.len();
                self.choose_kind(if shift { self.kind + n - 1 } else { self.kind + 1 });
                NoteKey::Handled
            }
            "backspace" if platform => {
                let start = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
                self.replace(Some(start..self.cursor), "");
                NoteKey::Handled
            }
            "backspace" => {
                let prev = self.prev_boundary();
                self.replace(Some(prev..self.cursor), "");
                NoteKey::Handled
            }
            "delete" => {
                let next = self.next_boundary();
                self.replace(Some(self.cursor..next), "");
                NoteKey::Handled
            }
            "left" => {
                self.cursor = if platform { self.line_start() } else { self.prev_boundary() };
                NoteKey::Handled
            }
            "right" => {
                self.cursor = if platform { self.line_end() } else { self.next_boundary() };
                NoteKey::Handled
            }
            "home" => {
                self.cursor = self.line_start();
                NoteKey::Handled
            }
            "end" => {
                self.cursor = self.line_end();
                NoteKey::Handled
            }
            "v" if platform => NoteKey::Paste,
            _ => NoteKey::Ignored,
        }
    }

    /// Replace `range` (bytes), else the marked text, else nothing at the
    /// caret, with `new`. The caret lands after it and the mark is cleared.
    pub fn replace(&mut self, range: Option<Range<usize>>, new: &str) {
        let range = self.clamp(range.or_else(|| self.marked.clone()).unwrap_or(self.cursor..self.cursor));
        self.text.replace_range(range.clone(), new);
        self.cursor = range.start + new.len();
        self.marked = None;
    }

    /// [`replace`](Self::replace), but `new` stays marked: Dictation shows
    /// its guess and replaces it as it hears more.
    pub fn replace_and_mark(&mut self, range: Option<Range<usize>>, new: &str) {
        let start = self.clamp(range.clone().or_else(|| self.marked.clone()).unwrap_or(self.cursor..self.cursor)).start;
        self.replace(range, new);
        self.marked = (!new.is_empty()).then(|| start..start + new.len());
    }

    fn clamp(&self, r: Range<usize>) -> Range<usize> {
        let floor = |mut i: usize| {
            i = i.min(self.text.len());
            while !self.text.is_char_boundary(i) {
                i -= 1;
            }
            i
        };
        let (s, e) = (floor(r.start), floor(r.end));
        s.min(e)..s.max(e)
    }

    fn prev_boundary(&self) -> usize {
        self.text[..self.cursor].char_indices().next_back().map_or(0, |(i, _)| i)
    }

    fn next_boundary(&self) -> usize {
        self.text[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |c| self.cursor + c.len_utf8())
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..].find('\n').map_or(self.text.len(), |i| self.cursor + i)
    }

    /// Byte offset of a UTF-16 offset, clamped to the text.
    pub fn utf16_to_byte(&self, utf16: usize) -> usize {
        let mut units = 0;
        for (i, c) in self.text.char_indices() {
            if units >= utf16 {
                return i;
            }
            units += c.len_utf16();
        }
        self.text.len()
    }

    pub fn byte_to_utf16(&self, byte: usize) -> usize {
        self.text[..self.clamp(byte..byte).start].encode_utf16().count()
    }

    pub fn range_from_utf16(&self, r: &Range<usize>) -> Range<usize> {
        self.utf16_to_byte(r.start)..self.utf16_to_byte(r.end)
    }

    pub fn range_to_utf16(&self, r: &Range<usize>) -> Range<usize> {
        self.byte_to_utf16(r.start)..self.byte_to_utf16(r.end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(s: &str) -> NoteState {
        let mut n = NoteState::default();
        n.replace(None, s);
        n
    }

    #[test]
    fn text_goes_in_at_the_caret() {
        let mut n = typed("helo");
        n.on_key("left", false, false);
        n.replace(None, "l");
        assert_eq!((n.text.as_str(), n.cursor), ("hello", 4));
    }

    #[test]
    fn dictation_replaces_its_own_guess() {
        let mut n = typed("got ");
        n.replace_and_mark(None, "first took in");
        assert_eq!(n.marked, Some(4..17));
        n.replace_and_mark(None, "first token");
        assert_eq!(n.text, "got first token");
        assert_eq!(n.marked, Some(4..15));
        n.replace(None, "first token out");
        assert_eq!(n.text, "got first token out");
        assert_eq!(n.marked, None);
        assert_eq!(n.cursor, n.text.len());
    }

    #[test]
    fn enter_sends_and_shift_enter_adds_a_line() {
        let mut n = NoteState::default();
        assert_eq!(n.on_key("enter", false, false), NoteKey::Save, "no text: the draft goes");
        n.replace(None, "x");
        assert_eq!(n.on_key("enter", true, false), NoteKey::Handled);
        assert!(n.text.ends_with('\n'));
        assert_eq!(n.on_key("enter", false, false), NoteKey::Save);
        assert_eq!(n.on_key("escape", false, false), NoteKey::Cancel);
    }

    #[test]
    fn tab_cycles_the_kind_both_ways() {
        let mut n = NoteState::default();
        assert_eq!(n.kind(), Kind::Note);
        n.suggest_kind(Kind::Solution);
        assert_eq!(n.kind(), Kind::Solution, "a draft sets the kind");
        n.on_key("tab", false, false);
        assert_eq!(n.kind(), Kind::Milestone);
        n.on_key("tab", true, false);
        n.on_key("tab", true, false);
        assert_eq!(n.kind(), Kind::Problem);
        n.suggest_kind(Kind::Note);
        assert_eq!(n.kind(), Kind::Problem, "the selection of the user stays");
    }

    #[test]
    fn backspace_and_utf16_respect_wide_characters() {
        let mut n = typed("a🙂b");
        assert_eq!(n.byte_to_utf16(n.text.len()), 4);
        assert_eq!(n.utf16_to_byte(3), 5);
        n.on_key("left", false, false);
        n.on_key("backspace", false, false);
        assert_eq!(n.text, "ab");
        n.on_key("backspace", false, true);
        assert_eq!(n.text, "b");
        assert_eq!(n.on_key("p", false, true), NoteKey::Ignored);
    }
}
