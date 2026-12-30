//! The matrix view of a debug session: a buffer of the paused program as a
//! grid of numbers, with a small picture of the whole buffer next to it.
//!
//! The view reads the buffer again on each stop, so it follows the program.
//! [`crate::matrix`] has the logic, and `debug_control` asks the debugger for
//! the bytes. All colors are one ink: a larger number has a stronger wash.

use std::ops::Range;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use gpui::{
    canvas, div, fill, point, prelude::*, px, rgb, size, uniform_list, AnyElement, Bounds, Context,
    Div, FocusHandle, KeyDownEvent, MouseButton, MouseDownEvent, Pixels, Point, ScrollDelta,
    ScrollStrategy, ScrollWheelEvent, SharedString, Stateful, UniformListScrollHandle, Window,
};
use jade_debug::BufferData;

use crate::app::JadeApp;
use crate::debug::DebugStatus;
use crate::debug_control::DebugTarget;
use crate::kumo::tokens::KumoTokens;
use crate::line_edit::{LineEdit, LineKey};
use crate::matrix::{format_value, Dtype, Matrix, Overview, Shape};
use crate::panels::terminal_panel::KeyMods;
use crate::theme::Theme;

const CELL_W: f32 = 72.0;
const CELL_H: f32 = 18.0;
const INDEX_W: f32 = 44.0;
/// The side of the picture of the whole buffer, in px and in cells.
const OVERVIEW: f32 = 120.0;
const OVERVIEW_CELLS: usize = 48;
/// The wash of the largest number.
const WASH: f32 = 0.34;

/// The text field that takes the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Expr,
    Rows,
    Cols,
}

/// The state of one matrix view.
pub struct MatrixPane {
    pub expr: LineEdit,
    /// The shape that the user typed. An empty field is a guess.
    pub rows: LineEdit,
    pub cols: LineEdit,
    pub dtype: Option<Dtype>,
    pub focus: FocusHandle,
    /// The view has the keyboard. The window sets it on each paint.
    pub has_keys: bool,
    field: Field,
    /// The number of the last request. An older answer has no effect.
    request: u64,
    pub loading: bool,
    pub matrix: Option<Matrix>,
    overview: Option<Overview>,
    pub error: Option<String>,
    /// The shape that other members of the program give.
    named: Option<(u64, u64)>,
    dtype_open: bool,
    /// The first column on screen. The list scrolls the rows by itself.
    first_col: usize,
    /// The part of a column that the wheel moved and that is not used yet.
    wheel: f32,
    list: UniformListScrollHandle,
    /// The width of the grid (f32 bits), from the last paint.
    width: Arc<AtomicU32>,
    /// The top-left corner of the picture (two f32), from the last paint.
    picture_at: Arc<AtomicU64>,
    pub selected: Option<(usize, usize)>,
}

impl MatrixPane {
    pub fn new(expr: &str, focus: FocusHandle) -> Self {
        MatrixPane {
            expr: LineEdit::new(expr),
            rows: LineEdit::default(),
            cols: LineEdit::default(),
            dtype: None,
            focus,
            has_keys: false,
            field: Field::Expr,
            request: 0,
            loading: false,
            matrix: None,
            overview: None,
            error: None,
            named: None,
            dtype_open: false,
            first_col: 0,
            wheel: 0.0,
            list: UniformListScrollHandle::new(),
            width: Arc::default(),
            picture_at: Arc::default(),
            selected: None,
        }
    }

    /// Show another buffer. The shape and the type of the old one go away.
    pub fn show(&mut self, expr: &str) {
        if self.expr.text() != expr {
            *self = MatrixPane {
                request: self.request,
                ..MatrixPane::new(expr, self.focus.clone())
            };
        }
    }

    /// Start a read. Gives its number and the expression, or `None` when the
    /// expression is empty.
    pub fn begin_load(&mut self) -> Option<(u64, String)> {
        let expr = self.expr.text().trim().to_string();
        self.request += 1;
        self.loading = !expr.is_empty();
        self.loading.then_some((self.request, expr))
    }

    pub fn set_buffer(
        &mut self,
        request: u64,
        result: Result<BufferData, String>,
        named: Option<(u64, u64)>,
    ) {
        if request != self.request {
            return;
        }
        self.loading = false;
        self.named = named;
        match result {
            Ok(data) => {
                self.error = None;
                self.build(data);
            }
            Err(e) => {
                self.error = Some(e);
                self.matrix = None;
                self.overview = None;
            }
        }
    }

