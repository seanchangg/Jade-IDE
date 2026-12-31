//! Version history: the versions of the active file from git, shown the way
//! a document editor shows them.
//!
//! ⌘⇧H, or the clock button in the action bar, puts this view in place of
//! the editor body. The single-pane mount and the split-pane body both
//! route here. The view has four parts:
//!
//! - The header names the picked version and holds the two lenses: "In
//!   this version" shows what the version changed, and "Since this
//!   version" shows what changed from it to the text in the editor.
//! - The timeline is one line for the whole life of the file. Each version
//!   is a tick: its height above the line is the count of added lines, and
//!   its height below is the count of removed lines. Behind the ticks, a
//!   faint outline in steps shows the size of the file at each version. A
//!   press picks a version, and a drag or the wheel scrubs through them.
//!   The play button steps from the picked version to the newest one, like
//!   a film of the file.
//! - The diff shows the file with the added and removed lines in place,
//!   and marks the changed words inside a changed line. The map on its
//!   right edge shows where the changes are. When the new side of the diff
//!   is the editor text, each change has a button that puts the old lines
//!   back, as one edit that undo takes back. A drag selects text, and ⌘C
//!   copies it with no line numbers and no signs. ⌘A selects all of it.
//! - The rail lists the versions by day, newest first.
//!
//! Speed: `git` runs off the UI thread (`JadeApp::history_blocking`), and a
//! generation number drops a result that a newer request replaced. The text
//! and the syntax colors of a version are kept by sha, so a second visit to
//! a version costs one diff. The render walks prepared rows only.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{
    canvas, deferred, div, fill, point, prelude::*, px, rgb, rgba, size, uniform_list, AnyElement,
    Bounds, ClipboardItem, Context, DispatchPhase, HighlightStyle, KeyDownEvent,
    ListHorizontalSizingBehavior, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, Point, Rgba, ScrollStrategy, ScrollWheelEvent, StyledText, UniformListScrollHandle,
};

use crate::app::{AppEvent, JadeApp, ToastKind};
use crate::beautiful::select::{is_word, span_at};
use crate::editor_view;
use crate::git_history::{self, DiffLine, FileHistory, LineKind, Version};
use crate::highlight::{self, Span, TokenPalette};
use crate::kumo::{self, scale};
use crate::panels::code_view::LINE_H;
use crate::theme::Theme;

/// Width of the version rail.
const RAIL_W: f32 = 264.0;
/// Height of one row of the rail: a version, or a day label.
const ENTRY_H: f32 = 40.0;
/// Height of the header, and of the rail header beside it.
const HEADER_H: f32 = 44.0;
/// Height of the timeline.
const STRIP_H: f32 = 64.0;
/// Space between the ends of the timeline and its first and last slots.
const STRIP_PAD: f32 = 12.0;
/// A slot of the timeline is never wider than this, so a short history
/// stays at the right end, next to "Now".
const MAX_SLOT_W: f32 = 28.0;
/// The tallest tick of the timeline, on each side of the line.
const TICK_MAX: f32 = 18.0;
/// Y of the timeline line, from the top of the strip.
const BASE_Y: f32 = 26.0;
const LABEL_FONT: f32 = 11.0;
/// Diff columns: the put-back button, one line number, and the sign.
const ACT_W: f32 = 20.0;
const NUM_W: f32 = 44.0;
const SIGN_W: f32 = 16.0;
const GUTTER_W: f32 = ACT_W + 2.0 * NUM_W + SIGN_W;
/// Width of the bar in the color of the change, left of the columns.
const EDGE_W: f32 = 2.0;
/// Space above the first row of the diff.
const LIST_PAD: f32 = 8.0;
/// Time between two scroll steps while a drag is past the edge of the diff,
/// and the longest step in px.
const EDGE_SCROLL_MS: u64 = 30;
const EDGE_SCROLL_MAX: f32 = 40.0;
/// Width of the change map on the right edge of the diff.
const MAP_W: f32 = 10.0;
const FONT_PX: f32 = 13.0;
/// Unchanged lines that stay around a change when the rest is folded.
const CONTEXT: usize = 3;
/// A run of unchanged lines shorter than this does not fold.
const MIN_GAP: usize = 4;
/// Time on each version while the replay runs.
const PLAY_MS: u64 = 900;
/// Wheel travel on the timeline that steps one version.
const WHEEL_STEP: f32 = 30.0;
/// The versions whose text stays in memory: at most this many, and at most
/// `BLOB_BUDGET` bytes of text. The syntax colors of a version take some
/// times the memory of its text, so the budget keeps a large file small.
const MAX_BLOBS: usize = 48;
const BLOB_BUDGET: usize = 6 << 20;

const CLEAR: Rgba = Rgba {
    r: 0.,
    g: 0.,
    b: 0.,
    a: 0.,
};

/// A packed `0xRRGGBB` with an alpha fraction.
fn alpha(rgb: u32, a: f32) -> Rgba {
    let a = (a.clamp(0.0, 1.0) * 255.0).round() as u32;
    rgba((rgb << 8) | (a & 0xff))
}

// ── state ───────────────────────────────────────────────────────────────────

/// The entry that the diff shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// The text in the editor, against the last version.
    Working,
    /// `versions[i]`, newest first.
    Version(usize),
}

/// What the diff compares a picked version with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compare {
    /// The version before it: what this version changed.
    Previous,
    /// The text in the editor: what changed since this version.
    Current,
}

/// The text of one version with its syntax colors, one list for each line.
#[derive(Debug, Default)]
pub struct Blob {
    pub text: String,
    pub syntax: Vec<Vec<Span>>,
}

/// One row of the diff list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    /// `lines[i]`.
    Line(usize),
    /// `count` unchanged lines from `lines[from]`, folded into one row.
    Gap { from: usize, count: usize },
}

/// A place in the text of the diff: `lines[line]`, and a byte of its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Spot {
    pub line: usize,
    pub byte: usize,
}

/// The text selection of the diff: where the press was, and where the
/// pointer is. The two are equal for no selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSel {
    pub anchor: Spot,
    pub head: Spot,
}

impl TextSel {
    /// The two ends in reading order. None for no selection.
    fn ends(&self) -> Option<(Spot, Spot)> {
        let (a, b) = (self.anchor.min(self.head), self.anchor.max(self.head));
        (a < b).then_some((a, b))
    }
}

/// One row of the rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Working,
    Day(String),
    Version(usize),
}

/// The diff on screen.
#[derive(Debug)]
pub struct DiffView {
    pub pick: Pick,
    pub compare: Compare,
    /// The buffer version that the diff read. None when no side is the
    /// editor text.
    pub buffer_version: Option<u64>,
    /// True when the new side is the editor text, so a hunk can go back.
    pub live: bool,
    pub lines: Vec<DiffLine>,
    /// The syntax colors of each line, parallel to `lines`.
    pub syntax: Vec<Vec<Span>>,
    pub hunks: Vec<Range<usize>>,
    pub added: usize,
    pub removed: usize,
    pub max_cols: usize,
    /// A line of plain words above the diff, for a diff with no marks.
    pub note: Option<&'static str>,
    /// The rows of the list, after the fold. See `set_rows`.
    pub rows: Vec<Row>,
    /// The row of the first line of each hunk, parallel to `hunks`.
    pub hunk_rows: Vec<usize>,
}

impl DiffView {
    /// Make the rows again, after the fold or the open gaps changed.
    pub fn set_rows(&mut self, fold: bool, expanded: &HashSet<usize>) {
        self.rows = fold_rows(self.lines.len(), &self.hunks, fold, expanded);
        self.hunk_rows = hunk_rows(&self.rows, &self.hunks);
    }

    /// The hunk whose first line is `lines[line]`.
    fn hunk_starting_at(&self, line: usize) -> Option<usize> {
        self.hunks.binary_search_by_key(&line, |h| h.start).ok()
    }
}

/// A result of a background job.
pub enum HistoryEvent {
    /// The version list of `file` is ready.
    Loaded {
        gen: u64,
        file: PathBuf,
        /// None when the file is not in a git work tree.
        history: Option<FileHistory>,
        stats: HashMap<String, (usize, usize)>,
        /// The newest version: its sha and its text.
        head: Option<(String, Arc<Blob>)>,
        /// The (added, removed) lines of the editor text against `head`.
        working: (usize, usize),
    },
    /// A diff is ready. `view` is None when a side has no text to show.
    Diff {
        gen: u64,
        /// The file of the texts in `fetched`.
        file: PathBuf,
        /// The theme of the syntax colors in `fetched`.
        theme: &'static str,
        fetched: Vec<(String, Arc<Blob>)>,
        view: Option<DiffView>,
    },
}

pub struct HistoryState {
    /// True from the open of the view to its close. The view follows the
    /// active tab in that time.
    pub open: bool,
    /// The file whose history is on screen. None when the view is closed,
    /// and while a PDF tab is active.
    pub file: Option<PathBuf>,
    /// The versions. None while the load runs, and for a file with no repo.
    pub history: Option<Arc<FileHistory>>,
    pub loading: bool,
    /// The (added, removed) lines of each version, by sha.
    pub stats: HashMap<String, (usize, usize)>,
    /// The (added, removed) lines of the editor text against the newest
    /// version.
    pub working: (usize, usize),
    /// The rows of the rail.
    pub entries: Vec<Entry>,
    pub pick: Pick,
    pub compare: Compare,
    /// True when the unchanged lines far from a change fold.
    pub fold: bool,
    /// The folded runs that the user opened, by their first line.
    pub expanded: HashSet<usize>,
    pub view: Option<DiffView>,
    /// True while a diff job runs.
    pub pending: bool,
    /// True when the last diff found no text to show.
    pub failed: bool,
    /// The hunk that the last jump went to.
    pub hunk_at: Option<usize>,
    /// The selected text. Its places are in the lines of `view`.
    pub sel: Option<TextSel>,
    /// The pointer of a drag that selects text, in window px.
    pub sel_drag: Option<Point<Pixels>>,
    /// True while the diff scrolls under a drag that is past its edge.
    edge_scroll: bool,
    /// True while the replay runs.
    pub playing: bool,
    /// True while a drag on the timeline is in progress.
    pub scrub: bool,
    /// The timeline slot under the pointer.
    pub hover_slot: Option<usize>,
    /// Wheel travel on the timeline that has not made a step yet.
    pub wheel: f32,
    pub scroll: UniformListScrollHandle,
    pub list_scroll: UniformListScrollHandle,
    /// The timeline from its last paint: x, y, w, h in window px.
    pub strip: Arc<Mutex<Option<[f32; 4]>>>,
    /// The change map from its last paint: x, y, w, h in window px.
    pub map: Arc<Mutex<Option<[f32; 4]>>>,
    /// The width of the diff list from its last paint, as f32 bits.
    pub view_w: Arc<AtomicU32>,
    /// The time of the load, for the day labels.
    pub now: i64,
    /// The theme that the syntax colors in `blobs` belong to.
    theme: &'static str,
    /// The next diff keeps the scroll position: it follows an edit.
    keep_scroll: bool,
    gen: u64,
    play_gen: u64,
    blobs: HashMap<String, Arc<Blob>>,
    blob_order: VecDeque<String>,
    /// Under test, a job runs in place.
    inline: bool,
}

impl HistoryState {
    pub fn new(inline: bool) -> Self {
        HistoryState {
            open: false,
            file: None,
            history: None,
            loading: false,
            stats: HashMap::new(),
            working: (0, 0),
            entries: Vec::new(),
            pick: Pick::Working,
            compare: Compare::Previous,
            fold: false,
            expanded: HashSet::new(),
            view: None,
            pending: false,
            failed: false,
            hunk_at: None,
            sel: None,
            sel_drag: None,
            edge_scroll: false,
            playing: false,
            scrub: false,
            hover_slot: None,
            wheel: 0.0,
            scroll: UniformListScrollHandle::new(),
            list_scroll: UniformListScrollHandle::new(),
            strip: Arc::new(Mutex::new(None)),
            map: Arc::new(Mutex::new(None)),
            view_w: Arc::new(AtomicU32::new(0)),
            now: 0,
            theme: "",
            keep_scroll: false,
            gen: 0,
            play_gen: 0,
            blobs: HashMap::new(),
            blob_order: VecDeque::new(),
            inline,
        }
    }

