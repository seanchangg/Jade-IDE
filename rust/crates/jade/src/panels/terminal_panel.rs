//! TERMINAL panel (feature inventory §5.2, Phase-4 wave 2).
//!
//! Renders a [`jade_term::GridSnapshot`] as monospace rows and forwards
//! keystrokes to the PTY. The color mapping (`Named`/`Indexed` ANSI → the
//! hardcoded jade-dark palette, `Default` → theme fg/bg, inverse-video swap)
//! and the key→bytes encoding are factored into pure, unit-tested functions;
//! the renderer is a thin projection over them.
//!
//! # Many terminals, one panel
//! `JadeApp` keeps a [`TermSession`] per open shell. A tab holds one shell or
//! many split panes, and the panel renders the panes of the active tab
//! ([`term_panes`]). One pane has the keyboard: the active terminal. The
//! header's tab strip (`app::bottom_panel`) switches between the tabs, and
//! `term_panes` has the list of the shortcuts while the grid holds focus.
//!
//! # jade-term contract (see `crates/jade-term`)
//! - on `TermEvent::Damaged` → `snapshot(id)` → repaint (cached in `JadeApp`);
//! - on `TermEvent::Exited` → a dim `[exited <code>]` line;
//! - `resize(cols, rows)` on panel resize (computed from pixel bounds here);
//! - `write(bytes)` for keystrokes (this module's [`key_to_bytes`]).
//!
//! # Why `[jade]` status lines are NOT echoed here
//! The TS `writeOutput` wrote to the xterm.js *display buffer*. `jade-term`
//! exposes only `write()`, which feeds the **PTY** (i.e. the shell's stdin), so
//! injecting `[jade] …` text there would run it as a shell command, not print
//! it. There is no display-inject API. So build/run status lines stay in the
//! plain output scrollback, kept as the bottom panel's OUTPUT view toggle
//! (`app.rs`), and the TERMINAL view is a real interactive shell.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use gpui::{
    canvas, div, prelude::*, px, rgb, AnyElement, Bounds, ClipboardItem, Context, Div, FocusHandle,
    FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, ScrollDelta,
    ScrollWheelEvent,
};
use jade_term::{Cell, Color, GridSnapshot, TermId, TermManager};

use crate::app::JadeApp;
use crate::panels::term_commands::{self, CommandHit};
use crate::panels::term_panes;

/// Terminal font size; cell width is measured from the real glyph advance at
/// this size (see [`render`]), so the PTY's cols always match what fits.
pub const FONT_SIZE: f32 = 12.0;
/// Fallback cell width if the text system can't resolve the mono font
/// (Menlo/JetBrains Mono 'M' advance at 12px ≈ 7.2px).
pub const CELL_W: f32 = 7.2;
/// Cell height == the per-row line height.
pub const CELL_H: f32 = 20.0;

/// The 16 ANSI colors, ported from `TERMINAL_THEME_DARK`
/// (`src/renderer/panels/terminal-panel.ts:13-46`). Index 0..=7 normal, 8..=15
/// bright; the jade-dark chrome reuses editor hues so program output matches.
pub const ANSI_DARK: [u32; 16] = [
    0x2B2D30, // 0 black
    0xCF6B6B, // 1 red
    0x56B389, // 2 green
    0xD4A76A, // 3 yellow
    0x8DB2FF, // 4 blue
    0x9BB5CF, // 5 magenta
    0x7A9484, // 6 cyan
    0xDFE1E5, // 7 white
    0x6F737A, // 8 bright black
    0xCF6B6B, // 9 bright red
    0x56B389, // 10 bright green
    0xD4A76A, // 11 bright yellow
    0x8DB2FF, // 12 bright blue
    0x9BB5CF, // 13 bright magenta
    0x7A9484, // 14 bright cyan
    0xDFE1E5, // 15 bright white
];

/// The 16 ANSI colors for jade-light, ported from `TERMINAL_THEME_LIGHT`
/// (`src/renderer/panels/terminal-panel.ts:28-40`): the same hues darkened for
/// contrast on the cream background. Swapped in on the theme toggle (§5.2 — a
/// canvas terminal can't read CSS vars, so the palette is chosen in code).
pub const ANSI_LIGHT: [u32; 16] = [
    0x1F2328, // 0 black
    0xB3403F, // 1 red
    0x2E7D5B, // 2 green
    0x9A6700, // 3 yellow
    0x2F5FD0, // 4 blue
    0x6E5494, // 5 magenta
    0x3E6D5D, // 6 cyan
    0xE8EAED, // 7 white
    0x6F737A, // 8 bright black
    0xB3403F, // 9 bright red
    0x2E7D5B, // 10 bright green
    0x9A6700, // 11 bright yellow
    0x2F5FD0, // 12 bright blue
    0x6E5494, // 13 bright magenta
    0x3E6D5D, // 14 bright cyan
    0xF5F6F8, // 15 bright white
];

/// jade-dark terminal default fg / bg (the palette's `foreground`/`background`).
pub const TERM_DEFAULT_FG: u32 = 0xDFE1E5;
pub const TERM_DEFAULT_BG: u32 = 0x1E1F22;

/// The active 16-color ANSI palette for a theme (`is_light` selects the light
/// port). The `Color::Default` fg/bg still come from the `Theme` surfaces.
pub fn ansi_palette(is_light: bool) -> &'static [u32; 16] {
    if is_light {
        &ANSI_LIGHT
    } else {
        &ANSI_DARK
    }
}

/// Resolve one raw [`Color`] into an `0xRRGGBB` value against a specific ANSI
/// `palette`. `Named`/`Indexed` map through it (256-color cube/greyscale computed
/// for 16..=255), `Rgb` passes through, `Default` yields the theme default.
pub fn resolve_color_pal(c: Color, default: u32, palette: &[u32; 16]) -> u32 {
    match c {
        Color::Named(i) => palette.get(i as usize).copied().unwrap_or(default),
        Color::Indexed(i) => indexed_rgb(i, default, palette),
        Color::Rgb(r, g, b) => rgb_u32(r, g, b),
        Color::Default => default,
    }
}

/// [`resolve_color_pal`] against the jade-dark palette (back-compat + tests).
pub fn resolve_color(c: Color, default: u32) -> u32 {
    resolve_color_pal(c, default, &ANSI_DARK)
}

fn rgb_u32(r: u8, g: u8, b: u8) -> u32 {
    ((r as u32) << 16) | ((g as u32) << 8) | b as u32
}

/// xterm 256-color resolution: 0..=15 the ANSI palette, 16..=231 the 6×6×6 RGB
/// cube, 232..=255 the 24-step greyscale ramp.
fn indexed_rgb(i: u8, default: u32, palette: &[u32; 16]) -> u32 {
    match i {
        0..=15 => palette[i as usize],
        16..=231 => {
            let n = i - 16;
            let r = n / 36;
            let g = (n % 36) / 6;
            let b = n % 6;
            let step = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            rgb_u32(step(r), step(g), step(b))
        }
        232..=255 => {
            let v = 8 + (i - 232) * 10;
            rgb_u32(v, v, v)
        }
        // exhaustive but keep the default arm for clarity
        #[allow(unreachable_patterns)]
        _ => default,
    }
}

/// Resolve a cell's (fg, bg) against a specific ANSI `palette`, honoring inverse
/// video by swapping. `def_fg`/`def_bg` are the theme defaults for `Color::Default`.
pub fn cell_colors_pal(cell: &Cell, def_fg: u32, def_bg: u32, palette: &[u32; 16]) -> (u32, u32) {
    let fg = resolve_color_pal(cell.fg, def_fg, palette);
    let bg = resolve_color_pal(cell.bg, def_bg, palette);
    if cell.flags.inverse {
        (bg, fg)
    } else {
        (fg, bg)
    }
}