    fn build(&mut self, data: BufferData) {
        let set = Shape {
            rows: number(&self.rows),
            cols: number(&self.cols),
            dtype: self.dtype,
        };
        let matrix = Matrix::new(data, set, self.named);
        self.overview = Some(matrix.overview(OVERVIEW_CELLS));
        self.first_col = self.first_col.min(matrix.cols - 1);
        self.selected = self
            .selected
            .filter(|(r, c)| *r < matrix.rows && *c < matrix.cols);
        self.matrix = Some(matrix);
    }

    /// Show the same bytes with another shape or type.
    fn reshape(&mut self) {
        if let Some(matrix) = self.matrix.take() {
            self.build(matrix.data);
        }
    }

    pub fn set_dtype(&mut self, dtype: Option<Dtype>) {
        self.dtype = dtype;
        self.dtype_open = false;
        self.reshape();
    }

    fn edit(&mut self, field: Field) -> &mut LineEdit {
        match field {
            Field::Expr => &mut self.expr,
            Field::Rows => &mut self.rows,
            Field::Cols => &mut self.cols,
        }
    }

    /// Put text in the active field. A shape field takes only digits.
    pub fn insert(&mut self, text: &str) {
        match self.field {
            Field::Expr => self.expr.insert(text),
            field => {
                let digits: String = text.chars().filter(char::is_ascii_digit).collect();
                self.edit(field).insert(&digits);
                self.reshape();
            }
        }
    }

    /// Apply a key to the active field.
    pub fn key(&mut self, key: &str, key_char: Option<&str>, mods: KeyMods) -> MatrixKey {
        match key {
            "enter" => return MatrixKey::Load,
            "tab" => {
                self.field = match (self.field, mods.shift) {
                    (Field::Expr, false) | (Field::Cols, true) => Field::Rows,
                    (Field::Rows, false) | (Field::Expr, true) => Field::Cols,
                    (Field::Cols, false) | (Field::Rows, true) => Field::Expr,
                };
                return MatrixKey::Changed;
            }
            _ => {}
        }
        let field = self.field;
        let types_text = key_char.is_some_and(|c| !c.chars().any(|c| c.is_ascii_digit()));
        if field != Field::Expr && types_text && key.chars().count() == 1 && !mods.platform {
            return MatrixKey::Changed;
        }
        match self.edit(field).key(key, key_char, mods) {
            LineKey::Ignored => MatrixKey::Ignored,
            LineKey::Moved => MatrixKey::Changed,
            LineKey::Edited => {
                if field != Field::Expr {
                    self.reshape();
                }
                MatrixKey::Changed
            }
        }
    }

    /// Bring an element to the top left of the grid and select it.
    pub fn go_to(&mut self, row: usize, col: usize) {
        self.selected = Some((row, col));
        self.first_col = col;
        self.list.scroll_to_item(row, ScrollStrategy::Top);
    }

    /// The columns on screen.
    pub fn columns(&self) -> Range<usize> {
        let Some(matrix) = &self.matrix else {
            return 0..0;
        };
        let width = f32::from_bits(self.width.load(Ordering::Relaxed));
        // Before the first paint the width is not known: draw enough columns
        // for a wide pane. The view clips the rest.
        let fit = match width - INDEX_W {
            w if w > 0.0 => (w / CELL_W).ceil() as usize + 1,
            _ => 24,
        };
        self.first_col..matrix.cols.min(self.first_col + fit)
    }

    fn scroll_columns(&mut self, dx: f32) -> bool {
        let Some(matrix) = &self.matrix else {
            return false;
        };
        self.wheel -= dx / CELL_W;
        let step = self.wheel.trunc();
        self.wheel -= step;
        let last = matrix.cols - 1;
        let next = (self.first_col as i64 + step as i64).clamp(0, last as i64) as usize;
        std::mem::replace(&mut self.first_col, next) != next
    }
}

/// What a key did in the matrix view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatrixKey {
    Load,
    Changed,
    Ignored,
}

fn number(edit: &LineEdit) -> Option<u64> {
    edit.text().parse().ok().filter(|n| *n > 0)
}

