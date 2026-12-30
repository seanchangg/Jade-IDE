//! The Instances window: a toolbar over the panes of [`crate::instances`].
//!
//! A pane has two header rows (the program, and its flags), the terminal of
//! the program, and in debug mode a lower part with the frames, the variables,
//! and the matrix view. The window draws the state of the app entity, so each
//! listener here is a listener of [`JadeApp`].
//!
//! # Keys
//!
//! | Key | Function |
//! |---|---|
//! | ⌘R / ⌘⇧R | Start the program of the pane / of all panes |
//! | ⌘. / ⌘⇧. | Stop the program of the pane / of all panes |
//! | F5, F10, F11, ⇧F11 | Continue, step over, step into, step out |
//! | ⌘ with F5, F10 | Continue or step each paused program |
//! | Ctrl-C | In debug mode: pause the program |
//! | ⌘T | New pane in the largest place |
//! | ⌘D / ⌘⇧D | Split the pane: right / down |
//! | ⌘W | Close the pane |
//! | ⌘⌥ arrow | Go to the pane on that side |
//! | ⌘⇧↩ | Zoom |
//! | ⌘L / ⌘P | Edit the flags / select the program |
//! | Tab | In the flags: go to the flags of the next pane |

use std::sync::atomic::Ordering;

use gpui::{
    canvas, div, prelude::*, px, rgb, AnyElement, App, Axis, Bounds, ClipboardItem, Context, Div,
    Entity, FocusHandle, FontWeight, KeyDownEvent, Keystroke, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Rgba, ScrollDelta, ScrollWheelEvent, SharedString,
    Stateful, Window,
};

use crate::app::JadeApp;
use crate::debug::DebugStatus;
use crate::debug_control::{DebugStep, DebugTarget};
use crate::instances::{
    expand, relative, Input, Instance, InstanceId, Phase, Program, ProgramChoice,
};
use crate::kumo::button::{dot, icon_button_xs};
use crate::kumo::tokens::KumoTokens;
use crate::line_edit::LineKey;
use crate::panels::debug_panel::{frames_col, short, variables_col};
use crate::panels::term_panes::{layout_view, Layout, Side};
use crate::panels::terminal_panel::{
    cell_width, grid_view, key_to_bytes, paste_bytes, selection_text, session_cell, KeyMods,
    TermSelection, CELL_H,
};
use crate::panels::{input_line, matrix_view};
use crate::theme::Theme;

/// The height of the lower part, as a share of the pane: with the variables,
/// and with the matrix.
const LOWER: [f32; 2] = [0.46, 0.62];
/// The most rows of the program menu.
const MENU_ROWS: usize = 12;

/// The root view of the window.
pub struct InstancesWindow {
    app: Entity<JadeApp>,
}

impl InstancesWindow {
    pub fn new(app: Entity<JadeApp>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.observe(&app, |_, _, cx| cx.notify()).detach();
        let owner = app.downgrade();
        window.on_window_should_close(cx, move |_, cx: &mut App| {
            let _ = owner.update(cx, |app, cx| app.close_instances(cx));
            true
        });
        if let Some(focus) = app.read(cx).instances.focus.clone() {
            window.focus(&focus, cx);
        }
        InstancesWindow { app }
    }
}

impl Render for InstancesWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.app.update(cx, |app, cx| {
            app.instances.note_focus(window);
            render(app, cx)
        })
    }
}