    pub fn versions(&self) -> &[Version] {
        self.history.as_ref().map(|h| h.versions.as_slice()).unwrap_or(&[])
    }

    /// The count of timeline slots: one for each version, and one for the
    /// editor text at the right end.
    pub fn slots(&self) -> usize {
        self.versions().len() + 1
    }

    /// The timeline slot of `pick`. Slot 0 is the oldest version.
    pub fn slot_of(&self, pick: Pick) -> usize {
        let n = self.versions().len();
        match pick {
            Pick::Working => n,
            Pick::Version(i) => n.saturating_sub(i + 1),
        }
    }

    pub fn pick_of(&self, slot: usize) -> Pick {
        let n = self.versions().len();
        if slot >= n {
            Pick::Working
        } else {
            Pick::Version(n - 1 - slot)
        }
    }

    /// The (added, removed) lines of a timeline slot.
    fn slot_counts(&self, slot: usize) -> (usize, usize) {
        match self.pick_of(slot) {
            Pick::Working => self.working,
            Pick::Version(i) => self.stats.get(&self.versions()[i].sha).copied().unwrap_or((0, 0)),
        }
    }

    /// The day of a timeline slot, for the label under it.
    fn slot_day(&self, slot: usize) -> String {
        match self.pick_of(slot) {
            Pick::Working => "Now".to_string(),
            Pick::Version(i) => short_day(self.versions()[i].time, self.now),
        }
    }

    /// The words under the title for the editor text.
    fn working_note(&self) -> String {
        if let Some(old) = self.history.as_ref().and_then(|h| h.old_name()) {
            return format!("Renamed from {old}, not committed");
        }
        let note = if self.loading {
            "Reading the history"
        } else if self.history.is_none() {
            "This file is not in a git repository"
        } else if self.versions().is_empty() {
            "Git does not track this file yet"
        } else if self.working == (0, 0) {
            "Same as the last version"
        } else {
            "Changes that are not committed"
        };
        note.to_string()
    }

    /// The title of the picked entry, and the line under it.
    fn title(&self) -> (String, String) {
        match self.pick {
            Pick::Working => ("Current version".to_string(), self.working_note()),
            Pick::Version(i) => match self.versions().get(i) {
                Some(v) => (
                    format!(
                        "{}, {}",
                        git_history::day_label(v.time, self.now),
                        git_history::time_label(v.time)
                    ),
                    format!("{} · {} · {}", v.author, v.short, v.subject),
                ),
                None => (String::new(), String::new()),
            },
        }
    }

    /// Keep the text of a version. The oldest entries go when the store is
    /// full. The two newest entries stay: they are the diff on screen.
    fn cache(&mut self, sha: String, blob: Arc<Blob>) {
        if self.blobs.insert(sha.clone(), blob).is_none() {
            self.blob_order.push_back(sha);
        }
        let mut bytes: usize = self.blobs.values().map(|b| b.text.len()).sum();
        while self.blob_order.len() > 2
            && (self.blob_order.len() > MAX_BLOBS || bytes > BLOB_BUDGET)
        {
            let Some(old) = self.blob_order.pop_front() else {
                break;
            };
            if let Some(blob) = self.blobs.remove(&old) {
                bytes -= blob.text.len();
            }
        }
    }

    /// Back to the closed state. The generation steps, so the result of a
    /// job that still runs has no effect.
    fn reset(&mut self) {
        let inline = self.inline;
        let (gen, play_gen) = (self.gen + 1, self.play_gen + 1);
        *self = HistoryState::new(inline);
        self.gen = gen;
        self.play_gen = play_gen;
    }

    /// Drop the data of the file, for a change to another file. The view
    /// stays open, and it keeps the choice of "Changes only".
    fn clear_file(&mut self) {
        let (open, fold) = (self.open, self.fold);
        self.reset();
        self.open = open;
        self.fold = fold;
    }
}

// ── pure parts ──────────────────────────────────────────────────────────────

/// The rows of the diff list. With `fold`, a run of unchanged lines that is
/// more than `CONTEXT` lines from a change becomes one `Gap` row, unless the
/// run is short or the user opened it.
pub fn fold_rows(
    lines: usize,
    hunks: &[Range<usize>],
    fold: bool,
    expanded: &HashSet<usize>,
) -> Vec<Row> {
    if !fold || hunks.is_empty() {
        return (0..lines).map(Row::Line).collect();
    }
    fn gap(rows: &mut Vec<Row>, from: usize, to: usize, expanded: &HashSet<usize>) {
        if to <= from {
            return;
        }
        if to - from < MIN_GAP || expanded.contains(&from) {
            rows.extend((from..to).map(Row::Line));
        } else {
            rows.push(Row::Gap {
                from,
                count: to - from,
            });
        }
    }
    let mut rows = Vec::new();
    // The next line that has no row yet.
    let mut at = 0;
    for h in hunks {
        let keep_from = h.start.saturating_sub(CONTEXT).max(at);
        gap(&mut rows, at, keep_from, expanded);
        let keep_to = (h.end + CONTEXT).min(lines);
        rows.extend((keep_from..keep_to).map(Row::Line));
        at = keep_to;
    }
    gap(&mut rows, at, lines, expanded);
    rows
}

/// The row of the first line of each hunk.
fn hunk_rows(rows: &[Row], hunks: &[Range<usize>]) -> Vec<usize> {
    let mut out = Vec::with_capacity(hunks.len());
    for (r, row) in rows.iter().enumerate() {
        match hunks.get(out.len()) {
            Some(h) if *row == Row::Line(h.start) => out.push(r),
            Some(_) => {}
            None => break,
        }
    }
    out
}

/// The text between two places of the diff, with one newline between lines.
/// A line that is in a fold is a part of it, as in the editor.
fn text_between(lines: &[DiffLine], from: Spot, to: Spot) -> String {
    let mut out = String::new();
    for i in from.line..=to.line {
        let Some(line) = lines.get(i) else {
            break;
        };
        if i > from.line {
            out.push('\n');
        }
        let start = if i == from.line { from.byte } else { 0 };
        let end = if i == to.line { to.byte } else { line.text.len() };
        out.push_str(line.text.get(start..end).unwrap_or_default());
    }
    out
}

/// The part of line `i` that is selected, in bytes of its text, and whether
/// the selection goes on to the next line.
fn selected_part(ends: Option<(Spot, Spot)>, i: usize, len: usize) -> (Option<Range<usize>>, bool) {
    let Some((from, to)) = ends.filter(|(from, to)| (from.line..=to.line).contains(&i)) else {
        return (None, false);
    };
    let start = if i == from.line { from.byte } else { 0 };
    let end = if i == to.line { to.byte } else { len };
    ((start < end).then_some(start..end), i < to.line)
}

/// How far `v` is outside `lo..hi`: less than zero before it, and more than
/// zero after it.
fn outside(v: f32, lo: f32, hi: f32) -> f32 {
    (v - hi).max(0.0) + (v - lo).min(0.0)
}

/// `top` painted on `under`, as one color. A run of text has one background.
fn over(top: Rgba, under: Rgba) -> Rgba {
    let rest = under.a * (1.0 - top.a);
    let a = top.a + rest;
    if a <= 0.0 {
        return CLEAR;
    }
    let mix = |t: f32, u: f32| (t * top.a + u * rest) / a;
    Rgba {
        r: mix(top.r, under.r),
        g: mix(top.g, under.g),
        b: mix(top.b, under.b),
        a,
    }
}

/// The rows of the rail: the editor text, then the versions under a label
/// for each day.
fn build_entries(versions: &[Version], now: i64) -> Vec<Entry> {
    let mut out = vec![Entry::Working];
    let mut last: Option<String> = None;
    for (i, v) in versions.iter().enumerate() {
        let day = git_history::day_label(v.time, now);
        if last.as_ref() != Some(&day) {
            out.push(Entry::Day(day.clone()));
            last = Some(day);
        }
        out.push(Entry::Version(i));
    }
    out
}

/// Where the slots sit in a timeline `w` px wide: the x of the left edge
/// of slot 0, and the width of one slot. The newest slot ends at `w`.
pub fn strip_layout(w: f32, slots: usize) -> (f32, f32) {
    let n = slots.max(1) as f32;
    let slot_w = (w / n).min(MAX_SLOT_W);
    (w - slot_w * n, slot_w)
}

/// The slot at `x` px from the left edge of the timeline. A point outside
/// the slots gives the nearest slot.
pub fn slot_at(x: f32, w: f32, slots: usize) -> usize {
    let (x0, slot_w) = strip_layout(w, slots);
    if slot_w <= 0.0 {
        return 0;
    }
    (((x - x0) / slot_w).floor().max(0.0) as usize).min(slots.saturating_sub(1))
}

/// The height of a timeline tick for `n` lines, when the largest count on
/// the timeline is `max`. The scale is a log, so a small change stays
/// visible next to a large one.
fn tick_h(n: usize, max: usize) -> f32 {
    if n == 0 {
        return 0.0;
    }
    let share = ((1 + n) as f32).ln() / ((1 + max.max(n)) as f32).ln();
    2.0 + (TICK_MAX - 2.0) * share
}

/// The count of lines in the file at each slot, as a running sum of the
/// line counts. The sum starts at zero at the oldest slot, so only its
/// shape is exact when the list does not go back to the first version.
pub fn file_sizes(slots: &[(usize, usize)]) -> Vec<i64> {
    let mut size = 0i64;
    slots
        .iter()
        .map(|&(added, removed)| {
            size += added as i64 - removed as i64;
            size
        })
        .collect()
}