fn pack_point(p: Point<Pixels>) -> u64 {
    (f32::from(p.x).to_bits() as u64) << 32 | f32::from(p.y).to_bits() as u64
}

fn unpack_point(v: u64) -> (f32, f32) {
    (f32::from_bits((v >> 32) as u32), f32::from_bits(v as u32))
}

/// Run `f` on the matrix view of `target`, if it is open.
fn with_pane<R>(
    app: &mut JadeApp,
    target: DebugTarget,
    f: impl FnOnce(&mut MatrixPane) -> R,
) -> Option<R> {
    app.debug_session_mut(target)?.matrix.as_mut().map(f)
}

/// The matrix view of `target`. Empty when it is not open.
pub fn render(app: &JadeApp, target: DebugTarget, cx: &mut Context<JadeApp>) -> AnyElement {
    let Some((session, pane)) = app
        .debug_session(target)
        .and_then(|s| Some((s, s.matrix.as_ref()?)))
    else {
        return div().into_any_element();
    };
    let theme = &app.theme;
    let t = &theme.kumo;
    let paused = session.status == DebugStatus::Paused;
    let note = |text: String| {
        div()
            .flex_1()
            .p(px(10.))
            .text_size(px(11.))
            .text_color(t.text_subtle)
            .child(text)
            .into_any_element()
    };
    let body = match (&pane.matrix, &pane.error) {
        (_, Some(e)) => note(e.clone()),
        (Some(matrix), None) => div()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_row()
            // Old numbers must not look like the numbers of now.
            .when(!paused, |d| d.opacity(0.45))
            .child(summary(pane, matrix, target, theme, cx))
            .child(grid(pane, matrix, target, theme, cx))
            .into_any_element(),
        (None, None) if pane.loading => note("Reading the buffer…".into()),
        (None, None) if !paused => note("The program runs. The matrix comes when it stops.".into()),
        (None, None) => note(
            "Type an expression, for example matrix.data or buffer->contents(). \
             Then press Enter."
                .into(),
        ),
    };
    div()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .track_focus(&pane.focus)
        .on_key_down(
            cx.listener(move |app: &mut JadeApp, ev: &KeyDownEvent, _w, cx| {
                on_key(app, target, ev, cx);
            }),
        )
        .child(toolbar(pane, target, theme, cx))
        .when(pane.dtype_open, |d| {
            d.child(dtypes(pane, target, theme, cx))
        })
        .child(body)
        .into_any_element()
}

fn on_key(app: &mut JadeApp, target: DebugTarget, ev: &KeyDownEvent, cx: &mut Context<JadeApp>) {
    let ks = &ev.keystroke;
    let mods = KeyMods {
        control: ks.modifiers.control,
        alt: ks.modifiers.alt,
        shift: ks.modifiers.shift,
        platform: ks.modifiers.platform,
    };
    let did = if mods.platform && ks.key == "v" {
        let text = cx.read_from_clipboard().and_then(|i| i.text());
        with_pane(app, target, |p| p.insert(&text.unwrap_or_default()));
        MatrixKey::Changed
    } else {
        let key = |p: &mut MatrixPane| p.key(&ks.key, ks.key_char.as_deref(), mods);
        with_pane(app, target, key).unwrap_or(MatrixKey::Ignored)
    };
    match did {
        // A shortcut of the window: the window root gets the key.
        MatrixKey::Ignored => return,
        MatrixKey::Load => app.load_matrix(target),
        MatrixKey::Changed => {}
    }
    cx.stop_propagation();
    cx.notify();
}

/// A text field of the toolbar. It takes the focus on a press.
fn field(
    pane: &MatrixPane,
    which: Field,
    placeholder: String,
    target: DebugTarget,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> Stateful<Div> {
    let (edit, name) = match which {
        Field::Expr => (&pane.expr, "expr"),
        Field::Rows => (&pane.rows, "rows"),
        Field::Cols => (&pane.cols, "cols"),
    };
    let active = pane.has_keys && pane.field == which;
    let name = format!("{}-matrix-{name}", target.name());
    let selector = name.clone();
    let focus = pane.focus.clone();
    let t = &theme.kumo;
    div()
        .id(SharedString::from(name))
        .debug_selector(move || selector)
        .h(px(20.))
        .px(px(6.))
        .flex()
        .items_center()
        .overflow_hidden()
        .border_1()
        .border_color(if active { t.line } else { t.hairline })
        .font_family(crate::fonts::mono_family())
        .text_size(px(11.))
        .cursor_text()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app: &mut JadeApp, _: &MouseDownEvent, window, cx| {
                window.focus(&focus, cx);
                with_pane(app, target, |p| p.field = which);
                cx.stop_propagation();
                cx.notify();
            }),
        )
        .child(super::input_line(
            edit.text(),
            &placeholder,
            active,
            true,
            theme.accent,
            theme,
            edit.cursor(),
        ))
}

