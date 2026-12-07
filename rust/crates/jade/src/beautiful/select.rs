//! Text in a card that the reader can select with the mouse and copy.
//!
//! GPUI has no selection for static text: an element paints its glyphs and
//! knows nothing about the element after it. The prose of a card is also not
//! one text. Each word is an element of its own, so that a paragraph wraps
//! and its last words can fade in ([`super::stream::pieces`]).
//!
//! So the selection is not in the elements. It is a range of the *flat text*:
//! the text of the card in the order the reader reads it. Each frame builds
//! the flat text again while it builds the elements:
//!
//!   - [`TextSelect::text`] adds one visible piece and gives its element. The
//!     element knows its range of the flat text, and paints the selected part
//!     of it on a wash.
//!   - [`TextSelect::para`] and [`TextSelect::gap`] add text that the reader
//!     does not see as glyphs but a copy must hold: the break between two
//!     blocks, the marker of a list item.
//!
//! Each piece records where it is on screen when it paints. A pointer
//! position then maps to an offset of the flat text: the nearest piece, then
//! the nearest character boundary in that piece. That works in the space
//! between two lines and at the side of a short line too.
//!
//! The state is behind an `Rc`, and the pointer handlers ([`TextSelect::area`])
//! hold only that. They bind to no view type, so the pop-out window of a card
//! can select the same text as the card in the editor.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    prelude::*, App, Bounds, Element, ElementId, GlobalElementId, HighlightStyle,
    InspectorElementId, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, Point, Rgba, StyledText, TextLayout, Window,
};

use super::tokens::BeautifulTokens;

/// The fill behind selected text: a thin wash of the ink. The card is drawn
/// in one ink, and the blue accent of the palette would be the only blue in
/// the window.
pub fn wash(t: &BeautifulTokens) -> Rgba {
    Rgba { a: 0.16, ..t.ink }
}

/// The selection of one card, and what the last frame drew. Cheap to clone:
/// each clone is the same selection.
#[derive(Clone, Default)]
pub struct TextSelect(Rc<RefCell<State>>);

#[derive(Default)]
struct State {
    /// The text of the card in reading order, as the newest frame built it.
    flat: String,
    /// The pieces that the newest frame painted.
    hits: Vec<Hit>,
    /// The two ends of the selection, as byte offsets of `flat`: where the
    /// press was, and where the pointer is now. Equal for no selection.
    anchor: usize,
    head: usize,
    /// The button is down after a press on the text.
    dragging: bool,
}

/// One painted piece: its range of the flat text, and where its glyphs are.
struct Hit {
    range: Range<usize>,
    layout: TextLayout,
    bounds: Bounds<Pixels>,
}

impl TextSelect {
    pub fn new() -> Self {
        Self::default()
    }

    // ── a frame ──────────────────────────────────────────────────────────

    /// Start a frame: forget the text and the pieces of the frame before.
    /// The selection stays. It is a range of offsets, and the text of a card
    /// only grows while the card is open.
    pub fn begin(&self) {
        let mut s = self.0.borrow_mut();
        s.flat.clear();
        s.hits.clear();
    }

    /// Add text that a copy holds and that no piece draws.
    pub fn gap(&self, text: &str) {
        self.0.borrow_mut().flat.push_str(text);
    }

    /// End a block: the next text starts after an empty line. Two calls with
    /// no text between them add one break, and a call before all text adds
    /// none.
    pub fn para(&self) {
        self.end_with("\n\n");
    }

    /// End a line: the next text starts on a new line.
    pub fn line(&self) {
        self.end_with("\n");
    }

    fn end_with(&self, tail: &str) {
        let mut s = self.0.borrow_mut();
        if s.flat.is_empty() || s.flat.ends_with(tail) {
            return;
        }
        let have = s.flat.len() - s.flat.trim_end_matches('\n').len();
        for _ in have..tail.len() {
            s.flat.push('\n');
        }
    }

