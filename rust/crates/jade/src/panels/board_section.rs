//! BOARD section of the runtime panel (`docs/embedded-mode.md` §3.11).
//!
//! The section shows only for an embedded project, above COUNTERS. Rows:
//!
//! - Driver: a badge (`arduino` or `idf`) with the tool version, or "missing"
//!   and the install hint.
//! - Board: the chosen board, and a search box over the catalog, as COUNTERS
//!   has. A board whose core is not installed shows grey with the install
//!   command; a click copies the command.
//! - Options: one row per board option. A click opens the value list.
//! - Port: the port of the next upload, a picker with the scanned ports, and
//!   Detect.
//! - Monitor baud: a number field.
//! - Actions: Run, Upload only, Monitor, and Configure (IDF only).
//!
//! The state and the actions are in `crate::app::embedded_mode`. This module
//! only draws. Each setting change saves through the debounced UI save.

use gpui::{
    div, prelude::*, px, rgb, ClipboardItem, Context, Div, KeyDownEvent, SharedString, Stateful,
};
use jade_build::embedded::{DriverId, ToolStatus};
use jade_build::EmbeddedSettings;

use super::runtime_panel::section_label;
use crate::app::embedded_mode::{board_matches, board_name, core_install_command, BOARD_MATCHES};
use crate::app::JadeApp;
use crate::kumo::{Button, ButtonVariant, Size};
use crate::theme::Theme;

/// The width of the label column, so that the values line up.
const LABEL_W: f32 = 76.;
/// The left pad of a line that continues a row under its value.
const VALUE_PAD: f32 = LABEL_W + 8.;

pub fn render(app: &JadeApp, theme: &Theme, cx: &mut Context<JadeApp>) -> Div {
    let Some((driver_id, _)) = app.embedded_project.clone() else {
        return div();
    };
    let settings = app.embedded_settings();

    let mut col = div()
        .flex()
        .flex_col()
        .gap_1()
        .text_xs()
        .child(section_label("BOARD", theme))
        .child(driver_row(app, driver_id, theme))
        .child(board_rows(app, &settings, theme, cx));
    if !app.board_options.is_empty() {
        col = col.child(option_rows(app, &settings, theme, cx));
    }
    col = col
        .child(port_rows(app, &settings, theme, cx))
        .child(baud_row(app, &settings, theme, cx))
        .child(action_row(app, driver_id, theme, cx));
    if let Some(task) = app.embedded_busy {
        col = col.child(note(task.label(), theme));
    }
    if let Some(status) = &app.board_ui.status {
        col = col.child(note(status.clone(), theme));
    }
    col
}

/// A value in the mono face, on one line.
fn mono(text: impl Into<SharedString>, color: u32) -> Div {
    div()
        .font_family(crate::fonts::mono_family())
        .text_size(px(10.))
        .text_color(rgb(color))
        .whitespace_nowrap()
        .overflow_hidden()
        .child(text.into())
}

/// One muted line of feedback.
fn note(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .text_size(px(10.))
        .text_color(rgb(theme.muted))
        .child(text.into())
}

/// One `label  value` row: the label in the UI face, then the value.
fn row(label: &str, value: impl IntoElement, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .min_w(px(0.))
        .child(
            div()
                .w(px(LABEL_W))
                .flex_none()
                .text_size(px(11.))
                .text_color(rgb(theme.muted))
                .child(label.to_string()),
        )
        .child(div().flex_1().min_w(px(0.)).overflow_hidden().child(value))
}

/// A line under a row's value, for an id or a hint.
fn under(el: impl IntoElement) -> Div {
    div().pl(px(VALUE_PAD)).min_w(px(0.)).child(el)
}

/// Attach the section's focus and key listener to the input that has them.
fn with_keys(el: Stateful<Div>, app: &JadeApp, cx: &mut Context<JadeApp>) -> Stateful<Div> {
    let Some(handle) = app.board_ui.focus.as_ref() else {
        return el;
    };
    el.track_focus(handle)
        .on_key_down(cx.listener(|a: &mut JadeApp, ev: &KeyDownEvent, _w, cx| {
            if a.board_key(&ev.keystroke, cx) {
                cx.stop_propagation();
                cx.notify();
            }
        }))
}