fn render(app: &mut JadeApp, cx: &mut Context<JadeApp>) -> AnyElement {
    let Some(focus) = app.instances.focus.clone() else {
        return div().into_any_element();
    };
    let app: &JadeApp = app;
    let theme = &app.theme;
    let size = app.instances.size.clone();
    let measure = canvas(
        |_, _, _| {},
        move |b: Bounds<Pixels>, _, _, _| {
            let (w, h) = (f32::from(b.size.width), f32::from(b.size.height));
            let packed = (w.to_bits() as u64) << 32 | h.to_bits() as u64;
            size.store(packed, Ordering::Relaxed);
        },
    )
    .absolute()
    .size_full();
    let cell_w = cell_width(cx);
    let mut draw = |app: &JadeApp, id: InstanceId, cx: &mut Context<JadeApp>| {
        pane(app, id, cell_w, &focus, cx)
    };
    let panes = match &app.instances.root {
        Some(_) if app.instances.zoomed => draw(app, app.instances.front, cx),
        Some(root) => layout_view(app, Layout::Instances, root, &mut draw, cx),
        None => div().into_any_element(),
    };
    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(rgb(theme.bg))
        .text_color(rgb(theme.text))
        .font_family(crate::fonts::ui_family())
        .track_focus(&focus)
        .on_key_down(
            cx.listener(|app: &mut JadeApp, ev: &KeyDownEvent, window, cx| {
                on_key(app, &ev.keystroke, window, cx);
            }),
        )
        .on_mouse_move(
            cx.listener(move |app: &mut JadeApp, ev: &MouseMoveEvent, _, cx| {
                if on_drag(app, ev, cell_w) {
                    cx.notify();
                }
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|app: &mut JadeApp, _: &MouseUpEvent, _, cx| {
                app.instances.divider = None;
                end_selection(app);
                cx.notify();
            }),
        )
        .child(toolbar(app, cx))
        .child(
            div()
                .relative()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .child(measure)
                .child(panes),
        )
        .into_any_element()
}

// ── The pointer ───────────────────────────────────────────────────────────────

/// Follow a held divider or a text selection.
fn on_drag(app: &mut JadeApp, ev: &MouseMoveEvent, cell_w: f32) -> bool {
    let held = app.instances.divider.is_some() || app.instances.selecting.is_some();
    if ev.pressed_button != Some(MouseButton::Left) {
        // The button came up outside the window.
        app.instances.divider = None;
        end_selection(app);
        return held;
    }
    if app.drag_divider(Layout::Instances, ev.position) {
        return true;
    }
    let term = app
        .instances
        .selecting
        .and_then(|id| app.instances.get_mut(id))
        .and_then(|i| i.term.as_mut());
    let Some(term) = term else {
        return false;
    };
    match (session_cell(term, cell_w, ev.position), &mut term.sel) {
        (Some(cell), Some(sel)) if sel.head != cell => {
            sel.head = cell;
            true
        }
        _ => false,
    }
}

/// End a selection. A click with no move selects nothing.
fn end_selection(app: &mut JadeApp) {
    let Some(id) = app.instances.selecting.take() else {
        return;
    };
    if let Some(term) = app.instances.get_mut(id).and_then(|i| i.term.as_mut()) {
        term.sel = term.sel.filter(|s| s.anchor != s.head);
    }
}

// ── The keys ──────────────────────────────────────────────────────────────────

fn on_key(app: &mut JadeApp, ks: &Keystroke, window: &mut Window, cx: &mut Context<JadeApp>) {
    let mods = KeyMods {
        control: ks.modifiers.control,
        alt: ks.modifiers.alt,
        shift: ks.modifiers.shift,
        platform: ks.modifiers.platform,
    };
    let focus = app.instances.focus.clone();
    let here = focus.as_ref().is_some_and(|f| f.is_focused(window));
    if shortcut(app, &ks.key, mods, cx) {
        // A shortcut can go to another pane. The matrix view of the old one
        // must not keep the keys.
        if let (Some(focus), false) = (focus, here) {
            window.focus(&focus, cx);
        }
    } else if here {
        match app.instances.input {
            Input::Terminal => terminal_key(app, ks, mods, cx),
            Input::Text => text_key(app, ks, mods, cx),
            Input::Menu => menu_key(app, ks, mods, cx),
        }
    } else if ks.key == "escape" {
        // Leave the matrix view.
        if let Some(focus) = focus {
            window.focus(&focus, cx);
        }
    }
    cx.stop_propagation();
    cx.notify();
}

/// The shortcuts of the window (see the table at the top of this file).
fn shortcut(app: &mut JadeApp, key: &str, m: KeyMods, cx: &mut Context<JadeApp>) -> bool {
    let front = app.instances.front;
    let step = match key {
        "f5" => Some(DebugStep::Continue),
        "f10" => Some(DebugStep::Over),
        "f11" if m.shift => Some(DebugStep::Out),
        "f11" => Some(DebugStep::Into),
        _ => None,
    };
    if let Some(step) = step {
        match m.platform {
            true => app.step_instances(step),
            false => app.debug_step(DebugTarget::Instance(front), step),
        }
        return true;
    }
    if !m.platform || m.control {
        return false;
    }
    match (key, m.alt, m.shift) {
        ("r", false, false) => app.launch_instances(&[front]),
        ("r", false, true) => app.launch_all_instances(),
        (".", false, false) => app.stop_instance(front),
        (".", false, true) | (">", false, _) => app.stop_instances(),
        ("t", false, false) => app.add_instance(cx),
        ("d", false, shift) => {
            let axis = if shift {
                Axis::Vertical
            } else {
                Axis::Horizontal
            };
            app.split_instance(front, axis, cx);
        }
        ("w", false, false) => app.close_instance(front, cx),
        ("enter", false, true) => app.toggle_instance_zoom(),
        ("l", false, false) => app.select_instance(front, Input::Text),
        ("p", false, false) => app.toggle_program_menu(front),
        (_, true, false) => match Side::from_key(key) {
            Some(side) => app.instance_neighbor(side),
            None => return false,
        },
        _ => return false,
    }
    true
}

fn terminal_key(app: &mut JadeApp, ks: &Keystroke, mods: KeyMods, cx: &mut Context<JadeApp>) {
    let front = app.instances.front;
    let manager = app.term.clone();
    let Some(pane) = app.instances.get_mut(front) else {
        return;
    };
    let debugged = pane.driver.is_some();
    let live = pane.phase == Phase::Live;
    let Some(term) = pane.term.as_mut() else {
        return;
    };
    let snap = term.snapshot.as_ref();
    if mods.platform && ks.key == "c" {
        let text = snap.zip(term.sel).map(|(s, sel)| selection_text(s, &sel));
        if let Some(text) = text.filter(|t| !t.is_empty()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
        return;
    }
    // The program ended: there is nothing that reads the keys.
    if !live {
        return;
    }
    // The debugger owns the program, so a Ctrl-C in the terminal has no
    // effect. It pauses the program instead.
    if debugged && mods.control && ks.key == "c" {
        app.debug_step(DebugTarget::Instance(front), DebugStep::Pause);
        return;
    }
    let bytes = if mods.platform && ks.key == "v" {
        let bracketed = snap.is_some_and(|s| s.bracketed_paste);
        cx.read_from_clipboard()
            .and_then(|i| i.text())
            .map(|text| paste_bytes(&text, bracketed))
    } else {
        let app_cursor = snap.is_some_and(|s| s.app_cursor);
        key_to_bytes(&ks.key, ks.key_char.as_deref(), mods, app_cursor)
    };
    if let Some(bytes) = bytes {
        manager.write(term.id, &bytes);
        term.scroll_back = 0;
        term.sel = None;
    }
}

fn text_key(app: &mut JadeApp, ks: &Keystroke, mods: KeyMods, cx: &mut Context<JadeApp>) {
    let front = app.instances.front;
    match ks.key.as_str() {
        "enter" => {
            app.launch_instances(&[front]);
            app.select_instance(front, Input::Terminal);
            return;
        }
        "escape" => return app.select_instance(front, Input::Terminal),
        "tab" => {
            let order = app.instances.order();
            let at = order.iter().position(|id| *id == front).unwrap_or(0);
            let step = if mods.shift { order.len() - 1 } else { 1 };
            return app.select_instance(order[(at + step) % order.len()], Input::Text);
        }
        _ => {}
    }
    let paste = (mods.platform && ks.key == "v")
        .then(|| cx.read_from_clipboard().and_then(|i| i.text()))
        .flatten();
    let Some(edit) = app.instances.get_mut(front).map(Instance::text_mut) else {
        return;
    };
    let edited = match paste {
        Some(text) => {
            edit.insert(&text);
            true
        }
        None => edit.key(&ks.key, ks.key_char.as_deref(), mods) == LineKey::Edited,
    };
    if edited {
        app.save_instances(cx);
    }
}

fn menu_key(app: &mut JadeApp, ks: &Keystroke, mods: KeyMods, cx: &mut Context<JadeApp>) {
    let choices = app.instances.choices();
    let front = app.instances.front;
    let Some(menu) = app.instances.menu.as_mut() else {
        return;
    };
    let last = choices.len().saturating_sub(1);
    match ks.key.as_str() {
        "escape" => app.select_instance(front, Input::Text),
        "down" => menu.selected = (menu.selected + 1).min(last),
        "up" => menu.selected = menu.selected.saturating_sub(1),
        "enter" => {
            if let Some(choice) = choices.get(menu.selected) {
                app.choose_program(choice.clone(), cx);
            }
        }
        "v" if mods.platform => {
            if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                menu.filter.insert(&text);
                menu.selected = 0;
            }
        }
        key => {
            if menu.filter.key(key, ks.key_char.as_deref(), mods) == LineKey::Edited {
                menu.selected = 0;
            }
        }
    }
}

// ── The toolbar ───────────────────────────────────────────────────────────────

/// A button with an icon and a label, in the outline style of Build and Run.
fn action(
    id: &'static str,
    icon: &'static str,
    label: &'static str,
    ink: Rgba,
    enabled: bool,
    t: &KumoTokens,
) -> Stateful<Div> {
    use crate::kumo::button::{Button, ButtonVariant};
    Button::new(id, label)
        .icon(icon)
        .size(crate::kumo::Size::Xs)
        .variant(ButtonVariant::Tinted)
        .ink(ink)
        .disabled(!enabled)
        .render(t)
        .debug_selector(move || id.into())
}

fn toolbar(app: &JadeApp, cx: &mut Context<JadeApp>) -> Div {
    let theme = &app.theme;
    let t = &theme.kumo;
    let count = |f: fn(&Instance) -> bool| app.instances.iter().filter(|i| f(i)).count();
    let (all, busy, paused) = (
        app.instances.iter().count(),
        count(Instance::is_busy),
        count(Instance::is_paused),
    );
    let failed = count(|i| matches!(i.phase, Phase::Failed(_)));
    let mut summary = format!("{busy} of {all} running");
    if paused > 0 {
        summary += &format!(" · {paused} paused");
    }
    if failed > 0 {
        summary += &format!(" · {failed} failed");
    }
    let amber = rgb(theme.amber);
    let gap = || div().w(px(6.)).flex_none();
    div()
        .flex_none()
        .h(px(34.))
        .px(px(8.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .bg(rgb(theme.panel))
        .border_b_1()
        .border_color(t.hairline)
        .child(
            action(
                "inst-launch-all",
                "play",
                "Launch all",
                t.text_link,
                true,
                t,
            )
            .on_click(cx.listener(|app: &mut JadeApp, _, _, cx| {
                app.launch_all_instances();
                app.select_instance(app.instances.front, Input::Terminal);
                cx.notify();
            })),
        )
        .child(
            action(
                "inst-stop-all",
                "square",
                "Stop all",
                t.text_danger,
                busy > 0,
                t,
            )
            .on_click(cx.listener(|app: &mut JadeApp, _, _, cx| {
                app.stop_instances();
                cx.notify();
            })),
        )
        .child(gap())
        .child(
            action(
                "inst-continue-all",
                "play",
                "Continue all",
                amber,
                paused > 0,
                t,
            )
            .on_click(cx.listener(|app: &mut JadeApp, _, _, cx| {
                app.step_instances(DebugStep::Continue);
                cx.notify();
            })),
        )
        .child(
            action(
                "inst-step-all",
                "arrow-down",
                "Step all",
                amber,
                paused > 0,
                t,
            )
            .on_click(cx.listener(|app: &mut JadeApp, _, _, cx| {
                app.step_instances(DebugStep::Over);
                cx.notify();
            })),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .whitespace_nowrap()
                .px(px(8.))
                .text_size(px(11.))
                .text_color(t.text_subtle)
                .child(summary),
        )
        .child(
            action("inst-add", "plus", "Add instance", t.text_subtle, true, t).on_click(
                cx.listener(|app: &mut JadeApp, _, window, cx| {
                    app.add_instance(cx);
                    focus_window(app, window, cx);
                    cx.notify();
                }),
            ),
        )
}

fn focus_window(app: &JadeApp, window: &mut Window, cx: &mut Context<JadeApp>) {
    if let Some(focus) = &app.instances.focus {
        window.focus(focus, cx);
    }
}

// ── A pane ────────────────────────────────────────────────────────────────────

fn pane(
    app: &JadeApp,
    id: InstanceId,
    cell_w: f32,
    focus: &FocusHandle,
    cx: &mut Context<JadeApp>,
) -> AnyElement {
    let Some(inst) = app.instances.get(id) else {
        return div().into_any_element();
    };
    let front = app.instances.front == id;
    let has_keys = front && app.instances.has_keys;
    let index = app
        .instances
        .order()
        .iter()
        .position(|p| *p == id)
        .unwrap_or(0);
    let menu = (front && app.instances.menu.is_some()).then(|| program_menu(app, cx));
    let lower = inst.is_paused() || inst.debug.matrix.is_some();
    let selector = format!("inst-pane-{index}");
    let focus_on_press = focus.clone();
    div()
        .id(SharedString::from(format!("inst-{id}-pane")))
        .debug_selector(move || selector)
        .relative()
        .size_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app: &mut JadeApp, _: &MouseDownEvent, window, cx| {
                if app.instances.front != id {
                    app.select_instance(id, Input::Terminal);
                    window.focus(&focus_on_press, cx);
                    cx.notify();
                }
            }),
        )
        .child(program_row(app, inst, index, front, cx))
        .child(text_row(app, inst, has_keys, focus, cx))
        .when(inst.driver.is_some(), |d| d.child(debug_row(app, inst, cx)))
        .child(body(app, inst, has_keys, cell_w, focus, cx))
        .when(lower, |d| d.child(lower_part(app, inst, cx)))
        .children(menu)
        .into_any_element()
}

/// The text and the ink of the state of a pane.
fn state(inst: &Instance, theme: &Theme) -> (String, Rgba) {
    let t = &theme.kumo;
    match &inst.phase {
        Phase::Idle => ("ready".into(), t.text_inactive),
        Phase::Building => ("building".into(), t.text_subtle),
        Phase::Starting => ("starting".into(), t.text_subtle),
        Phase::Live if inst.is_paused() => ("paused".into(), rgb(theme.amber)),
        Phase::Live => ("running".into(), t.text_success),
        Phase::Ended(Some(code)) => {
            let ink = if *code == 0 {
                t.text_subtle
            } else {
                t.text_danger
            };
            (format!("exit {code}"), ink)
        }
        Phase::Ended(None) => ("stopped".into(), t.text_subtle),
        Phase::Failed(_) => ("failed".into(), t.text_danger),
    }
}

/// An icon button of the header of a pane.
fn pane_button(
    id: InstanceId,
    name: &'static str,
    icon: &'static str,
    active: bool,
    t: &KumoTokens,
    cx: &mut Context<JadeApp>,
    f: fn(&mut JadeApp, InstanceId, &mut Context<JadeApp>),
) -> Stateful<Div> {
    let id_text = format!("inst-{id}-{name}");
    let selector = id_text.clone();
    icon_button_xs(SharedString::from(id_text), icon, active, t)
        .debug_selector(move || selector)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |app: &mut JadeApp, _, window, cx| {
            f(app, id, cx);
            focus_window(app, window, cx);
            cx.notify();
        }))
}

