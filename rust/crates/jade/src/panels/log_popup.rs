//! What the project log shows: the entry field (⌘L) with its draft, the
//! settings menu, and the status bar item. The log itself is in Notion.
//!
//! The note field is the one popup that is NOT a captured-keystroke buffer.
//! It registers the app as the system input handler for its focus handle
//! (`window.handle_input`), the way the editor does, so macOS Dictation and
//! an IME can write into it. `on_key_down` takes only the keys that are not
//! text: Enter, Esc, Tab, the arrows, Backspace, ⌘V.
//!
//! Drawn in one ink: text tones and hairlines, no fills of color.

use gpui::{
    canvas, div, prelude::*, px, Context, ElementInputHandler, FocusHandle, KeyDownEvent,
    SharedString,
};
use jade_log::Kind;

use crate::app::project_log::DraftState;
use crate::app::JadeApp;
use crate::kumo::{scale, Button, ButtonVariant, Size as KumoSize, Surface, Text as KumoText, TextTone};
use crate::note_popup::NoteState;
use crate::theme::Theme;

/// One line of the note, wrapped at word ends, with the caret at byte
/// `caret` of the line when it is on this line.
fn note_line(line: &str, caret: Option<usize>, theme: &Theme) -> gpui::Div {
    let t = &theme.kumo;
    let run = |s: &str| {
        div()
            .flex_none()
            .whitespace_nowrap()
            .text_color(t.text_default)
            .child(s.to_string())
    };
    let bar = || div().flex_none().w(px(1.5)).h(px(15.)).bg(t.text_default);

    let mut row = div().flex().flex_row().flex_wrap().items_center().min_h(px(20.));
    // A token is a word with the spaces after it, so a wrap never starts a
    // line with a space.
    let mut start = 0;
    let mut tokens = Vec::new();
    let bytes = line.as_bytes();
    for i in 1..=line.len() {
        if i == line.len() || (bytes[i - 1] == b' ' && bytes[i] != b' ') {
            tokens.push(start..i);
            start = i;
        }
    }
    let mut placed = false;
    for tok in tokens {
        match caret {
            Some(c) if !placed && c >= tok.start && c < tok.end && line.is_char_boundary(c) => {
                if c > tok.start {
                    row = row.child(run(&line[tok.start..c]));
                }
                row = row.child(bar()).child(run(&line[c..tok.end]));
                placed = true;
            }
            _ => row = row.child(run(&line[tok])),
        }
    }
    if caret.is_some() && !placed {
        row = row.child(bar());
    }
    row
}

