//! Terminal tabs and their split panes.
//!
//! Each tab of the TERMINAL panel is like one iTerm window: it holds one
//! shell, or many shells side by side and one above the other. [`TermTab`]
//! has the layout of one tab as a tree ([`Node`]). The shells themselves are
//! in [`JadeApp::terms`], one [`TermSession`] for each pane of each tab.
//!
//! One pane of the active tab has the keyboard. It is
//! [`JadeApp::active_term`], and the active tab is the tab that holds it.
//! Each tab remembers its own front pane, so a tab comes back as the user
//! left it.
//!
//! # Rules of the tree
//! - Each terminal is in one pane of one tab.
//! - A split has two or more parts, and no part of a split is a split along
//!   the same axis. So a divider moves space between its two neighbors only.
//! - The part sizes are shares. Only their ratio has a meaning.
//!
//! # Keys (the terminal has the keyboard)
//!
//! | Key | Function |
//! |---|---|
//! | ⌘D / ⌘⇧D | Split the pane: right / down |
//! | ⌘W / ⌘⌥W | Close the pane / the tab |
//! | ⌘⌥ arrow | Go to the pane on that side; ←/→ at the edge go to the next tab |
//! | ⌘[ / ⌘] | Go to the previous / next pane of the tab |
//! | ⌘⌃ arrow | Move the divider of the pane |
//! | ⌘⇧↩ | Zoom: show only the front pane of the tab, or all panes again |
//! | ⌘T | New tab |
//! | ⌘⇧[ / ⌘⇧], ⌘1…⌘9 | Go to a tab |

use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use gpui::{
    canvas, div, prelude::*, px, AnyElement, Axis, Bounds, Context, CursorStyle, MouseButton,
    MouseDownEvent, Pixels, Point,
};
use jade_term::TermId;
use serde::{Deserialize, Serialize};

use crate::app::{JadeApp, ToastKind};
use crate::panels::terminal_panel::{self, KeyMods, TermSession, CELL_H, CELL_W};
use crate::panes::drag_shares;

/// The narrowest and the lowest a pane can go in px. A divider stops there,
/// and a split that makes smaller panes does not start.
const MIN_W: f32 = 120.0;
const MIN_H: f32 = 3.0 * CELL_H;

/// Thickness of the strip between two panes. A hairline is in its middle.
const DIVIDER: f32 = 6.0;

/// How far one ⌘⌃ arrow key moves a divider, in px.
const NUDGE: f32 = CELL_H;

fn min_px(axis: Axis) -> f32 {
    match axis {
        Axis::Horizontal => MIN_W,
        Axis::Vertical => MIN_H,
    }
}

/// A side of a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Up,
    Down,
}

impl Side {
    pub(crate) fn from_key(key: &str) -> Option<Self> {
        Some(match key {
            "left" => Side::Left,
            "right" => Side::Right,
            "up" => Side::Up,
            "down" => Side::Down,
            _ => return None,
        })
    }

    fn axis(self) -> Axis {
        match self {
            Side::Left | Side::Right => Axis::Horizontal,
            Side::Up | Side::Down => Axis::Vertical,
        }
    }

    /// +1 for right and down, -1 for left and up.
    fn sign(self) -> i32 {
        match self {
            Side::Right | Side::Down => 1,
            Side::Left | Side::Up => -1,
        }
    }
}

/// The place of a pane in its tab. The tab is the unit square.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    x: (f32, f32),
    y: (f32, f32),
}

impl Area {
    const TAB: Area = Area {
        x: (0.0, 1.0),
        y: (0.0, 1.0),
    };

    fn span(&self, axis: Axis) -> (f32, f32) {
        match axis {
            Axis::Horizontal => self.x,
            Axis::Vertical => self.y,
        }
    }

    fn with_span(mut self, axis: Axis, span: (f32, f32)) -> Self {
        match axis {
            Axis::Horizontal => self.x = span,
            Axis::Vertical => self.y = span,
        }
        self
    }
}

/// The layout of a tab: one pane, or a split.
#[derive(Debug)]
pub enum Node {
    Pane(TermId),
    Split(Split),
}

/// Parts in a row (horizontal axis) or in a column (vertical axis).
#[derive(Debug)]
pub struct Split {
    axis: Axis,
    parts: Vec<Part>,
    /// The px that the parts fill along the axis (f32 bits). A canvas writes
    /// it on each paint, and a divider needs it to change px into a share.
    len: Arc<AtomicU32>,
}

#[derive(Debug)]
struct Part {
    node: Node,
    share: f32,
}

impl Node {
    /// The terminals of the panes, in reading order.
    pub fn panes(&self) -> Vec<TermId> {
        self.areas().into_iter().map(|(id, _)| id).collect()
    }

    pub(crate) fn contains(&self, id: TermId) -> bool {
        match self {
            Node::Pane(p) => *p == id,
            Node::Split(s) => s.parts.iter().any(|part| part.node.contains(id)),
        }
    }

    fn first(&self) -> TermId {
        match self {
            Node::Pane(id) => *id,
            Node::Split(s) => s.parts[0].node.first(),
        }
    }