/// The first row: the number, the state, the mode, the program, the buttons.
fn program_row(
    app: &JadeApp,
    inst: &Instance,
    index: usize,
    front: bool,
    cx: &mut Context<JadeApp>,
) -> Div {
    let theme = &app.theme;
    let t = &theme.kumo;
    let id = inst.id;
    let (text, ink) = state(inst, theme);
    let program = match (inst.program, &inst.file) {
        (Program::Command, _) => "Terminal command".to_string(),
        (Program::File, Some(file)) => file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        (Program::File, None) => "Select a program".to_string(),
    };
    let mode = |name: &'static str, debug: bool, cx: &mut Context<JadeApp>| {
        let active = inst.debug_mode == debug;
        let id_text = format!("inst-{id}-mode-{}", name.to_lowercase());
        let selector = id_text.clone();
        div()
            .id(SharedString::from(id_text))
            .debug_selector(move || selector)
            .px(px(6.))
            .h_full()
            .flex()
            .items_center()
            .text_color(if active {
                t.text_default
            } else {
                t.text_subtle
            })
            .when(active, |d| d.bg(t.tint))
            .cursor_pointer()
            .on_click(cx.listener(move |app: &mut JadeApp, _, _, cx| {
                app.set_instance_debug(id, debug, cx);
                cx.notify();
            }))
            .child(name)
    };
    let program_id = format!("inst-{id}-program");
    let selector = program_id.clone();
    let hover = t.tint;
    let picker = div()
        .id(SharedString::from(program_id))
        .debug_selector(move || selector)
        .h(px(20.))
        .px(px(6.))
        .min_w(px(0.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .overflow_hidden()
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .on_click(cx.listener(move |app: &mut JadeApp, _, window, cx| {
            app.toggle_program_menu(id);
            focus_window(app, window, cx);
            cx.notify();
        }))
        .child(program)
        .child(crate::kumo::icon("chevron-down", 10., t.text_subtle));
    let start = if inst.is_busy() {
        pane_button(id, "stop", "square", false, t, cx, |app, id, _| {
            app.stop_instance(id)
        })
    } else {
        pane_button(id, "start", "play", false, t, cx, |app, id, _| {
            app.launch_instances(&[id]);
            app.select_instance(id, Input::Terminal);
        })
    };
    let split = app.instances.order().len() > 1;
    let zoomed = app.instances.zoomed;
    div()
        .flex_none()
        .h(px(28.))
        .pl(px(8.))
        .pr(px(4.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .text_size(px(12.))
        .bg(if front { t.base } else { rgb(theme.panel) })
        .child(
            div()
                .flex_none()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if front { t.text_default } else { t.text_subtle })
                .child(format!("#{index}")),
        )
        .child(
            div()
                .flex_none()
                .h(px(20.))
                .flex()
                .flex_row()
                .border_1()
                .border_color(t.hairline)
                .text_size(px(11.))
                .child(mode("Run", false, cx))
                .child(mode("Debug", true, cx)),
        )
        .child(picker)
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(5.))
                .whitespace_nowrap()
                .text_size(px(11.))
                .text_color(t.text_subtle)
                .child(dot(ink))
                .child(text),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .flex_row()
                .child(start)
                .child(pane_button(
                    id,
                    "split-right",
                    "columns-2",
                    false,
                    t,
                    cx,
                    |app, id, cx| app.split_instance(id, Axis::Horizontal, cx),
                ))
                .child(pane_button(
                    id,
                    "split-down",
                    "rows-2",
                    false,
                    t,
                    cx,
                    |app, id, cx| app.split_instance(id, Axis::Vertical, cx),
                ))
                .when(split, |d| {
                    let icon = if zoomed { "minimize-2" } else { "maximize-2" };
                    d.child(pane_button(
                        id,
                        "zoom",
                        icon,
                        zoomed,
                        t,
                        cx,
                        |app, id, _| {
                            let input = app.instances.input;
                            app.select_instance(id, input);
                            app.toggle_instance_zoom();
                        },
                    ))
                    .child(pane_button(
                        id,
                        "close",
                        "x",
                        false,
                        t,
                        cx,
                        |app, id, cx| app.close_instance(id, cx),
                    ))
                }),
        )
}