/// A thin caret for an input in edit.
fn caret(theme: &Theme) -> Div {
    div().w(px(1.)).h(px(12.)).bg(rgb(theme.accent))
}

fn driver_row(app: &JadeApp, id: DriverId, theme: &Theme) -> Div {
    let badge = div()
        .flex_none()
        .flex()
        .items_center()
        .px(px(5.))
        .h(px(16.))
        .bg(rgb(theme.bg))
        .border_1()
        .border_color(rgb(theme.border))
        .font_family(crate::fonts::mono_family())
        .text_size(px(9.))
        .text_color(rgb(theme.text))
        .child(id.as_str());
    let mut line = div().flex().flex_row().items_center().gap_2().child(badge);
    let mut hint = None;
    match &app.embedded_tool {
        None => line = line.child(mono("checking", theme.muted)),
        Some(ToolStatus::Found { version }) => {
            line = line.child(mono(version.clone(), theme.muted))
        }
        Some(ToolStatus::Missing { install_hint }) => {
            line = line.child(
                div()
                    .text_size(px(10.))
                    .text_color(rgb(theme.red))
                    .child("missing"),
            );
            hint = Some(install_hint.clone()).filter(|h| !h.is_empty());
        }
    }
    let mut col = div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(row("Driver", line, theme));
    if let Some(hint) = hint {
        col = col.child(under(
            div()
                .font_family(crate::fonts::mono_family())
                .text_size(px(9.))
                .text_color(rgb(theme.muted))
                .child(hint),
        ));
    }
    col
}

fn board_rows(
    app: &JadeApp,
    settings: &EmbeddedSettings,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> Div {
    let name = board_name(&app.board_catalog, &settings.board);
    let current = match (settings.board.is_empty(), name) {
        (true, _) => mono("none", theme.muted),
        (false, Some(name)) => mono(name.to_string(), theme.text),
        (false, None) => mono(settings.board.clone(), theme.text),
    };
    let mut col = div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(row("Board", current, theme));
    if name.is_some() {
        col = col.child(under(
            mono(settings.board.clone(), theme.muted).text_size(px(9.)),
        ));
    }
    // A missing tool has no catalog; the Driver row shows the install hint.
    if !matches!(app.embedded_tool, Some(ToolStatus::Missing { .. })) {
        col = col
            .child(search_box(app, theme, cx))
            .child(match_rows(app, theme, cx));
    }
    col
}

/// The board search box: a captured-keystroke input like the COUNTERS box.
fn search_box(app: &JadeApp, theme: &Theme, cx: &mut Context<JadeApp>) -> Stateful<Div> {
    let editing = app.board_search_editing;
    let placeholder = match (&app.embedded_tool, app.board_catalog.len()) {
        (None, _) => "loading boards".to_string(),
        (_, 0) => "type a board id".to_string(),
        (_, n) => format!("search {n} boards"),
    };
    let mut input = div()
        .id("board-search")
        .flex()
        .flex_row()
        .items_center()
        .h(px(18.))
        .px(px(4.))
        .bg(rgb(theme.bg))
        .border_1()
        .border_color(rgb(if editing { theme.accent } else { theme.border }))
        .text_size(px(10.))
        .font_family(crate::fonts::mono_family())
        .cursor_text()
        .on_click(cx.listener(|a: &mut JadeApp, _e, _w, cx| {
            a.begin_board_search();
            cx.notify();
        }));
    // The baud field takes the focus while the user types a rate.
    if app.board_ui.baud_edit.is_none() {
        input = with_keys(input, app, cx);
    }
    input
        .child(if app.board_search.is_empty() && !editing {
            div().text_color(rgb(theme.muted)).child(placeholder)
        } else {
            div()
                .text_color(rgb(theme.text))
                .child(app.board_search.clone())
        })
        .when(editing, |d| d.child(caret(theme)))
}

/// The top catalog matches while the user types. A click on an installed
/// board chooses it. A click on a board without its core copies the install
/// command.
fn match_rows(app: &JadeApp, theme: &Theme, cx: &mut Context<JadeApp>) -> Div {
    let mut list = div().flex().flex_col();
    if !app.board_search_editing || app.board_search.trim().is_empty() {
        return list;
    }
    let hits = board_matches(&app.board_catalog, &app.board_search, BOARD_MATCHES);
    if hits.is_empty() && !app.board_catalog.is_empty() {
        return list.child(note("no match", theme));
    }
    for (i, b) in hits.into_iter().enumerate() {
        let mut item = div()
            .id(("board-match", i))
            .flex()
            .flex_col()
            .px(px(4.))
            .py(px(2.))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme.border)));
        if b.installed && !b.id.is_empty() {
            let id = b.id.clone();
            item = item
                .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
                    a.select_board(&id, cx);
                    cx.notify();
                }))
                .child(mono(b.name.clone(), theme.text))
                .child(mono(b.id.clone(), theme.muted).text_size(px(9.)));
        } else {
            let command = b.core.as_deref().map(core_install_command);
            let shown = command
                .clone()
                .unwrap_or_else(|| "core not installed".to_string());
            item = item
                .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
                    if let Some(command) = &command {
                        cx.write_to_clipboard(ClipboardItem::new_string(command.clone()));
                        a.board_ui.status =
                            Some("install command copied; run it in a terminal".into());
                    }
                    cx.notify();
                }))
                .child(mono(b.name.clone(), theme.muted))
                .child(mono(shown, theme.muted).text_size(px(9.)));
        }
        list = list.child(item);
    }
    list
}