/// [`cell_colors_pal`] against the jade-dark palette (back-compat + tests).
pub fn cell_colors(cell: &Cell, def_fg: u32, def_bg: u32) -> (u32, u32) {
    cell_colors_pal(cell, def_fg, def_bg, &ANSI_DARK)
}

/// Modifier state for [`key_to_bytes`] (a testable subset of `gpui::Modifiers`).
#[derive(Clone, Copy, Default, Debug)]
pub struct KeyMods {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    /// cmd (macOS) — reserved for app shortcuts, never sent to the PTY.
    pub platform: bool,
}

/// Encode a GPUI keystroke into the bytes to `write()` to the PTY. Returns
/// `None` for keys that shouldn't reach the shell (cmd-chords, unmapped keys).
///
/// - Enter → `\r`; Shift/Option+Enter → `ESC \r` (Ink/Claude Code reads that
///   as "insert newline" instead of "submit").
/// - Backspace → `0x7f`, Tab → `\t`, Escape → `0x1b`, Space → ` `.
/// - Shift+Tab → `ESC [ Z` (backtab — Claude Code cycles modes with it).
/// - Option+Backspace → `ESC 0x7f` (delete word); Ctrl+Space → NUL.
/// - Arrows/Home/End → CSI (`ESC [ A…`), or SS3 (`ESC O A…`) when the app
///   switched on DECCKM (`app_cursor`, e.g. full-screen TUIs). With
///   Shift/Option/Ctrl held they use the xterm modified form
///   (`ESC [ 1 ; m A…`, m = 1 + shift·1 + alt·2 + ctrl·4).
/// - Delete → `ESC [ 3~` (`ESC [ 3 ; m ~` modified); PageUp/PageDown →
///   `ESC [ 5~`/`ESC [ 6~`.
/// - Ctrl+letter → the C0 control code (`Ctrl+C` → `0x03`).
/// - Otherwise the printable `key_char` (which already reflects Shift), else a
///   single-character `key`.
pub fn key_to_bytes(
    key: &str,
    key_char: Option<&str>,
    mods: KeyMods,
    app_cursor: bool,
) -> Option<Vec<u8>> {
    // cmd-chords (copy/paste/etc.) are app-level, not shell input.
    if mods.platform {
        return None;
    }

    // Ctrl+letter → C0 control byte (Ctrl+C=3, Ctrl+D=4, Ctrl+Z=26, …).
    if mods.control && key.chars().count() == 1 {
        let ch = key.chars().next().unwrap();
        if ch.is_ascii_alphabetic() {
            return Some(vec![(ch.to_ascii_lowercase() as u8) & 0x1f]);
        }
    }

    // DECCKM: cursor keys switch from CSI to SS3 encoding.
    let pre = if app_cursor { b'O' } else { b'[' };
    // xterm modifier parameter: 1 + shift·1 + alt·2 + ctrl·4 (1 = no modifier).
    let modc = 1 + (mods.shift as u8) + ((mods.alt as u8) << 1) + ((mods.control as u8) << 2);
    match key {
        "enter" if mods.shift || mods.alt => return Some(b"\x1b\r".to_vec()),
        "enter" => return Some(vec![b'\r']),
        "backspace" if mods.alt => return Some(vec![0x1b, 0x7f]),
        "backspace" => return Some(vec![0x7f]),
        "tab" if mods.shift => return Some(b"\x1b[Z".to_vec()),
        "tab" => return Some(vec![b'\t']),
        "escape" => return Some(vec![0x1b]),
        "space" if mods.control => return Some(vec![0x00]),
        "space" => return Some(vec![b' ']),
        "up" | "down" | "right" | "left" | "home" | "end" => {
            let ch = match key {
                "up" => b'A',
                "down" => b'B',
                "right" => b'C',
                "left" => b'D',
                "home" => b'H',
                _ => b'F',
            };
            // Modified cursor keys always use the CSI form, even under DECCKM.
            return Some(if modc > 1 {
                format!("\x1b[1;{}{}", modc, ch as char).into_bytes()
            } else {
                vec![0x1b, pre, ch]
            });
        }
        "delete" if modc > 1 => return Some(format!("\x1b[3;{modc}~").into_bytes()),
        "delete" => return Some(b"\x1b[3~".to_vec()),
        "pageup" => return Some(b"\x1b[5~".to_vec()),
        "pagedown" => return Some(b"\x1b[6~".to_vec()),
        _ => {}
    }

    // Printable input (no control chord). key_char already accounts for Shift.
    if !mods.control {
        if let Some(kc) = key_char {
            if !kc.is_empty() {
                return Some(kc.as_bytes().to_vec());
            }
        }
        if key.chars().count() == 1 {
            return Some(key.as_bytes().to_vec());
        }
    }
    None
}

/// Encode clipboard text for the PTY (⌘V). Newlines become `\r` (what a
/// terminal keyboard sends); in bracketed-paste mode the text is wrapped in
/// `ESC [ 200~` … `ESC [ 201~` with any embedded `ESC` stripped so the paste
/// can't jade the closing marker (or any other control sequence).
pub fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        let clean: String = normalized.chars().filter(|&c| c != '\x1b').collect();
        let mut out = b"\x1b[200~".to_vec();
        out.extend_from_slice(clean.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        normalized.into_bytes()
    }
}

/// A mouse selection over the terminal grid, in logical (row, col) cells of the
/// combined `scrollback ++ viewport` buffer (row 0 = oldest scrollback line).
/// `anchor` is where the drag started, `head` where it currently is; either may
/// come first in the buffer. Both endpoints are inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TermSelection {
    pub anchor: (usize, usize),
    pub head: (usize, usize),
}

impl TermSelection {
    /// (start, end) in buffer order, both inclusive.
    pub fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// The inclusive column range this selection covers on logical `row` (a row
    /// of `cols` cells), or `None` when the row is outside the selection.
    /// Interior rows of a multi-row selection are covered edge to edge.
    pub fn row_range(&self, row: usize, cols: usize) -> Option<(usize, usize)> {
        let (a, b) = self.ordered();
        if row < a.0 || row > b.0 || cols == 0 {
            return None;
        }
        let c0 = if row == a.0 { a.1 } else { 0 };
        let c1 = if row == b.0 {
            b.1.min(cols - 1)
        } else {
            cols - 1
        };
        (c0 <= c1).then_some((c0, c1))
    }
}