/// The second row: the flags of the program, or the command.
fn text_row(
    app: &JadeApp,
    inst: &Instance,
    has_keys: bool,
    focus: &FocusHandle,
    cx: &mut Context<JadeApp>,
) -> Stateful<Div> {
    let theme = &app.theme;
    let t = &theme.kumo;
    let id = inst.id;
    let active = has_keys && app.instances.input == Input::Text;
    let hint = match inst.program {
        Program::File => "flags, for example --world-size {n} --name node{i}",
        Program::Command if inst.debug_mode => "program and flags",
        Program::Command => "command (empty: a shell)",
    };
    let selector = format!("inst-{id}-text");
    let focus = focus.clone();
    let edit = inst.text();
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector)
        .flex_none()
        .h(px(24.))
        .px(px(8.))
        .flex()
        .items_center()
        .overflow_hidden()
        .border_y_1()
        .border_color(if active { t.line } else { t.hairline })
        .font_family(crate::fonts::mono_family())
        .text_size(px(11.))
        .cursor_text()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app: &mut JadeApp, _: &MouseDownEvent, window, cx| {
                app.select_instance(id, Input::Text);
                window.focus(&focus, cx);
                cx.stop_propagation();
                cx.notify();
            }),
        )
        .child(input_line(
            edit.text(),
            hint,
            active,
            true,
            theme.accent,
            theme,
            edit.cursor(),
        ))
}