/// One row per board option. A click shows the values; a click on a value
/// saves it.
fn option_rows(
    app: &JadeApp,
    settings: &EmbeddedSettings,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> Div {
    let mut col = div()
        .flex()
        .flex_col()
        .gap(px(1.))
        .child(row("Options", div(), theme));
    for (i, opt) in app.board_options.iter().enumerate() {
        let current = settings
            .board_options
            .get(&opt.key)
            .cloned()
            .or_else(|| opt.selected.clone())
            .unwrap_or_default();
        let shown = opt
            .values
            .iter()
            .find(|(v, _)| *v == current)
            .map(|(_, l)| l.clone())
            .unwrap_or_else(|| current.clone());
        let open = app.board_ui.option_open.as_deref() == Some(opt.key.as_str());
        let key = opt.key.clone();
        col = col.child(
            div()
                .id(("board-option", i))
                .flex()
                .flex_row()
                .justify_between()
                .gap_2()
                .pl(px(8.))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme.border)))
                .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
                    a.toggle_board_option(&key);
                    cx.notify();
                }))
                .child(
                    div()
                        .text_color(rgb(theme.muted))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(opt.label.clone()),
                )
                .child(mono(shown, theme.text).flex_none()),
        );
        if open {
            for (j, (value, label)) in opt.values.iter().enumerate() {
                let selected = *value == current;
                let key = opt.key.clone();
                let value = value.clone();
                col = col.child(
                    div()
                        .id(("board-option-value", i * 1000 + j))
                        .pl(px(16.))
                        .py(px(1.))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(theme.border)))
                        .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
                            a.set_board_option(&key, &value, cx);
                            cx.notify();
                        }))
                        .child(mono(
                            label.clone(),
                            if selected { theme.text } else { theme.muted },
                        )),
                );
            }
        }
    }
    col
}