/// One open terminal: its PTY id plus the view state that belongs to that
/// terminal alone. The panel renders the sessions of the active tab; the others
/// keep their snapshot, scrollback offset, and selection in the background.
pub struct TermSession {
    /// PTY id handed out by [`TermManager`].
    pub id: TermId,
    /// The base name of the directory the shell started in, or the name of
    /// the program (`monitor <port>`).
    pub title: String,
    /// Latest grid snapshot (refreshed on `Damaged` while this session is on
    /// screen; rendered by [`pane`]).
    pub snapshot: Option<GridSnapshot>,
    /// Last cols/rows applied by the resize canvas (packed `cols<<16 | rows`),
    /// so we only `resize()` when the derived geometry actually changed. Zero
    /// before the first paint: the PTY starts at 80x24.
    pub last_size: Arc<AtomicU32>,
    /// Grid origin in window px (`x.to_bits()<<32 | y.to_bits()`), written by
    /// the resize canvas each paint so mouse listeners can map window
    /// coordinates to grid cells (same trick as `editor_text_left`).
    pub origin: Arc<AtomicU64>,
    /// Set once the child exits — renders the dim `[exited <code>]` line. The
    /// pane stays until the user closes it.
    pub exited: bool,
    pub exit_code: Option<i32>,
    /// Rows scrolled up into scrollback (0 = pinned to the live bottom).
    /// Scroll-wheel-up increases it; typing / new snapshots pin back.
    pub scroll_back: usize,
    /// Mouse selection over the grid, in logical (row, col) cells of the
    /// combined `scrollback ++ viewport` buffer. ⌘C copies it as text.
    pub sel: Option<TermSelection>,
    /// True while the left button is down extending `sel`.
    pub sel_dragging: bool,
    /// The press that started the drag also gave this pane the keyboard. Its
    /// release then runs no command: the user only went to the pane.
    pub focus_click: bool,
    /// The shell wrote while this terminal was in the background. The tab marks
    /// it until the user switches to it.
    pub activity: bool,
    /// The command under the mouse (click-to-run, see `term_commands`). The
    /// panel underlines its rows and shows the run mark; a click runs it (see
    /// [`click_runs`]). `None` while the mouse is over prose or off the grid,
    /// and in each pane without the keyboard.
    pub hover: Option<CommandHit>,
}

impl TermSession {
    /// A fresh session for the terminal `id`, before its first snapshot.
    pub fn new(id: TermId, title: String) -> Self {
        Self {
            id,
            title,
            snapshot: None,
            last_size: Arc::default(),
            origin: Arc::default(),
            exited: false,
            exit_code: None,
            scroll_back: 0,
            sel: None,
            sel_dragging: false,
            focus_click: false,
            activity: false,
            hover: None,
        }
    }

    /// Take a new snapshot. A scrolled-up view stays anchored to its content:
    /// as lines spill into scrollback, the offset grows by the same amount, so
    /// what the user is reading stays in place (clamped in the renderer). At
    /// the live bottom (offset 0) the view stays pinned.
    pub fn show(&mut self, new: GridSnapshot) {
        let len = new.scrollback.len();
        if self.scroll_back > 0 {
            if let Some(old) = &self.snapshot {
                let grown = len.saturating_sub(old.scrollback.len());
                self.scroll_back = (self.scroll_back + grown).min(len);
            }
        }
        self.snapshot = Some(new);
    }

    /// The (cols, rows) that the panel measured last. Zeros before the first
    /// paint.
    pub fn fitted(&self) -> (usize, usize) {
        let packed = self.last_size.load(Ordering::Relaxed);
        ((packed >> 16) as usize, (packed & 0xffff) as usize)
    }
}

/// The palette slot a new tab takes, given the slots the open tabs
/// already hold and a palette of `len` colors: the lowest free slot, so the bar
/// stays as colorful as it can and a re-opened slot is re-used. Past `len` open
/// tabs the colors have to repeat, and it wraps.
pub fn next_color(used: &[usize], len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (0..len)
        .find(|slot| !used.contains(slot))
        .unwrap_or(used.len() % len)
}

/// The tab `delta` steps along a strip of `len` tabs, wrapping at both ends
/// (⌘⌥← / ⌘⌥→). `None` when there is nothing to move to.
pub fn wrap_index(current: usize, len: usize, delta: i32) -> Option<usize> {
    if len < 2 {
        return None;
    }
    Some((current as i32 + delta).rem_euclid(len as i32) as usize)
}

/// The tab ⌘`nth` selects out of `len` open tabs, counting from 1. As on macOS,
/// 9 means the last tab however many are open. `None` for a tab that is not
/// open.
pub fn nth_index(nth: usize, len: usize) -> Option<usize> {
    if len == 0 || nth == 0 {
        return None;
    }
    if nth == 9 {
        return Some(len - 1);
    }
    (nth <= len).then_some(nth - 1)
}

/// Extract the selected cells as plain text: one line per logical row, each
/// trimmed of trailing whitespace (grid rows are space-padded to `cols`), joined
/// with `\n`.
pub fn selection_text(snap: &GridSnapshot, sel: &TermSelection) -> String {
    let n = snap.scrollback.len();
    let (a, b) = sel.ordered();
    let mut lines = Vec::new();
    for row in a.0..=b.0 {
        let cells = if row < n {
            snap.scrollback.get(row)
        } else {
            snap.cells.get(row - n)
        };
        let Some(cells) = cells else { break };
        let Some((c0, c1)) = sel.row_range(row, cells.len()) else {
            continue;
        };
        let line: String = cells[c0..=c1].iter().map(|c| c.ch).collect();
        lines.push(line.trim_end().to_string());
    }
    lines.join("\n")
}

/// Map a mouse position (already relative to the grid origin) to the logical
/// (row, col) cell under it, clamped to the `rows`×`cols` window starting at
/// logical row `top`.
pub fn hit_cell(
    x: f32,
    y: f32,
    cell_w: f32,
    top: usize,
    rows: usize,
    cols: usize,
) -> (usize, usize) {
    let col = ((x / cell_w).floor().max(0.0) as usize).min(cols.saturating_sub(1));
    let disp = ((y / CELL_H).floor().max(0.0) as usize).min(rows.saturating_sub(1));
    (top + disp, col)
}

/// Selection wash strength: the selected cells' bg is blended 25% toward the
/// theme accent (the editor uses a 15% accent wash; the terminal needs a bit
/// more to read over colored program output).
const SEL_ALPHA: f32 = 0.25;