    /// One visible piece of text. The element draws `text` in the style of
    /// its parent, with the selected part on `wash`.
    pub fn text(&self, text: &str, wash: Rgba) -> Selectable {
        let mut s = self.0.borrow_mut();
        let start = s.flat.len();
        s.flat.push_str(text);
        let range = start..s.flat.len();

        // The part of this piece that the selection covers, in its own bytes.
        let (lo, hi) = (s.anchor.min(s.head), s.anchor.max(s.head));
        let lo = floor_boundary(text, lo.clamp(range.start, range.end) - range.start);
        let hi = floor_boundary(text, hi.clamp(range.start, range.end) - range.start);
        let mut styled = StyledText::new(text.to_string());
        if lo < hi {
            let style = HighlightStyle {
                background_color: Some(wash.into()),
                ..Default::default()
            };
            styled = styled.with_highlights([(lo..hi, style)]);
        }
        Selectable {
            text: styled,
            range,
            select: self.clone(),
        }
    }

    // ── the pointer ──────────────────────────────────────────────────────

    /// Make `el` the area where a press and a drag select text. `el` must
    /// hold each piece of the frame.
    ///
    /// The handlers redraw the window themselves and stop no event, so the
    /// element keeps each behavior that it had.
    pub fn area<E: InteractiveElement>(&self, el: E) -> E {
        let (press, drag, up, up_out) = (self.clone(), self.clone(), self.clone(), self.clone());
        el.on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, _| {
            if press.press(ev.position, ev.click_count, ev.modifiers.shift) {
                window.refresh();
            }
        })
        .on_mouse_move(move |ev: &MouseMoveEvent, window, _| {
            let held = ev.pressed_button == Some(MouseButton::Left);
            if drag.drag(ev.position, held) {
                window.refresh();
            }
        })
        .on_mouse_up(MouseButton::Left, move |_: &MouseUpEvent, _, _| up.release())
        .on_mouse_up_out(MouseButton::Left, move |_: &MouseUpEvent, _, _| up_out.release())
    }

    /// The button went down at `position`. One click puts the anchor there,
    /// two select the word, three select the line, and a click with Shift
    /// moves the end of the selection. Returns true when the selection
    /// changed.
    pub fn press(&self, position: Point<Pixels>, clicks: usize, shift: bool) -> bool {
        let Some(at) = self.index_at(position) else {
            return false;
        };
        let mut s = self.0.borrow_mut();
        let before = (s.anchor, s.head);
        match clicks {
            _ if shift => s.head = at,
            2 => (s.anchor, s.head) = span_at(&s.flat, at, is_word),
            n if n >= 3 => (s.anchor, s.head) = span_at(&s.flat, at, |c| c != '\n'),
            _ => (s.anchor, s.head) = (at, at),
        }
        // A drag after two or three clicks does not make the selection
        // smaller than the word or the line.
        s.dragging = clicks <= 1;
        before != (s.anchor, s.head)
    }

    /// The pointer moved to `position`; `held` says that the button is down.
    /// Returns true when the selection changed.
    pub fn drag(&self, position: Point<Pixels>, held: bool) -> bool {
        if !self.0.borrow().dragging {
            return false;
        }
        if !held {
            // The button came up where no handler saw it.
            self.release();
            return false;
        }
        let Some(at) = self.index_at(position) else {
            return false;
        };
        let mut s = self.0.borrow_mut();
        let moved = s.head != at;
        s.head = at;
        moved
    }

    /// The button came up: the drag is done, and the selection stays.
    pub fn release(&self) {
        self.0.borrow_mut().dragging = false;
    }

    // ── the selection ────────────────────────────────────────────────────

    /// The selected text, or `None` when there is no selection.
    pub fn selected(&self) -> Option<String> {
        let s = self.0.borrow();
        let lo = floor_boundary(&s.flat, s.anchor.min(s.head));
        let hi = floor_boundary(&s.flat, s.anchor.max(s.head));
        (lo < hi).then(|| s.flat[lo..hi].to_string())
    }

    /// Remove the selection.
    pub fn clear(&self) {
        let mut s = self.0.borrow_mut();
        (s.anchor, s.head, s.dragging) = (0, 0, false);
    }

    /// The text of the newest frame in reading order.
    pub fn flat(&self) -> String {
        self.0.borrow().flat.clone()
    }

    /// The offset of the flat text nearest to `position`, or `None` when the
    /// frame painted no text.
    fn index_at(&self, position: Point<Pixels>) -> Option<usize> {
        let s = self.0.borrow();
        // The nearest piece: the line first, then the place in the line. A
        // pointer between two lines, or right of a short line, then gets the
        // piece that a reader expects.
        let apart = |hit: &Hit| {
            let b = hit.bounds;
            let dy = f32::from((b.top() - position.y).max(position.y - b.bottom())).max(0.0);
            let dx = f32::from((b.left() - position.x).max(position.x - b.right())).max(0.0);
            (dy, dx)
        };
        let hit = s.hits.iter().min_by(|a, b| {
            let (a, b) = (apart(a), apart(b));
            a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1))
        })?;
        let text = s.flat.get(hit.range.clone())?;

        // The character under the pointer, with the pointer moved into the
        // piece when it is outside.
        let b = hit.bounds;
        let inset = gpui::px(0.5);
        let inside = Point {
            x: position.x.clamp(b.left(), (b.right() - inset).max(b.left())),
            y: position.y.clamp(b.top(), (b.bottom() - inset).max(b.top())),
        };
        let (Ok(under) | Err(under)) = hit.layout.index_for_position(inside);
        let under = floor_boundary(text, under.min(text.len()));

        // A selection ends between two characters: go to the nearer side.
        let next = text[under..].chars().next().map(|c| under + c.len_utf8());
        let at = match next {
            Some(next) if next_is_nearer(&hit.layout, under, next, position) => next,
            _ => under,
        };
        Some(hit.range.start + at)
    }
}