/// The row of the debugger: where the program is, and the step buttons.
fn debug_row(app: &JadeApp, inst: &Instance, cx: &mut Context<JadeApp>) -> Div {
    let theme = &app.theme;
    let t = &theme.kumo;
    let id = inst.id;
    let place = match (inst.debug.status, inst.debug.selected_location()) {
        (DebugStatus::Paused, Some((file, line))) => {
            format!("{}:{line} · {}", short(&file), inst.debug.reason)
        }
        (DebugStatus::Paused, None) => inst.debug.reason.clone(),
        (DebugStatus::Running, _) => "running".to_string(),
        _ => "the debugger starts".to_string(),
    };
    let paused = inst.is_paused();
    let mut step = |name, icon, f| pane_button(id, name, icon, false, t, cx, f);
    let mut buttons = vec![if paused {
        step(
            "continue",
            "play",
            |app: &mut JadeApp, id, _: &mut Context<JadeApp>| {
                app.debug_step(DebugTarget::Instance(id), DebugStep::Continue)
            },
        )
    } else {
        step(
            "pause",
            "pause",
            |app: &mut JadeApp, id, _: &mut Context<JadeApp>| {
                app.debug_step(DebugTarget::Instance(id), DebugStep::Pause)
            },
        )
    }];
    if paused {
        buttons.push(step("over", "arrow-down", |app, id, _| {
            app.debug_step(DebugTarget::Instance(id), DebugStep::Over)
        }));
        buttons.push(step("into", "arrow-down-to-line", |app, id, _| {
            app.debug_step(DebugTarget::Instance(id), DebugStep::Into)
        }));
        buttons.push(step("out", "arrow-up-from-line", |app, id, _| {
            app.debug_step(DebugTarget::Instance(id), DebugStep::Out)
        }));
    }
    div()
        .flex_none()
        .h(px(24.))
        .pl(px(8.))
        .pr(px(4.))
        .flex()
        .flex_row()
        .items_center()
        .border_b_1()
        .border_color(t.hairline)
        .text_size(px(11.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_color(if paused {
                    rgb(theme.amber)
                } else {
                    t.text_subtle
                })
                .child(place),
        )
        .children(buttons)
}

/// The terminal of the program, or what the pane has to say before it starts.
fn body(
    app: &JadeApp,
    inst: &Instance,
    has_keys: bool,
    cell_w: f32,
    focus: &FocusHandle,
    cx: &mut Context<JadeApp>,
) -> AnyElement {
    let t = &app.theme.kumo;
    let id = inst.id;
    let message = match &inst.phase {
        Phase::Failed(text) => Some((text.clone(), t.text_danger)),
        Phase::Starting => Some((
            "The debugger starts the program. macOS can show a dialog that asks for your \
             password. Then the other panes start with no dialog."
                .to_string(),
            t.text_subtle,
        )),
        Phase::Idle => Some((
            match (inst.program, &inst.file) {
                (Program::File, None) => "Select a program above. Then press ⌘R.",
                _ => "Press ⌘R to start.",
            }
            .to_string(),
            t.text_subtle,
        )),
        _ => None,
    };
    let term = inst.term.as_ref().filter(|_| message.is_none());
    if let Some(term) = term {
        let keys = has_keys && app.instances.input == Input::Terminal;
        let selector = format!("inst-{id}-term");
        let focus = focus.clone();
        return div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector)
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .p(px(4.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |app: &mut JadeApp, ev: &MouseDownEvent, window, cx| {
                    window.focus(&focus, cx);
                    app.select_instance(id, Input::Terminal);
                    let term = app.instances.get_mut(id).and_then(|i| i.term.as_mut());
                    if let Some(term) = term {
                        term.sel =
                            session_cell(term, cell_w, ev.position).map(|cell| TermSelection {
                                anchor: cell,
                                head: cell,
                            });
                        app.instances.selecting = Some(id);
                    }
                    cx.notify();
                }),
            )
            .on_scroll_wheel(
                cx.listener(move |app: &mut JadeApp, ev: &ScrollWheelEvent, _, cx| {
                    let dy = match ev.delta {
                        ScrollDelta::Lines(p) => p.y,
                        ScrollDelta::Pixels(p) => f32::from(p.y) / CELL_H,
                    };
                    let term = app.instances.get_mut(id).and_then(|i| i.term.as_mut());
                    let Some(term) = term else {
                        return;
                    };
                    let max = term.snapshot.as_ref().map_or(0, |s| s.scrollback.len());
                    let next = term.scroll_back as i64 + dy.round() as i64;
                    let next = next.clamp(0, max as i64) as usize;
                    if std::mem::replace(&mut term.scroll_back, next) != next {
                        cx.notify();
                    }
                }),
            )
            .child(grid_view(app, term, keys, cell_w))
            .into_any_element();
    }
    // Before the first start: the text with the numbers of this pane in it.
    let order = app.instances.order();
    let index = order.iter().position(|p| *p == id).unwrap_or(0);
    let text = expand(inst.text().text(), index, order.len());
    let preview = match (&inst.phase, inst.program, &inst.file) {
        (Phase::Idle, Program::File, Some(file)) => {
            let name = file.file_stem().unwrap_or_default().to_string_lossy();
            Some(format!("$ {name} {text}"))
        }
        (Phase::Idle, Program::Command, _) if !text.is_empty() => Some(format!("$ {text}")),
        _ => None,
    };
    let log = inst.log.iter().rev().take(200).rev().map(|line| {
        div()
            .flex_none()
            .whitespace_nowrap()
            .child(if line.is_empty() {
                " ".to_string()
            } else {
                line.clone()
            })
    });
    div()
        .id(SharedString::from(format!("inst-{id}-log")))
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .p(px(8.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(2.))
        .children(message.map(|(text, ink)| {
            div()
                .flex_none()
                .pb(px(6.))
                .text_size(px(12.))
                .text_color(ink)
                .child(text)
        }))
        .child(
            div()
                .flex_none()
                .font_family(crate::fonts::mono_family())
                .text_size(px(11.))
                .text_color(t.text_subtle)
                .children(preview)
                .children(log),
        )
        .into_any_element()
}

/// The frames and the variables of a paused program, or its matrix view.
fn lower_part(app: &JadeApp, inst: &Instance, cx: &mut Context<JadeApp>) -> Div {
    use crate::kumo::tabs::{TabBar, TabItem, TabsAppearance};
    let t = &app.theme.kumo;
    let id = inst.id;
    let target = DebugTarget::Instance(id);
    let bar = TabBar::new(TabsAppearance::Underline).size(crate::kumo::Size::Xs);
    let tab = |name: &'static str, matrix: bool| {
        let id_text = format!("inst-{id}-tab-{}", name.to_lowercase());
        let selector = id_text.clone();
        let item = TabItem::new(
            SharedString::from(id_text),
            name,
            inst.show_matrix == matrix,
        );
        bar.trigger(item, t)
            .py(px(4.))
            .debug_selector(move || selector)
            .on_click(cx.listener(move |app: &mut JadeApp, _, _, cx| {
                if matrix {
                    app.show_instance_matrix(id, cx);
                } else if let Some(pane) = app.instances.get_mut(id) {
                    pane.show_matrix = false;
                }
                cx.notify();
            }))
    };
    let tabs = [tab("Variables", false), tab("Matrix", true)];
    let bar = tabs.into_iter().fold(bar, TabBar::push);
    let content = if inst.show_matrix {
        matrix_view::render(app, target, cx)
    } else {
        div()
            .size_full()
            .flex()
            .flex_row()
            .child(frames_col(app, target, 150., cx))
            .child(variables_col(app, target, cx))
            .into_any_element()
    };
    div()
        .flex_none()
        .h(gpui::relative(LOWER[inst.show_matrix as usize]))
        .w_full()
        .flex()
        .flex_col()
        .border_t_1()
        .border_color(t.hairline)
        .child(bar.render(t).flex_none())
        .child(div().flex_1().min_h(px(0.)).child(content))
}