/// Blend `over` onto `base` (both `0xRRGGBB`) at alpha `a`, returning opaque
/// `0xRRGGBB` (runs render solid colors, so the wash is pre-composited).
pub fn blend(base: u32, over: u32, a: f32) -> u32 {
    let ch = |shift: u32| {
        let b = ((base >> shift) & 0xff) as f32;
        let o = ((over >> shift) & 0xff) as f32;
        (b + (o - b) * a) as u32 & 0xff
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// The inclusive column span of a row's visible text, or `None` for a blank
/// row.
pub fn text_extent(row: &[Cell]) -> Option<(usize, usize)> {
    let first = row.iter().position(|c| !c.ch.is_whitespace())?;
    let last = row.iter().rposition(|c| !c.ch.is_whitespace())?;
    Some((first, last))
}

/// A maximal run of adjacent cells sharing fg/bg/weight — rendered as one span
/// so a row is a handful of divs, not one-per-column.
struct Run {
    text: String,
    fg: u32,
    bg: u32,
    bold: bool,
    /// Part of the hovered command: drawn with an underline.
    underline: bool,
}

fn row_runs(
    cells: &[Cell],
    def_fg: u32,
    def_bg: u32,
    palette: &[u32; 16],
    sel: Option<(usize, usize)>,
    sel_tint: u32,
    ul: Option<(usize, usize)>,
) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for (i, cell) in cells.iter().enumerate() {
        let (fg, mut bg) = cell_colors_pal(cell, def_fg, def_bg, palette);
        if sel.is_some_and(|(c0, c1)| i >= c0 && i <= c1) {
            bg = blend(bg, sel_tint, SEL_ALPHA);
        }
        let bold = cell.flags.bold;
        let underline = ul.is_some_and(|(c0, c1)| i >= c0 && i <= c1);
        match runs.last_mut() {
            Some(r) if r.fg == fg && r.bg == bg && r.bold == bold && r.underline == underline => {
                r.text.push(cell.ch)
            }
            _ => runs.push(Run {
                text: cell.ch.to_string(),
                fg,
                bg,
                bold,
                underline,
            }),
        }
    }
    runs
}

/// Text colors of a pane without the keyboard go this far toward the
/// background, so the pane that has it stands out.
const DIM: f32 = 0.35;

/// The width of a terminal cell: the real advance of the mono font. So the
/// cols reported to the PTY match what the rows actually render at (a hardcoded
/// width drifts per font, and TUIs right-align/rule against the reported width).
pub(crate) fn cell_width(cx: &gpui::App) -> f32 {
    let font = gpui::font(crate::fonts::mono_family());
    let font_id = cx.text_system().resolve_font(&font);
    cx.text_system()
        .advance(font_id, px(FONT_SIZE), 'M')
        .map(|a| f32::from(a.width))
        .unwrap_or(CELL_W)
}

/// Render the TERMINAL body: the panes of the active tab. Focusable so
/// `on_key_down` reaches [`key_to_bytes`] → `write()`. Renders empty until
/// the first [`TermSession`] opens.
///
/// The keyboard and a selection drag belong to the active terminal, so their
/// listeners are here. The listeners of one pane are in [`pane`].
pub fn render(app: &JadeApp, handle: FocusHandle, cx: &mut Context<JadeApp>) -> impl IntoElement {
    let cell_w = cell_width(cx);

    let body = div()
        .id("terminal-body")
        .debug_selector(|| "terminal-body".into())
        .relative()
        .flex_1()
        .w_full()
        .overflow_hidden()
        .bg(rgb(app.theme.bg))
        .track_focus(&handle)
        .font_family(crate::fonts::mono_family())
        .text_size(px(FONT_SIZE))
        .line_height(px(CELL_H));

    // Drag extends the selection head; releasing the button ends the drag, and
    // a plain click (no movement past the start cell) leaves no selection.
    // The drag can go over other panes: the selection stays in its own pane.
    // With no button down the move tracks the command under the mouse.
    let body = body.on_mouse_move(cx.listener(
        move |app: &mut JadeApp, ev: &MouseMoveEvent, _w, cx| {
            if !app.active_term().is_some_and(|s| s.sel_dragging) {
                // A held divider is not a pointer over a command.
                let hit = match ev.pressed_button {
                    None => hit_under(app, cell_w, ev.position),
                    Some(_) => None,
                };
                if let Some(session) = app.active_term_mut() {
                    if session.hover != hit {
                        session.hover = hit;
                        cx.notify();
                    }
                }
                return;
            }
            if ev.pressed_button != Some(MouseButton::Left) {
                if let Some(session) = app.active_term_mut() {
                    session.sel_dragging = false;
                }
                return;
            }
            let cell = cell_at(app, cell_w, ev.position);
            let Some(session) = app.active_term_mut() else {
                return;
            };
            if let (Some(cell), Some(sel)) = (cell, session.sel.as_mut()) {
                if sel.head != cell {
                    sel.head = cell;
                    cx.notify();
                }
            }
        },
    ));
    // Leaving the grid clears the hover, so no underline or mark lingers.
    // (`on_hover` reports the element's own hover transitions; the mouse-exit
    // event is the window's, and a move onto the strip header never sends it.)
    let body = body.on_hover(cx.listener(|app: &mut JadeApp, hovered: &bool, _w, cx| {
        if *hovered {
            return;
        }
        if let Some(session) = app.active_term_mut() {
            if session.hover.take().is_some() {
                cx.notify();
            }
        }
    }));

    // A plain click (down and up on the same cell) on a command line runs it
    // at once; a sensitive command needs the second click of a double click.
    // ⌘-click runs in a new tab. A drag is a selection and never runs, and
    // the click that gives a pane the keyboard does only that.
    let body = body.on_mouse_up(
        MouseButton::Left,
        cx.listener(move |app: &mut JadeApp, ev: &MouseUpEvent, _w, cx| {
            let Some(session) = app.active_term_mut() else {
                return;
            };
            if session.sel_dragging {
                session.sel_dragging = false;
                let plain = session.sel.is_some_and(|s| s.anchor == s.head);
                if plain {
                    session.sel = None;
                }
                let runs = plain && !session.focus_click;
                cx.notify();
                if runs {
                    if let Some(hit) = hit_under(app, cell_w, ev.position) {
                        if click_runs(hit.sensitive, ev.click_count) {
                            let target = if ev.modifiers.platform {
                                crate::panels::term_run::RunTarget::NewTab
                            } else {
                                crate::panels::term_run::RunTarget::Same
                            };
                            app.run_term_command(&hit, target);
                        }
                    }
                }
            }
        }),
    );

    // Keystrokes → PTY bytes. The terminal modes ride along from the latest
    // snapshot: DECCKM flips the arrow-key encoding, bracketed paste wraps ⌘V
    // payloads. Any keystroke also pins the view back to the live bottom (like
    // every terminal: typing jumps you out of scrollback).
    let body = body.on_key_down(cx.listener(
        |app: &mut JadeApp, ev: &gpui::KeyDownEvent, _window, cx| {
            let Some(id) = app.active_term().map(|s| s.id) else {
                return;
            };
            let ks = &ev.keystroke;
            let mods = KeyMods {
                control: ks.modifiers.control,
                alt: ks.modifiers.alt,
                shift: ks.modifiers.shift,
                platform: ks.modifiers.platform,
            };
            // The tab and pane shortcuts. The window root has other functions
            // for some of them (⌘⇧D, ⌘1), so the event stops here.
            if app.terminal_chord(&ks.key, mods, cx) {
                cx.stop_propagation();
                cx.notify();
                return;
            }
            let snap = app.active_term().and_then(|s| s.snapshot.as_ref());
            let bracketed = snap.is_some_and(|s| s.bracketed_paste);
            let app_cursor = snap.is_some_and(|s| s.app_cursor);
            // ⌘C copies the mouse selection (Ctrl+C stays the shell interrupt).
            if mods.platform && ks.key == "c" {
                // Text selected in the answer card is the newer selection:
                // a press in the terminal removes it.
                if app.explain_copy(cx) {
                    return;
                }
                let session = app.active_term();
                let sel = session.and_then(|s| s.sel);
                if let (Some(sel), Some(snap)) = (sel, session.and_then(|s| s.snapshot.as_ref())) {
                    let text = selection_text(snap, &sel);
                    if !text.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                }
                return;
            }
            // ⌘V pastes into the shell (Claude Code and any REPL need this).
            if mods.platform && ks.key == "v" {
                if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    app.term.write(id, &paste_bytes(&text, bracketed));
                    app.pin_terminal_to_bottom();
                    cx.notify();
                }
                return;
            }
            if let Some(bytes) = key_to_bytes(&ks.key, ks.key_char.as_deref(), mods, app_cursor) {
                app.term.write(id, &bytes);
                app.pin_terminal_to_bottom();
                cx.notify();
            }
        },
    ));

    body.children(term_panes::render(app, cell_w, cx))
}