/// The smallest edit that turns `old` into `new`: the byte range of `old`
/// to replace, and the text that goes there.
pub fn minimal_edit<'a>(old: &str, new: &'a str) -> (Range<usize>, &'a str) {
    let mut p = old.bytes().zip(new.bytes()).take_while(|(a, b)| a == b).count();
    while !old.is_char_boundary(p) || !new.is_char_boundary(p) {
        p -= 1;
    }
    let (o, n) = (&old[p..], &new[p..]);
    let mut s = o.bytes().rev().zip(n.bytes().rev()).take_while(|(a, b)| a == b).count();
    while !o.is_char_boundary(o.len() - s) || !n.is_char_boundary(n.len() - s) {
        s -= 1;
    }
    (p..old.len() - s, &n[..n.len() - s])
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// The day of `time` for a timeline label: "Dec 5", or "Dec 5, 2025" in
/// another year.
fn short_day(time: i64, now: i64) -> String {
    let (t, n) = (jade_log::time::local(time), jade_log::time::local(now));
    let month = MONTHS[(t.month.clamp(1, 12) - 1) as usize];
    if t.year == n.year {
        format!("{month} {}", t.day)
    } else {
        format!("{month} {}, {}", t.day, t.year)
    }
}

/// The display columns of the widest line, with a tab as four columns.
fn max_cols(lines: &[DiffLine]) -> usize {
    lines
        .iter()
        .map(|l| l.text.chars().map(|c| if c == '\t' { 4 } else { 1 }).sum())
        .max()
        .unwrap_or(0)
}

// ── background jobs ─────────────────────────────────────────────────────────

/// One side of a diff.
enum Source {
    /// Text that is in memory.
    Have(Arc<Blob>),
    /// A version to read from git.
    Read { sha: String, rel: PathBuf },
    /// The other side: the diff then has no marks.
    Same,
}

struct DiffJob {
    gen: u64,
    pick: Pick,
    compare: Compare,
    buffer_version: Option<u64>,
    live: bool,
    note: Option<&'static str>,
    old: Source,
    new: Source,
    root: PathBuf,
    file: PathBuf,
    palette: TokenPalette,
    /// The theme that `palette` belongs to.
    theme: &'static str,
}

fn make_blob(file: &Path, text: String, palette: TokenPalette) -> Blob {
    let syntax = highlight::highlight_file(file, &text, palette);
    Blob { text, syntax }
}

/// Blocking. The version list of `file`, the line counts, the newest
/// version, and the line counts of `buffer` against it.
#[allow(clippy::type_complexity)]
fn load(
    file: &Path,
    buffer: &str,
    palette: TokenPalette,
) -> (
    Option<FileHistory>,
    HashMap<String, (usize, usize)>,
    Option<(String, Arc<Blob>)>,
    (usize, usize),
) {
    let Some(history) = git_history::load_history(file) else {
        return (None, HashMap::new(), None, (0, 0));
    };
    let stats = git_history::load_stats(&history);
    let head = history.versions.first().and_then(|v| {
        let text = git_history::content_at(&history.repo_root, &v.sha, &v.path)?;
        Some((v.sha.clone(), Arc::new(make_blob(file, text, palette))))
    });
    let working = head
        .as_ref()
        .map(|(_, b)| git_history::diff_stats(&git_history::diff_lines(&b.text, buffer)))
        .unwrap_or((0, 0));
    (Some(history), stats, head, working)
}

/// Blocking. Reads the sides that are not in memory and makes the diff.
fn run_diff(job: DiffJob) -> HistoryEvent {
    let mut fetched = Vec::new();
    let mut resolve = |src: Source| -> Option<Option<Arc<Blob>>> {
        match src {
            Source::Have(b) => Some(Some(b)),
            Source::Same => Some(None),
            Source::Read { sha, rel } => {
                let text = git_history::content_at(&job.root, &sha, &rel)?;
                let blob = Arc::new(make_blob(&job.file, text, job.palette));
                fetched.push((sha, blob.clone()));
                Some(Some(blob))
            }
        }
    };
    let sides = resolve(job.new).and_then(|new| Some((resolve(job.old)?, new?)));
    let view = sides.map(|(old, new)| {
        let old = old.unwrap_or_else(|| new.clone());
        let lines = git_history::diff_lines(&old.text, &new.text);
        let syntax = lines
            .iter()
            .map(|l| {
                let (side, no) = match l.kind {
                    LineKind::Removed => (&old, l.old_no),
                    _ => (&new, l.new_no),
                };
                no.and_then(|n| side.syntax.get(n - 1)).cloned().unwrap_or_default()
            })
            .collect();
        let (added, removed) = git_history::diff_stats(&lines);
        DiffView {
            pick: job.pick,
            compare: job.compare,
            buffer_version: job.buffer_version,
            live: job.live,
            hunks: git_history::hunks(&lines),
            max_cols: max_cols(&lines),
            lines,
            syntax,
            added,
            removed,
            note: job.note,
            rows: Vec::new(),
            hunk_rows: Vec::new(),
        }
    });
    HistoryEvent::Diff {
        gen: job.gen,
        file: job.file,
        theme: job.theme,
        fetched,
        view,
    }
}

// ── app wiring ──────────────────────────────────────────────────────────────

impl JadeApp {
    /// True when the history of the active tab is on screen.
    pub fn history_active(&self) -> bool {
        self.history.file.is_some()
            && self.editor.active_tab().map(|t| &t.path) == self.history.file.as_ref()
    }

    /// ⌘⇧H and the action-bar button: open the history of the active file,
    /// or close it.
    pub fn toggle_history(&mut self) {
        if self.history.file.is_some() {
            self.history_close();
        } else {
            self.history_open();
        }
    }

    pub fn history_open(&mut self) {
        let Some(tab) = self.editor.active_tab() else {
            return;
        };
        // The history is a history of text. A PDF tab has none to compare.
        if crate::pdf::is_pdf(&tab.path) {
            self.status_line("[jade] The version history shows text files only.");
            return;
        }
        self.history.open = true;
        // The view takes the keys through the focus handle of the editor.
        self.pending_editor_focus = true;
        self.history_load();
    }

    /// Load the history of the active file into the open view.
    fn history_load(&mut self) {
        let Some(tab) = self.editor.active_tab() else {
            return;
        };
        let file = tab.path.clone();
        let buffer = tab.buffer.to_string();
        let palette = self.editor_palette();
        self.dismiss_popups();
        // The find bar belongs to the editor body, which goes off screen.
        self.find = None;
        self.history.clear_file();
        self.history.file = Some(file.clone());
        self.history.theme = self.theme.name;
        self.history.loading = true;
        self.history.now = jade_log::time::now_epoch();
        self.history.entries = vec![Entry::Working];
        let gen = self.history.gen;
        self.history_blocking(move || {
            let (history, stats, head, working) = load(&file, &buffer, palette);
            HistoryEvent::Loaded {
                gen,
                file,
                history,
                stats,
                head,
                working,
            }
        });
    }

    pub fn history_close(&mut self) {
        self.history.reset();
        self.pending_editor_focus = true;
    }

    /// Run `work` off the UI thread and apply its event (in place under
    /// test).
    fn history_blocking(&mut self, work: impl FnOnce() -> HistoryEvent + Send + 'static) {
        if self.history.inline {
            let event = work();
            self.on_history_event(event);
            return;
        }
        let tx = self.app_tx.clone();
        self.runtime.spawn_blocking(move || {
            let _ = tx.send(AppEvent::History(work()));
        });
    }

    /// A jump goes to a line of the active file. When the jump also changed
    /// the file, the view closes, because the line is in the editor body.
    pub fn history_yield_to_jump(&mut self) {
        if self.history.open && !self.history_active() {
            self.history.reset();
        }
    }

    /// Called at the top of a render. The view stays open when another tab
    /// becomes active, and it shows the history of that file. A diff that
    /// reads the editor text is made again when that text changes.
    pub fn history_prepare(&mut self) {
        if !self.history.open {
            return;
        }
        if !self.history_active() {
            match self.editor.active_tab().map(|t| crate::pdf::is_pdf(&t.path)) {
                Some(false) => self.history_load(),
                // A PDF tab shows its pages. The view waits for the next
                // text file.
                Some(true) => {
                    if self.history.file.is_some() {
                        self.history.clear_file();
                    }
                }
                // The last tab closed.
                None => self.history.reset(),
            }
            return;
        }
        if self.history.loading {
            return;
        }
        // The stored syntax colors belong to one theme. After a change of
        // theme, read the versions again with the new colors.
        if self.history.theme != self.theme.name {
            self.history.theme = self.theme.name;
            self.history.blobs.clear();
            self.history.blob_order.clear();
            self.history.keep_scroll = true;
            self.history_request();
            return;
        }
        let version = self.editor.active_tab().map(|t| t.buffer.version());
        let stale = self
            .history
            .view
            .as_ref()
            .is_some_and(|v| v.buffer_version.is_some() && v.buffer_version != version);
        if stale && !self.history.pending {
            self.history.keep_scroll = true;
            self.history_request();
        }
    }

    pub fn on_history_event(&mut self, event: HistoryEvent) {
        match event {
            HistoryEvent::Loaded {
                gen,
                file,
                history,
                stats,
                head,
                working,
            } => {
                let h = &mut self.history;
                if gen != h.gen || h.file.as_ref() != Some(&file) {
                    return;
                }
                h.loading = false;
                h.stats = stats;
                h.working = working;
                h.history = history.map(Arc::new);
                h.entries = build_entries(h.versions(), h.now);
                if let Some((sha, blob)) = head {
                    h.cache(sha, blob);
                }
                // Open on the work that is not committed. When there is
                // none, open on what the last version changed.
                h.pick = if working != (0, 0) || h.versions().is_empty() {
                    Pick::Working
                } else {
                    Pick::Version(0)
                };
                self.history_request();
            }
            HistoryEvent::Diff {
                gen,
                file,
                theme,
                fetched,
                view,
            } => {
                let h = &mut self.history;
                // The text of a result that a newer request replaced is
                // still good to keep, when its colors are of this theme.
                // The key of a text is the commit, so a text of another
                // file must not get in.
                if theme == h.theme && h.file.as_ref() == Some(&file) {
                    for (sha, blob) in fetched {
                        h.cache(sha, blob);
                    }
                }
                if gen != h.gen {
                    return;
                }
                h.pending = false;
                let keep = std::mem::take(&mut h.keep_scroll);
                // The selection is a range of the lines on screen, so it
                // stays only when the new diff has the same lines.
                let same = matches!((&h.view, &view), (Some(a), Some(b)) if a.lines == b.lines);
                if !same {
                    h.sel = None;
                    h.sel_drag = None;
                }
                let Some(mut view) = view else {
                    h.view = None;
                    h.failed = true;
                    return;
                };
                h.failed = false;
                view.set_rows(h.fold, &h.expanded);
                if view.pick == Pick::Working {
                    h.working = (view.added, view.removed);
                }
                if keep {
                    h.hunk_at = h.hunk_at.filter(|i| *i < view.hunks.len());
                } else {
                    // A new version starts at its first change.
                    h.hunk_at = (!view.hunks.is_empty()).then_some(0);
                    match view.hunk_rows.first() {
                        Some(&row) => h.scroll.scroll_to_item(row, ScrollStrategy::Center),
                        None => h.scroll.scroll_to_item(0, ScrollStrategy::Top),
                    }
                }
                h.view = Some(view);
            }
        }
    }

    /// Start the diff for the pick and the lens.
    fn history_request(&mut self) {
        let (Some(file), Some(tab)) = (self.history.file.clone(), self.editor.active_tab()) else {
            return;
        };
        let palette = self.editor_palette();
        let h = &mut self.history;
        let history = h.history.clone();
        let versions = history.as_ref().map(|x| x.versions.as_slice()).unwrap_or(&[]);
        let read = |i: usize| -> Source {
            let v = &versions[i];
            match h.blobs.get(&v.sha) {
                Some(b) => Source::Have(b.clone()),
                None => Source::Read {
                    sha: v.sha.clone(),
                    rel: v.path.clone(),
                },
            }
        };
        // The editor text keeps the colors that the tab already has.
        let buffer = || {
            Source::Have(Arc::new(Blob {
                text: tab.buffer.to_string(),
                syntax: tab.highlights.clone(),
            }))
        };
        let pick = match h.pick {
            Pick::Version(i) if i >= versions.len() => Pick::Working,
            p => p,
        };
        let (old, new, live, note) = match (pick, h.compare) {
            (Pick::Working, _) if versions.is_empty() => (
                Source::Same,
                buffer(),
                false,
                Some(if history.is_some() {
                    "Git does not track this file yet. The history starts with the first commit."
                } else {
                    "This file is not in a git repository, so it has no versions."
                }),
            ),
            (Pick::Working, _) => (read(0), buffer(), true, None),
            (Pick::Version(i), Compare::Current) => (read(i), buffer(), true, None),
            (Pick::Version(i), Compare::Previous) if i + 1 < versions.len() => {
                (read(i + 1), read(i), false, None)
            }
            (Pick::Version(i), Compare::Previous) => (
                Source::Same,
                read(i),
                false,
                Some("This is the first version of the file."),
            ),
        };
        let job = DiffJob {
            gen: h.gen + 1,
            pick,
            compare: h.compare,
            buffer_version: live.then(|| tab.buffer.version()),
            live,
            note,
            old,
            new,
            root: history.as_ref().map(|x| x.repo_root.clone()).unwrap_or_default(),
            file,
            palette,
            theme: h.theme,
        };
        h.pick = pick;
        h.gen += 1;
        h.pending = true;
        self.history_blocking(move || run_diff(job));
    }

    /// Show another entry.
    pub fn history_pick(&mut self, pick: Pick) {
        let h = &mut self.history;
        if h.loading || (h.pick == pick && (h.pending || h.view.as_ref().is_some_and(|v| v.pick == pick))) {
            return;
        }
        h.pick = pick;
        h.expanded.clear();
        h.keep_scroll = false;
        let entry = match pick {
            Pick::Working => Entry::Working,
            Pick::Version(i) => Entry::Version(i),
        };
        if let Some(ix) = h.entries.iter().position(|e| *e == entry) {
            h.list_scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
        self.history_request();
    }

    /// Step along the timeline: +1 is one version newer. Gives false at an
    /// end of the timeline.
    pub fn history_step(&mut self, delta: isize) -> bool {
        let h = &self.history;
        let slot = h.slot_of(h.pick) as isize;
        let next = (slot + delta).clamp(0, h.slots() as isize - 1);
        if next == slot {
            return false;
        }
        self.history_pick(self.history.pick_of(next as usize));
        true
    }

    /// Switch the lens of a picked version.
    pub fn history_set_compare(&mut self, compare: Compare) {
        if self.history.compare == compare {
            return;
        }
        self.history.compare = compare;
        self.history.expanded.clear();
        self.history.keep_scroll = false;
        self.history_request();
    }

    /// Fold the unchanged lines, or show the whole file again.
    pub fn history_toggle_fold(&mut self) {
        let h = &mut self.history;
        h.fold = !h.fold;
        h.expanded.clear();
        if let Some(view) = &mut h.view {
            view.set_rows(h.fold, &h.expanded);
            let at = h.hunk_at.unwrap_or(0);
            if let Some(&row) = view.hunk_rows.get(at) {
                h.scroll.scroll_to_item(row, ScrollStrategy::Center);
            }
        }
    }

    /// Open the folded run that starts at `lines[from]`.
    pub fn history_expand(&mut self, from: usize) {
        let h = &mut self.history;
        h.expanded.insert(from);
        if let Some(view) = &mut h.view {
            view.set_rows(h.fold, &h.expanded);
        }
    }

    /// Go to the next change (+1) or to the change before (-1).
    pub fn history_jump(&mut self, dir: isize) {
        let h = &mut self.history;
        let Some(view) = &h.view else {
            return;
        };
        if view.hunks.is_empty() {
            return;
        }
        let last = view.hunks.len() as isize - 1;
        let next = match h.hunk_at {
            Some(i) => (i as isize + dir).clamp(0, last),
            None if dir > 0 => 0,
            None => last,
        } as usize;
        h.hunk_at = Some(next);
        h.scroll.scroll_to_item(view.hunk_rows[next], ScrollStrategy::Center);
    }

    /// Put the text of the picked version into the editor, as one edit that
    /// undo takes back. The file on disk does not change until a save.
    pub fn history_restore(&mut self, cx: &mut Context<Self>) {
        let h = &self.history;
        let Pick::Version(i) = h.pick else {
            return;
        };
        let (Some(v), Some(tab)) = (h.versions().get(i), self.editor.active_tab()) else {
            return;
        };
        let Some(blob) = h.blobs.get(&v.sha).cloned() else {
            return;
        };
        let label = format!(
            "{}, {}",
            git_history::day_label(v.time, h.now),
            git_history::time_label(v.time)
        );
        let now = tab.buffer.to_string();
        if now == blob.text {
            self.history_close();
            self.push_toast(ToastKind::Success, "The file already has the text of this version.");
            return;
        }
        let (range, with) = minimal_edit(&now, &blob.text);
        self.history_apply_edit(range, with, cx);
        self.history_close();
        self.push_toast(
            ToastKind::Success,
            format!("Restored the version of {label}. Undo takes it back."),
        );
    }

    /// Put the old lines of one change back into the editor text. Only a
    /// diff whose new side is the editor text has this.
    pub fn history_revert_hunk(&mut self, hunk: usize, cx: &mut Context<Self>) {
        let (Some(view), Some(tab)) = (&self.history.view, self.editor.active_tab()) else {
            return;
        };
        // The diff must be of the text that is in the buffer now.
        if !view.live || view.buffer_version != Some(tab.buffer.version()) {
            return;
        }
        let Some(range) = view.hunks.get(hunk).cloned() else {
            return;
        };
        let text = tab.buffer.to_string();
        let Some((bytes, with)) = git_history::revert_edit(&view.lines, range, &text) else {
            return;
        };
        self.history_apply_edit(bytes, &with, cx);
        // `history_prepare` sees the new buffer version and makes the diff
        // again, at the same scroll position.
        self.history.keep_scroll = true;
        self.history_request();
    }

    pub fn history_stop_play(&mut self) {
        self.history.playing = false;
        self.history.play_gen += 1;
    }

    /// Start or stop the replay. It steps from the picked version to the
    /// newest one. At the newest one, it starts from the oldest.
    pub fn history_toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.history.playing {
            self.history_stop_play();
            return;
        }
        if self.history.versions().is_empty() {
            return;
        }
        let h = &self.history;
        if h.slot_of(h.pick) + 1 >= h.slots() {
            let oldest = self.history.pick_of(0);
            self.history_pick(oldest);
        }
        self.history.playing = true;
        self.history.play_gen += 1;
        let generation = self.history.play_gen;
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(PLAY_MS)).await;
            let more = this.update(cx, |app, cx| {
                if app.history.play_gen != generation || !app.history.playing {
                    return false;
                }
                let more = app.history_step(1);
                if !more {
                    app.history.playing = false;
                }
                cx.notify();
                more
            });
            if !matches!(more, Ok(true)) {
                break;
            }
        })
        .detach();
    }

    /// The timeline slot at window x, from the last paint of the timeline.
    fn history_slot_at(&self, x: f32) -> Option<usize> {
        let b = self.history.strip.lock().ok().and_then(|b| *b)?;
        Some(slot_at(x - b[0] - STRIP_PAD, b[2] - 2.0 * STRIP_PAD, self.history.slots()))
    }

    /// Pick the version under window x. Gives true when the pick changed.
    pub fn history_scrub(&mut self, x: f32) -> bool {
        let Some(slot) = self.history_slot_at(x) else {
            return false;
        };
        let pick = self.history.pick_of(slot);
        if pick == self.history.pick {
            return false;
        }
        self.history_pick(pick);
        true
    }

    /// Scroll the diff to the point of the change map at window y.
    fn history_map_goto(&mut self, y: f32) {
        let (Some(b), Some(view)) = (self.history.map.lock().ok().and_then(|b| *b), &self.history.view) else {
            return;
        };
        if b[3] <= 0.0 || view.rows.is_empty() {
            return;
        }
        let share = ((y - b[1]) / b[3]).clamp(0.0, 1.0);
        let row = ((share * view.rows.len() as f32) as usize).min(view.rows.len() - 1);
        self.history.scroll.scroll_to_item(row, ScrollStrategy::Center);
    }

    // ── the text selection ───────────────────────────────────────────────

    /// The place in the text that is nearest to the window point `at`. A
    /// point outside the diff gives a place on its first or last row on
    /// screen. None when the diff has no lines.
    fn history_spot_at(&self, at: Point<Pixels>) -> Option<Spot> {
        let view = self.history.view.as_ref()?;
        let last = view.lines.len().checked_sub(1)?;
        let end = Spot {
            line: last,
            byte: view.lines[last].text.len(),
        };
        let base = self.history.scroll.0.borrow().base_handle.clone();
        let (b, offset) = (base.bounds(), base.offset());
        let y = at.y.clamp(b.top(), b.bottom().max(b.top())) - b.top() - offset.y;
        let row = ((f32::from(y) - LIST_PAD) / LINE_H).max(0.0);
        Some(match view.rows.get(row as usize) {
            Some(&Row::Line(line)) => {
                let text = &view.lines[line].text;
                let x = f32::from(at.x - b.left() - offset.x) - EDGE_W - GUTTER_W;
                let col = editor_view::px_to_char_col(text, x, self.char_w());
                let byte = text.char_indices().nth(col).map_or(text.len(), |(i, _)| i);
                Spot { line, byte }
            }
            // The upper half of a fold is the place before its lines, and
            // the lower half is the place after them.
            Some(&Row::Gap { from, .. }) if row.fract() < 0.5 => Spot { line: from, byte: 0 },
            Some(&Row::Gap { from, count }) if from + count <= last => Spot {
                line: from + count,
                byte: 0,
            },
            _ => end,
        })
    }

    /// True when window y is under the last row of the diff.
    fn history_under_rows(&self, y: Pixels) -> bool {
        let rows = self.history.view.as_ref().map_or(0, |v| v.rows.len());
        let base = self.history.scroll.0.borrow().base_handle.clone();
        y > base.bounds().top() + base.offset().y + px(LIST_PAD + rows as f32 * LINE_H)
    }

    /// The button went down on the text at `at`. One click starts a
    /// selection, two select the word, three select the line, and a click
    /// with Shift moves the end of the selection.
    pub fn history_select_press(&mut self, at: Point<Pixels>, clicks: usize, shift: bool) {
        // The rows go on under the change map, which has its own press.
        let right = self.history.scroll.0.borrow().base_handle.bounds().right();
        if at.x >= right - px(MAP_W) {
            return;
        }
        let Some(spot) = self.history_spot_at(at) else {
            return;
        };
        // The replay would take the text away from under the pointer.
        self.history_stop_play();
        let h = &mut self.history;
        let text = h.view.as_ref().map_or("", |v| v.lines[spot.line].text.as_str());
        let (anchor, head) = match clicks {
            _ if shift => (h.sel.map_or(spot, |s| s.anchor), spot),
            0 | 1 => (spot, spot),
            n => {
                let (start, end) = if n == 2 {
                    span_at(text, spot.byte, is_word)
                } else {
                    (0, text.len())
                };
                (Spot { byte: start, ..spot }, Spot { byte: end, ..spot })
            }
        };
        h.sel = Some(TextSel { anchor, head });
        // A drag after two or three clicks does not make the selection
        // smaller than the word or the line.
        h.sel_drag = (clicks <= 1 || shift).then_some(at);
    }

    /// The pointer moved to `at` while the drag holds the button. Past an
    /// edge of the diff, the diff scrolls until the pointer comes back.
    pub fn history_select_drag(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        if self.history.sel_drag.is_none() {
            return;
        }
        self.history.sel_drag = Some(at);
        self.history_select_to(at);
        if self.history.edge_scroll || self.history_edge_step().is_none() {
            return;
        }
        self.history.edge_scroll = true;
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(EDGE_SCROLL_MS)).await;
            let more = this.update(cx, |app, cx| {
                let more = app.history_edge_scroll();
                app.history.edge_scroll = more;
                if more {
                    cx.notify();
                }
                more
            });
            if !matches!(more, Ok(true)) {
                break;
            }
        })
        .detach();
    }

    /// Move the end of the selection to the window point `at`.
    fn history_select_to(&mut self, at: Point<Pixels>) {
        let spot = self.history_spot_at(at);
        if let (Some(sel), Some(spot)) = (&mut self.history.sel, spot) {
            sel.head = spot;
        }
    }

    /// The scroll offset after one step to the side where the drag is past
    /// the edge. None when the drag is inside the diff, or at the end.
    fn history_edge_step(&self) -> Option<Point<Pixels>> {
        let at = self.history.sel_drag?;
        let base = self.history.scroll.0.borrow().base_handle.clone();
        let (b, now, max) = (base.bounds(), base.offset(), base.max_offset());
        let step = |v: Pixels, lo: Pixels, hi: Pixels, now: Pixels, max: Pixels| {
            let past = outside(f32::from(v), f32::from(lo), f32::from(hi));
            // The farther the pointer, the faster the scroll.
            let by = (past * 0.5).clamp(-EDGE_SCROLL_MAX, EDGE_SCROLL_MAX);
            px((f32::from(now) - by).clamp(-f32::from(max).max(0.0), 0.0))
        };
        let next = point(
            step(at.x, b.left(), b.right() - px(MAP_W), now.x, max.x),
            step(at.y, b.top(), b.bottom(), now.y, max.y),
        );
        (next != now).then_some(next)
    }

    /// Scroll one step under a drag that is past the edge, and take the
    /// selection along. Gives false when there is no step to make.
    fn history_edge_scroll(&mut self) -> bool {
        let (Some(at), Some(next)) = (self.history.sel_drag, self.history_edge_step()) else {
            return false;
        };
        self.history.scroll.0.borrow().base_handle.set_offset(next);
        self.history_select_to(at);
        true
    }

    /// Select all the text of the diff.
    pub fn history_select_all(&mut self) {
        let lines = self.history.view.as_ref().map_or(&[][..], |v| &v.lines);
        let Some(last) = lines.last() else {
            return;
        };
        let head = Spot {
            line: lines.len() - 1,
            byte: last.text.len(),
        };
        self.history.sel = Some(TextSel {
            anchor: Spot { line: 0, byte: 0 },
            head,
        });
    }

    /// The selected text of the diff.
    pub fn history_selected(&self) -> Option<String> {
        let (from, to) = self.history.sel?.ends()?;
        Some(text_between(&self.history.view.as_ref()?.lines, from, to))
    }

    /// ⌘C: copy the selected text. With no selection, the clipboard stays.
    fn history_copy(&self, cx: &mut Context<Self>) {
        if let Some(text) = self.history_selected() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    /// The keys of the view. Gives true for a key that it used. The text
    /// does not take a typed key while the history is on screen.
    pub fn history_key(&mut self, ks: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        let m = ks.modifiers;
        let key = ks.key.as_str();
        if m.platform {
            match key {
                "h" if m.shift => self.history_close(),
                "w" => self.history_close(),
                // A put-back is an edit: save, undo, and redo stay.
                "s" => self.editor_save(cx),
                "z" if m.shift => self.editor_redo(cx),
                "z" => self.editor_undo(cx),
                "c" if !m.shift => self.history_copy(cx),
                "a" if !m.shift => self.history_select_all(),
                // These act on the editor body or on its selection, and
                // the editor body is not on screen.
                "e" | "m" | "d" if m.shift => {}
                "a" | "c" | "k" | "x" | "v" | "f" | "backspace" => {}
                // The other chords (quick open, the panels) are global.
                _ => return false,
            }
            return true;
        }
        if m.control || m.function {
            return false;
        }
        match key {
            "escape" => self.history_close(),
            "down" if m.alt => self.history_jump(1),
            "up" if m.alt => self.history_jump(-1),
            "j" => self.history_jump(1),
            "k" => self.history_jump(-1),
            "left" | "down" => {
                self.history_stop_play();
                self.history_step(-1);
            }
            "right" | "up" => {
                self.history_stop_play();
                self.history_step(1);
            }
            "space" => self.history_toggle_play(cx),
            _ => {}
        }
        true
    }
}