    /// Give half of the pane `at` to a new pane `new`, to its right or below
    /// it. False when `at` is not here.
    pub(crate) fn split(&mut self, at: TermId, axis: Axis, new: TermId) -> bool {
        match self {
            Node::Pane(id) if *id == at => {
                *self = Node::Split(Split {
                    axis,
                    parts: [at, new]
                        .map(|id| Part {
                            node: Node::Pane(id),
                            share: 1.0,
                        })
                        .into(),
                    len: Arc::default(),
                });
                true
            }
            Node::Pane(_) => false,
            Node::Split(s) => {
                let here = s
                    .parts
                    .iter()
                    .position(|p| matches!(p.node, Node::Pane(id) if id == at));
                match here {
                    Some(i) if s.axis == axis => {
                        let share = s.parts[i].share / 2.0;
                        s.parts[i].share = share;
                        s.parts.insert(
                            i + 1,
                            Part {
                                node: Node::Pane(new),
                                share,
                            },
                        );
                        true
                    }
                    _ => s.parts.iter_mut().any(|p| p.node.split(at, axis, new)),
                }
            }
        }
    }

    /// Take the pane `id` out of a split. The part before it gets its space
    /// (the part after it, for the first part). Returns a pane of that part,
    /// or `None` when `id` is not in a split here.
    pub(crate) fn remove(&mut self, id: TermId) -> Option<TermId> {
        let Node::Split(s) = self else {
            return None;
        };
        let here = s
            .parts
            .iter()
            .position(|p| matches!(p.node, Node::Pane(p) if p == id));
        let heir = match here {
            Some(i) => {
                let gone = s.parts.remove(i);
                let to = &mut s.parts[i.saturating_sub(1)];
                to.share += gone.share;
                to.node.first()
            }
            None => s.parts.iter_mut().find_map(|p| p.node.remove(id))?,
        };
        s.join_parts();
        if s.parts.len() == 1 {
            *self = s.parts.remove(0).node;
        }
        Some(heir)
    }

    /// The place of each pane, in reading order.
    fn areas(&self) -> Vec<(TermId, Area)> {
        fn walk(node: &Node, area: Area, out: &mut Vec<(TermId, Area)>) {
            let s = match node {
                Node::Pane(id) => return out.push((*id, area)),
                Node::Split(s) => s,
            };
            let (start, end) = area.span(s.axis);
            let unit = (end - start) / s.total();
            let mut at = start;
            for part in &s.parts {
                let next = at + part.share * unit;
                walk(&part.node, area.with_span(s.axis, (at, next)), out);
                at = next;
            }
        }
        let mut out = Vec::new();
        walk(self, Area::TAB, &mut out);
        out
    }

    /// The pane that touches `side` of the pane `id`. When many panes touch
    /// that side, the one with the longest common edge, then the first one.
    pub(crate) fn neighbor(&self, id: TermId, side: Side) -> Option<TermId> {
        /// Below a pixel for each window.
        const EPS: f32 = 1e-4;
        let areas = self.areas();
        let here = areas.iter().find(|(p, _)| *p == id)?.1;
        let (start, end) = here.span(side.axis());
        let cross = side.axis().invert();
        let (c0, c1) = here.span(cross);
        let mut best = None;
        let mut longest = EPS;
        for (p, area) in &areas {
            let (s, e) = area.span(side.axis());
            let touches = if side.sign() > 0 {
                (s - end).abs() < EPS
            } else {
                (e - start).abs() < EPS
            };
            let (a0, a1) = area.span(cross);
            let common = a1.min(c1) - a0.max(c0);
            if touches && common > longest + EPS {
                best = Some(*p);
                longest = common;
            }
        }
        best
    }

    /// The split at `path`: the part number to follow at each level.
    fn split_at_mut(&mut self, path: &[usize]) -> Option<&mut Split> {
        let Node::Split(s) = self else {
            return None;
        };
        match path.split_first() {
            None => Some(s),
            Some((i, rest)) => s.parts.get_mut(*i)?.node.split_at_mut(rest),
        }
    }

    /// Move the divider at the right or bottom edge of the pane `id` one step
    /// to `side`. For the last pane of its split, the divider is at the left
    /// or top edge. False when the pane has no divider on that axis.
    pub(crate) fn nudge(&mut self, id: TermId, side: Side) -> bool {
        let Node::Split(s) = self else {
            return false;
        };
        let Some(i) = s.parts.iter().position(|p| p.node.contains(id)) else {
            return false;
        };
        // The nearest divider is in the deepest split.
        if s.parts[i].node.nudge(id, side) {
            return true;
        }
        if s.axis != side.axis() {
            return false;
        }
        let left = i.min(s.parts.len() - 2);
        s.drag(left, side.sign() as f32 * NUDGE, s.shares(left));
        true
    }
}

impl Split {
    fn total(&self) -> f32 {
        self.parts.iter().map(|p| p.share).sum()
    }

    /// The shares of part `left` and of the part after it.
    fn shares(&self, left: usize) -> (f32, f32) {
        (self.parts[left].share, self.parts[left + 1].share)
    }

    /// Put the divider after part `left` at `d_px` from the place where the
    /// two shares were `from`.
    fn drag(&mut self, left: usize, d_px: f32, from: (f32, f32)) {
        let len = f32::from_bits(self.len.load(Ordering::Relaxed));
        let total = self.total();
        if left + 1 >= self.parts.len() {
            return;
        }
        if let Some((a, b)) = drag_shares(d_px, from.0, from.1, total, len, min_px(self.axis)) {
            self.parts[left].share = a;
            self.parts[left + 1].share = b;
        }
    }