/// One pane: the grid of terminal `id` over a canvas that measures it. A
/// press gives the pane the keyboard and starts a selection there. The scroll
/// wheel moves the pane under the pointer, with or without the keyboard.
pub fn pane(app: &JadeApp, id: TermId, cell_w: f32, cx: &mut Context<JadeApp>) -> AnyElement {
    let Some(session) = app.terms.iter().find(|s| s.id == id) else {
        return div().into_any_element();
    };
    let front = app.active_term().is_some_and(|s| s.id == id);
    let theme = &app.theme;
    let ink = Ink::new(theme, front);

    // Start a mouse selection at the cell under the cursor (drag extends it,
    // ⌘C copies). Over a command line the cursor is a hand: a click there
    // runs it.
    let focus = app.term_focus.clone();
    let body = div()
        .id(("term-pane", id as usize))
        .debug_selector(move || format!("term-pane-{id}"))
        .relative()
        .size_full()
        .overflow_hidden()
        .map(|el| {
            if session.hover.is_some() {
                el.cursor_pointer()
            } else {
                el.cursor_text()
            }
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app: &mut JadeApp, ev: &MouseDownEvent, window, cx| {
                if let Some(focus) = &focus {
                    window.focus(focus, cx);
                }
                // The selection is in the terminal now, not in the answer card.
                app.explain_select.clear();
                let focus_click = !app.active_term().is_some_and(|s| s.id == id);
                if focus_click {
                    app.select_terminal(id);
                    cx.notify();
                }
                let cell = cell_at(app, cell_w, ev.position);
                if let (Some(cell), Some(session)) = (cell, app.active_term_mut()) {
                    session.sel = Some(TermSelection {
                        anchor: cell,
                        head: cell,
                    });
                    session.sel_dragging = true;
                    session.focus_click = focus_click;
                    cx.notify();
                }
            }),
        )
        // Scroll wheel walks up/down through the scrollback window. One wheel
        // line is one grid row; clamped to the available scrollback.
        .on_scroll_wheel(
            cx.listener(move |app: &mut JadeApp, ev: &ScrollWheelEvent, _w, cx| {
                let dy = match ev.delta {
                    ScrollDelta::Lines(p) => p.y,
                    ScrollDelta::Pixels(p) => f32::from(p.y) / CELL_H,
                };
                // Wheel-up (positive dy) reveals older lines; wheel-down returns to live.
                let rows = dy.round() as i64;
                let Some(session) = app.term_session_mut(id) else {
                    return;
                };
                let max = session.snapshot.as_ref().map_or(0, |s| s.scrollback.len());
                let next = (session.scroll_back as i64 + rows).clamp(0, max as i64);
                if next != session.scroll_back as i64 {
                    session.scroll_back = next as usize;
                    cx.notify();
                }
            }),
        )
        // Resize underlay: derive cols×rows from bounds, resize only on change.
        .child(resize_canvas(app.term.clone(), session, cell_w));

    let mut grid = div().absolute().top_0().left_0().flex().flex_col();
    let mut cursor_block = None;
    let mut run_mark = None;
    if let Some(snap) = &session.snapshot {
        // Window `rows` display lines out of `scrollback ++ cells`, offset up
        // from the live bottom by `scroll_back` (clamped). At offset 0 the
        // window is exactly the viewport; scrolling up reveals scrollback.
        let n = snap.scrollback.len();
        let rows = snap.rows;
        let back = session.scroll_back.min(n);
        // Logical index of the first displayed row (0 = oldest scrollback line).
        let top = n.saturating_sub(back);
        let hover = session.hover.as_ref();
        grid = render_window(grid, snap, top, rows, &ink, session.sel, hover);
        // The run mark: a small "run" label after the hovered command's last
        // row, anchored to its display row so it rides along with scrolling
        // and vanishes with the row. Drawn over the grid in the chrome font.
        if let Some(hit) = hover {
            if hit.last_row >= top && hit.last_row < top + rows {
                let disp = hit.last_row - top;
                let grid_w = snap.cols as f32 * cell_w;
                let left = (hit.end_col as f32 * cell_w + 12.0).min((grid_w - 56.0).max(0.0));
                run_mark = Some(
                    div()
                        .absolute()
                        .left(px(left))
                        .top(px(disp as f32 * CELL_H))
                        .h(px(CELL_H))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(3.))
                        .px(px(4.))
                        .bg(rgb(ink.bg))
                        .font_family(crate::fonts::ui_family())
                        .text_size(px(10.))
                        .text_color(rgb(theme.muted))
                        .child(crate::kumo::icon("play", 9., theme.kumo.text_subtle))
                        .child(if hit.sensitive {
                            "double-click to run"
                        } else {
                            "run"
                        })
                        .debug_selector(|| "term-run-mark".into()),
                );
            }
        }
        cursor_block = cursor_view(session, snap, &ink, front, cell_w);
    }
    if session.exited {
        let code = session
            .exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string());
        grid = grid.child(
            div()
                .text_color(rgb(theme.muted))
                .child(format!("[exited {code}]")),
        );
    }

    body.child(grid)
        .children(cursor_block)
        .children(run_mark)
        .into_any_element()
}

/// The block cursor: an fg-colored cell with the covered glyph in bg color.
/// Ink/Claude Code position the real cursor in the input box; without this
/// there is no visible caret at all. Its display row shifts down by the
/// scrollback offset, and it hides once scrolled off the top. A pane without
/// the keyboard has only the outline of the block.
fn cursor_view(
    session: &TermSession,
    snap: &GridSnapshot,
    ink: &Ink,
    front: bool,
    cell_w: f32,
) -> Option<Div> {
    let cur = snap.cursor;
    let disp_row = cur.line + session.scroll_back.min(snap.scrollback.len());
    if !cur.visible || session.exited || disp_row >= snap.rows {
        return None;
    }
    let block = div()
        .absolute()
        .left(px(cur.col as f32 * cell_w))
        .top(px(disp_row as f32 * CELL_H))
        .w(px(cell_w))
        .h(px(CELL_H));
    Some(if front {
        let ch = snap
            .cells
            .get(cur.line)
            .and_then(|row| row.get(cur.col))
            .map(|c| c.ch)
            .unwrap_or(' ');
        block
            .bg(rgb(ink.fg))
            .text_color(rgb(ink.bg))
            .child(ch.to_string())
    } else {
        block
            .border_1()
            .border_color(rgb(blend(ink.fg, ink.bg, ink.dim)))
    })
}

/// The grid of `session` for a view outside the TERMINAL panel (the Instances
/// window): the rows, the selection, and the cursor over the canvas that fits
/// the PTY to the view. The view adds its own listeners.
pub(crate) fn grid_view(app: &JadeApp, session: &TermSession, front: bool, cell_w: f32) -> Div {
    let ink = Ink::new(&app.theme, front);
    let mut el = div()
        .relative()
        .size_full()
        .overflow_hidden()
        .font_family(crate::fonts::mono_family())
        .text_size(px(FONT_SIZE))
        .line_height(px(CELL_H))
        .child(resize_canvas(app.term.clone(), session, cell_w));
    if let Some(snap) = &session.snapshot {
        let n = snap.scrollback.len();
        let top = n - session.scroll_back.min(n);
        let grid = div().absolute().top_0().left_0().flex().flex_col();
        el = el
            .child(render_window(grid, snap, top, snap.rows, &ink, session.sel, None))
            .children(cursor_view(session, snap, &ink, front, cell_w));
    }
    el
}

/// The top-left corner of a session's grid in window px, as its resize canvas
/// recorded it on the last paint.
fn grid_origin(session: &TermSession) -> (f32, f32) {
    let packed = session.origin.load(Ordering::Relaxed);
    (
        f32::from_bits((packed >> 32) as u32),
        f32::from_bits(packed as u32),
    )
}

/// Map a window-space mouse position to the logical cell of the active
/// terminal under it. See [`session_cell`].
fn cell_at(app: &JadeApp, cell_w: f32, pos: gpui::Point<Pixels>) -> Option<(usize, usize)> {
    session_cell(app.active_term()?, cell_w, pos)
}