// ── view ────────────────────────────────────────────────────────────────────

/// The whole view, in place of the editor body.
pub fn pane_body(app: &JadeApp, cx: &mut Context<JadeApp>, theme: &Theme) -> AnyElement {
    let t = &theme.kumo;
    let handle = app.editor_focus.clone().unwrap_or_else(|| cx.focus_handle());
    let focus = handle.clone();
    let end_scrub = |a: &mut JadeApp, _e: &MouseUpEvent, _w: &mut gpui::Window, cx: &mut Context<JadeApp>| {
        if a.history.scrub {
            a.history.scrub = false;
            cx.notify();
        }
    };
    div()
        .id("history-body")
        .debug_selector(|| "history-body".into())
        .track_focus(&handle)
        .flex()
        .flex_row()
        .flex_1()
        .size_full()
        .min_h(px(0.))
        .bg(t.canvas)
        .text_size(scale::TEXT_XS)
        .text_color(t.text_default)
        .font_family(crate::fonts::ui_family())
        .on_key_down(cx.listener(|a: &mut JadeApp, ev: &KeyDownEvent, _w, cx| {
            if a.history_key(&ev.keystroke, cx) {
                cx.stop_propagation();
                cx.notify();
            }
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_a: &mut JadeApp, _e: &MouseDownEvent, window, cx| {
                window.focus(&focus, cx);
            }),
        )
        // A drag that starts on the timeline goes on over the whole view.
        .on_mouse_move(cx.listener(|a: &mut JadeApp, e: &MouseMoveEvent, _w, cx| {
            if !a.history.scrub {
                return;
            }
            if e.pressed_button != Some(MouseButton::Left) {
                a.history.scrub = false;
            } else if a.history_scrub(f32::from(e.position.x)) {
                cx.notify();
            }
        }))
        .on_mouse_up(MouseButton::Left, cx.listener(end_scrub))
        .on_mouse_up_out(MouseButton::Left, cx.listener(end_scrub))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .h_full()
                .child(header(app, cx, theme))
                .child(strip_row(app, cx, theme))
                .child(diff_area(app, cx, theme)),
        )
        .child(rail(app, cx, theme))
        .into_any_element()
}

