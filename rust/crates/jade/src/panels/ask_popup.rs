//! The Ask prompt (⌘K): one field for a question about the selected code.
//!
//! The prompt is a card over the editor, under the selection: the place where
//! the answer card comes next ([`super::explain_card::clamp_card`] puts both).
//!
//! Enter sends the question to the Ask agent ([`crate::ask_agent`]), which can
//! search the project and the web, and change files in the project when the
//! question asks for a change. The request holds the context of an Explain
//! request and the path of the file, and the answer streams into the Explain
//! card ([`super::explain_card`]). This file is only the prompt.
//!
//! The field is the one the project log uses ([`super::log_popup::text_field`]):
//! text arrives through the system input path, so Dictation and an IME can
//! write into it. `on_key_down` takes only the keys that are not text.
//!
//! Drawn in one ink: text tones and hairlines, no fills of color.

use gpui::{div, prelude::*, px, Context, FocusHandle, KeyDownEvent, MouseButton};

use crate::app::JadeApp;
use crate::explain::AskPrompt;
use crate::kumo::{scale, Size as KumoSize, Surface, Text as KumoText, TextTone};

use super::explain_card::{clamp_card, park_offscreen_anchor, CARD_W};

/// The height of the card with one line of text, and of each line after it.
/// An estimate: the card must be in the editor before its first paint.
const BASE_H: f32 = 98.0;
const LINE_H: f32 = 20.0;

/// Render the prompt over the editor, or `None` when it is not open.
pub fn render(
    app: &JadeApp,
    flow_visible: bool,
    scroll_top: usize,
    cx: &mut Context<JadeApp>,
) -> Option<gpui::AnyElement> {
    let theme = app.theme.clone();
    let t = &theme.kumo;
    // A follow-up has its field in the answer card.
    let ask = app.ask.as_ref().filter(|a| !a.follow_up)?;
    let focus = app.ask_focus.clone()?;

    // What the question is about: the file and the selected lines.
    let name = ask
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lines = if ask.start_row == ask.end_row {
        format!("L{}", ask.start_row + 1)
    } else {
        format!("L{}\u{2013}{}", ask.start_row + 1, ask.end_row + 1)
    };
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(scale::SPACE_2)
        .h(px(26.))
        .px(scale::SPACE_3)
        .child(KumoText::new("Ask about").tone(TextTone::Secondary).size(KumoSize::Xs).render(t))
        .child(
            div()
                .font_family(crate::fonts::mono_family())
                .text_size(scale::TEXT_XS)
                .text_color(t.text_default)
                .child(format!("{name} {lines}")),
        );

    let field = super::log_popup::text_field(
        &ask.field,
        "Ask a question about the selected code.",
        &focus,
        &theme,
        cx,
    )
    .px(scale::SPACE_3)
    .py(scale::SPACE_2_5)
    .min_h(px(44.))
    .max_h(px(220.))
    .overflow_hidden();

    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_end()
        .h(px(26.))
        .px(scale::SPACE_3)
        .border_t_1()
        .border_color(t.hairline)
        .child(
            KumoText::new("Enter ask · ⇧Enter line · Esc cancel")
                .tone(TextTone::Secondary)
                .size(KumoSize::Xs)
                .render(t),
        );

    // Under the last row of the selection, as the answer card is. The same
    // clamp keeps the card in the editor when the selection is near an edge
    // or not on screen.
    let display_row = app
        .editor
        .active_tab()
        .map(|tab| tab.display_row(ask.end_row))
        .unwrap_or(ask.end_row);
    let anchor_x = super::code_view::popup_x(0, flow_visible, app.char_w(), app.editor_h_scroll());
    let anchor_y = super::code_view::popup_y(display_row, scroll_top);
    let (_, view_h) = app.editor_size();
    let anchor_y = park_offscreen_anchor(anchor_y, view_h);
    let height = BASE_H + LINE_H * ask.field.text.matches('\n').count() as f32;
    let (left, top, _) = clamp_card((anchor_x, anchor_y), CARD_W, app.editor_size(), Some(height));

    let panel = Surface::overlay(t)
        .absolute()
        .left(px(left))
        .top(px(top))
        .w(px(CARD_W))
        .flex()
        .flex_col()
        .overflow_hidden()
        .occlude()
        .debug_selector(|| "ask-popup".to_string())
        .track_focus(&focus)
        .on_key_down(cx.listener(|a: &mut JadeApp, ev: &KeyDownEvent, _w, cx| {
            let ks = &ev.keystroke;
            if a.ask_key(&ks.key, ks.modifiers.shift, ks.modifiers.platform, cx) {
                cx.stop_propagation();
                cx.notify();
            }
        }))
        // Clicks belong to the card, not to the buffer underneath it.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(header)
        .child(div().h(px(1.)).bg(t.hairline))
        .child(field)
        .child(footer);

    Some(panel.into_any_element())
}

/// The field of a follow-up question: the bottom row of the answer card
/// ([`super::explain_card::render`]), so that the conversation stays in view.
pub fn follow_up_field(
    app: &JadeApp,
    ask: &AskPrompt,
    focus: &FocusHandle,
    cx: &mut Context<JadeApp>,
) -> gpui::Div {
    let theme = app.theme.clone();
    let t = &theme.kumo;
    super::log_popup::text_field(&ask.field, "Ask a follow-up question.", focus, &theme, cx)
        .flex_none()
        .w_full()
        .px(scale::SPACE_3)
        .py(scale::SPACE_2_5)
        .max_h(px(120.))
        .overflow_hidden()
        .border_t_1()
        .border_color(t.hairline)
        .debug_selector(|| "ask-follow-up".to_string())
        .track_focus(focus)
        .on_key_down(cx.listener(|a: &mut JadeApp, ev: &KeyDownEvent, _w, cx| {
            let ks = &ev.keystroke;
            if a.ask_key(&ks.key, ks.modifiers.shift, ks.modifiers.platform, cx) {
                cx.stop_propagation();
                cx.notify();
            }
        }))
}

/// A click on the editor closes the prompt. The click still goes to the
/// editor, so the caret moves as it does with no prompt. Painted under the
/// cards, which keep their own clicks.
pub fn backdrop(app: &JadeApp, cx: &mut Context<JadeApp>) -> Option<gpui::AnyElement> {
    app.ask.as_ref()?;
    let entity = cx.entity();
    Some(
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                entity.update(cx, |a, cx| {
                    a.close_ask();
                    cx.notify();
                });
            })
            .into_any_element(),
    )
}