/// Map a window-space mouse position to the logical cell of `session` under
/// it, using the grid origin the resize canvas recorded and the same window
/// placement math as the renderer. A position off the grid gives the nearest
/// cell. `None` before the first snapshot.
pub(crate) fn session_cell(
    session: &TermSession,
    cell_w: f32,
    pos: gpui::Point<Pixels>,
) -> Option<(usize, usize)> {
    let snap = session.snapshot.as_ref()?;
    let (ox, oy) = grid_origin(session);
    let n = snap.scrollback.len();
    let top = n - session.scroll_back.min(n);
    Some(hit_cell(
        f32::from(pos.x) - ox,
        f32::from(pos.y) - oy,
        cell_w,
        top,
        snap.rows,
        snap.cols,
    ))
}

/// Does a click with `click_count` run a command? A plain command runs on the
/// first click. A sensitive one waits for the second click of a double
/// click, so a stray click cannot remove or publish anything.
pub fn click_runs(sensitive: bool, click_count: usize) -> bool {
    if sensitive {
        click_count == 2
    } else {
        click_count == 1
    }
}

/// The command of the active terminal under a window-space mouse position: the
/// position must be inside the grid, on a row of a detected command, and no
/// further right than a few cells past that row's text (the run mark sits
/// there). `None` otherwise, and always `None` before the first snapshot.
fn hit_under(app: &JadeApp, cell_w: f32, pos: gpui::Point<Pixels>) -> Option<CommandHit> {
    /// Cells past the end of the text that still count as the command.
    const SLACK: usize = 10;
    let session = app.active_term()?;
    let snap = session.snapshot.as_ref()?;
    let (ox, oy) = grid_origin(session);
    let x = f32::from(pos.x) - ox;
    let y = f32::from(pos.y) - oy;
    if x < 0.0 || y < 0.0 || x >= snap.cols as f32 * cell_w || y >= snap.rows as f32 * CELL_H {
        return None;
    }
    let n = snap.scrollback.len();
    let top = n - session.scroll_back.min(n);
    let (row, col) = hit_cell(x, y, cell_w, top, snap.rows, snap.cols);
    let hits = term_commands::detect_window(snap, top, snap.rows, &app.known_commands);
    let hit = term_commands::hit_at(&hits, row)?;
    (row < hit.last_row || col < hit.end_col + SLACK).then(|| hit.clone())
}

/// The colors that a pane draws its grid with.
struct Ink {
    /// The theme colors for `Color::Default`.
    fg: u32,
    bg: u32,
    palette: &'static [u32; 16],
    /// The wash of selected cells (see [`SEL_ALPHA`]).
    sel_tint: u32,
    red: u32,
    /// How far each color goes toward `bg`: 0 for the pane with the keyboard,
    /// [`DIM`] for the others.
    dim: f32,
}

impl Ink {
    fn new(theme: &crate::theme::Theme, front: bool) -> Self {
        Ink {
            fg: theme.text,
            bg: theme.bg,
            palette: ansi_palette(theme.is_light),
            sel_tint: theme.accent,
            red: theme.red,
            dim: if front { 0.0 } else { DIM },
        }
    }
}

/// Render `count` display rows starting at logical index `top` of the combined
/// `scrollback ++ cells` buffer (0 = oldest scrollback line). Rows past the end
/// of the viewport render blank (the buffer never has fewer than the viewport).
/// Cells inside `sel` get their bg washed toward the selection tint.
fn render_window(
    mut grid: Div,
    snap: &GridSnapshot,
    top: usize,
    count: usize,
    ink: &Ink,
    sel: Option<TermSelection>,
    hover: Option<&CommandHit>,
) -> Div {
    let n = snap.scrollback.len();
    // The hovered command's rows get an underline under their text (not the
    // pad cells), in the same wash as a selection so the panel stays one ink.
    // A sensitive command's underline leans toward the theme red instead.
    let ul_color = match hover {
        Some(h) if h.sensitive => blend(ink.fg, ink.red, 0.5),
        _ => blend(ink.fg, ink.sel_tint, 0.5),
    };
    for i in 0..count {
        let idx = top + i;
        let row = if idx < n {
            snap.scrollback.get(idx)
        } else {
            snap.cells.get(idx - n)
        };
        let mut line = div().flex().flex_row().h(px(CELL_H)).items_center();
        if let Some(row) = row {
            let row_sel = sel.and_then(|s| s.row_range(idx, row.len()));
            let row_ul = hover
                .filter(|h| h.covers(idx))
                .and_then(|_| text_extent(row));
            for r in row_runs(
                row,
                ink.fg,
                ink.bg,
                ink.palette,
                row_sel,
                ink.sel_tint,
                row_ul,
            ) {
                let mut span = div()
                    .text_color(rgb(blend(r.fg, ink.bg, ink.dim)))
                    .child(r.text);
                if r.bg != ink.bg {
                    span = span.bg(rgb(blend(r.bg, ink.bg, ink.dim)));
                }
                if r.bold {
                    span = span.font_weight(FontWeight::BOLD);
                }
                if r.underline {
                    span = span
                        .text_decoration_1()
                        .text_decoration_color(rgb(ul_color));
                }
                line = line.child(span);
            }
        }
        grid = grid.child(line);
    }
    grid
}