/// "+12 −3" in the mono face. A count of zero is left out.
fn counts(added: usize, removed: usize, theme: &Theme) -> gpui::Div {
    let mut row = div()
        .flex()
        .flex_row()
        .flex_none()
        .gap(px(6.))
        .font_family(crate::fonts::mono_family())
        .text_size(px(11.));
    if added > 0 {
        row = row.child(div().text_color(alpha(theme.accent, 0.9)).child(format!("+{added}")));
    }
    if removed > 0 {
        row = row.child(div().text_color(alpha(theme.red, 0.9)).child(format!("−{removed}")));
    }
    row
}

/// One lens of the header: flat text, with the brand underline when picked.
fn lens(
    id: &'static str,
    label: &'static str,
    compare: Compare,
    app: &JadeApp,
    cx: &mut Context<JadeApp>,
    theme: &Theme,
) -> impl IntoElement {
    let t = &theme.kumo;
    let on = app.history.compare == compare;
    let ink = t.text_default;
    let mut el = div()
        .id(id)
        .debug_selector(move || id.to_string())
        .relative()
        .flex()
        .items_center()
        .h_full()
        .px(scale::SPACE_2)
        .cursor_pointer()
        .text_color(if on { t.text_default } else { t.text_subtle })
        .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
            a.history_set_compare(compare);
            cx.notify();
        }))
        .child(label);
    if on {
        el = el.font_weight(gpui::FontWeight::MEDIUM).child(
            div()
                .absolute()
                .bottom_0()
                .left_0()
                .right_0()
                .h(px(2.))
                .bg(t.brand),
        );
    } else {
        el = el.hover(move |s| s.text_color(ink));
    }
    el
}

/// The header: back, the picked version, the line counts, the lenses, the
/// fold switch, and Restore.
fn header(app: &JadeApp, cx: &mut Context<JadeApp>, theme: &Theme) -> impl IntoElement {
    let t = &theme.kumo;
    let h = &app.history;
    let (title, meta) = h.title();
    let back = kumo::button::icon_button("history-back", "arrow-left", false, t)
        .debug_selector(|| "history-back".into())
        .on_click(cx.listener(|a: &mut JadeApp, _e, _w, cx| {
            a.history_close();
            cx.notify();
        }));
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_none()
        .gap(scale::SPACE_3)
        .h(px(HEADER_H))
        .pl(scale::SPACE_2)
        .pr(scale::SPACE_3)
        .border_b_1()
        .border_color(t.hairline)
        .child(back)
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .child(
                    div()
                        .text_size(scale::TEXT_SM)
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .whitespace_nowrap()
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(t.text_subtle)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(meta),
                ),
        );

    // The counts belong to the diff on screen, not to a diff on its way.
    if let Some(view) = h.view.as_ref().filter(|v| v.pick == h.pick) {
        row = row.child(if view.hunks.is_empty() && view.note.is_none() {
            div().flex_none().text_color(t.text_subtle).child("No changes")
        } else {
            counts(view.added, view.removed, theme)
        });
    }
    if matches!(h.pick, Pick::Version(_)) {
        row = row.child(
            div()
                .flex()
                .flex_row()
                .flex_none()
                .h_full()
                .child(lens("history-lens-in", "In this version", Compare::Previous, app, cx, theme))
                .child(lens("history-lens-since", "Since this version", Compare::Current, app, cx, theme)),
        );
    }
    // The fold switch takes the brand ink while it is on.
    let fold = kumo::Button::new("history-fold", "Changes only").size(kumo::Size::Xs);
    row = row.child(
        if h.fold {
            fold.variant(kumo::ButtonVariant::Tinted).ink(t.brand)
        } else {
            fold.variant(kumo::ButtonVariant::Outline)
        }
        .render(t)
            .debug_selector(|| "history-fold".into())
            .on_click(cx.listener(|a: &mut JadeApp, _e, _w, cx| {
                a.history_toggle_fold();
                cx.notify();
            })),
    );
    if matches!(h.pick, Pick::Version(_)) {
        let ready = h.view.as_ref().is_some_and(|v| v.pick == h.pick);
        row = row.child(
            kumo::Button::new("history-restore", "Restore this version")
                .size(kumo::Size::Sm)
                .variant(kumo::ButtonVariant::Tinted)
                .ink(t.brand)
                .icon("rotate-ccw")
                .disabled(!ready)
                .render(t)
                .debug_selector(|| "history-restore".into())
                .on_click(cx.listener(|a: &mut JadeApp, _e, _w, cx| {
                    a.history_restore(cx);
                    cx.notify();
                })),
        );
    }
    row
}

fn quad(window: &mut gpui::Window, x: f32, y: f32, w: f32, h: f32, color: Rgba) {
    window.paint_quad(fill(
        Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        },
        color,
    ));
}

struct StripSpec {
    /// The (added, removed) lines of each slot, oldest first. The last slot
    /// is the editor text.
    slots: Vec<(usize, usize)>,
    /// The first slot of each day and its label, oldest first.
    labels: Vec<(usize, String)>,
    picked: usize,
    /// The day of the picked slot.
    picked_label: String,
    hover: Option<usize>,
    bounds: Arc<Mutex<Option<[f32; 4]>>>,
    line: Rgba,
    /// The ink of the file-size outline.
    ink: Rgba,
    add: u32,
    rem: u32,
    brand: Rgba,
    hover_ink: Rgba,
    dot: Rgba,
    text: Rgba,
    text_strong: Rgba,
}