/// A text field over `note`: the lines with the caret, or `placeholder` when
/// there is no text. Shared with the Ask prompt ([`super::ask_popup`]).
///
/// The text sits over a canvas that registers the input handler for this
/// frame. Without the registration, Dictation has nowhere to write.
pub(super) fn text_field(
    note: &NoteState,
    placeholder: &str,
    focus: &FocusHandle,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> gpui::Div {
    let t = &theme.kumo;
    // The caret is a byte offset into the whole note; find its line.
    let mut body = div().flex().flex_col().text_size(scale::TEXT_SM);
    if note.text.is_empty() {
        body = body.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(1.))
                .min_h(px(20.))
                .child(div().flex_none().w(px(1.5)).h(px(15.)).bg(t.text_default))
                .child(
                    div()
                        .text_color(t.text_placeholder)
                        .child(placeholder.to_string()),
                ),
        );
    } else {
        let mut offset = 0;
        for line in note.text.split('\n') {
            let end = offset + line.len();
            let caret = (note.cursor >= offset && note.cursor <= end).then(|| note.cursor - offset);
            body = body.child(note_line(line, caret, theme));
            offset = end + 1;
        }
    }

    let entity = cx.entity();
    let handle = focus.clone();
    div()
        .relative()
        .child(
            canvas(
                move |_bounds, _window, _cx| {},
                move |bounds, _, window, cx| {
                    window.handle_input(&handle, ElementInputHandler::new(bounds, entity.clone()), cx);
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
        .child(body)
}

/// The entry field overlay. `focus` is the handle that owns the keyboard
/// while it is open.
pub fn overlay(app: &JadeApp, focus: FocusHandle, cx: &mut Context<JadeApp>) -> gpui::AnyElement {
    let theme = app.theme.clone();
    let t = &theme.kumo;
    let Some(note) = app.log.note.as_ref() else {
        return div().into_any_element();
    };

    // Kind row: plain labels, the chosen one in full ink over a 2px rule.
    let mut kinds = div().flex().flex_row().gap(scale::SPACE_4).px(scale::SPACE_3).pt(scale::SPACE_2);
    for (idx, kind) in Kind::ALL.iter().enumerate() {
        let on = idx == note.kind;
        kinds = kinds.child(
            div()
                .id(SharedString::from(format!("note-kind-{idx}")))
                .pb(scale::SPACE_1)
                .border_b_2()
                .border_color(if on { t.text_default } else { gpui::rgba(0x00000000) })
                .text_size(scale::TEXT_XS)
                .text_color(if on { t.text_default } else { t.text_subtle })
                .cursor_pointer()
                .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
                    if let Some(n) = a.log.note.as_mut() {
                        n.choose_kind(idx);
                    }
                    cx.notify();
                }))
                .child(kind.label()),
        );
    }

    // The draft: what the model suggests from the diff, the output, and the
    // Claude Code session. One quiet line while there is none.
    let quiet = |text: &str| {
        div()
            .px(scale::SPACE_3)
            .py(scale::SPACE_2)
            .text_size(scale::TEXT_XS)
            .text_color(t.text_subtle)
            .child(text.to_string())
    };
    let draft = match &app.log.draft {
        DraftState::Off => None,
        DraftState::Collecting | DraftState::Writing => Some(quiet("Claude reads the changes and writes a draft…")),
        DraftState::Nothing => Some(quiet("Nothing to suggest. Describe the note.")),
        DraftState::Failed => Some(quiet("No draft: Claude did not answer. Describe the entry.")),
        DraftState::Ready(entry) => {
            let mut block = div()
                .flex()
                .flex_col()
                .gap(scale::SPACE_1)
                .px(scale::SPACE_3)
                .py(scale::SPACE_2)
                .max_h(px(200.))
                .overflow_hidden()
                .debug_selector(|| "note-draft".to_string())
                .child(
                    div()
                        .text_size(scale::TEXT_SM)
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(t.text_default)
                        .child(entry.title.clone()),
                );
            if !entry.body.is_empty() {
                block = block.child(
                    div()
                        .text_size(scale::TEXT_XS)
                        .text_color(t.text_subtle)
                        .child(entry.body.clone()),
                );
            }
            Some(block)
        }
    };
    let placeholder = match &app.log.draft {
        DraftState::Ready(_) => "Enter sends this draft. Or speak or type to change it.",
        _ => "What happened? Type, or start Dictation and speak.",
    };

    let field = text_field(note, placeholder, &focus, &theme, cx)
        .px(scale::SPACE_3)
        .py(scale::SPACE_2_5)
        .min_h(px(64.))
        .max_h(px(220.))
        .overflow_hidden();

    // Footer: where the note points, and the keys.
    let at = app
        .active_file
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(26.))
        .px(scale::SPACE_3)
        .border_t_1()
        .border_color(t.hairline)
        .child(KumoText::new(at).tone(TextTone::Secondary).size(KumoSize::Xs).render(t))
        .child(
            KumoText::new(if app.log.send_when_ready {
                "Sends when the draft is ready · Esc cancel"
            } else {
                "Enter send · ⇧Enter line · Tab kind · Esc cancel"
            })
                .tone(TextTone::Secondary)
                .size(KumoSize::Xs)
                .render(t),
        );

    let panel = Surface::overlay(t)
        .w(px(560.))
        .flex()
        .flex_col()
        .overflow_hidden()
        .occlude()
        .debug_selector(|| "note-popup".to_string())
        .child(kinds)
        .child(div().h(px(1.)).bg(t.hairline));
    let panel = match draft {
        Some(draft) => panel.child(draft).child(div().h(px(1.)).bg(t.hairline)),
        None => panel,
    };
    let panel = panel.child(field).child(footer);

    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .pt(px(80.))
        .track_focus(&focus)
        .on_key_down(cx.listener(|a: &mut JadeApp, ev: &KeyDownEvent, _w, cx| {
            let ks = &ev.keystroke;
            if a.note_key(&ks.key, ks.modifiers.shift, ks.modifiers.platform, cx) {
                cx.stop_propagation();
                cx.notify();
            }
        }))
        .child(
            div()
                .id("note-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .bg(gpui::rgba(0x00000066))
                .on_click(cx.listener(|a: &mut JadeApp, _e, _w, cx| {
                    a.close_note();
                    cx.notify();
                })),
        )
        .child(panel)
        .into_any_element()
}