    /// Put the parts of each split along the same axis in its place.
    fn join_parts(&mut self) {
        for part in std::mem::take(&mut self.parts) {
            match part.node {
                Node::Split(s) if s.axis == self.axis => {
                    let unit = part.share / s.total();
                    self.parts.extend(s.parts.into_iter().map(|p| Part {
                        node: p.node,
                        share: p.share * unit,
                    }));
                }
                _ => self.parts.push(part),
            }
        }
    }
}

/// A layout in a file. A pane is the index of its settings in the saved list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SavedNode {
    Pane(usize),
    Split {
        /// Side by side, or one above the other.
        row: bool,
        parts: Vec<(f32, SavedNode)>,
    },
}

impl Node {
    /// This layout for a file. `index` gives the number of a pane.
    pub(crate) fn save(&self, index: &dyn Fn(TermId) -> usize) -> SavedNode {
        match self {
            Node::Pane(id) => SavedNode::Pane(index(*id)),
            Node::Split(s) => SavedNode::Split {
                row: s.axis == Axis::Horizontal,
                parts: s
                    .parts
                    .iter()
                    .map(|p| (p.share, p.node.save(index)))
                    .collect(),
            },
        }
    }

    /// A layout from a file, or `None` when it breaks a rule of the tree. The
    /// caller compares [`Node::panes`] with the panes that it has.
    pub(crate) fn load(saved: &SavedNode, id: &dyn Fn(usize) -> TermId) -> Option<Node> {
        let (row, parts) = match saved {
            SavedNode::Pane(i) => return Some(Node::Pane(id(*i))),
            SavedNode::Split { row, parts } => (*row, parts),
        };
        let valid = |share: f32| share.is_finite() && share > 0.0;
        if parts.len() < 2 || !parts.iter().all(|(share, _)| valid(*share)) {
            return None;
        }
        let parts = parts
            .iter()
            .map(|(share, node)| {
                Some(Part {
                    node: Node::load(node, id)?,
                    share: *share,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let axis = if row { Axis::Horizontal } else { Axis::Vertical };
        let mut split = Split {
            axis,
            parts,
            len: Arc::default(),
        };
        split.join_parts();
        Some(Node::Split(split))
    }

    /// The pane with the most space in a view of `w` × `h` px, and the axis
    /// along which a split leaves the better halves.
    pub(crate) fn largest(&self, w: f32, h: f32) -> (TermId, Axis) {
        let size = |a: &Area| ((a.x.1 - a.x.0) * w, (a.y.1 - a.y.0) * h);
        let areas = self.areas();
        // The first one of equal panes: the reading order stays.
        let (id, area) = areas
            .iter()
            .rev()
            .max_by(|(_, a), (_, b)| {
                let (a, b) = (size(a), size(b));
                (a.0 * a.1).total_cmp(&(b.0 * b.1))
            })
            .expect("a layout has a pane");
        let (w, h) = size(area);
        let axis = if w >= h { Axis::Horizontal } else { Axis::Vertical };
        (*id, axis)
    }
}

/// One tab of the terminal bar.
pub struct TermTab {
    /// The slot of the tab in the theme's `series` palette, which colors its
    /// segment of the header bar. Assigned by [`terminal_panel::next_color`]
    /// and never changes, so a tab keeps its color when its neighbors close.
    pub color: usize,
    root: Node,
    /// The pane that has the keyboard while the tab is on screen.
    pub front: TermId,
    /// Only the front pane is on screen, at the full size of the tab.
    pub zoomed: bool,
}

impl TermTab {
    fn new(id: TermId, color: usize) -> Self {
        TermTab {
            color,
            root: Node::Pane(id),
            front: id,
            zoomed: false,
        }
    }

    /// The terminals of the tab, in reading order.
    pub fn panes(&self) -> Vec<TermId> {
        self.root.panes()
    }

    pub fn contains(&self, id: TermId) -> bool {
        self.root.contains(id)
    }

    pub fn is_split(&self) -> bool {
        matches!(self.root, Node::Split(_))
    }

    /// The terminals on screen while the tab is active.
    fn shown(&self) -> Vec<TermId> {
        if self.zoomed {
            vec![self.front]
        } else {
            self.panes()
        }
    }
}

/// A divider that the user holds.
pub struct TermDividerDrag {
    /// The split in the active tab, see [`Node::split_at_mut`].
    path: Vec<usize>,
    /// The part before the divider.
    left: usize,
    /// The pointer and the two shares at the start of the drag.
    start: Point<Pixels>,
    shares: (f32, f32),
}

impl JadeApp {
    /// The index of the tab that holds terminal `id`.
    fn term_tab_of(&self, id: TermId) -> Option<usize> {
        self.term_tabs.iter().position(|t| t.contains(id))
    }

    /// The index of the tab on screen.
    pub fn active_term_tab(&self) -> Option<usize> {
        self.term_tab_of(self.active_term()?.id)
    }

    /// The terminals that the panel shows now: the panes of the active tab.
    fn terms_on_screen(&self) -> Vec<TermId> {
        self.active_term_tab()
            .map(|i| self.term_tabs[i].shown())
            .unwrap_or_default()
    }

    /// True when terminal `id` is a pane that the panel shows.
    pub fn term_on_screen(&self, id: TermId) -> bool {
        self.active_term_tab().is_some_and(|i| {
            let tab = &self.term_tabs[i];
            if tab.zoomed {
                tab.front == id
            } else {
                tab.contains(id)
            }
        })
    }

    /// The session of terminal `id`.
    pub fn term_session_mut(&mut self, id: TermId) -> Option<&mut TermSession> {
        self.terms.iter_mut().find(|s| s.id == id)
    }

    /// Run `change`, which can put other terminals on screen. Each terminal
    /// that was not on screen before gets a new snapshot: `on_term_event`
    /// takes none for a terminal in the background.
    fn change_term_layout(&mut self, change: impl FnOnce(&mut Self)) {
        // The path of a held divider can point to another split afterwards.
        self.term_divider = None;
        let before = self.terms_on_screen();
        change(self);
        for id in self.terms_on_screen() {
            if before.contains(&id) {
                continue;
            }
            let snapshot = self.term.snapshot(id);
            if let Some(session) = self.term_session_mut(id) {
                session.activity = false;
                session.sel_dragging = false;
                if snapshot.is_some() {
                    session.snapshot = snapshot;
                }
            }
        }
    }

    /// Give the keyboard to terminal `id` of `terms`.
    fn set_front_term(&mut self, id: TermId) {
        if let Some(session) = self.active_term_mut() {
            if session.id != id {
                session.hover = None;
                session.sel_dragging = false;
            }
        }
        if let Some(i) = self.terms.iter().position(|s| s.id == id) {
            self.term_index = i;
        }
        if let Some(tab) = self.term_tab_of(id) {
            self.term_tabs[tab].front = id;
        }
    }

    /// Open a new tab with `session` as its one pane, and show it.
    pub fn add_term_tab(&mut self, session: TermSession) {
        self.change_term_layout(|app| {
            let id = session.id;
            let used: Vec<usize> = app.term_tabs.iter().map(|t| t.color).collect();
            let color = terminal_panel::next_color(&used, app.theme.series.len());
            app.terms.push(session);
            app.term_tabs.push(TermTab::new(id, color));
            app.set_front_term(id);
        });
    }

    /// Give the keyboard to terminal `id`, and show its tab. Ignores an id
    /// that is no longer open.
    pub fn select_terminal(&mut self, id: TermId) {
        if self.terms.iter().any(|s| s.id == id) {
            self.change_term_layout(|app| app.set_front_term(id));
        }
    }

    /// Show the tab at `index` with the pane that had the keyboard last.
    fn select_term_tab(&mut self, index: usize) {
        if let Some(front) = self.term_tabs.get(index).map(|t| t.front) {
            self.select_terminal(front);
        }
    }

    /// ⌘1…⌘9: show the `nth` tab, counting from 1. As on macOS, 9 means the
    /// last tab however many are open.
    pub fn select_terminal_at(&mut self, nth: usize) {
        if let Some(i) = terminal_panel::nth_index(nth, self.term_tabs.len()) {
            self.select_term_tab(i);
        }
    }

    /// Move `delta` tabs along the bar, wrapping at both ends.
    pub fn cycle_terminal(&mut self, delta: i32) {
        let Some(at) = self.active_term_tab() else {
            return;
        };
        if let Some(i) = terminal_panel::wrap_index(at, self.term_tabs.len(), delta) {
            self.select_term_tab(i);
        }
    }

    /// Move the keyboard `delta` panes along the active tab, in reading
    /// order, wrapping at both ends.
    pub fn cycle_term_pane(&mut self, delta: i32) {
        let (Some(tab), Some(id)) = (self.active_term_tab(), self.active_term().map(|s| s.id))
        else {
            return;
        };
        let panes = self.term_tabs[tab].panes();
        let at = panes.iter().position(|p| *p == id).unwrap_or(0);
        if let Some(i) = terminal_panel::wrap_index(at, panes.len(), delta) {
            self.select_terminal(panes[i]);
        }
    }

    /// Move the keyboard to the pane on `side`. With no pane there, left and
    /// right go to the previous and the next tab.
    pub fn focus_term_side(&mut self, side: Side) {
        let (Some(tab), Some(id)) = (self.active_term_tab(), self.active_term().map(|s| s.id))
        else {
            return;
        };
        match self.term_tabs[tab].root.neighbor(id, side) {
            Some(next) => self.select_terminal(next),
            None if side.axis() == Axis::Horizontal => self.cycle_terminal(side.sign()),
            None => {}
        }
    }

    /// Split the front pane and start a shell in the new half: to the right
    /// (horizontal axis) or below (vertical axis). The shell starts in the
    /// directory where the process of the front pane is now.
    pub fn split_terminal(&mut self, axis: Axis) {
        let (Some(tab), Some(session)) = (self.active_term_tab(), self.active_term()) else {
            return;
        };
        let at = session.id;
        if !can_split(&self.term_tabs[tab], session, axis) {
            self.push_toast(
                ToastKind::Error,
                "This terminal pane is too small to split.",
            );
            return;
        }
        let cwd = self
            .term
            .cwd(at)
            .filter(|dir| dir.is_dir())
            .unwrap_or_else(|| self.terminal_cwd());
        self.term_failed = false;
        if let Some(session) = self.start_shell(&cwd) {
            self.add_term_pane(at, axis, session);
        }
    }

    /// Put `session` in a new pane next to terminal `at`, and give it the
    /// keyboard.
    pub(crate) fn add_term_pane(&mut self, at: TermId, axis: Axis, session: TermSession) {
        let Some(tab) = self.term_tab_of(at) else {
            return;
        };
        self.change_term_layout(|app| {
            let id = session.id;
            app.terms.push(session);
            app.term_tabs[tab].root.split(at, axis, id);
            app.term_tabs[tab].zoomed = false;
            app.set_front_term(id);
        });
    }

    /// Show only the front pane of the active tab, or show all its panes
    /// again. A tab with one pane does not change.
    pub fn toggle_term_zoom(&mut self) {
        let Some(tab) = self.active_term_tab() else {
            return;
        };
        if self.term_tabs[tab].is_split() {
            self.change_term_layout(|app| app.term_tabs[tab].zoomed ^= true);
        }
    }

    /// Start `$SHELL` in `cwd`. Without a PTY, the OUTPUT view gets a line
    /// and the result is `None` (§5.2).
    pub(crate) fn start_shell(&mut self, cwd: &Path) -> Option<TermSession> {
        match self.term.create(cwd) {
            Ok(id) => {
                let title = cwd
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    // A root directory has no base name.
                    .unwrap_or_else(|| cwd.display().to_string());
                Some(TermSession::new(id, title))
            }
            Err(e) => {
                self.term_failed = true;
                self.status_line(&format!("[jade] terminal unavailable: {e}"));
                None
            }
        }
    }

    /// Take terminal `id` out of its tab. Its neighbor in the tab gets the
    /// space, and the last pane takes the tab with it. When `id` had the
    /// keyboard, the neighbor gets it, or else the tab that takes the place
    /// of the closed one. The caller stops the process.
    pub(crate) fn remove_term_session(&mut self, id: TermId) {
        let (Some(i), Some(t)) = (
            self.terms.iter().position(|s| s.id == id),
            self.term_tab_of(id),
        ) else {
            return;
        };
        let active = self.active_term().map(|s| s.id);
        self.change_term_layout(|app| {
            app.terms.remove(i);
            let tab = &mut app.term_tabs[t];
            match tab.root.remove(id) {
                Some(heir) => {
                    if tab.front == id {
                        tab.front = heir;
                        tab.zoomed = false;
                    }
                    tab.zoomed &= tab.is_split();
                }
                None => {
                    app.term_tabs.remove(t);
                }
            }
            app.term_index = 0;
            let next = if active == Some(id) {
                let last = app.term_tabs.len().saturating_sub(1);
                app.term_tabs.get(t.min(last)).map(|tab| tab.front)
            } else {
                active
            };
            if let Some(next) = next {
                app.set_front_term(next);
            }
        });
    }

    /// Close one pane (⌘W, or its button in the header) and stop its shell.
    /// The last pane of the last tab hides the bottom strip. The next show of
    /// the TERMINAL view starts a new shell.
    pub fn action_close_terminal(&mut self, id: TermId, cx: &mut Context<Self>) {
        if !self.terms.iter().any(|s| s.id == id) {
            return;
        }
        self.remove_term_session(id);
        self.term.destroy(id);
        if self.terms.is_empty() && self.output_visible && !self.bottom_closing {
            self.action_toggle_output(cx);
        }
    }

    /// Close the tab that holds terminal `id`, with all its panes (⌘⌥W, or a
    /// middle click on its segment of the bar).
    pub fn action_close_term_tab(&mut self, id: TermId, cx: &mut Context<Self>) {
        let Some(tab) = self.term_tab_of(id) else {
            return;
        };
        for id in self.term_tabs[tab].panes() {
            self.action_close_terminal(id, cx);
        }
    }

    fn layout_root_mut(&mut self, layout: Layout) -> Option<&mut Node> {
        match layout {
            Layout::Terminal => {
                let tab = self.active_term_tab()?;
                Some(&mut self.term_tabs[tab].root)
            }
            Layout::Instances => self.instances.root.as_mut(),
        }
    }

    fn held_divider(&self, layout: Layout) -> Option<&TermDividerDrag> {
        match layout {
            Layout::Terminal => self.term_divider.as_ref(),
            Layout::Instances => self.instances.divider.as_ref(),
        }
    }

    pub(crate) fn held_divider_mut(&mut self, layout: Layout) -> &mut Option<TermDividerDrag> {
        match layout {
            Layout::Terminal => &mut self.term_divider,
            Layout::Instances => &mut self.instances.divider,
        }
    }

    /// Follow the pointer with the held divider. False when none is held.
    pub(crate) fn drag_divider(&mut self, layout: Layout, to: Point<Pixels>) -> bool {
        let Some(drag) = self.held_divider_mut(layout).take() else {
            return false;
        };
        let Some(root) = self.layout_root_mut(layout) else {
            return false;
        };
        if let Some(split) = root.split_at_mut(&drag.path) {
            let d = match split.axis {
                Axis::Horizontal => to.x - drag.start.x,
                Axis::Vertical => to.y - drag.start.y,
            };
            split.drag(drag.left, f32::from(d), drag.shares);
        }
        *self.held_divider_mut(layout) = Some(drag);
        true
    }

    /// Run the tab and pane shortcuts (see the table at the top of this
    /// file). False when the key is not one of them. `key_to_bytes` drops
    /// each ⌘ key, so no shortcut takes a key from the shell.
    pub(crate) fn terminal_chord(
        &mut self,
        key: &str,
        mods: KeyMods,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(id) = self.active_term().map(|s| s.id) else {
            return false;
        };
        if !mods.platform {
            return false;
        }
        let side = Side::from_key(key);
        match (key, mods.control, mods.alt, mods.shift) {
            ("t", false, _, _) => self.action_new_terminal(),
            ("w", false, false, _) => self.action_close_terminal(id, cx),
            ("w", false, true, _) => self.action_close_term_tab(id, cx),
            ("d", false, false, false) => self.split_terminal(Axis::Horizontal),
            ("d", false, false, true) => self.split_terminal(Axis::Vertical),
            ("enter", false, false, true) => self.toggle_term_zoom(),
            ("[", false, false, false) => self.cycle_term_pane(-1),
            ("]", false, false, false) => self.cycle_term_pane(1),
            // macOS gives ⌘⇧[ as `{` with no shift.
            ("{", false, false, _) | ("[", false, false, true) => self.cycle_terminal(-1),
            ("}", false, false, _) | ("]", false, false, true) => self.cycle_terminal(1),
            ("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9", false, false, _) => {
                self.select_terminal_at(key.parse().unwrap_or(1))
            }
            (_, false, true, _) if side.is_some() => {
                if let Some(side) = side {
                    self.focus_term_side(side);
                }
            }
            (_, true, false, _) if side.is_some() => {
                if let (Some(side), Some(tab)) = (side, self.active_term_tab()) {
                    self.term_tabs[tab].root.nudge(id, side);
                }
            }
            _ => return false,
        }
        true
    }
}

/// True when each half of the pane of `session` keeps the smallest size. A
/// pane that was never on screen has no size, and it can split.
fn can_split(tab: &TermTab, session: &TermSession, axis: Axis) -> bool {
    let (cols, rows) = session.fitted();
    if cols == 0 {
        return true;
    }
    let px = match axis {
        Axis::Horizontal => cols as f32 * CELL_W,
        Axis::Vertical => rows as f32 * CELL_H,
    };
    // A zoomed pane goes back to its part of the tab first.
    let part = if tab.zoomed {
        let areas = tab.root.areas();
        let area = areas.iter().find(|(id, _)| *id == session.id);
        area.map_or(1.0, |(_, a)| a.span(axis).1 - a.span(axis).0)
    } else {
        1.0
    };
    px * part / 2.0 >= min_px(axis)
}

/// The view that a pane layout belongs to. The bottom panel and the Instances
/// window draw their panes with the same code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    /// The active tab of the TERMINAL panel.
    Terminal,
    /// The Instances window (`crate::instances`).
    Instances,
}

impl Layout {
    /// The first part of the element ids of its dividers.
    fn divider_name(self) -> &'static str {
        match self {
            Layout::Terminal => "term-divider",
            Layout::Instances => "inst-divider",
        }
    }
}

/// Draws the pane with the given id.
pub(crate) type PaneView<'a> =
    &'a mut dyn FnMut(&JadeApp, TermId, &mut Context<JadeApp>) -> AnyElement;

/// The panes of the active tab. `cell_w` is the width of a terminal cell.
pub fn render(app: &JadeApp, cell_w: f32, cx: &mut Context<JadeApp>) -> Option<AnyElement> {
    let tab = &app.term_tabs[app.active_term_tab()?];
    let mut pane = |app: &JadeApp, id: TermId, cx: &mut Context<JadeApp>| {
        terminal_panel::pane(app, id, cell_w, cx)
    };
    Some(if tab.zoomed {
        pane(app, tab.front, cx)
    } else {
        layout_view(app, Layout::Terminal, &tab.root, &mut pane, cx)
    })
}

/// All panes of `root`, with a divider between each two of them.
pub(crate) fn layout_view(
    app: &JadeApp,
    layout: Layout,
    root: &Node,
    pane: PaneView,
    cx: &mut Context<JadeApp>,
) -> AnyElement {
    node_view(app, layout, root, &mut Vec::new(), pane, cx)
}

fn node_view(
    app: &JadeApp,
    layout: Layout,
    node: &Node,
    path: &mut Vec<usize>,
    pane: PaneView,
    cx: &mut Context<JadeApp>,
) -> AnyElement {
    let split = match node {
        Node::Pane(id) => return pane(app, *id, cx),
        Node::Split(split) => split,
    };
    let row = split.axis == Axis::Horizontal;
    let len = split.len.clone();
    let dividers = DIVIDER * (split.parts.len() - 1) as f32;
    let measure = canvas(
        |_, _, _| {},
        move |b: Bounds<Pixels>, _, _, _| {
            let px = f32::from(if row { b.size.width } else { b.size.height });
            len.store((px - dividers).max(0.0).to_bits(), Ordering::Relaxed);
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full();
    let mut el = div()
        .relative()
        .flex()
        .size_full()
        .map(|el| if row { el.flex_row() } else { el.flex_col() })
        .child(measure);
    for (i, part) in split.parts.iter().enumerate() {
        if i > 0 {
            el = el.child(divider(app, layout, split, path, i - 1, cx));
        }
        path.push(i);
        let child = node_view(app, layout, &part.node, path, pane, cx);
        path.pop();
        el = el.child(
            div()
                .flex_basis(px(0.))
                .flex_grow(part.share)
                .flex_shrink(1.)
                .min_w(px(0.))
                .min_h(px(0.))
                .map(|el| if row { el.h_full() } else { el.w_full() })
                .child(child),
        );
    }
    el.into_any_element()
}

/// The strip between part `left` of the split at `path` and the part after
/// it. A drag moves space between the two. A double click gives each part of
/// the split the same size, as in the editor panes.
fn divider(
    app: &JadeApp,
    layout: Layout,
    split: &Split,
    path: &[usize],
    left: usize,
    cx: &mut Context<JadeApp>,
) -> AnyElement {
    let t = &app.theme.kumo;
    let tint = t.tint;
    let row = split.axis == Axis::Horizontal;
    let held = app
        .held_divider(layout)
        .is_some_and(|d| d.path == path && d.left == left);
    let name = path
        .iter()
        .chain([&left])
        .fold(layout.divider_name().to_string(), |s, i| format!("{s}-{i}"));
    let selector = name.clone();
    let path = path.to_vec();
    let shares = split.shares(left);
    div()
        .id(gpui::SharedString::from(name))
        .debug_selector(move || selector)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .map(|el| {
            if row {
                el.w(px(DIVIDER))
                    .h_full()
                    .cursor(CursorStyle::ResizeLeftRight)
            } else {
                el.h(px(DIVIDER)).w_full().cursor(CursorStyle::ResizeUpDown)
            }
        })
        .hover(move |s| s.bg(tint))
        .when(held, |s| s.bg(tint))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app: &mut JadeApp, ev: &MouseDownEvent, _w, cx| {
                *app.held_divider_mut(layout) = None;
                if ev.click_count < 2 {
                    *app.held_divider_mut(layout) = Some(TermDividerDrag {
                        path: path.clone(),
                        left,
                        start: ev.position,
                        shares,
                    });
                } else if let Some(split) = app
                    .layout_root_mut(layout)
                    .and_then(|root| root.split_at_mut(&path))
                {
                    split.parts.iter_mut().for_each(|p| p.share = 1.0);
                }
                cx.notify();
            }),
        )
        .child(div().bg(t.hairline).map(|el| {
            if row {
                el.w(px(1.)).h_full()
            } else {
                el.h(px(1.)).w_full()
            }
        }))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use Axis::{Horizontal, Vertical};

    /// `1 | 2 | (3 / 4)`: three columns, and the last one has two rows.
    fn tree() -> Node {
        let mut root = Node::Pane(1);
        assert!(root.split(1, Horizontal, 2));
        assert!(root.split(2, Horizontal, 3));
        assert!(root.split(3, Vertical, 4));
        root
    }

    /// The tree as text: `[a b]` is a row, `{a b}` is a column, and each part
    /// has its percentage of the split.
    fn text(node: &Node) -> String {
        let s = match node {
            Node::Pane(id) => return id.to_string(),
            Node::Split(s) => s,
        };
        assert!(s.parts.len() > 1, "a split has two or more parts");
        let parts: Vec<String> = s
            .parts
            .iter()
            .map(|p| {
                if let Node::Split(inner) = &p.node {
                    assert_ne!(inner.axis, s.axis, "no split along the same axis");
                }
                let percent = (100.0 * p.share / s.total()).round();
                format!("{}:{percent}", text(&p.node))
            })
            .collect();
        match s.axis {
            Horizontal => format!("[{}]", parts.join(" ")),
            Vertical => format!("{{{}}}", parts.join(" ")),
        }
    }

    /// Give each split `px` of space, as the paint does.
    fn measure(node: &Node, px: f32) {
        if let Node::Split(s) = node {
            s.len.store(px.to_bits(), Ordering::Relaxed);
            s.parts.iter().for_each(|p| measure(&p.node, px));
        }
    }

    #[test]
    fn a_split_takes_half_of_the_pane() {
        assert_eq!(text(&tree()), "[1:50 2:25 {3:50 4:50}:25]");
        assert_eq!(tree().panes(), [1, 2, 3, 4]);
        assert!(!tree().split(9, Horizontal, 5), "no such pane");
    }

    #[test]
    fn a_closed_pane_gives_its_space_to_its_neighbor() {
        // The part before it, and for the first part the part after it.
        let mut t = tree();
        assert_eq!(t.remove(2), Some(1));
        assert_eq!(text(&t), "[1:75 {3:50 4:50}:25]");
        let mut t = tree();
        assert_eq!(t.remove(1), Some(2));
        assert_eq!(text(&t), "[2:75 {3:50 4:50}:25]");
        // A split with one part left goes away.
        let mut t = tree();
        assert_eq!(t.remove(3), Some(4));
        assert_eq!(text(&t), "[1:50 2:25 4:25]");
        // The last pane is not in a split.
        for (id, heir) in [(1, 2), (2, 4), (4, 0)] {
            assert_eq!(t.remove(id), Some(heir).filter(|h| *h != 0));
        }
        assert_eq!(text(&t), "4");
    }

    #[test]
    fn a_split_joins_the_row_that_it_comes_back_to() {
        // 1 | (2 / (3 | 4)): without 2, the panes 3 and 4 are in the first row.
        let mut t = Node::Pane(1);
        t.split(1, Horizontal, 2);
        t.split(2, Vertical, 3);
        t.split(3, Horizontal, 4);
        assert_eq!(text(&t), "[1:50 {2:50 [3:50 4:50]:50}:50]");
        assert_eq!(t.remove(2), Some(3));
        assert_eq!(text(&t), "[1:50 3:25 4:25]");
    }

    #[test]
    fn the_neighbor_is_the_pane_that_touches_the_side() {
        let t = tree();
        assert_eq!(t.neighbor(1, Side::Right), Some(2));
        assert_eq!(t.neighbor(2, Side::Left), Some(1));
        assert_eq!(t.neighbor(2, Side::Right), Some(3), "the first of two");
        assert_eq!(t.neighbor(4, Side::Left), Some(2));
        assert_eq!(t.neighbor(3, Side::Down), Some(4));
        assert_eq!(t.neighbor(4, Side::Up), Some(3));
        for (id, side) in [
            (1, Side::Left),
            (1, Side::Up),
            (3, Side::Right),
            (3, Side::Up),
            (4, Side::Down),
        ] {
            assert_eq!(t.neighbor(id, side), None, "{id} {side:?}");
        }
        // The longest common edge wins.
        let mut t = tree();
        measure(&t, 1000.0);
        t.nudge(3, Side::Up);
        assert_eq!(t.neighbor(2, Side::Right), Some(4));
    }

    #[test]
    fn a_divider_moves_space_between_its_neighbors_only() {
        let mut t = tree();
        // Before the first paint there is no size, and nothing moves.
        t.nudge(1, Side::Right);
        assert_eq!(text(&t), "[1:50 2:25 {3:50 4:50}:25]");
        measure(&t, 1000.0);
        let root = t.split_at_mut(&[]).unwrap();
        root.drag(0, 100.0, root.shares(0));
        assert_eq!(text(&t), "[1:60 2:15 {3:50 4:50}:25]");
        // It stops at the smallest width: 12% of 1000 px.
        let root = t.split_at_mut(&[]).unwrap();
        root.drag(0, 900.0, root.shares(0));
        assert_eq!(text(&t), "[1:63 2:12 {3:50 4:50}:25]");
        let inner = t.split_at_mut(&[2]).unwrap();
        inner.drag(0, -250.0, inner.shares(0));
        assert_eq!(text(&t), "[1:63 2:12 {3:25 4:75}:25]");
        // A path or a divider that is not there does nothing.
        assert!(t.split_at_mut(&[0]).is_none());
        assert!(t.split_at_mut(&[7]).is_none());
        t.split_at_mut(&[]).unwrap().drag(2, 50.0, (1.0, 1.0));
        assert_eq!(text(&t), "[1:63 2:12 {3:25 4:75}:25]");
    }

    #[test]
    fn a_key_moves_the_nearest_divider_on_its_axis() {
        let mut t = tree();
        measure(&t, 1000.0);
        // Pane 4 is in the last column: its divider is on its left side.
        assert!(t.nudge(4, Side::Left));
        assert_eq!(text(&t), "[1:50 2:23 {3:50 4:50}:27]");
        assert!(t.nudge(1, Side::Right));
        assert_eq!(text(&t), "[1:52 2:21 {3:50 4:50}:27]");
        assert!(t.nudge(4, Side::Down));
        assert_eq!(text(&t), "[1:52 2:21 {3:52 4:48}:27]");
        assert!(!t.nudge(1, Side::Down), "no divider on that axis");
    }

    #[test]
    fn a_small_pane_does_not_split() {
        let tab = TermTab::new(1, 0);
        let session = |cols: u32, rows: u32| {
            let s = TermSession::new(1, "t".into());
            s.last_size.store((cols << 16) | rows, Ordering::Relaxed);
            s
        };
        assert!(can_split(&tab, &session(0, 0), Horizontal), "not painted");
        assert!(can_split(&tab, &session(34, 6), Horizontal));
        assert!(!can_split(&tab, &session(33, 6), Horizontal));
        assert!(can_split(&tab, &session(34, 6), Vertical));
        assert!(!can_split(&tab, &session(34, 5), Vertical));
        // A zoomed pane has the size of the tab, but it goes back to a half.
        let mut tab = TermTab::new(1, 0);
        tab.root.split(1, Vertical, 2);
        tab.zoomed = true;
        assert!(!can_split(&tab, &session(80, 11), Vertical));
        assert!(can_split(&tab, &session(80, 12), Vertical));
    }

    #[test]
    fn a_layout_comes_back_from_a_file() {
        let t = tree();
        let saved = t.save(&|id| id as usize - 1);
        let json = serde_json::to_string(&saved).unwrap();
        let back: SavedNode = serde_json::from_str(&json).unwrap();
        assert_eq!(back, saved);
        let loaded = Node::load(&back, &|i| i as TermId + 1).unwrap();
        assert_eq!(text(&loaded), text(&t));
        // A bad file gives no layout.
        for json in [
            r#"{"row":true,"parts":[[1.0,0]]}"#,
            r#"{"row":true,"parts":[[0.0,0],[1.0,1]]}"#,
            r#"{"row":true,"parts":[]}"#,
        ] {
            let bad: SavedNode = serde_json::from_str(json).unwrap();
            assert!(Node::load(&bad, &|i| i as TermId).is_none(), "{json}");
        }
    }

    #[test]
    fn new_panes_fill_the_largest_place() {
        // A wide window: two columns, then a 2 × 2 grid.
        let mut t = Node::Pane(1);
        for new in 2..=4 {
            let (at, axis) = t.largest(1200.0, 800.0);
            t.split(at, axis, new);
        }
        assert_eq!(text(&t), "[{1:50 3:50}:50 {2:50 4:50}:50]");
    }
}