/// The timeline: a line with one tick for each version. See the module
/// comment for what a tick shows.
fn strip_canvas(spec: StripSpec) -> impl IntoElement {
    canvas(
        move |_, _, _| {},
        move |bounds: Bounds<Pixels>, _, window: &mut gpui::Window, cx: &mut gpui::App| {
            let (bx, by) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
            let (bw, bh) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            if let Ok(mut b) = spec.bounds.lock() {
                *b = Some([bx, by, bw, bh]);
            }
            let w = bw - 2.0 * STRIP_PAD;
            let n = spec.slots.len();
            if w <= 4.0 || n == 0 {
                return;
            }
            let (x0, slot_w) = strip_layout(w, n);
            let center = |slot: usize| bx + STRIP_PAD + x0 + (slot as f32 + 0.5) * slot_w;
            let base = by + BASE_Y;
            let tick_w = (slot_w - 2.0).clamp(1.0, 4.0);
            let max = spec.slots.iter().map(|s| s.0.max(s.1)).max().unwrap_or(0).max(1);

            // Behind the ticks: the size of the file at each version, as a
            // faint outline in steps. It shows where the file grew.
            let sizes = file_sizes(&spec.slots);
            let lo = sizes.iter().copied().min().unwrap_or(0).min(0);
            let hi = sizes.iter().copied().max().unwrap_or(0);
            if hi > lo {
                let top = |size: i64| {
                    let share = (size - lo) as f32 / (hi - lo) as f32;
                    base - (share * (BASE_Y - 5.0)).round()
                };
                let (fill_ink, line_ink) = (
                    kumo::KumoTokens::alpha(spec.ink, 0.06),
                    kumo::KumoTokens::alpha(spec.ink, 0.30),
                );
                let mut before: Option<f32> = None;
                for (slot, &size) in sizes.iter().enumerate() {
                    let x = (center(slot) - slot_w / 2.0).round();
                    let y = top(size);
                    let w = (center(slot) + slot_w / 2.0).round() - x;
                    quad(window, x, y, w, base - y, fill_ink);
                    quad(window, x, y, w, 1.0, line_ink);
                    if let Some(prev) = before.filter(|p| (*p - y).abs() >= 1.0) {
                        quad(window, x, prev.min(y), 1.0, (prev - y).abs() + 1.0, line_ink);
                    }
                    before = Some(y);
                }
            }

            quad(window, bx, base, bw, 1.0, spec.line);
            if let Some(slot) = spec.hover.filter(|s| *s != spec.picked && *s < n) {
                quad(window, center(slot).floor(), by + 4.0, 1.0, BASE_Y + TICK_MAX, spec.hover_ink);
            }
            for (slot, &(added, removed)) in spec.slots.iter().enumerate() {
                let x = center(slot) - tick_w / 2.0;
                // The editor text is not a version yet, so its tick is faint.
                let strength = if slot + 1 == n { 0.45 } else { 0.85 };
                if added == 0 && removed == 0 {
                    quad(window, x, base - 1.0, tick_w, 3.0, spec.dot);
                    continue;
                }
                let (up, down) = (tick_h(added, max), tick_h(removed, max));
                if up > 0.0 {
                    quad(window, x, base - up, tick_w, up, alpha(spec.add, strength));
                }
                if down > 0.0 {
                    quad(window, x, base + 1.0, tick_w, down, alpha(spec.rem, strength));
                }
            }
            // The picked slot: a brand line with a square head.
            if spec.picked < n {
                let x = center(spec.picked).floor();
                quad(window, x, by + 4.0, 1.0, BASE_Y + TICK_MAX, spec.brand);
                quad(window, x - 2.0, by + 2.0, 5.0, 5.0, spec.brand);
            }

            // The day labels. The day of the picked slot comes first, under
            // the head, so the date of the version on screen is always
            // there. Then the first slot of each day, from the newest. A
            // label that would touch a label on the strip is left out.
            let font = window.text_style().font();
            let line_h = px(LABEL_FONT + 3.0);
            let y = base + TICK_MAX + 5.0;
            let mut taken: Vec<(f32, f32)> = Vec::new();
            let picked = (spec.picked, &spec.picked_label, spec.text_strong);
            let days = spec
                .labels
                .iter()
                .rev()
                .filter(|(_, label)| *label != spec.picked_label)
                .map(|(slot, label)| (*slot, label, spec.text));
            for (slot, label, color) in std::iter::once(picked).chain(days) {
                if slot >= n {
                    continue;
                }
                let run = gpui::TextRun {
                    len: label.len(),
                    font: font.clone(),
                    color: color.into(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped =
                    window
                        .text_system()
                        .shape_line(label.clone().into(), px(LABEL_FONT), &[run], None);
                let lw = f32::from(shaped.width);
                let x = (center(slot) - lw / 2.0).min(bx + bw - lw - 2.0).max(bx + 2.0);
                if taken.iter().any(|&(a, b)| x < b + 8.0 && x + lw + 8.0 > a) {
                    continue;
                }
                taken.push((x, x + lw));
                quad(window, center(slot).floor(), base + TICK_MAX + 1.0, 1.0, 3.0, spec.line);
                let _ = shaped.paint(
                    point(px(x), px(y)),
                    line_h,
                    gpui::TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// The play button and the timeline.
fn strip_row(app: &JadeApp, cx: &mut Context<JadeApp>, theme: &Theme) -> impl IntoElement {
    let t = &theme.kumo;
    let h = &app.history;
    let n = h.slots();
    let versions = h.versions();

    // A label at the first slot of each day, and "Now" at the right end.
    let mut labels: Vec<(usize, String)> = Vec::new();
    let mut last_day = None;
    for slot in 0..n - 1 {
        let v = &versions[n - 2 - slot];
        let l = jade_log::time::local(v.time);
        let day = (l.year, l.month, l.day);
        if last_day != Some(day) {
            labels.push((slot, short_day(v.time, h.now)));
            last_day = Some(day);
        }
    }
    labels.push((n - 1, "Now".to_string()));

    let slots: Vec<(usize, usize)> = (0..n).map(|s| h.slot_counts(s)).collect();
    // The line count of the file is exact only when the list goes back to
    // the first version.
    let sizes = (versions.len() < git_history::MAX_VERSIONS).then(|| file_sizes(&slots));

    let play = kumo::button::icon_button(
        "history-play",
        if h.playing { "pause" } else { "play" },
        h.playing,
        t,
    )
    .debug_selector(|| "history-play".into())
    .on_click(cx.listener(|a: &mut JadeApp, _e, _w, cx| {
        a.history_toggle_play(cx);
        cx.notify();
    }));

    let mut strip = div()
        .id("history-strip")
        .debug_selector(|| "history-strip".into())
        .relative()
        .flex_1()
        .h_full()
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|a: &mut JadeApp, e: &MouseDownEvent, _w, cx| {
                a.history.scrub = true;
                a.history_stop_play();
                a.history_scrub(f32::from(e.position.x));
                cx.notify();
            }),
        )
        .on_mouse_move(cx.listener(|a: &mut JadeApp, e: &MouseMoveEvent, _w, cx| {
            let slot = a.history_slot_at(f32::from(e.position.x));
            if a.history.hover_slot != slot {
                a.history.hover_slot = slot;
                cx.notify();
            }
        }))
        .on_hover(cx.listener(|a: &mut JadeApp, hovered: &bool, _w, cx| {
            if !*hovered && a.history.hover_slot.take().is_some() {
                cx.notify();
            }
        }))
        // The wheel scrubs: up or right is newer, down or left is older.
        .on_scroll_wheel(cx.listener(|a: &mut JadeApp, e: &ScrollWheelEvent, _w, cx| {
            cx.stop_propagation();
            let delta = e.delta.pixel_delta(px(16.));
            let (dx, dy) = (f32::from(delta.x), f32::from(delta.y));
            a.history.wheel += if dx.abs() > dy.abs() { dx } else { dy };
            let steps = (a.history.wheel / WHEEL_STEP).trunc();
            if steps != 0.0 {
                a.history.wheel -= steps * WHEEL_STEP;
                a.history_stop_play();
                a.history_step(steps as isize);
                cx.notify();
            }
        }))
        .child(strip_canvas(StripSpec {
            slots,
            labels,
            picked: h.slot_of(h.pick),
            picked_label: h.slot_day(h.slot_of(h.pick)),
            hover: h.hover_slot,
            bounds: h.strip.clone(),
            line: t.line,
            ink: t.text_subtle,
            add: theme.accent,
            rem: theme.red,
            brand: t.brand,
            hover_ink: t.text_inactive,
            dot: t.text_inactive,
            text: t.text_subtle,
            text_strong: t.text_default,
        }));

    // The tip of the slot under the pointer, below the line.
    let bounds = h.strip.lock().ok().and_then(|b| *b);
    if let (Some(slot), Some(b)) = (h.hover_slot.filter(|s| *s < n), bounds) {
        let text = match h.pick_of(slot) {
            Pick::Working => format!("Now · {}", h.working_note()),
            Pick::Version(i) => {
                let v = &versions[i];
                let subject = &v.subject;
                let size = sizes
                    .as_ref()
                    .and_then(|s| s.get(slot))
                    .filter(|s| **s > 0)
                    .map(|s| format!(" · {s} lines"))
                    .unwrap_or_default();
                format!(
                    "{}, {}{size} · {subject}",
                    short_day(v.time, h.now),
                    git_history::time_label(v.time)
                )
            }
        };
        let (x0, slot_w) = strip_layout(b[2] - 2.0 * STRIP_PAD, n);
        let x = STRIP_PAD + x0 + (slot as f32 + 0.5) * slot_w;
        // The tip opens to the side with more room, and a long subject
        // ends in an ellipsis before the edge of the timeline.
        let right = x > b[2] * 0.5;
        let room = if right { x + 8.0 } else { b[2] - x + 8.0 };
        let tip = kumo::tooltip_panel(text, t)
            .absolute()
            .top(px(STRIP_H + 2.0))
            .max_w(px((room - 4.0).max(120.0)))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .text_size(scale::TEXT_XS);
        strip = strip.child(deferred(if right {
            tip.right(px(b[2] - x - 8.0))
        } else {
            tip.left(px(x - 8.0))
        }));
    }

    div()
        .flex()
        .flex_row()
        .items_center()
        .flex_none()
        .h(px(STRIP_H))
        .pl(scale::SPACE_2)
        .gap(scale::SPACE_1)
        .border_b_1()
        .border_color(t.hairline)
        .child(play)
        .child(strip)
}

/// Words in the middle of the diff area, when there is no diff to show.
fn placeholder(text: &'static str, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_1()
        .size_full()
        .items_center()
        .justify_center()
        .text_color(theme.kumo.text_subtle)
        .child(text)
        .into_any_element()
}

/// The fill behind selected text: a thin wash of the ink. The rows of a
/// change are green and red, so the accent would look like a change.
fn select_wash(theme: &Theme) -> Rgba {
    kumo::KumoTokens::alpha(theme.kumo.text_default, 0.18)
}

/// One line of the diff. `ends` are the two ends of the text selection.
fn line_row(
    view: &DiffView,
    i: usize,
    ends: Option<(Spot, Spot)>,
    code_w: f32,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> AnyElement {
    let t = &theme.kumo;
    let line = &view.lines[i];
    let (hue, sign) = match line.kind {
        LineKind::Added => (Some(theme.accent), "+"),
        LineKind::Removed => (Some(theme.red), "−"),
        LineKind::Same => (None, ""),
    };
    let word = hue.map(|c| alpha(c, 0.28));
    // An old line reads as gone: its colors step back.
    let strength = if line.kind == LineKind::Removed { 0.72 } else { 1.0 };
    let syntax = view.syntax.get(i).map(Vec::as_slice).unwrap_or(&[]);
    let wash = select_wash(theme);
    let (selected, goes_on) = selected_part(ends, i, line.text.len());
    let cells =
        editor_view::merge_line_styles(line.text.len(), syntax, selected, &[], None, &line.spans);
    let display = editor_view::DisplayLine::new(line.text.clone());
    let mut highlights = cells
        .into_iter()
        .map(|(r, s)| {
            let mark = word.filter(|_| s.find_match);
            let back = match (s.selected, mark) {
                (true, mark) => Some(over(wash, mark.unwrap_or(CLEAR))),
                (false, mark) => mark,
            };
            let style = HighlightStyle {
                color: s.color.map(|c| alpha(c, strength).into()),
                background_color: back.map(Into::into),
                ..Default::default()
            };
            (display.map_range(r), style)
        })
        .collect::<Vec<_>>();
    let mut text = display.text;
    // One more cell for the newline, so that an empty line shows too.
    if goes_on {
        let style = HighlightStyle {
            background_color: Some(wash.into()),
            ..Default::default()
        };
        highlights.push((text.len()..text.len() + 1, style));
        text.push(' ');
    }
    let styled = StyledText::new(text).with_highlights(highlights);

    let number = |n: Option<usize>| {
        div()
            .w(px(NUM_W))
            .flex_none()
            .pr(px(8.))
            .text_right()
            .text_color(rgb(theme.muted))
            .child(n.map(|n| n.to_string()).unwrap_or_default())
    };
    // The put-back button sits on the first line of a change.
    let mut action = div().w(px(ACT_W)).h_full().flex_none();
    if let Some(hunk) = view.hunk_starting_at(i).filter(|_| view.live) {
        let tint = t.tint;
        action = action.child(
            div()
                .id(("history-put-back", hunk))
                .debug_selector(move || format!("history-put-back-{hunk}"))
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| s.bg(tint))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |a: &mut JadeApp, _e: &MouseDownEvent, _w, cx| {
                        a.history_revert_hunk(hunk, cx);
                        cx.notify();
                    }),
                )
                .child(crate::assets::ui_icon("undo-2", 12., kumo::pack(t.text_subtle))),
        );
    }
    let mut row = div()
        .flex()
        .flex_row()
        .h(px(LINE_H))
        .items_center()
        .border_l_2()
        .border_color(hue.map(|c| alpha(c, 0.8)).unwrap_or(CLEAR));
    if let Some(c) = hue {
        row = row.bg(alpha(c, 0.09));
    }
    let code = div()
        .debug_selector(move || format!("history-code-{i}"))
        .flex_none()
        .min_w(px(code_w))
        .whitespace_nowrap()
        .cursor_text()
        .text_color(alpha(theme.text, strength))
        .child(styled);
    // A press on the line numbers starts at the start of the line.
    let text = div()
        .flex()
        .flex_row()
        .flex_none()
        .h_full()
        .items_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|a: &mut JadeApp, e: &MouseDownEvent, _w, cx| {
                a.history_select_press(e.position, e.click_count, e.modifiers.shift);
                cx.notify();
            }),
        )
        .child(number(line.old_no))
        .child(number(line.new_no))
        .child(
            div()
                .w(px(SIGN_W))
                .flex_none()
                .text_color(hue.map(|c| alpha(c, 0.9)).unwrap_or(CLEAR))
                .child(sign),
        )
        .child(code);
    row.child(action).child(text).into_any_element()
}

/// A folded run of unchanged lines. A press opens it. `selected` says that
/// the selection holds its lines.
fn gap_row(
    from: usize,
    count: usize,
    selected: bool,
    code_w: f32,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> AnyElement {
    let t = &theme.kumo;
    let ink = t.text_default;
    div()
        .id(("history-gap", from))
        .debug_selector(move || format!("history-gap-{from}"))
        .flex()
        .flex_row()
        .h(px(LINE_H))
        .items_center()
        .border_l_2()
        .border_color(CLEAR)
        .bg(if selected { select_wash(theme) } else { t.tint })
        .cursor_pointer()
        .text_color(if selected { ink } else { t.text_subtle })
        .hover(move |s| s.text_color(ink))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |a: &mut JadeApp, _e: &MouseDownEvent, _w, cx| {
                a.history_expand(from);
                cx.notify();
            }),
        )
        .child(
            div()
                .w(px(GUTTER_W))
                .flex_none()
                .pr(px(SIGN_W + 8.0))
                .text_right()
                .child("⋯"),
        )
        .child(
            div()
                .flex_none()
                .min_w(px(code_w))
                .font_family(crate::fonts::ui_family())
                .text_size(px(11.))
                .child(format!(
                    "{count} unchanged {}",
                    if count == 1 { "line" } else { "lines" }
                )),
        )
        .into_any_element()
}