/// The list of programs under the first row of the front pane.
fn program_menu(app: &JadeApp, cx: &mut Context<JadeApp>) -> AnyElement {
    let theme = &app.theme;
    let t = &theme.kumo;
    let choices = app.instances.choices();
    let Some(menu) = &app.instances.menu else {
        return div().into_any_element();
    };
    // The selected row stays in view.
    let first = (menu.selected + 1).saturating_sub(MENU_ROWS);
    let hover = t.tint;
    let rows = choices.iter().enumerate().skip(first).take(MENU_ROWS);
    let rows = rows.map(|(i, choice)| {
        let (icon, name, folder) = match choice {
            ProgramChoice::Command => ("terminal", "Terminal command".to_string(), String::new()),
            ProgramChoice::File(path) => {
                let text = relative(path, &app.instances.workspace);
                match text.rsplit_once('/') {
                    Some((folder, name)) => ("play", name.to_string(), folder.to_string()),
                    None => ("play", text, String::new()),
                }
            }
        };
        let choice = choice.clone();
        div()
            .id(("inst-choice", i))
            .debug_selector(move || format!("inst-choice-{i}"))
            .h(px(22.))
            .px(px(8.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .whitespace_nowrap()
            .overflow_hidden()
            .cursor_pointer()
            .when(i == menu.selected, |d| d.bg(t.tint))
            .hover(move |s| s.bg(hover))
            .on_click(cx.listener(move |app: &mut JadeApp, _, _, cx| {
                app.choose_program(choice.clone(), cx);
                cx.notify();
            }))
            .child(crate::kumo::icon(icon, 11., t.text_subtle))
            .child(name)
            .child(
                div()
                    .text_color(t.text_subtle)
                    .text_size(px(11.))
                    .child(folder),
            )
    });
    let rows: Vec<_> = rows.collect();
    let empty = choices.is_empty();
    crate::kumo::Surface::overlay(t)
        .id("inst-menu")
        .debug_selector(|| "inst-menu".into())
        .absolute()
        .top(px(28.))
        .left(px(8.))
        .w(px(340.))
        .max_w_full()
        .occlude()
        .flex()
        .flex_col()
        .text_size(px(12.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .h(px(26.))
                .px(px(8.))
                .flex()
                .items_center()
                .border_b_1()
                .border_color(t.hairline)
                .child(input_line(
                    menu.filter.text(),
                    "Find a file with a main function, or type a path",
                    true,
                    true,
                    theme.accent,
                    theme,
                    menu.filter.cursor(),
                )),
        )
        .children(rows)
        .when(empty, |d| {
            d.child(
                div()
                    .p(px(8.))
                    .text_color(t.text_subtle)
                    .child("No program agrees with this text."),
            )
        })
        .into_any_element()
}