/// The status bar item: the Notion state. A click opens the database.
pub fn status_item(app: &JadeApp, cx: &mut Context<JadeApp>, theme: &Theme) -> gpui::AnyElement {
    let t = &theme.kumo;
    let (text, problem) = app.log.status_label();
    let hover_bg = t.tint;
    div()
        .id("log-status")
        .flex()
        .items_center()
        .gap(scale::SPACE_1)
        .px(scale::SPACE_1)
        .h_full()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(|a: &mut JadeApp, _e, _w, cx| {
            a.log_status_clicked(cx);
            cx.notify();
        }))
        .child(KumoText::new("Log").tone(TextTone::Secondary).size(KumoSize::Xs).render(t))
        .child(
            KumoText::new(text)
                .tone(if problem { TextTone::Body } else { TextTone::Secondary })
                .size(KumoSize::Xs)
                .render(t),
        )
        .into_any_element()
}

/// True when a keystroke should type a character (see `quick_open.rs`).
fn is_printable(ev: &KeyDownEvent) -> bool {
    let m = &ev.keystroke.modifiers;
    ev.keystroke.key_char.is_some() && !m.platform && !m.control && !m.alt && !m.function
}

/// The end of `s` that fits a field of `max` characters. A URL is told
/// apart by its end, so that is the part to show.
fn tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let rest: String = s.chars().skip(n - (max - 1)).collect();
    format!("…{rest}")
}