struct MapSpec {
    /// Each change: its first row, its count of rows, and its kinds.
    marks: Vec<(usize, usize, bool, bool)>,
    rows: usize,
    scroll: UniformListScrollHandle,
    bounds: Arc<Mutex<Option<[f32; 4]>>>,
    add: u32,
    rem: u32,
    thumb: Rgba,
}

/// The change map: the whole diff on one narrow column. A mark shows where
/// a change is, and the band shows the part that is on screen.
fn map_canvas(spec: MapSpec) -> impl IntoElement {
    canvas(
        move |_, _, _| {},
        move |bounds: Bounds<Pixels>, _, window: &mut gpui::Window, _cx: &mut gpui::App| {
            let (bx, by) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
            let (bw, bh) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            if let Ok(mut b) = spec.bounds.lock() {
                *b = Some([bx, by, bw, bh]);
            }
            if bh <= 4.0 || spec.rows == 0 {
                return;
            }
            let base = spec.scroll.0.borrow().base_handle.clone();
            let view_h = f32::from(base.bounds().size.height);
            let content = f32::from(base.max_offset().y) + view_h;
            if content > view_h && view_h > 0.0 {
                let top = -f32::from(base.offset().y) / content;
                quad(window, bx, by + top * bh, bw, (view_h / content * bh).max(8.0), spec.thumb);
            }
            let rows = spec.rows as f32;
            for &(row, len, added, removed) in &spec.marks {
                let y = by + row as f32 / rows * bh;
                let h = (len as f32 / rows * bh).max(2.0);
                let (x, w) = (bx + 2.0, bw - 4.0);
                match (removed, added) {
                    (true, true) => {
                        quad(window, x, y, w / 2.0, h, alpha(spec.rem, 0.85));
                        quad(window, x + w / 2.0, y, w / 2.0, h, alpha(spec.add, 0.85));
                    }
                    (true, false) => quad(window, x, y, w, h, alpha(spec.rem, 0.85)),
                    _ => quad(window, x, y, w, h, alpha(spec.add, 0.85)),
                }
            }
        },
    )
    .size_full()
}

/// The diff: the note, the list of lines, and the change map.
fn diff_area(app: &JadeApp, cx: &mut Context<JadeApp>, theme: &Theme) -> impl IntoElement {
    let t = &theme.kumo;
    let h = &app.history;
    let area = div().relative().flex().flex_col().flex_1().min_h(px(0.));
    let Some(view) = &h.view else {
        return area.child(placeholder(
            if h.failed {
                "This version has no text to show. It is binary, or the file was not at this path."
            } else {
                "Reading the history…"
            },
            theme,
        ));
    };

    let view_w = f32::from_bits(h.view_w.load(Ordering::Relaxed));
    let list = uniform_list(
        "history-lines",
        view.rows.len(),
        cx.processor(move |this, range: Range<usize>, _window, cx| {
            let mut out: Vec<AnyElement> = Vec::with_capacity(range.len());
            let theme = this.theme.clone();
            let char_w = this.char_w();
            let Some(view) = &this.history.view else {
                return out;
            };
            // Every row has the same width: the widest line, or the list
            // when that is wider, so a wash goes to the right edge.
            let code_w = (view.max_cols as f32 * char_w + 48.0).max(view_w - GUTTER_W - MAP_W);
            let ends = this.history.sel.and_then(|s| s.ends());
            for ri in range {
                match view.rows.get(ri) {
                    Some(&Row::Line(i)) => {
                        out.push(line_row(view, i, ends, code_w, &theme, cx))
                    }
                    Some(&Row::Gap { from, count }) => {
                        let start = Spot { line: from, byte: 0 };
                        let selected =
                            ends.is_some_and(|(a, b)| a.line < from + count && b > start);
                        out.push(gap_row(from, count, selected, code_w, &theme, cx))
                    }
                    None => break,
                }
            }
            out
        }),
    )
    .track_scroll(&h.scroll)
    .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
    .flex_1()
    .size_full()
    .pt(px(LIST_PAD))
    .text_size(px(FONT_PX))
    .line_height(px(LINE_H))
    .font_family(crate::fonts::mono_family());

    // The list width, captured at paint, sets the width of the rows. The
    // first paint has no width yet, so a change of width paints again.
    //
    // A drag that selects text goes on over each part of the window and
    // outside it. An element gets no event there, so the window listens.
    let width = h.view_w.clone();
    let dragging = h.sel_drag.is_some();
    let entity = cx.entity();
    let measure = canvas(
        move |_, _, _| {},
        move |b: Bounds<Pixels>, _, window: &mut gpui::Window, _cx: &mut gpui::App| {
            let w = f32::from(b.size.width);
            if (f32::from_bits(width.swap(w.to_bits(), Ordering::Relaxed)) - w).abs() > 0.5 {
                window.request_animation_frame();
            }
            if !dragging {
                return;
            }
            let on_move = entity.clone();
            window.on_mouse_event(move |e: &MouseMoveEvent, phase, _w, cx| {
                if phase != DispatchPhase::Capture {
                    return;
                }
                on_move.update(cx, |a, cx| {
                    if e.pressed_button == Some(MouseButton::Left) {
                        a.history_select_drag(e.position, cx);
                    } else {
                        // The button came up where no handler saw it.
                        a.history.sel_drag = None;
                    }
                    cx.notify();
                });
            });
            window.on_mouse_event(move |_: &MouseUpEvent, phase, _w, cx| {
                if phase == DispatchPhase::Capture {
                    entity.update(cx, |a, cx| {
                        a.history.sel_drag = None;
                        cx.notify();
                    });
                }
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full();

    let marks = view
        .hunks
        .iter()
        .zip(&view.hunk_rows)
        .map(|(hunk, &row)| {
            let kinds = &view.lines[hunk.clone()];
            (
                row,
                hunk.len(),
                kinds.iter().any(|l| l.kind == LineKind::Added),
                kinds.iter().any(|l| l.kind == LineKind::Removed),
            )
        })
        .collect();
    let map = div()
        .id("history-map")
        .debug_selector(|| "history-map".into())
        .absolute()
        .top_0()
        .right_0()
        .bottom_0()
        .w(px(MAP_W))
        .border_l_1()
        .border_color(t.hairline)
        // A long line ends at the map: it does not show through the marks.
        .bg(t.canvas)
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|a: &mut JadeApp, e: &MouseDownEvent, _w, cx| {
                a.history_map_goto(f32::from(e.position.y));
                cx.notify();
            }),
        )
        .on_mouse_move(cx.listener(|a: &mut JadeApp, e: &MouseMoveEvent, _w, cx| {
            let other_drag = a.history.scrub || a.history.sel_drag.is_some();
            if e.pressed_button == Some(MouseButton::Left) && !other_drag {
                a.history_map_goto(f32::from(e.position.y));
                cx.notify();
            }
        }))
        .child(map_canvas(MapSpec {
            marks,
            rows: view.rows.len(),
            scroll: h.scroll.clone(),
            bounds: h.map.clone(),
            add: theme.accent,
            rem: theme.red,
            thumb: kumo::KumoTokens::alpha(t.text_subtle, 0.16),
        }));

    let mut area = area;
    if let Some(note) = view.note {
        area = area.child(
            div()
                .flex_none()
                .px(scale::SPACE_3)
                .py(scale::SPACE_1_5)
                .border_b_1()
                .border_color(t.hairline)
                .text_color(t.text_subtle)
                .child(note),
        );
    }
    area.child(
        div()
            .relative()
            .flex()
            .flex_1()
            .min_h(px(0.))
            // The space under the last row is the end of the text.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|a: &mut JadeApp, e: &MouseDownEvent, _w, cx| {
                    if a.history_under_rows(e.position.y) {
                        a.history_select_press(e.position, 1, e.modifiers.shift);
                        cx.notify();
                    }
                }),
            )
            .child(measure)
            .child(list)
            .child(map),
    )
}

