//! Debug panel (feature inventory §5.8).
//!
//! CLion-style panel that docks above the terminal (hiding it, restored on hide —
//! the docking lives in `app.rs`). Header: a status line (running muted / paused
//! amber bold / exited italic) + Continue · Step Over/Into/Out · Stop · close.
//! Columns: FRAMES (240px, click navigates, frame 0 active) | VARIABLES
//! (expandable tree, lazy child fetch, expansion survives steps) | CONSOLE
//! (ANSI-stripped, autoscroll). A pure projection over [`crate::debug::DebugSession`].
//! While the matrix view is open, it takes the place of the CONSOLE column.
//!
//! The Instances window shows the same FRAMES and VARIABLES columns in each of
//! its debug panes, so these take a [`DebugTarget`].

use gpui::{div, prelude::*, px, rgb, AnyElement, Context, FontWeight, SharedString};

use crate::app::JadeApp;
use crate::debug::{flatten_vars, DebugStatus};
use crate::debug_control::{DebugStep, DebugTarget};
use crate::theme::Theme;

/// Panel height (§5.8 "240px").
const PANEL_H: f32 = 240.0;

pub fn render(app: &JadeApp, cx: &mut Context<JadeApp>) -> impl IntoElement {
    let theme = app.theme.clone();

    div()
        .id("debug-panel")
        .flex()
        .flex_col()
        .h(px(PANEL_H))
        .w_full()
        .bg(rgb(theme.bg))
        .border_t_1()
        .border_color(theme.kumo.hairline)
        .child(header(app, &theme, cx))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_1()
                .w_full()
                .overflow_hidden()
                .child(frames_col(app, DebugTarget::Main, 240., cx))
                .child(variables_col(app, DebugTarget::Main, cx))
                .child(if app.debug.matrix.is_some() {
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .h_full()
                        .child(super::matrix_view::render(app, DebugTarget::Main, cx))
                        .into_any_element()
                } else {
                    console_col(app, &theme).into_any_element()
                }),
        )
}

fn header(app: &JadeApp, theme: &Theme, cx: &mut Context<JadeApp>) -> impl IntoElement {
    // Status line with §5.8 colors.
    let (status_text, status_color, bold, italic) = match app.debug.status {
        DebugStatus::Running => ("running".to_string(), theme.muted, false, false),
        DebugStatus::Paused => {
            let loc = app
                .debug
                .location
                .as_ref()
                .map(|(f, l)| format!("paused · {}:{}", short(f), l))
                .unwrap_or_else(|| "paused".to_string());
            (loc, theme.amber, true, false)
        }
        DebugStatus::Exited => {
            let code = app.debug.exit_code.unwrap_or(0);
            (format!("exited ({code})"), theme.muted, false, true)
        }
        DebugStatus::Idle => ("idle".to_string(), theme.muted, false, false),
    };

    let mut status = div()
        .text_xs()
        .text_color(rgb(status_color))
        .child(status_text);
    if bold {
        status = status.font_weight(FontWeight::BOLD);
    }
    if italic {
        status = status.italic();
    }

    // Icon-only control button; `icon` is a bundled lucide glyph name. The
    // same ghost icon button the action bar uses.
    let btn = |id: &'static str,
               icon: &'static str,
               action: fn(&mut JadeApp, &mut Context<JadeApp>),
               cx: &mut Context<JadeApp>| {
        crate::kumo::button::icon_button(id, icon, false, &theme.kumo).on_click(cx.listener(
            move |a: &mut JadeApp, _e, _w, cx| {
                action(a, cx);
                cx.notify();
            },
        ))
    };

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(28.))
        .pl(px(10.))
        .pr(px(4.))
        .bg(rgb(theme.panel))
        .border_b_1()
        .border_color(theme.kumo.hairline)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().flex().items_center().child(crate::assets::ui_icon(
                    "bug",
                    13.,
                    theme.muted,
                )))
                .child(
                    div()
                        .text_color(rgb(theme.muted))
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("DEBUG"),
                )
                .child(status),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(if app.debug.status == DebugStatus::Running {
                    let pause = |a: &mut JadeApp, _: &mut Context<JadeApp>| {
                        a.debug_step(DebugTarget::Main, DebugStep::Pause)
                    };
                    btn("dbg-pause", "pause", pause, cx)
                } else {
                    let go = |a: &mut JadeApp, _: &mut Context<JadeApp>| {
                        a.debug_step(DebugTarget::Main, DebugStep::Continue)
                    };
                    btn("dbg-cont", "play", go, cx)
                })
                .child(btn(
                    "dbg-over",
                    "arrow-down",
                    |a, _| a.debug_step(DebugTarget::Main, DebugStep::Over),
                    cx,
                ))
                .child(btn(
                    "dbg-into",
                    "arrow-down-to-line",
                    |a, _| a.debug_step(DebugTarget::Main, DebugStep::Into),
                    cx,
                ))
                .child(btn(
                    "dbg-out",
                    "arrow-up-from-line",
                    |a, _| a.debug_step(DebugTarget::Main, DebugStep::Out),
                    cx,
                ))
                .child(btn("dbg-stop", "square", |a, _| a.action_stop(), cx))
                .child(btn("dbg-close", "x", |a, _| a.hide_debug(), cx)),
        )
}

fn col_label(text: &str, theme: &Theme) -> impl IntoElement {
    div()
        .text_color(rgb(theme.muted))
        .text_size(px(10.))
        .font_weight(FontWeight::MEDIUM)
        .px(px(10.))
        .py(px(4.))
        .border_b_1()
        .border_color(theme.kumo.hairline)
        .child(text.to_string())
}