/// The project log settings: a popover under its toolbar button. Every
/// value belongs to the open directory, except the token.
pub fn settings_menu(app: &JadeApp, focus: FocusHandle, cx: &mut Context<JadeApp>) -> gpui::AnyElement {
    use crate::app::project_log::{LogSwitch, SettingsField, SyncState};

    let theme = app.theme.clone();
    let t = &theme.kumo;
    let Some(state) = app.log.settings.as_ref() else {
        return div().into_any_element();
    };
    let prefs = &app.log.prefs;
    let hover_bg = t.tint;

    let label = |text: &str| {
        div()
            .text_color(t.text_subtle)
            .text_size(px(10.))
            .font_weight(gpui::FontWeight::MEDIUM)
            .px_1()
            .child(text.to_string())
    };
    let hint = |text: String| div().px_1().text_color(t.text_subtle).child(text);

    // A text field: a hairline box, in full ink while it takes the keys.
    let field = |which: SettingsField, shown: String, placeholder: &'static str| {
        let on = state.field == Some(which);
        let id = match which {
            SettingsField::Url => "log-set-url",
            SettingsField::Token => "log-set-token",
        };
        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .flex()
            .items_center()
            .h(px(26.))
            .px(scale::SPACE_2)
            .overflow_hidden()
            .border_1()
            .border_color(if on { t.text_default } else { t.line })
            .cursor_text()
            .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
                a.log_focus_field(which);
                cx.notify();
            }))
            .child(crate::panels::input_line(
                &shown,
                placeholder,
                on,
                true,
                theme.text,
                &theme,
                shown.len(),
            ))
    };

    // A switch row: a 12px box, filled in ink when on.
    let switch = |which: LogSwitch, on: bool, text: &'static str, id: &'static str| {
        let mut mark = div().w(px(12.)).h(px(12.)).flex_none().border_1().border_color(t.text_subtle);
        if on {
            mark = mark.bg(t.text_default).border_color(t.text_default);
        }
        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_1()
            .py(px(4.))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
                a.log_toggle(which);
                cx.notify();
            }))
            .child(mark)
            .child(div().text_color(t.text_default).child(text))
    };

    let directory = app.workspace_root.to_string_lossy().into_owned();
    let token_state = match (&state.error, app.log.has_token()) {
        (Some(e), _) => format!("Not stored in the keychain: {e}"),
        (None, true) => "A token is set. Paste a new one to replace it.".to_string(),
        (None, false) => "No token. Paste the token of your Notion integration.".to_string(),
    };
    let (status, _) = app.log.status_label();
    let detail = match &app.log.sync {
        SyncState::Failed(e) => Some(e.clone()),
        _ => None,
    };
    let divider = || div().h(px(1.)).bg(t.hairline).my(px(2.));
    let button = |id: &'static str, text: &'static str| {
        Button::new(id, text)
            .variant(ButtonVariant::Secondary)
            .size(KumoSize::Sm)
            .render(t)
            .debug_selector(move || id.to_string())
    };

    let mut panel = Surface::overlay(t)
        .id("log-settings")
        .debug_selector(|| "log-settings".to_string())
        .absolute()
        .top(px(40.))
        .right(px(8.))
        .w(px(340.))
        .flex()
        .flex_col()
        .gap_1()
        .p_2()
        .text_xs()
        .occlude()
        .on_click(cx.listener(|_a: &mut JadeApp, _e, _w, cx| cx.stop_propagation()))
        .child(label("PROJECT LOG"))
        .child(hint(tail(&directory, 46)))
        .child(divider())
        .child(label("NOTION PAGE OR DATABASE"))
        .child(field(SettingsField::Url, tail(&state.url, 44), "Paste the URL, then press Enter"))
        .child(label("NOTION TOKEN (ALL PROJECTS)"))
        .child(field(
            SettingsField::Token,
            "•".repeat(state.token.chars().count().min(40)),
            "Paste a token, then press Enter",
        ))
        .child(hint(token_state))
        .child(divider())
        .child(switch(LogSwitch::Enabled, prefs.enabled, "Log for this project (⌘L)", "log-set-enabled"))
        .child(switch(LogSwitch::UseModel, prefs.use_model, "Claude writes the draft", "log-set-model"))
        .child(switch(LogSwitch::Sessions, prefs.claude_transcripts, "Draft reads Claude Code sessions", "log-set-sessions"))
        .child(switch(LogSwitch::Dictation, prefs.dictation, "Dictation starts with the field", "log-set-dictation"))
        .child(divider())
        .child(hint(status));
    if let Some(detail) = detail {
        panel = panel.child(div().px_1().text_color(t.text_default).child(detail));
    }
    let has_database = app.log.database_url.as_ref().is_some_and(|u| !u.is_empty());
    let mut actions = div().flex().flex_row().gap(scale::SPACE_2).px_1().pt(px(2.)).child(
        button("log-set-sync", "Sync now").on_click(cx.listener(|a: &mut JadeApp, _e, _w, cx| {
            a.log_sync();
            cx.notify();
        })),
    );
    if has_database {
        actions = actions.child(button("log-set-open", "Open in Notion").on_click(cx.listener(
            |a: &mut JadeApp, _e, _w, cx| {
                if let Some(url) = a.log.database_url.clone() {
                    cx.open_url(&url);
                }
            },
        )));
    }
    let panel = panel.child(actions);

    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .track_focus(&focus)
        .on_key_down(cx.listener(|a: &mut JadeApp, ev: &KeyDownEvent, _w, cx| {
            let ks = &ev.keystroke;
            let used = a.log_settings_key(
                &ks.key,
                ks.key_char.as_deref(),
                is_printable(ev),
                ks.modifiers.platform,
                cx,
            );
            if used {
                cx.stop_propagation();
                cx.notify();
            }
        }))
        .child(
            div()
                .id("log-settings-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .on_click(cx.listener(|a: &mut JadeApp, _e, _w, cx| {
                    a.close_log_settings();
                    cx.notify();
                })),
        )
        .child(panel)
        .into_any_element()
}