/// One row of the rail.
fn entry_row(app: &JadeApp, ix: usize, theme: &Theme, cx: &mut Context<JadeApp>) -> AnyElement {
    let t = &theme.kumo;
    let h = &app.history;
    let (pick, title, sub, stat) = match h.entries.get(ix) {
        Some(Entry::Day(label)) => {
            return div()
                .h(px(ENTRY_H))
                .w_full()
                .flex()
                .items_end()
                .px(scale::SPACE_3)
                .pb(px(5.))
                .text_size(px(11.))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(t.text_subtle)
                .child(label.clone())
                .into_any_element();
        }
        Some(Entry::Working) => (
            Pick::Working,
            "Current version".to_string(),
            h.working_note(),
            h.working,
        ),
        Some(Entry::Version(i)) => match h.versions().get(*i) {
            Some(v) => (
                Pick::Version(*i),
                git_history::time_label(v.time),
                v.subject.clone(),
                h.stats.get(&v.sha).copied().unwrap_or((0, 0)),
            ),
            None => return div().h(px(ENTRY_H)).into_any_element(),
        },
        None => return div().h(px(ENTRY_H)).into_any_element(),
    };
    let on = h.pick == pick;
    let tint = t.tint;
    let mut row = div()
        .id(("history-entry", ix))
        .debug_selector(move || match pick {
            Pick::Working => "history-entry-now".to_string(),
            Pick::Version(i) => format!("history-entry-{i}"),
        })
        .h(px(ENTRY_H))
        .w_full()
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(1.))
        .px(scale::SPACE_3)
        .border_l_2()
        .border_color(if on { t.brand } else { CLEAR })
        .cursor_pointer()
        .hover(move |s| s.bg(tint))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |a: &mut JadeApp, _e: &MouseDownEvent, _w, cx| {
                a.history_stop_play();
                a.history_pick(pick);
                cx.notify();
            }),
        );
    if on {
        row = row.bg(tint);
    }
    let mut name = div().whitespace_nowrap().child(title);
    if on {
        name = name.font_weight(gpui::FontWeight::MEDIUM);
    }
    row.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(scale::SPACE_2)
            .child(name)
            .child(counts(stat.0, stat.1, theme)),
    )
    .child(
        div()
            .text_size(px(11.))
            .text_color(t.text_subtle)
            .whitespace_nowrap()
            .overflow_hidden()
            .text_ellipsis()
            .child(sub),
    )
    .into_any_element()
}

/// The rail: the versions by day, and the keys of the view.
fn rail(app: &JadeApp, cx: &mut Context<JadeApp>, theme: &Theme) -> impl IntoElement {
    let t = &theme.kumo;
    let h = &app.history;
    let count = h.versions().len();
    let head = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(HEADER_H))
        .px(scale::SPACE_3)
        .border_b_1()
        .border_color(t.hairline)
        .child(
            div()
                .text_size(scale::TEXT_XS)
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(t.text_subtle)
                .child("VERSION HISTORY"),
        )
        .child(
            div()
                .font_family(crate::fonts::mono_family())
                .text_size(px(11.))
                .text_color(t.text_inactive)
                .child(if h.loading { String::new() } else { count.to_string() }),
        );
    let list = uniform_list(
        "history-versions",
        h.entries.len(),
        cx.processor(move |this, range: Range<usize>, _window, cx| {
            let theme = this.theme.clone();
            range.map(|ix| entry_row(this, ix, &theme, cx)).collect::<Vec<_>>()
        }),
    )
    .track_scroll(&h.list_scroll)
    .flex_1()
    .size_full();
    let key = |keys: &'static str, what: &'static str| {
        div()
            .flex()
            .flex_row()
            .gap(px(4.))
            .child(div().text_color(t.text_subtle).child(keys))
            .child(what)
    };
    let keys = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(28.))
        .px(scale::SPACE_3)
        .border_t_1()
        .border_color(t.hairline)
        .text_size(px(11.))
        .text_color(t.text_inactive)
        .whitespace_nowrap()
        .child(key("← →", "versions"))
        .child(key("J K", "changes"))
        .child(key("Space", "replay"));
    div()
        .flex()
        .flex_col()
        .flex_none()
        .w(px(RAIL_W))
        .h_full()
        .border_l_1()
        .border_color(t.hairline)
        .bg(rgb(theme.panel))
        .child(head)
        .child(list)
        .child(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_keeps_context_and_folds_the_rest() {
        let none = HashSet::new();
        // 30 lines, with changes at lines 10 and 20..22.
        let hunks = vec![10..11, 20..22];
        let rows = fold_rows(30, &hunks, true, &none);
        assert_eq!(rows[0], Row::Gap { from: 0, count: 7 });
        assert_eq!(rows[1], Row::Line(7));
        assert_eq!(rows[7], Row::Line(13));
        // The three lines between the two contexts are too few to fold.
        assert_eq!(rows[8], Row::Line(14));
        assert_eq!(*rows.last().unwrap(), Row::Gap { from: 25, count: 5 });
        assert_eq!(hunk_rows(&rows, &hunks), vec![4, 14]);

        // With no fold, and with no change, every line has a row.
        assert_eq!(fold_rows(30, &hunks, false, &none).len(), 30);
        assert_eq!(fold_rows(30, &[], true, &none).len(), 30);

        // An opened run shows its lines.
        let open: HashSet<usize> = [0].into_iter().collect();
        let rows = fold_rows(30, &hunks, true, &open);
        assert_eq!(rows[0], Row::Line(0));
        assert_eq!(rows[7], Row::Line(7));
        assert_eq!(hunk_rows(&rows, &hunks), vec![10, 20]);
    }

    #[test]
    fn fold_joins_changes_that_are_near() {
        let none = HashSet::new();
        // The context of the two changes overlaps: no line shows twice.
        let hunks = vec![15..16, 18..19];
        let rows = fold_rows(40, &hunks, true, &none);
        let lines: Vec<usize> = rows
            .iter()
            .filter_map(|r| match r {
                Row::Line(i) => Some(*i),
                Row::Gap { .. } => None,
            })
            .collect();
        assert_eq!(lines, (12..22).collect::<Vec<_>>());
        // The ten lines, and one fold on each side.
        assert_eq!(rows.len(), 12);
    }

    #[test]
    fn the_selection_is_text_with_no_signs() {
        let lines = git_history::diff_lines("one\ntwo\n\nfour\n", "one\n2\n\nfour\n");
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["one", "two", "2", "", "four"]);
        let spot = |line, byte| Spot { line, byte };
        assert_eq!(text_between(&lines, spot(0, 1), spot(1, 2)), "ne\ntw");
        assert_eq!(text_between(&lines, spot(1, 1), spot(1, 3)), "wo");
        assert_eq!(text_between(&lines, spot(2, 1), spot(4, 0)), "\n\n");
        assert_eq!(text_between(&lines, spot(0, 0), spot(4, 4)), "one\ntwo\n2\n\nfour");

        // The ends come in reading order for a drag in each direction.
        let sel = |anchor, head| TextSel { anchor, head }.ends();
        let ends = sel(spot(3, 0), spot(1, 2));
        assert_eq!(ends, Some((spot(1, 2), spot(3, 0))));
        assert_eq!(sel(spot(1, 2), spot(1, 2)), None);
        // The part of each line, and whether its newline is selected too.
        assert_eq!(selected_part(ends, 0, 3), (None, false));
        assert_eq!(selected_part(ends, 1, 3), (Some(2..3), true));
        assert_eq!(selected_part(ends, 2, 1), (Some(0..1), true));
        assert_eq!(selected_part(ends, 3, 0), (None, false));
        assert_eq!(selected_part(None, 1, 3), (None, false));
    }

    #[test]
    fn a_wash_on_a_mark_keeps_the_two() {
        let c = |r: f32, a: f32| Rgba { r, g: 0., b: 0., a };
        // On nothing, the top color stays. An opaque color stays opaque.
        assert_eq!(over(c(0.5, 0.2), CLEAR), c(0.5, 0.2));
        assert_eq!(over(CLEAR, CLEAR), CLEAR);
        let both = over(c(1.0, 0.5), c(0.0, 1.0));
        assert_eq!((both.r, both.a), (0.5, 1.0));
        // Two thin colors give a color that is less thin.
        let a = over(c(1.0, 0.18), c(1.0, 0.28)).a;
        assert!((a - 0.4096).abs() < 1e-5, "{a}");
    }

    #[test]
    fn outside_has_the_sign_of_the_side() {
        assert_eq!(outside(5.0, 0.0, 10.0), 0.0);
        assert_eq!(outside(-3.0, 0.0, 10.0), -3.0);
        assert_eq!(outside(14.0, 0.0, 10.0), 4.0);
    }

    #[test]
    fn slots_sit_at_the_right_end() {
        // Four slots in 400 px: each takes the maximum width.
        let (x0, w) = strip_layout(400.0, 4);
        assert_eq!((x0, w), (400.0 - 4.0 * MAX_SLOT_W, MAX_SLOT_W));
        assert_eq!(slot_at(399.0, 400.0, 4), 3);
        assert_eq!(slot_at(x0 + 1.0, 400.0, 4), 0);
        // A point left of the first slot, or right of the last one.
        assert_eq!(slot_at(0.0, 400.0, 4), 0);
        assert_eq!(slot_at(900.0, 400.0, 4), 3);
        // Many slots share the width.
        let (x0, w) = strip_layout(400.0, 100);
        assert_eq!((x0, w), (0.0, 4.0));
        assert_eq!(slot_at(202.0, 400.0, 100), 50);
    }

    #[test]
    fn ticks_use_a_log_scale() {
        assert_eq!(tick_h(0, 100), 0.0);
        assert_eq!(tick_h(100, 100), TICK_MAX);
        let (small, mid) = (tick_h(1, 100), tick_h(10, 100));
        assert!(small >= 2.0 && small < mid && mid < TICK_MAX);
    }

    #[test]
    fn file_sizes_are_a_running_sum() {
        // A file of 5 lines grows by 2, loses 4, then a merge changes nothing.
        assert_eq!(file_sizes(&[(5, 0), (4, 2), (0, 4), (0, 0)]), vec![5, 7, 3, 3]);
        assert!(file_sizes(&[]).is_empty());
    }

    #[test]
    fn minimal_edit_trims_the_common_ends() {
        let (r, with) = minimal_edit("one two three", "one 2 three");
        assert_eq!((r, with), (4..7, "2"));
        let (r, with) = minimal_edit("same", "same");
        assert_eq!((r.len(), with), (0, ""));
        let (r, with) = minimal_edit("", "new");
        assert_eq!((r, with), (0..0, "new"));
        let (r, with) = minimal_edit("abc", "");
        assert_eq!((r, with), (0..3, ""));
        // The ends stay on char boundaries: é and è share their first byte.
        let (old, new) = ("café!", "cafè!");
        let (r, with) = minimal_edit(old, new);
        assert_eq!((&old[r], with), ("é", "è"));
        // A repeat does not make the two ends overlap.
        let (r, with) = minimal_edit("aa", "aaa");
        let mut text = "aa".to_string();
        text.replace_range(r, with);
        assert_eq!(text, "aaa");
    }

    #[test]
    fn entries_group_the_versions_by_day() {
        let day = 86_400;
        // Noon in the time zone of this machine, so an hour before it is
        // the same day in each zone.
        let base = 400 * day;
        let l = jade_log::time::local(base);
        let now = base - (l.hour * 3600 + l.minute * 60 + l.second) as i64 + 12 * 3600;
        let v = |time: i64| Version {
            sha: format!("{time:040}"),
            short: String::new(),
            author: String::new(),
            time,
            subject: String::new(),
            path: PathBuf::new(),
        };
        // Two versions on one day, and one version three days before.
        let versions = vec![v(now - 3600), v(now - 7200), v(now - 3 * day)];
        let entries = build_entries(&versions, now);
        assert_eq!(entries[0], Entry::Working);
        assert!(matches!(entries[1], Entry::Day(_)));
        assert_eq!(entries[2..4], [Entry::Version(0), Entry::Version(1)]);
        assert!(matches!(entries[4], Entry::Day(_)));
        assert_eq!(entries[5], Entry::Version(2));
        assert_eq!(entries.len(), 6);
    }
}