/// The stack frames of a session. A click selects a frame.
pub(crate) fn frames_col(
    app: &JadeApp,
    target: DebugTarget,
    width: f32,
    cx: &mut Context<JadeApp>,
) -> AnyElement {
    let theme = &app.theme;
    let Some(session) = app.debug_session(target) else {
        return div().into_any_element();
    };
    let name = target.name();
    let mut col = div()
        .id(SharedString::from(format!("{name}-frames")))
        .flex()
        .flex_col()
        .w(px(width))
        .flex_none()
        .h_full()
        .overflow_y_scroll()
        .border_r_1()
        .border_color(theme.kumo.hairline)
        .child(col_label("FRAMES", theme));

    for (i, f) in session.frames.iter().enumerate() {
        let active = i == session.active_frame;
        let mut row = div()
            .id(SharedString::from(format!("{name}-frame-{i}")))
            .flex()
            .flex_col()
            .px(px(10.))
            .py(px(2.))
            .cursor_pointer()
            .hover(|s| s.bg(theme.kumo.fill_hover))
            .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
                a.debug_select_frame(target, i);
                cx.notify();
            }))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(rgb(if active { theme.accent } else { theme.text }))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(f.function_name.clone()),
            )
            .child(
                div()
                    .text_size(px(9.))
                    .text_color(rgb(theme.muted))
                    .child(format!("{}:{}", short(&f.file), f.line)),
            );
        if active {
            row = row.bg(theme.kumo.recessed);
        }
        col = col.child(row);
    }
    col.into_any_element()
}

/// The variables of the selected frame. A buffer has a button that shows it as
/// a matrix.
pub(crate) fn variables_col(
    app: &JadeApp,
    target: DebugTarget,
    cx: &mut Context<JadeApp>,
) -> AnyElement {
    let theme = &app.theme;
    let Some(session) = app.debug_session(target) else {
        return div().into_any_element();
    };
    let name = target.name();
    let mut col = div()
        .id(SharedString::from(format!("{name}-vars")))
        .flex()
        .flex_col()
        .flex_1() // equal share with the console
        // min_w(0) + x-clip: nowrap variable values otherwise refuse to
        // shrink (flex min-width:auto) and crush the console to ~1 char.
        .min_w(px(0.))
        .overflow_x_hidden()
        .h_full()
        .overflow_y_scroll()
        .border_r_1()
        .border_color(theme.kumo.hairline)
        .child(col_label("VARIABLES", theme));

    for row in flatten_vars(session) {
        let indent = 10.0 + row.depth as f32 * 12.0;
        let marker = if row.expandable {
            if row.expanded {
                "▾"
            } else {
                "▸"
            }
        } else {
            " "
        };
        let path = row.var.path.clone();
        let expandable = row.expandable;
        let line = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .pl(px(indent))
            .pr(px(6.))
            .h(px(18.))
            .text_size(px(11.))
            .whitespace_nowrap();

        // Expansion caret (only clickable when expandable + has a path).
        let caret: gpui::AnyElement = match (expandable, path.clone()) {
            (true, Some(p)) => div()
                .id(SharedString::from(format!("{name}-var-{p}")))
                .w(px(10.))
                .flex_none()
                .text_color(rgb(theme.muted))
                .cursor_pointer()
                .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
                    a.debug_toggle_var(target, &p);
                    cx.notify();
                }))
                .child(marker)
                .into_any_element(),
            _ => div()
                .w(px(10.))
                .flex_none()
                .text_color(rgb(theme.muted))
                .child(marker)
                .into_any_element(),
        };
        let line = line
            .child(caret)
            .child(
                div()
                    .text_color(rgb(theme.periwinkle))
                    .child(row.var.name.clone()),
            )
            .child(div().text_color(rgb(theme.muted)).child(":"))
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .text_color(rgb(theme.text))
                    .child(row.var.value.clone()),
            )
            .child(
                div()
                    .text_color(rgb(theme.muted))
                    .child(row.var.type_.clone()),
            );
        let matrix = crate::matrix::target(row.var).map(|expr| {
            let expr = expr.to_string();
            let id = format!("{name}-show-{expr}");
            let selector = id.clone();
            crate::kumo::button::icon_button_xs(
                SharedString::from(id),
                "grid-3x3",
                false,
                &theme.kumo,
            )
            .debug_selector(move || selector)
            .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
                a.open_matrix(target, &expr, cx);
                cx.notify();
            }))
        });
        col = col.child(line.children(matrix));
    }
    col.into_any_element()
}

fn console_col(app: &JadeApp, theme: &Theme) -> impl IntoElement {
    let start = app.debug.console.len().saturating_sub(300);
    let mut list = div().flex().flex_col();
    for line in &app.debug.console[start..] {
        let text = if line.is_empty() {
            " ".to_string()
        } else {
            line.clone()
        };
        list = list.child(
            div()
                .text_size(px(11.))
                .text_color(rgb(theme.muted))
                .whitespace_nowrap()
                .child(text),
        );
    }
    // Live partial line (e.g. the "(lldb) " prompt — no trailing newline yet).
    if !app.debug.console_partial.is_empty() {
        list = list.child(
            div()
                .text_size(px(11.))
                .text_color(rgb(theme.text))
                .whitespace_nowrap()
                .child(app.debug.console_partial.clone()),
        );
    }
    div()
        .id("debug-console")
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.))
        .overflow_x_hidden()
        .h_full()
        .overflow_y_scroll()
        .child(col_label("CONSOLE", theme))
        .child(
            div()
                .px(px(10.))
                .py(px(4.))
                .font_family(crate::fonts::mono_family())
                .child(list),
        )
}

/// Shorten a path to its basename for the compact frame/status readouts.
pub(crate) fn short(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}