/// Whether `position` is nearer to the end of the character `under..next`
/// than to its start. False when the two ends are not on one line.
fn next_is_nearer(layout: &TextLayout, under: usize, next: usize, position: Point<Pixels>) -> bool {
    match (layout.position_for_index(under), layout.position_for_index(next)) {
        (Some(a), Some(b)) if a.y == b.y => position.x > a.x + (b.x - a.x) / 2.,
        _ => false,
    }
}

/// The largest character boundary of `text` that is not after `index`.
fn floor_boundary(text: &str, index: usize) -> usize {
    let mut i = index.min(text.len());
    while !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The span around the byte `at` of `text` in which each character is `part`
/// of the unit: a word, or a line. With no such character at `at`, the span
/// is the one character there.
fn span_at(text: &str, at: usize, part: impl Fn(char) -> bool) -> (usize, usize) {
    let at = floor_boundary(text, at);
    let start = text[..at]
        .char_indices()
        .rev()
        .take_while(|(_, c)| part(*c))
        .last()
        .map_or(at, |(i, _)| i);
    let end = at + text[at..].chars().take_while(|c| part(*c)).map(char::len_utf8).sum::<usize>();
    if start == end {
        let one = text[at..].chars().next().map_or(0, char::len_utf8);
        return (at, at + one);
    }
    (start, end)
}

/// One piece of selectable text: a [`StyledText`] that records where it
/// painted, so that a pointer position can find it.
pub struct Selectable {
    text: StyledText,
    range: Range<usize>,
    select: TextSelect,
}

impl IntoElement for Selectable {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for Selectable {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.text.request_layout(None, None, window, cx)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.text.prepaint(None, None, bounds, &mut (), window, cx);
        // Only now does the layout know its bounds: a piece that is in this
        // list can answer a position.
        self.select.0.borrow_mut().hits.push(Hit {
            range: self.range.clone(),
            layout: self.text.layout().clone(),
            bounds,
        });
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.text.paint(None, None, bounds, &mut (), &mut (), window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WASH: Rgba = Rgba { r: 0., g: 0., b: 1., a: 0.3 };

    /// Build the flat text of a frame as a card does: two paragraphs and a
    /// list of two items.
    fn frame(sel: &TextSelect) {
        sel.begin();
        sel.para();
        for word in ["The ", "first ", "one."] {
            let _ = sel.text(word, WASH);
        }
        sel.para();
        sel.para();
        let _ = sel.text("Second.", WASH);
        for item in ["alpha", "beta"] {
            sel.line();
            sel.gap("\u{2022} ");
            let _ = sel.text(item, WASH);
        }
    }

    /// The flat text is what a copy of all the card gives: one empty line
    /// between blocks, one line for each list item, no break at the start.
    #[test]
    fn the_flat_text_reads_like_the_card() {
        let sel = TextSelect::new();
        frame(&sel);
        assert_eq!(sel.flat(), "The first one.\n\nSecond.\n\u{2022} alpha\n\u{2022} beta");
        // The next frame starts again and gives the same text.
        frame(&sel);
        assert_eq!(sel.flat(), "The first one.\n\nSecond.\n\u{2022} alpha\n\u{2022} beta");
    }

    /// A paragraph break after a line break adds only the newline that is
    /// not there.
    #[test]
    fn breaks_do_not_add_up() {
        let sel = TextSelect::new();
        sel.begin();
        let _ = sel.text("a", WASH);
        sel.line();
        sel.line();
        sel.para();
        sel.para();
        let _ = sel.text("b", WASH);
        assert_eq!(sel.flat(), "a\n\nb");
    }

    /// The selection is a range of the flat text in each direction, across
    /// the pieces and the breaks.
    #[test]
    fn the_selection_is_a_range_of_the_flat_text() {
        let sel = TextSelect::new();
        frame(&sel);
        assert_eq!(sel.selected(), None);
        {
            let mut s = sel.0.borrow_mut();
            (s.anchor, s.head) = (4, 22);
        }
        assert_eq!(sel.selected().as_deref(), Some("first one.\n\nSecond"));
        {
            let mut s = sel.0.borrow_mut();
            (s.anchor, s.head) = (22, 4);
        }
        assert_eq!(sel.selected().as_deref(), Some("first one.\n\nSecond"));
        // The selection stays over the next frame, and goes on a clear.
        frame(&sel);
        assert_eq!(sel.selected().as_deref(), Some("first one.\n\nSecond"));
        sel.clear();
        assert_eq!(sel.selected(), None);
    }

    /// An offset from an older, longer text must not panic or cut a
    /// character in two.
    #[test]
    fn a_stale_selection_stays_in_the_text() {
        let sel = TextSelect::new();
        sel.begin();
        let _ = sel.text("naïve", WASH);
        {
            let mut s = sel.0.borrow_mut();
            // 3 is in the middle of "ï".
            (s.anchor, s.head) = (3, 900);
        }
        assert_eq!(sel.selected().as_deref(), Some("ïve"));
        // A piece built with that selection must not panic either.
        sel.begin();
        let _ = sel.text("naïve", WASH);
    }

    #[test]
    fn two_clicks_take_the_word_and_three_take_the_line() {
        let text = "call `read_frame` now\nnext line";
        let word = |at| {
            let (a, b) = span_at(text, at, is_word);
            &text[a..b]
        };
        assert_eq!(word(0), "call");
        assert_eq!(word(2), "call");
        assert_eq!(word(9), "read_frame");
        // At the end of a word, the word before is the one.
        assert_eq!(word(4), "call");
        // On a character that is not in a word: that character.
        assert_eq!(word(5), "`");
        assert_eq!(span_at(text, text.len(), is_word), (27, 31));

        let line = |at| {
            let (a, b) = span_at(text, at, |c| c != '\n');
            &text[a..b]
        };
        assert_eq!(line(7), "call `read_frame` now");
        assert_eq!(line(25), "next line");
        assert_eq!(span_at("", 0, is_word), (0, 0));
    }

    #[test]
    fn a_boundary_is_never_in_a_character() {
        assert_eq!(floor_boundary("aé", 2), 1);
        assert_eq!(floor_boundary("aé", 3), 3);
        assert_eq!(floor_boundary("aé", 99), 3);
    }
}