/// The Port row: the port of the next upload, the picker, and Detect.
fn port_rows(
    app: &JadeApp,
    settings: &EmbeddedSettings,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> Div {
    let shown = match app.effective_port() {
        Some((port, true)) => div()
            .flex()
            .flex_row()
            .gap_1()
            .child(mono(port, theme.text))
            .child(mono("auto", theme.muted).flex_none()),
        Some((port, false)) => mono(port, theme.text),
        None => mono("auto", theme.muted),
    };
    let value = div()
        .id("board-port")
        .cursor_pointer()
        .hover(|s| s.bg(rgb(theme.border)))
        .on_click(cx.listener(|a: &mut JadeApp, _e, _w, cx| {
            a.board_ui.port_picker_open = !a.board_ui.port_picker_open;
            cx.notify();
        }))
        .child(shown);
    let scanning = app.board_ui.ports_scanning;
    let detect = Button::new("board-detect", "Detect")
        .size(Size::Xs)
        .variant(ButtonVariant::Secondary)
        .disabled(scanning)
        .render(&theme.kumo)
        .on_click(cx.listener(|a: &mut JadeApp, _e, _w, cx| {
            if !a.board_ui.ports_scanning {
                a.scan_ports();
            }
            a.board_ui.port_picker_open = true;
            cx.notify();
        }));
    let line = row("Port", value, theme).child(detect);
    let mut col = div().flex().flex_col().gap(px(2.)).child(line);
    if !app.board_ui.port_picker_open {
        return col;
    }

    let mut list = div().flex().flex_col().pl(px(8.));
    list = list.child(
        div()
            .id("board-port-auto")
            .px(px(4.))
            .py(px(2.))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme.border)))
            .on_click(cx.listener(|a: &mut JadeApp, _e, _w, cx| {
                a.set_port("", cx);
                cx.notify();
            }))
            .child(mono(
                "auto-detect on each upload",
                if settings.port.is_empty() {
                    theme.text
                } else {
                    theme.muted
                },
            )),
    );
    for (i, p) in app.ports.iter().enumerate() {
        let selected = settings.port == p.path;
        let path = p.path.clone();
        let mut item = div()
            .id(("board-port-row", i))
            .flex()
            .flex_col()
            .px(px(4.))
            .py(px(2.))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme.border)))
            .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
                a.set_port(&path, cx);
                cx.notify();
            }))
            .child(mono(
                p.path.clone(),
                if selected { theme.text } else { theme.muted },
            ));
        if !p.description.is_empty() {
            item = item.child(
                div()
                    .text_size(px(9.))
                    .text_color(rgb(theme.muted))
                    .overflow_hidden()
                    .child(p.description.clone()),
            );
        }
        list = list.child(item);
    }
    if scanning {
        list = list.child(note("scanning", theme));
    } else if app.ports.is_empty() {
        list = list.child(note("no serial ports", theme));
    }
    col = col.child(list);
    col
}

/// The Monitor baud row. A click opens a number field; Enter saves it.
fn baud_row(
    app: &JadeApp,
    settings: &EmbeddedSettings,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> Div {
    let value = match &app.board_ui.baud_edit {
        Some(buf) => {
            let input = div()
                .id("board-baud")
                .flex()
                .flex_row()
                .items_center()
                .h(px(18.))
                .px(px(4.))
                .bg(rgb(theme.bg))
                .border_1()
                .border_color(rgb(theme.accent))
                .font_family(crate::fonts::mono_family())
                .text_size(px(10.))
                .cursor_text()
                .child(div().text_color(rgb(theme.text)).child(buf.clone()))
                .child(caret(theme));
            with_keys(input, app, cx).into_any_element()
        }
        None => div()
            .id("board-baud")
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme.border)))
            .on_click(cx.listener(|a: &mut JadeApp, _e, _w, cx| {
                a.begin_baud_edit();
                cx.notify();
            }))
            .child(mono(settings.monitor_baud.to_string(), theme.text))
            .into_any_element(),
    };
    row("Monitor baud", value, theme)
}

/// Run, Upload only, Monitor, and Configure (IDF only).
fn action_row(app: &JadeApp, id: DriverId, theme: &Theme, cx: &mut Context<JadeApp>) -> Div {
    let busy = app.embedded_busy.is_some() || app.building || app.running;
    let button = |key: &'static str, label: &'static str| {
        Button::new(key, label)
            .size(Size::Xs)
            .variant(ButtonVariant::Secondary)
            .disabled(busy)
            .render(&theme.kumo)
            .debug_selector(move || key.to_string())
    };
    let mut line = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap_1()
        // Build alone checks the sketch with no board on the port. The action
        // bar's Upload button runs build, upload, monitor (§3.7).
        .child(button("board-build", "Build").on_click(cx.listener(
            |a: &mut JadeApp, _e, _w, cx| {
                a.action_build();
                cx.notify();
            },
        )))
        .child(button("board-upload", "Upload only").on_click(cx.listener(
            |a: &mut JadeApp, _e, _w, cx| {
                a.action_upload_only();
                cx.notify();
            },
        )))
        .child(button("board-monitor", "Monitor").on_click(cx.listener(
            |a: &mut JadeApp, _e, _w, cx| {
                a.action_monitor();
                cx.notify();
            },
        )));
    if id == DriverId::Idf {
        line = line.child(button("board-configure", "Configure").on_click(cx.listener(
            |a: &mut JadeApp, _e, _w, cx| {
                a.action_configure();
                cx.notify();
            },
        )));
    }
    line
}