/// The underlay that measures the pane of `session` and fits its PTY to it.
fn resize_canvas(
    manager: Arc<TermManager>,
    session: &TermSession,
    cell_w: f32,
) -> impl IntoElement {
    let id = session.id;
    let last = session.last_size.clone();
    let origin = session.origin.clone();
    canvas(
        move |_, _, _| {},
        move |bounds: Bounds<Pixels>, _, _window, _| {
            // Record the grid origin in window px so the mouse-selection
            // listeners can map event positions to cells (the canvas fills the
            // pane, and the grid is painted from its top-left).
            let ox = f32::from(bounds.origin.x).to_bits() as u64;
            let oy = f32::from(bounds.origin.y).to_bits() as u64;
            origin.store((ox << 32) | oy, Ordering::Relaxed);
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            let cols = ((w / cell_w).floor() as u16).max(2);
            let rows = ((h / CELL_H).floor() as u16).max(2);
            let packed = ((cols as u32) << 16) | rows as u32;
            // Resize only when the derived geometry actually changed, so the
            // Damaged→snapshot→repaint loop this triggers can't run away.
            if last.swap(packed, Ordering::Relaxed) != packed {
                manager.resize(id, cols, rows);
            }
        },
    )
    .absolute()
    .size_full()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jade_term::CellFlags;

    fn cell(ch: char, fg: Color, bg: Color, inverse: bool) -> Cell {
        Cell {
            ch,
            fg,
            bg,
            flags: CellFlags {
                inverse,
                ..Default::default()
            },
        }
    }

    #[test]
    fn named_and_default_colors() {
        assert_eq!(resolve_color(Color::Named(1), TERM_DEFAULT_FG), 0xCF6B6B); // red
        assert_eq!(resolve_color(Color::Named(2), TERM_DEFAULT_FG), 0x56B389); // green
        assert_eq!(resolve_color(Color::Named(4), TERM_DEFAULT_FG), 0x8DB2FF); // blue
                                                                               // Default resolves to whatever theme default is supplied.
        assert_eq!(
            resolve_color(Color::Default, TERM_DEFAULT_FG),
            TERM_DEFAULT_FG
        );
        assert_eq!(resolve_color(Color::Default, 0x123456), 0x123456);
    }

    #[test]
    fn indexed_and_rgb_colors() {
        // Low indices alias the ANSI palette.
        assert_eq!(resolve_color(Color::Indexed(1), TERM_DEFAULT_FG), 0xCF6B6B);
        // Cube corner 16 = (0,0,0); 231 = (255,255,255).
        assert_eq!(resolve_color(Color::Indexed(16), TERM_DEFAULT_FG), 0x000000);
        assert_eq!(
            resolve_color(Color::Indexed(231), TERM_DEFAULT_FG),
            0xFFFFFF
        );
        // Greyscale ramp start.
        assert_eq!(
            resolve_color(Color::Indexed(232), TERM_DEFAULT_FG),
            0x080808
        );
        // Truecolor passes through.
        assert_eq!(resolve_color(Color::Rgb(0x12, 0x34, 0x56), 0), 0x123456);
    }

    #[test]
    fn inverse_swaps_fg_bg() {
        let c = cell('x', Color::Named(1), Color::Default, false);
        assert_eq!(
            cell_colors(&c, TERM_DEFAULT_FG, TERM_DEFAULT_BG),
            (0xCF6B6B, TERM_DEFAULT_BG)
        );
        let c = cell('x', Color::Named(1), Color::Default, true);
        assert_eq!(
            cell_colors(&c, TERM_DEFAULT_FG, TERM_DEFAULT_BG),
            (TERM_DEFAULT_BG, 0xCF6B6B)
        );
    }

    #[test]
    fn key_encoding_specials() {
        let m = KeyMods::default();
        assert_eq!(
            key_to_bytes("enter", Some("\n"), m, false),
            Some(vec![b'\r'])
        );
        assert_eq!(key_to_bytes("backspace", None, m, false), Some(vec![0x7f]));
        assert_eq!(key_to_bytes("tab", Some("\t"), m, false), Some(vec![b'\t']));
        assert_eq!(key_to_bytes("escape", None, m, false), Some(vec![0x1b]));
        assert_eq!(key_to_bytes("space", Some(" "), m, false), Some(vec![b' ']));
        assert_eq!(
            key_to_bytes("delete", None, m, false),
            Some(b"\x1b[3~".to_vec())
        );
        assert_eq!(
            key_to_bytes("pageup", None, m, false),
            Some(b"\x1b[5~".to_vec())
        );
        assert_eq!(
            key_to_bytes("pagedown", None, m, false),
            Some(b"\x1b[6~".to_vec())
        );
    }

    #[test]
    fn key_encoding_modified_specials() {
        let shift = KeyMods {
            shift: true,
            ..Default::default()
        };
        let alt = KeyMods {
            alt: true,
            ..Default::default()
        };
        let ctrl = KeyMods {
            control: true,
            ..Default::default()
        };
        // Shift+Tab is backtab (CSI Z) — Claude Code cycles its modes with it.
        assert_eq!(
            key_to_bytes("tab", None, shift, false),
            Some(b"\x1b[Z".to_vec())
        );
        // Option+Backspace deletes the previous word (ESC DEL).
        assert_eq!(
            key_to_bytes("backspace", None, alt, false),
            Some(vec![0x1b, 0x7f])
        );
        // Ctrl+Space is NUL (readline set-mark, tmux default prefix alt).
        assert_eq!(key_to_bytes("space", None, ctrl, false), Some(vec![0x00]));
        // Modified arrows use the xterm form, even under DECCKM.
        assert_eq!(
            key_to_bytes("up", None, shift, false),
            Some(b"\x1b[1;2A".to_vec())
        );
        assert_eq!(
            key_to_bytes("left", None, alt, true),
            Some(b"\x1b[1;3D".to_vec())
        );
        assert_eq!(
            key_to_bytes("right", None, ctrl, false),
            Some(b"\x1b[1;5C".to_vec())
        );
        let ctrl_shift = KeyMods {
            control: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            key_to_bytes("end", None, ctrl_shift, false),
            Some(b"\x1b[1;6F".to_vec())
        );
        // Modified forward-delete.
        assert_eq!(
            key_to_bytes("delete", None, shift, false),
            Some(b"\x1b[3;2~".to_vec())
        );
    }

    #[test]
    fn shift_or_alt_enter_is_newline() {
        // Ink/Claude Code treat ESC CR as "insert newline, don't submit".
        let shift = KeyMods {
            shift: true,
            ..Default::default()
        };
        let alt = KeyMods {
            alt: true,
            ..Default::default()
        };
        assert_eq!(
            key_to_bytes("enter", Some("\n"), shift, false),
            Some(b"\x1b\r".to_vec())
        );
        assert_eq!(
            key_to_bytes("enter", Some("\n"), alt, false),
            Some(b"\x1b\r".to_vec())
        );
    }

    #[test]
    fn key_encoding_arrows() {
        let m = KeyMods::default();
        assert_eq!(key_to_bytes("up", None, m, false), Some(b"\x1b[A".to_vec()));
        assert_eq!(
            key_to_bytes("down", None, m, false),
            Some(b"\x1b[B".to_vec())
        );
        assert_eq!(
            key_to_bytes("right", None, m, false),
            Some(b"\x1b[C".to_vec())
        );
        assert_eq!(
            key_to_bytes("left", None, m, false),
            Some(b"\x1b[D".to_vec())
        );
        // DECCKM (application cursor keys) switches to SS3.
        assert_eq!(key_to_bytes("up", None, m, true), Some(b"\x1bOA".to_vec()));
        assert_eq!(
            key_to_bytes("down", None, m, true),
            Some(b"\x1bOB".to_vec())
        );
        assert_eq!(
            key_to_bytes("home", None, m, true),
            Some(b"\x1bOH".to_vec())
        );
        assert_eq!(key_to_bytes("end", None, m, true), Some(b"\x1bOF".to_vec()));
    }

    #[test]
    fn key_encoding_ctrl_and_printable() {
        let ctrl = KeyMods {
            control: true,
            ..Default::default()
        };
        assert_eq!(key_to_bytes("c", Some("c"), ctrl, false), Some(vec![0x03])); // Ctrl+C
        assert_eq!(key_to_bytes("d", Some("d"), ctrl, false), Some(vec![0x04])); // Ctrl+D

        let m = KeyMods::default();
        assert_eq!(key_to_bytes("a", Some("a"), m, false), Some(b"a".to_vec()));
        assert_eq!(key_to_bytes("!", Some("!"), m, false), Some(b"!".to_vec())); // shifted char

        // cmd-chords are not shell input.
        let cmd = KeyMods {
            platform: true,
            ..Default::default()
        };
        assert_eq!(key_to_bytes("c", Some("c"), cmd, false), None);
    }

    #[test]
    fn paste_encoding() {
        // Plain paste: newlines become CR, like a terminal keyboard.
        assert_eq!(paste_bytes("ab\ncd\r\nef", false), b"ab\rcd\ref".to_vec());
        // Bracketed paste wraps and strips embedded ESC (marker forgery).
        assert_eq!(
            paste_bytes("hi\x1b[201~there\n!", true),
            b"\x1b[200~hi[201~there\r!\x1b[201~".to_vec()
        );
    }

    #[test]
    fn row_runs_group_adjacent() {
        let cells = vec![
            cell('a', Color::Named(1), Color::Default, false),
            cell('b', Color::Named(1), Color::Default, false),
            cell('c', Color::Named(2), Color::Default, false),
        ];
        let runs = row_runs(
            &cells,
            TERM_DEFAULT_FG,
            TERM_DEFAULT_BG,
            &ANSI_DARK,
            None,
            0,
            None,
        );
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].text, "ab");
        assert_eq!(runs[1].text, "c");
    }

    #[test]
    fn selection_splits_runs_with_washed_bg() {
        let cells = vec![
            cell('a', Color::Default, Color::Default, false),
            cell('b', Color::Default, Color::Default, false),
            cell('c', Color::Default, Color::Default, false),
        ];
        let tint = 0x56B389;
        let runs = row_runs(
            &cells,
            TERM_DEFAULT_FG,
            TERM_DEFAULT_BG,
            &ANSI_DARK,
            Some((1, 1)),
            tint,
            None,
        );
        // 'a' | selected 'b' | 'c' — the selected run's bg is the blend.
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].bg, TERM_DEFAULT_BG);
        assert_eq!(runs[1].bg, blend(TERM_DEFAULT_BG, tint, SEL_ALPHA));
        assert_ne!(runs[1].bg, TERM_DEFAULT_BG);
        assert_eq!(runs[2].bg, TERM_DEFAULT_BG);
    }

    fn text_row(s: &str, cols: usize) -> Vec<Cell> {
        let mut row: Vec<Cell> = s
            .chars()
            .map(|ch| cell(ch, Color::Default, Color::Default, false))
            .collect();
        row.resize(cols, cell(' ', Color::Default, Color::Default, false));
        row
    }

    fn snap_with(scrollback: &[&str], viewport: &[&str], cols: usize) -> GridSnapshot {
        GridSnapshot {
            cols,
            rows: viewport.len(),
            cursor: jade_term::Cursor {
                col: 0,
                line: 0,
                visible: false,
            },
            cells: viewport.iter().map(|s| text_row(s, cols)).collect(),
            scrollback: scrollback.iter().map(|s| text_row(s, cols)).collect(),
            app_cursor: false,
            bracketed_paste: false,
        }
    }

    #[test]
    fn selection_row_range() {
        // Backwards drag (head before anchor) normalizes.
        let sel = TermSelection {
            anchor: (2, 3),
            head: (0, 5),
        };
        assert_eq!(sel.row_range(0, 10), Some((5, 9))); // first row: head col → edge
        assert_eq!(sel.row_range(1, 10), Some((0, 9))); // interior: full width
        assert_eq!(sel.row_range(2, 10), Some((0, 3))); // last row: edge → anchor col
        assert_eq!(sel.row_range(3, 10), None); // outside
                                                // Single-row selection.
        let sel = TermSelection {
            anchor: (1, 4),
            head: (1, 2),
        };
        assert_eq!(sel.row_range(1, 10), Some((2, 4)));
    }

    #[test]
    fn selection_text_spans_scrollback_and_viewport() {
        let snap = snap_with(&["old line"], &["hello world", "second"], 12);
        // From scrollback col 4 through viewport row 0 col 4 (inclusive).
        let sel = TermSelection {
            anchor: (0, 4),
            head: (1, 4),
        };
        assert_eq!(selection_text(&snap, &sel), "line\nhello");
        // Trailing pad cells are trimmed on full-width interior rows.
        let sel = TermSelection {
            anchor: (0, 0),
            head: (2, 5),
        };
        assert_eq!(selection_text(&snap, &sel), "old line\nhello world\nsecond");
        // Backwards drag yields the same text.
        let rev = TermSelection {
            anchor: (2, 5),
            head: (0, 0),
        };
        assert_eq!(selection_text(&snap, &rev), "old line\nhello world\nsecond");
    }

    #[test]
    fn single_click_runs_plain_commands_and_double_click_runs_sensitive_ones() {
        assert!(click_runs(false, 1));
        assert!(!click_runs(false, 2));
        assert!(!click_runs(true, 1));
        assert!(click_runs(true, 2));
        assert!(!click_runs(true, 3));
    }

    #[test]
    fn hit_cell_maps_and_clamps() {
        // 8px cells, 20px rows, window starting at logical row 10, 24×80 grid.
        assert_eq!(hit_cell(0.0, 0.0, 8.0, 10, 24, 80), (10, 0));
        assert_eq!(hit_cell(17.0, 45.0, 8.0, 10, 24, 80), (12, 2));
        // Negative (above/left of the grid) clamps to the window start.
        assert_eq!(hit_cell(-5.0, -5.0, 8.0, 10, 24, 80), (10, 0));
        // Past the right/bottom edge clamps to the last cell.
        assert_eq!(hit_cell(10_000.0, 10_000.0, 8.0, 10, 24, 80), (33, 79));
    }

    #[test]
    fn light_ansi_mapping() {
        let light = ansi_palette(true);
        assert_eq!(light, &ANSI_LIGHT);
        // Named colors resolve through the light palette (darkened hues).
        assert_eq!(resolve_color_pal(Color::Named(1), 0, light), 0xB3403F); // red
        assert_eq!(resolve_color_pal(Color::Named(2), 0, light), 0x2E7D5B); // green
        assert_eq!(resolve_color_pal(Color::Named(4), 0, light), 0x2F5FD0); // blue
                                                                            // ANSI black (index 0) is the dark charcoal fg on light, not near-black bg.
        assert_eq!(resolve_color_pal(Color::Named(0), 0, light), 0x1F2328);
        // Indexed 0..=15 also route through the light palette.
        assert_eq!(resolve_color_pal(Color::Indexed(3), 0, light), 0x9A6700); // yellow
                                                                              // Dark palette still selected when not light.
        assert_eq!(ansi_palette(false), &ANSI_DARK);
        assert_eq!(resolve_color_pal(Color::Named(1), 0, &ANSI_DARK), 0xCF6B6B);
        // Default falls back to the supplied theme default regardless of palette.
        assert_eq!(resolve_color_pal(Color::Default, 0x123456, light), 0x123456);
    }

    #[test]
    fn tab_cycling_wraps_both_ways() {
        // One terminal (or none) has nowhere to go — ⌘⌥←→ must not move.
        assert_eq!(wrap_index(0, 0, 1), None);
        assert_eq!(wrap_index(0, 1, 1), None);
        assert_eq!(wrap_index(0, 1, -1), None);
        // Forward, then over the end and back to the first tab.
        assert_eq!(wrap_index(0, 3, 1), Some(1));
        assert_eq!(wrap_index(1, 3, 1), Some(2));
        assert_eq!(wrap_index(2, 3, 1), Some(0));
        // Backward, then off the front and around to the last tab.
        assert_eq!(wrap_index(2, 3, -1), Some(1));
        assert_eq!(wrap_index(0, 3, -1), Some(2));
    }

    #[test]
    fn colors_fill_the_lowest_free_slot_and_survive_a_close() {
        // Terminals opened in order take the palette in order.
        assert_eq!(next_color(&[], 5), 0);
        assert_eq!(next_color(&[0], 5), 1);
        assert_eq!(next_color(&[0, 1], 5), 2);
        // Closing the middle terminal frees its slot, and the terminals that
        // stay open keep the colors they had.
        assert_eq!(next_color(&[0, 2], 5), 1);
        // Past the palette the colors have to repeat.
        assert_eq!(next_color(&[0, 1, 2, 3, 4], 5), 0);
        assert_eq!(next_color(&[0, 1, 2, 3, 4, 0], 5), 1);
    }

    #[test]
    fn digit_shortcuts_count_from_one_and_nine_is_last() {
        assert_eq!(nth_index(1, 3), Some(0));
        assert_eq!(nth_index(3, 3), Some(2));
        // 9 is the last tab, not the ninth.
        assert_eq!(nth_index(9, 3), Some(2));
        assert_eq!(nth_index(9, 1), Some(0));
        // A tab that is not open leaves the strip alone.
        assert_eq!(nth_index(4, 3), None);
        assert_eq!(nth_index(1, 0), None);
        assert_eq!(nth_index(0, 3), None);
    }
}