fn toolbar(
    pane: &MatrixPane,
    target: DebugTarget,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> Div {
    let t = &theme.kumo;
    let guess = |f: fn(&Matrix) -> usize, name: &str| match &pane.matrix {
        Some(m) => f(m).to_string(),
        None => name.to_string(),
    };
    let label = match (&pane.matrix, pane.dtype) {
        (Some(m), _) => m.dtype.label(),
        (None, Some(dtype)) => dtype.label(),
        (None, None) => "type",
    };
    let id = |part: &str| SharedString::from(format!("{}-matrix-{part}", target.name()));
    div()
        .flex_none()
        .h(px(28.))
        .px(px(8.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .border_b_1()
        .border_color(t.hairline)
        .child(
            field(pane, Field::Expr, "expression".into(), target, theme, cx)
                .flex_1()
                .min_w(px(60.)),
        )
        .child(
            field(
                pane,
                Field::Rows,
                guess(|m| m.rows, "rows"),
                target,
                theme,
                cx,
            )
            .w(px(56.))
            .flex_none(),
        )
        .child(
            div()
                .text_size(px(11.))
                .text_color(t.text_subtle)
                .child("×"),
        )
        .child(
            field(
                pane,
                Field::Cols,
                guess(|m| m.cols, "columns"),
                target,
                theme,
                cx,
            )
            .w(px(56.))
            .flex_none(),
        )
        .child(
            text_button(id("dtype"), label, pane.dtype_open, t).on_click(cx.listener(
                move |app: &mut JadeApp, _, _, cx| {
                    with_pane(app, target, |p| p.dtype_open = !p.dtype_open);
                    cx.notify();
                },
            )),
        )
        .child(
            crate::kumo::button::icon_button_xs(id("close"), "x", false, t)
                .debug_selector(move || format!("{}-matrix-close", target.name()))
                .on_click(cx.listener(move |app: &mut JadeApp, _, _, cx| {
                    app.close_matrix(target);
                    cx.notify();
                })),
        )
}

/// A small button with text. An active one has the default ink.
fn text_button(id: SharedString, label: &str, active: bool, t: &KumoTokens) -> Stateful<Div> {
    let selector = id.to_string();
    let hover = t.tint;
    div()
        .id(id)
        .debug_selector(move || selector)
        .h(px(20.))
        .px(px(6.))
        .flex()
        .flex_none()
        .items_center()
        .font_family(crate::fonts::mono_family())
        .text_size(px(11.))
        .text_color(if active {
            t.text_default
        } else {
            t.text_subtle
        })
        .when(active, |d| d.bg(t.tint))
        .hover(move |s| s.bg(hover))
        .cursor_pointer()
        .child(label.to_string())
}

/// The row of number types.
fn dtypes(pane: &MatrixPane, target: DebugTarget, theme: &Theme, cx: &mut Context<JadeApp>) -> Div {
    let t = &theme.kumo;
    let choices = std::iter::once(None).chain(Dtype::ALL.map(Some));
    div()
        .flex_none()
        .flex()
        .flex_row()
        .flex_wrap()
        .px(px(8.))
        .py(px(2.))
        .border_b_1()
        .border_color(t.hairline)
        .children(choices.map(|dtype| {
            let label = dtype.map_or("auto", Dtype::label);
            let id = SharedString::from(format!("{}-dtype-{label}", target.name()));
            text_button(id, label, pane.dtype == dtype, t).on_click(cx.listener(
                move |app: &mut JadeApp, _, _, cx| {
                    with_pane(app, target, |p| p.set_dtype(dtype));
                    cx.notify();
                },
            ))
        }))
}

/// The picture of the whole buffer and the numbers about it.
fn summary(
    pane: &MatrixPane,
    matrix: &Matrix,
    target: DebugTarget,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> Stateful<Div> {
    let t = &theme.kumo;
    let s = &matrix.stats;
    let value = |v: f64| format_value(v, matrix.dtype);
    // The mean of whole numbers is not a whole number.
    let mean = format_value(s.mean, Dtype::F64);
    let mut facts = vec![
        ("min", value(s.min)),
        ("max", value(s.max)),
        ("mean", mean),
        ("nonzero", format!("{} of {}", s.nonzero, s.count)),
    ];
    if s.bad > 0 {
        facts.push(("NaN / inf", s.bad.to_string()));
    }
    let shown = matrix.rows.saturating_mul(matrix.cols);
    if s.count < shown {
        facts.push(("read", format!("{} of {shown}", s.count)));
    }
    if let Some((r, c)) = pane.selected {
        let text = matrix.at(r, c).map_or("—".to_string(), |v| v.to_string());
        facts.insert(0, ("", format!("[{r}, {c}] = {text}")));
    }
    let picture = pane.overview.clone();
    let ink = theme.accent;
    let edge = t.hairline;
    let at = pane.picture_at.clone();
    let name = format!("{}-matrix-picture", target.name());
    let selector = name.clone();
    div()
        .id(SharedString::from(format!(
            "{}-matrix-facts",
            target.name()
        )))
        .flex_none()
        .w(px(OVERVIEW + 20.))
        .h_full()
        .p(px(10.))
        .overflow_y_scroll()
        .border_r_1()
        .border_color(t.hairline)
        .flex()
        .flex_col()
        .gap(px(3.))
        .child(
            div()
                .id(SharedString::from(name))
                .debug_selector(move || selector)
                .flex_none()
                .size(px(OVERVIEW))
                .border_1()
                .border_color(edge)
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |app: &mut JadeApp, ev: &MouseDownEvent, _, cx| {
                        with_pane(app, target, |p| p.press_picture(ev.position));
                        cx.notify();
                    }),
                )
                .child(
                    canvas(
                        |_, _, _| {},
                        move |b, _, window, _| {
                            at.store(pack_point(b.origin), Ordering::Relaxed);
                            if let Some(picture) = &picture {
                                paint_overview(picture, b, ink, window);
                            }
                        },
                    )
                    .size_full(),
                ),
        )
        .children(facts.into_iter().map(|(name, value)| {
            div()
                .flex_none()
                .flex()
                .flex_row()
                .gap(px(6.))
                .text_size(px(10.))
                .whitespace_nowrap()
                .when(!name.is_empty(), |d| {
                    d.child(div().text_color(t.text_subtle).child(name))
                })
                .child(
                    div()
                        .font_family(crate::fonts::mono_family())
                        .text_color(t.text_default)
                        .child(value),
                )
        }))
}

impl MatrixPane {
    /// Go to the element under a press on the picture.
    fn press_picture(&mut self, at: Point<Pixels>) {
        let Some((rows, cols)) = self.matrix.as_ref().map(|m| (m.rows, m.cols)) else {
            return;
        };
        let (x0, y0) = unpack_point(self.picture_at.load(Ordering::Relaxed));
        let index = |v: f32, n: usize| {
            let share = (v / (OVERVIEW - 2.0)).clamp(0.0, 1.0) as f64;
            ((share * n as f64) as usize).min(n - 1)
        };
        self.go_to(
            index(f32::from(at.y) - y0, rows),
            index(f32::from(at.x) - x0, cols),
        );
    }
}

/// Draw the picture. Cells next to each other with the same strength are one
/// quad.
fn paint_overview(o: &Overview, b: Bounds<Pixels>, ink: u32, window: &mut Window) {
    const LEVELS: f32 = 24.0;
    let (w, h) = (
        f32::from(b.size.width) / o.w as f32,
        f32::from(b.size.height) / o.h as f32,
    );
    for (r, row) in o.cells.chunks(o.w).enumerate() {
        let level = |c: usize| row[c].map_or(0, |v| (v * LEVELS).ceil() as u32);
        let mut start = 0;
        while start < o.w {
            let v = level(start);
            let end = (start + 1..o.w).find(|c| level(*c) != v).unwrap_or(o.w);
            if v > 0 {
                let origin = b.origin + point(px(start as f32 * w), px(r as f32 * h));
                let area = size(px((end - start) as f32 * w), px(h));
                let color = KumoTokens::alpha(rgb(ink), 0.08 + 0.8 * v as f32 / LEVELS);
                window.paint_quad(fill(Bounds::new(origin, area), color));
            }
            start = end;
        }
    }
}

fn grid(
    pane: &MatrixPane,
    matrix: &Matrix,
    target: DebugTarget,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> Div {
    let t = &theme.kumo;
    let width = pane.width.clone();
    let measure = canvas(
        |_, _, _| {},
        move |b: Bounds<Pixels>, _, _, _| {
            width.store(f32::from(b.size.width).to_bits(), Ordering::Relaxed);
        },
    )
    .absolute()
    .size_full();
    let head = div()
        .flex_none()
        .h(px(CELL_H))
        .flex()
        .flex_row()
        .text_color(t.text_subtle)
        .child(div().flex_none().w(px(INDEX_W)))
        .children(pane.columns().map(|c| number_cell(c.to_string())));
    let rows = uniform_list(
        SharedString::from(format!("{}-matrix-rows", target.name())),
        matrix.rows,
        cx.processor(move |app: &mut JadeApp, range: Range<usize>, _w, cx| {
            grid_rows(app, target, range, cx)
        }),
    )
    .track_scroll(&pane.list)
    .flex_1()
    .min_h(px(0.));
    div()
        .relative()
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .font_family(crate::fonts::mono_family())
        .text_size(px(11.))
        .on_scroll_wheel(
            cx.listener(move |app: &mut JadeApp, ev: &ScrollWheelEvent, _, cx| {
                let dx = match ev.delta {
                    ScrollDelta::Lines(p) => p.x * CELL_W,
                    ScrollDelta::Pixels(p) => f32::from(p.x),
                };
                if with_pane(app, target, |p| p.scroll_columns(dx)) == Some(true) {
                    cx.notify();
                }
            }),
        )
        .child(measure)
        .child(head)
        .child(rows)
}

fn number_cell(text: String) -> Div {
    div()
        .flex_none()
        .w(px(CELL_W))
        .h(px(CELL_H))
        .px(px(6.))
        .flex()
        .items_center()
        .justify_end()
        .overflow_hidden()
        .whitespace_nowrap()
        .child(text)
}

fn grid_rows(
    app: &mut JadeApp,
    target: DebugTarget,
    range: Range<usize>,
    cx: &mut Context<JadeApp>,
) -> Vec<Div> {
    let t = app.theme.kumo;
    let ink = rgb(app.theme.accent);
    let Some((pane, matrix)) = app
        .debug_session(target)
        .and_then(|s| s.matrix.as_ref())
        .and_then(|p| Some((p, p.matrix.as_ref()?)))
    else {
        return Vec::new();
    };
    let columns = pane.columns();
    range
        .map(|r| {
            let index = div()
                .flex_none()
                .w(px(INDEX_W))
                .pr(px(6.))
                .flex()
                .items_center()
                .justify_end()
                .text_color(t.text_subtle)
                .child(r.to_string());
            let cells = columns.clone().map(|c| {
                let value = matrix.at(r, c);
                let text = value.map_or("·".to_string(), |v| format_value(v, matrix.dtype));
                let wash = value.map_or(0.0, |v| matrix.strength(v)) * WASH;
                number_cell(text)
                    .text_color(if value.is_some_and(|v| v != 0.0) {
                        t.text_default
                    } else {
                        t.text_subtle
                    })
                    .when(wash > 0.0, |d| d.bg(KumoTokens::alpha(ink, wash)))
                    .border_1()
                    .border_color(if pane.selected == Some((r, c)) {
                        ink
                    } else {
                        gpui::transparent_black().into()
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |app: &mut JadeApp, _: &MouseDownEvent, _, cx| {
                            with_pane(app, target, |p| p.selected = Some((r, c)));
                            cx.notify();
                        }),
                    )
            });
            div()
                .h(px(CELL_H))
                .flex()
                .flex_row()
                .child(index)
                .children(cells.collect::<Vec<_>>())
        })
        .collect()
}
