//! PDF viewer: a `.pdf` tab shows its pages, one page at a time, with a page
//! flipper.
//!
//! [`crate::pdf`] draws the pages with CoreGraphics. The tab keeps an empty
//! text buffer: the bytes of a PDF are not text, and nothing writes them
//! back to the file.
//!
//! The bar above the page holds the flipper (previous, next, "3 / 12", and a
//! track that moves through a long document) and the zoom controls (out, in,
//! fit page, fit width). The keys: ← → and Page Up / Page Down flip, ↑ ↓ and
//! Space move in a page that does not fit and flip at its edge, Home and End
//! go to the first and the last page, ⌘+ ⌘- ⌘0 zoom. The wheel moves in the
//! page; at an edge of the page, the next push flips. A pinch zooms.
//!
//! Speed: CoreGraphics opens the file and draws each page on the background
//! executor. `JadeApp::pdf_prepare`, at the top of a render, starts at most
//! one job for each document on screen: the current page at the pixel size
//! of its box, then the page after it and the page before it, so a flip
//! shows a page that is ready. While a page at a new size is not ready, the
//! view stretches the last image of that page.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use gpui::{
    canvas, div, prelude::*, px, relative, rgb, AnyElement, Bounds, Context, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, ScrollDelta,
    ScrollWheelEvent, TouchPhase, Window,
};

use crate::app::JadeApp;
use crate::kumo::{self, scale};
use crate::pdf::{PageBitmap, PdfDoc};
use crate::theme::Theme;

pub use crate::pdf::is_pdf;

/// Canvas between the page and the edges of the view, in px.
pub const MARGIN: f32 = 16.0;
pub const MIN_SCALE: f32 = 0.1;
pub const MAX_SCALE: f32 = 8.0;
/// The zoom buttons step through these scales. 1.0 is one PDF point per px.
const ZOOM_LADDER: [f32; 15] = [
    0.1, 0.25, 0.33, 0.5, 0.67, 0.75, 0.9, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0, 6.0, 8.0,
];
/// The largest page bitmap. A larger box gets a bitmap of this size, and the
/// GPU stretches it.
const MAX_PIXELS: f64 = 16_000_000.0;
const MAX_SIDE: f64 = 8192.0;
/// The next and the previous page are drawn ahead only while the bitmap of
/// the current page is at most this large (32 MB).
const AHEAD_MAX_PIXELS: f64 = 8_000_000.0;
/// One line of a mouse wheel, in px.
const WHEEL_LINE_PX: f32 = 48.0;
/// A push of this many px past an edge of the page flips.
const FLIP_PX: f32 = 48.0;
/// Wheel events this far apart are two gestures.
const GESTURE_GAP_MS: u64 = 200;
/// An arrow key moves a page that does not fit by this many px.
const KEY_STEP_PX: f32 = 48.0;
/// The height of the bar above the page.
const BAR_H: f32 = 30.0;

// ── geometry ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum PdfZoom {
    /// The whole page is in the view.
    #[default]
    FitPage,
    /// The page is as wide as the view.
    FitWidth,
    /// Px for each PDF point.
    Scale(f32),
}

/// Where the page is in its view. All values are px; `left` and `top` are
/// relative to the view.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageLayout {
    pub scale: f32,
    pub w: f32,
    pub h: f32,
    pub left: f32,
    pub top: f32,
    /// The scroll offset, inside its limits.
    pub scroll: (f32, f32),
    pub max_scroll: (f32, f32),
}

/// Px for each PDF point of a `page` (points) in a `view` (px).
pub fn scale_for(page: (f32, f32), view: (f32, f32), zoom: PdfZoom) -> f32 {
    let avail_w = (view.0 - 2.0 * MARGIN).max(1.0);
    let avail_h = (view.1 - 2.0 * MARGIN).max(1.0);
    let scale = match zoom {
        PdfZoom::FitPage => (avail_w / page.0).min(avail_h / page.1),
        PdfZoom::FitWidth => avail_w / page.0,
        PdfZoom::Scale(s) => s,
    };
    scale.clamp(MIN_SCALE, MAX_SCALE)
}

/// Put a `page` (points) in a `view` (px). A page that fits on an axis sits
/// in the middle of it. A page that does not fit scrolls there, with
/// [`MARGIN`] of canvas at each end.
pub fn layout(page: (f32, f32), view: (f32, f32), zoom: PdfZoom, scroll: (f32, f32)) -> PageLayout {
    let scale = scale_for(page, view, zoom);
    // Whole px, so the bitmap maps one to one onto the screen.
    let w = (page.0 * scale).round().max(1.0);
    let h = (page.1 * scale).round().max(1.0);
    let axis = |size: f32, view: f32, scroll: f32| {
        let max = (size + 2.0 * MARGIN - view).max(0.0);
        // `max` and `min`, not `clamp`: a NaN offset becomes 0.
        let scroll = scroll.max(0.0).min(max);
        let origin = if max > 0.0 {
            MARGIN - scroll
        } else {
            ((view - size) / 2.0).floor()
        };
        (origin, scroll, max)
    };
    let (left, sx, max_x) = axis(w, view.0, scroll.0);
    let (top, sy, max_y) = axis(h, view.1, scroll.1);
    PageLayout {
        scale,
        w,
        h,
        left,
        top,
        scroll: (sx, sy),
        max_scroll: (max_x, max_y),
    }
}

/// The bitmap size for a page box of `w` x `h` px on a display with
/// `scale_factor` device pixels for each px.
pub fn pixel_size(w: f32, h: f32, scale_factor: f32) -> (u32, u32) {
    let mut pw = (w * scale_factor) as f64;
    let mut ph = (h * scale_factor) as f64;
    let over = (pw * ph / MAX_PIXELS)
        .sqrt()
        .max(pw / MAX_SIDE)
        .max(ph / MAX_SIDE);
    if over > 1.0 {
        pw /= over;
        ph /= over;
    }
    (pw.round().max(1.0) as u32, ph.round().max(1.0) as u32)
}

/// The next scale of the zoom ladder above (`up`) or below `current`.
pub fn zoom_step(current: f32, up: bool) -> f32 {
    let next = if up {
        ZOOM_LADDER.iter().copied().find(|s| *s > current * 1.01)
    } else {
        ZOOM_LADDER
            .iter()
            .rev()
            .copied()
            .find(|s| *s < current * 0.99)
    };
    next.unwrap_or(if up { MAX_SCALE } else { MIN_SCALE })
}

/// The page (from 0) under window x `x` on a track at `track_x` that is
/// `track_w` wide, for a document of `count` pages.
pub fn scrub_page(x: f32, track_x: f32, track_w: f32, count: usize) -> usize {
    if count < 2 || track_w <= 0.0 {
        return 0;
    }
    let share = ((x - track_x) / track_w).clamp(0.0, 1.0);
    (share * (count - 1) as f32).round() as usize
}

/// Turns wheel pushes past an edge of the page into page flips.
///
/// A trackpad gesture does one thing: it moves in the page, or it flips one
/// page. So a move that comes to the end of a page stops there, and its
/// momentum does not go through the next pages. A mouse wheel has no
/// gestures: each notch past the edge flips.
#[derive(Debug, Default)]
pub struct WheelFlip {
    /// Push past the edge so far, in px. Positive is toward the next page.
    over: f32,
    /// This gesture moved in the page or flipped already.
    spent: bool,
    last_ms: u64,
}

impl WheelFlip {
    /// Take one wheel event. `moved` says that the page took part of the
    /// delta, and `push` is the part that it could not take. Returns the
    /// flip: -1, 0, or 1.
    pub fn feed(
        &mut self,
        moved: bool,
        push: f32,
        precise: bool,
        started: bool,
        now_ms: u64,
    ) -> i32 {
        if started || now_ms.saturating_sub(self.last_ms) > GESTURE_GAP_MS {
            self.over = 0.0;
            self.spent = false;
        }
        self.last_ms = now_ms;
        if moved {
            self.over = 0.0;
            self.spent = precise;
        }
        if push == 0.0 || self.spent {
            return 0;
        }
        if self.over * push < 0.0 {
            self.over = 0.0;
        }
        self.over += push;
        if self.over.abs() < FLIP_PX {
            return 0;
        }
        let flip = if self.over > 0.0 { 1 } else { -1 };
        self.over = 0.0;
        self.spent = precise;
        flip
    }
}

// ── app state ───────────────────────────────────────────────────────────────

/// The key of a drawn page: the page (from 0) and its bitmap size.
type PageKey = (usize, u32, u32);

/// The time and the size of a file, to see that it changed on disk.
type Stamp = (SystemTime, u64);

fn file_stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

struct PageImage {
    key: PageKey,
    /// The document generation that drew it.
    gen: u64,
    image: Arc<gpui::RenderImage>,
}

#[derive(Default)]
enum Load {
    /// Not open. The next render of the tab opens the file.
    #[default]
    Idle,
    Opening,
    Ready(Arc<PdfDoc>),
    /// The message for the user.
    Failed(String),
}

/// Background work for one document.
enum Job {
    Open {
        gen: u64,
    },
    Draw {
        doc: Arc<PdfDoc>,
        gen: u64,
        key: PageKey,
    },
}

/// The view state of one PDF file. It stays when the tab closes, so a later
/// open of the file shows the same page.
#[derive(Default)]
pub struct PdfDocState {
    load: Load,
    /// Counts the opens of the file. A job result of an older generation
    /// has no effect.
    gen: u64,
    stamp: Option<Stamp>,
    /// The current page, from 0.
    pub page: usize,
    pub zoom: PdfZoom,
    /// The scroll offset in px. [`layout`] puts it inside its limits; an
    /// infinite y means the bottom of the page.
    pub scroll: (f32, f32),
    images: Vec<PageImage>,
    /// The draw job in progress.
    pending: Option<PageKey>,
    /// Pages that did not draw. They are not tried again.
    bad: Vec<PageKey>,
    wheel: WheelFlip,
    /// The page view from its last paint: x, y, w, h in window px.
    pub view: Arc<Mutex<Option<[f32; 4]>>>,
    /// The flipper track from its last paint: x and w in window px.
    pub track: Arc<Mutex<Option<[f32; 2]>>>,
}

impl PdfDocState {
    fn doc(&self) -> Option<&Arc<PdfDoc>> {
        match &self.load {
            Load::Ready(doc) => Some(doc),
            _ => None,
        }
    }

    /// The number of pages; 0 while the document is not open.
    pub fn page_count(&self) -> usize {
        self.doc().map(|d| d.page_count()).unwrap_or(0)
    }

    /// The message of a failed open.
    pub fn error(&self) -> Option<&str> {
        match &self.load {
            Load::Failed(message) => Some(message),
            _ => None,
        }
    }

    fn view_size(&self) -> Option<(f32, f32)> {
        let view = (*self.view.lock().unwrap_or_else(|e| e.into_inner()))?;
        Some((view[2], view[3]))
    }

    /// The current page in the view. `None` before the document is open and
    /// before the first paint.
    pub fn layout(&self) -> Option<PageLayout> {
        let size = self.doc()?.page_size(self.page)?;
        Some(layout(size, self.view_size()?, self.zoom, self.scroll))
    }

    /// The drawn sizes of the pages in the cache, for tests.
    #[cfg(test)]
    pub fn image_keys(&self) -> Vec<(usize, u32, u32)> {
        self.images.iter().map(|i| i.key).collect()
    }

    fn has(&self, key: PageKey) -> bool {
        self.images
            .iter()
            .any(|i| i.gen == self.gen && i.key == key)
    }

    /// The image to paint for the current page: the newest one. The exact
    /// size is the newest when it is in the cache.
    fn shown_image(&self) -> Option<&Arc<gpui::RenderImage>> {
        let image = self.images.iter().rev().find(|i| i.key.0 == self.page)?;
        Some(&image.image)
    }

    /// Forget the open document: the file changed, or its tab closed. The
    /// images stay as stand-ins until [`plan`](Self::plan) replaces them.
    fn unload(&mut self) {
        self.load = Load::Idle;
        self.gen += 1;
        self.stamp = None;
        self.pending = None;
        self.bad.clear();
    }

    /// Decide the next job for a document on screen, and move the images
    /// that are no longer of use into `dropped`.
    fn plan(
        &mut self,
        scale_factor: f32,
        dropped: &mut Vec<Arc<gpui::RenderImage>>,
    ) -> Option<Job> {
        let doc = match &self.load {
            Load::Idle => {
                self.load = Load::Opening;
                return Some(Job::Open { gen: self.gen });
            }
            Load::Ready(doc) => doc.clone(),
            Load::Opening | Load::Failed(_) => return None,
        };
        self.page = self.page.min(doc.page_count().saturating_sub(1));
        let view = self.view_size()?;
        let zoom = self.zoom;
        let key_for = |page: usize| -> Option<PageKey> {
            let box_ = layout(doc.page_size(page)?, view, zoom, (0.0, 0.0));
            let (w, h) = pixel_size(box_.w, box_.h, scale_factor);
            Some((page, w, h))
        };
        // The current page, then the pages a flip goes to. At a high zoom
        // the bitmaps are large, and only the current page is kept.
        let mut wanted: Vec<PageKey> = Vec::with_capacity(3);
        wanted.extend(key_for(self.page));
        let ahead = wanted
            .first()
            .is_some_and(|(_, w, h)| *w as f64 * *h as f64 <= AHEAD_MAX_PIXELS);
        if ahead {
            wanted.extend(self.page.checked_add(1).and_then(key_for));
            wanted.extend(self.page.checked_sub(1).and_then(key_for));
        }

        // Keep the wanted images. While the current page has no image at the
        // wanted size, keep its newest other image as the stand-in.
        let gen = self.gen;
        let current = wanted.first().copied();
        let exact = current.is_some_and(|key| self.has(key));
        let stand_in = if exact {
            None
        } else {
            self.images.iter().rposition(|i| i.key.0 == self.page)
        };
        let mut kept = Vec::with_capacity(self.images.len());
        for (n, image) in std::mem::take(&mut self.images).into_iter().enumerate() {
            if (image.gen == gen && wanted.contains(&image.key)) || Some(n) == stand_in {
                kept.push(image);
            } else {
                dropped.push(image.image);
            }
        }
        self.images = kept;

        if self.pending.is_some() {
            return None;
        }
        let key = wanted
            .into_iter()
            .find(|key| !self.has(*key) && !self.bad.contains(key))?;
        self.pending = Some(key);
        Some(Job::Draw { doc, gen, key })
    }
}

#[derive(Default)]
pub struct PdfState {
    pub docs: HashMap<PathBuf, PdfDocState>,
    /// The document whose flipper track a drag moves.
    pub scrub: Option<PathBuf>,
    /// Images that left the cache. The next render takes them out of the
    /// sprite atlas, which does not free a texture by itself.
    dropped: Vec<Arc<gpui::RenderImage>>,
}

impl JadeApp {
    /// True when the active tab is a PDF: the focused pane shows pages and
    /// has no text to edit.
    pub fn pdf_active(&self) -> bool {
        self.editor.active_tab().is_some_and(|t| is_pdf(&t.path))
    }

    /// True when pane `idx` shows the pages of a PDF tab.
    pub fn pane_shows_pdf(&self, idx: usize) -> bool {
        self.pane_active_tab(idx).is_some_and(|t| is_pdf(&t.path))
    }

    /// Called at the top of a render: free what closed tabs and hidden tabs
    /// held, and start the next open or draw job of each PDF on screen.
    pub fn pdf_prepare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parked = self.panes.iter().filter_map(|p| p.editor.as_ref());
        let open: HashSet<PathBuf> = std::iter::once(&self.editor)
            .chain(parked)
            .flat_map(|e| e.tabs.iter())
            .filter(|t| is_pdf(&t.path))
            .map(|t| t.path.clone())
            .collect();
        if open.is_empty() && self.pdf.docs.is_empty() && self.pdf.dropped.is_empty() {
            return;
        }
        let shown: Vec<PathBuf> = (0..self.pane_count())
            .filter_map(|idx| self.pane_active_tab(idx))
            .filter(|t| is_pdf(&t.path))
            .map(|t| t.path.clone())
            .collect();
        // The find bar belongs to the editor body, which is off screen. An
        // open bar also keeps the keyboard from the page view.
        if self.pdf_active() && self.find.is_some() {
            self.find = None;
            self.pending_editor_focus = true;
        }

        let scale_factor = window.scale_factor();
        let mut jobs = Vec::new();
        let pdf = &mut self.pdf;
        if pdf.scrub.as_ref().is_some_and(|p| !shown.contains(p)) {
            pdf.scrub = None;
        }
        for (path, st) in pdf.docs.iter_mut() {
            if shown.contains(path) {
                continue;
            }
            // A hidden tab keeps its document but no page images. A closed
            // tab keeps only its page number and its zoom.
            pdf.dropped.extend(st.images.drain(..).map(|i| i.image));
            if !open.contains(path) && !matches!(st.load, Load::Idle) {
                st.unload();
            }
        }
        for path in shown {
            let st = pdf.docs.entry(path.clone()).or_default();
            if let Some(job) = st.plan(scale_factor, &mut pdf.dropped) {
                jobs.push((path, job));
            }
        }
        for image in std::mem::take(&mut pdf.dropped) {
            cx.drop_image(image, Some(window));
        }
        for (path, job) in jobs {
            self.pdf_spawn(path, job, cx);
        }
    }

    /// Run `job` on the background executor and apply its result here.
    fn pdf_spawn(&mut self, path: PathBuf, job: Job, cx: &mut Context<Self>) {
        match job {
            Job::Open { gen } => {
                let file = path.clone();
                let work = cx
                    .background_executor()
                    .spawn(async move { (file_stamp(&file), PdfDoc::open(&file)) });
                cx.spawn(async move |this, cx| {
                    let (stamp, result) = work.await;
                    let _ = this.update(cx, |app, cx| {
                        app.pdf_opened(&path, gen, stamp, result);
                        cx.notify();
                    });
                })
                .detach();
            }
            Job::Draw { doc, gen, key } => {
                let work = cx
                    .background_executor()
                    .spawn(async move { doc.render(key.0, key.1, key.2) });
                cx.spawn(async move |this, cx| {
                    let bitmap = work.await;
                    let _ = this.update(cx, |app, cx| {
                        app.pdf_drawn(&path, gen, key, bitmap);
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    fn pdf_opened(
        &mut self,
        path: &Path,
        gen: u64,
        stamp: Option<Stamp>,
        result: Result<PdfDoc, String>,
    ) {
        let Some(st) = self.pdf.docs.get_mut(path) else {
            return;
        };
        if st.gen != gen || !matches!(st.load, Load::Opening) {
            return;
        }
        st.stamp = stamp;
        st.load = match result {
            Ok(doc) => Load::Ready(Arc::new(doc)),
            Err(message) => Load::Failed(message),
        };
    }

    fn pdf_drawn(&mut self, path: &Path, gen: u64, key: PageKey, bitmap: Option<PageBitmap>) {
        let Some(st) = self.pdf.docs.get_mut(path) else {
            return;
        };
        if st.gen != gen {
            return;
        }
        st.pending = None;
        let image = bitmap
            .and_then(|b| image::RgbaImage::from_raw(b.w, b.h, b.bgra))
            .map(|buf| gpui::RenderImage::new(smallvec::smallvec![image::Frame::new(buf)]));
        match image {
            Some(image) => st.images.push(PageImage {
                key,
                gen,
                image: Arc::new(image),
            }),
            None => st.bad.push(key),
        }
    }

    /// The files on disk changed: a PDF that a build wrote again opens again
    /// at the same page. Its old image stays until the new one is ready.
    pub fn pdf_refresh_from_disk(&mut self) {
        for (path, st) in self.pdf.docs.iter_mut() {
            let loaded = matches!(st.load, Load::Ready(_) | Load::Failed(_));
            if loaded && file_stamp(path) != st.stamp {
                st.unload();
            }
        }
    }

    /// Flip `delta` pages. A flip back with `land_bottom` shows the end of
    /// the page, the way a reader comes to it. Returns false at the first
    /// and the last page.
    pub fn pdf_flip(&mut self, path: &Path, delta: i64, land_bottom: bool) -> bool {
        let Some(st) = self.pdf.docs.get_mut(path) else {
            return false;
        };
        let last = st.page_count().saturating_sub(1) as i64;
        let to = (st.page as i64).saturating_add(delta).clamp(0, last) as usize;
        if to == st.page {
            return false;
        }
        st.page = to;
        st.scroll.1 = if land_bottom { f32::INFINITY } else { 0.0 };
        true
    }

    /// Go to `page` (from 0); a page past the end is the last page.
    pub fn pdf_go_to(&mut self, path: &Path, page: usize) {
        let Some(st) = self.pdf.docs.get_mut(path) else {
            return;
        };
        let page = page.min(st.page_count().saturating_sub(1));
        if page != st.page {
            st.page = page;
            st.scroll.1 = 0.0;
        }
    }

    pub fn pdf_set_zoom(&mut self, path: &Path, zoom: PdfZoom) {
        if let Some(st) = self.pdf.docs.get_mut(path) {
            st.zoom = zoom;
        }
    }

    /// Zoom to `scale` px for each point. The point of the page in the
    /// middle of the view stays there.
    pub fn pdf_zoom_to(&mut self, path: &Path, scale: f32) {
        let Some(st) = self.pdf.docs.get_mut(path) else {
            return;
        };
        let scale = scale.clamp(MIN_SCALE, MAX_SCALE);
        if let (Some(old), Some(view)) = (st.layout(), st.view_size()) {
            let grow = scale / old.scale;
            // The share of the page at the middle of the view, per axis.
            let middle = |scroll: f32, max: f32, view: f32, size: f32| {
                if max > 0.0 {
                    (scroll + view / 2.0 - MARGIN) / size
                } else {
                    0.5
                }
            };
            let mx = middle(old.scroll.0, old.max_scroll.0, view.0, old.w);
            let my = middle(old.scroll.1, old.max_scroll.1, view.1, old.h);
            st.scroll = (
                mx * old.w * grow + MARGIN - view.0 / 2.0,
                my * old.h * grow + MARGIN - view.1 / 2.0,
            );
        }
        st.zoom = PdfZoom::Scale(scale);
    }

    /// One step of the zoom buttons.
    pub fn pdf_zoom_step(&mut self, path: &Path, up: bool) {
        let current = self.pdf.docs.get(path).and_then(|st| st.layout());
        let current = current.map(|l| l.scale).unwrap_or(1.0);
        self.pdf_zoom_to(path, zoom_step(current, up));
    }

    /// A pinch, or a wheel with ⌘: zoom by `factor`.
    pub fn pdf_zoom_by(&mut self, path: &Path, factor: f32) {
        let current = self.pdf.docs.get(path).and_then(|st| st.layout());
        if let Some(current) = current {
            self.pdf_zoom_to(path, current.scale * factor);
        }
    }

    /// One wheel event over the page: `dx` and `dy` are the content deltas
    /// in px. The page moves as far as it can; a push past an edge is for
    /// [`WheelFlip`].
    pub fn pdf_wheel(&mut self, path: &Path, dx: f32, dy: f32, precise: bool, started: bool) {
        let now = self.now_ms();
        let Some(st) = self.pdf.docs.get_mut(path) else {
            return;
        };
        let Some(lay) = st.layout() else {
            return;
        };
        let want = (lay.scroll.0 - dx, lay.scroll.1 - dy);
        let to = (
            want.0.clamp(0.0, lay.max_scroll.0),
            want.1.clamp(0.0, lay.max_scroll.1),
        );
        let moved = (to.0 - lay.scroll.0).abs() > 0.01 || (to.1 - lay.scroll.1).abs() > 0.01;
        st.scroll = to;
        // A sideways swipe flips too, like a page of a book.
        let (push_x, push_y) = (want.0 - to.0, want.1 - to.1);
        let push = if push_x.abs() > push_y.abs() {
            push_x
        } else {
            push_y
        };
        let flip = st.wheel.feed(moved, push, precise, started, now);
        if flip != 0 {
            self.pdf_flip(path, flip as i64, flip < 0);
        }
    }

    /// ↑ ↓ and Space: move `dy` px in a page that does not fit, and flip at
    /// its edge.
    fn pdf_step(&mut self, path: &Path, dy: f32) {
        let Some(st) = self.pdf.docs.get_mut(path) else {
            return;
        };
        if let Some(lay) = st.layout() {
            let to = (lay.scroll.1 + dy).clamp(0.0, lay.max_scroll.1);
            if (to - lay.scroll.1).abs() > 0.5 {
                st.scroll = (lay.scroll.0, to);
                return;
            }
        }
        self.pdf_flip(path, if dy > 0.0 { 1 } else { -1 }, dy < 0.0);
    }

    /// A press or a drag on the flipper track at window x `x`.
    pub fn pdf_scrub_to(&mut self, x: f32) {
        let Some(path) = self.pdf.scrub.clone() else {
            return;
        };
        let track = self
            .pdf
            .docs
            .get(&path)
            .and_then(|st| *st.track.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some([track_x, track_w]) = track {
            let count = self.pdf.docs.get(&path).map_or(0, |st| st.page_count());
            self.pdf_go_to(&path, scrub_page(x, track_x, track_w, count));
        }
    }

    /// The keys of the focused PDF tab. Returns true when the key is used.
    pub fn pdf_key(&mut self, ks: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        let Some(path) = self.editor.active_tab().map(|t| t.path.clone()) else {
            return false;
        };
        let m = ks.modifiers;
        let key = ks.key.as_str();
        if m.platform && !m.control && !m.alt {
            match key {
                "w" => {
                    if let Some(i) = self.editor.active {
                        self.close_tab(i);
                    }
                }
                "\\" => {
                    self.split_pane();
                    self.schedule_ui_save(cx);
                }
                "=" | "+" => self.pdf_zoom_step(&path, true),
                "-" => self.pdf_zoom_step(&path, false),
                "0" => self.pdf_set_zoom(&path, PdfZoom::FitPage),
                "up" => self.pdf_go_to(&path, 0),
                "down" => self.pdf_go_to(&path, usize::MAX),
                // These act on the text of a tab, and a PDF tab has no text.
                "s" | "z" | "x" | "v" | "f" | "backspace" => {}
                "a" if !m.shift => {}
                // The other chords (quick open, the panels) are global.
                _ => return false,
            }
            return true;
        }
        if m.control || m.alt || m.function {
            return false;
        }
        let view_h = self.pdf.docs.get(&path).and_then(|st| st.view_size());
        let screen = view_h.map_or(KEY_STEP_PX, |v| (v.1 * 0.9).max(KEY_STEP_PX));
        match key {
            "left" | "pageup" => {
                self.pdf_flip(&path, -1, false);
            }
            "right" | "pagedown" => {
                self.pdf_flip(&path, 1, false);
            }
            "up" => self.pdf_step(&path, -KEY_STEP_PX),
            "down" => self.pdf_step(&path, KEY_STEP_PX),
            "space" if m.shift => self.pdf_step(&path, -screen),
            "space" => self.pdf_step(&path, screen),
            "home" => self.pdf_go_to(&path, 0),
            "end" => self.pdf_go_to(&path, usize::MAX),
            _ => return false,
        }
        true
    }
}

// ── view ────────────────────────────────────────────────────────────────────

/// The page view of the PDF tab in pane `idx`, in place of the editor body.
/// The focused pane takes the keys; a click in another pane focuses it.
pub fn pane_body(
    app: &JadeApp,
    idx: usize,
    cx: &mut Context<JadeApp>,
    theme: &Theme,
) -> AnyElement {
    let t = &theme.kumo;
    let Some(path) = app.pane_active_tab(idx).map(|tab| tab.path.clone()) else {
        return div().into_any_element();
    };
    let end_scrub =
        |a: &mut JadeApp, _e: &MouseUpEvent, _w: &mut Window, cx: &mut Context<JadeApp>| {
            if a.pdf.scrub.take().is_some() {
                cx.notify();
            }
        };
    let mut body = div()
        .id(("pdf-body", idx))
        .debug_selector(|| "pdf-body".into())
        .flex()
        .flex_col()
        .flex_1()
        .size_full()
        .min_h(px(0.))
        .bg(t.canvas)
        .text_size(scale::TEXT_XS)
        .text_color(t.text_default)
        .font_family(crate::fonts::ui_family())
        // A drag that starts on the track goes on over the whole view.
        .on_mouse_move(cx.listener(|a: &mut JadeApp, e: &MouseMoveEvent, _w, cx| {
            if a.pdf.scrub.is_none() {
                return;
            }
            if e.pressed_button != Some(MouseButton::Left) {
                a.pdf.scrub = None;
            } else {
                a.pdf_scrub_to(f32::from(e.position.x));
            }
            cx.notify();
        }))
        .on_mouse_up(MouseButton::Left, cx.listener(end_scrub))
        .on_mouse_up_out(MouseButton::Left, cx.listener(end_scrub));
    if idx == app.focused_pane() {
        let handle = app
            .editor_focus
            .clone()
            .unwrap_or_else(|| cx.focus_handle());
        let focus = handle.clone();
        body = body
            .track_focus(&handle)
            .on_key_down(cx.listener(|a: &mut JadeApp, ev: &KeyDownEvent, _w, cx| {
                if a.pdf_key(&ev.keystroke, cx) {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_a: &mut JadeApp, _e: &MouseDownEvent, window, cx| {
                    window.focus(&focus, cx);
                }),
            );
    } else {
        body = body.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |a: &mut JadeApp, _e: &MouseDownEvent, _w, cx| {
                a.focus_pane(idx);
                cx.notify();
            }),
        );
    }
    let st = app.pdf.docs.get(&path);
    // The bar has its height before the document is open too. The page view
    // thus has its final size at the first paint, and the first page is
    // drawn one time.
    body = match st.filter(|st| st.page_count() > 0) {
        Some(st) => body.child(bar(st, &path, idx, theme, cx)),
        None => body.child(div().flex_none().h(px(BAR_H))),
    };
    body.child(page_view(st, &path, idx, theme, cx))
        .into_any_element()
}

/// The bar above the page: the flipper on the left, the zoom on the right.
fn bar(
    st: &PdfDocState,
    path: &Path,
    idx: usize,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> impl IntoElement {
    let t = &theme.kumo;
    let count = st.page_count();
    let flip = |id: &'static str, icon: &'static str, delta: i64, cx: &mut Context<JadeApp>| {
        let to = st.page as i64 + delta;
        let enabled = to >= 0 && to < count as i64;
        let path = path.to_path_buf();
        kumo::Button::icon_only((id, idx), icon)
            .size(kumo::Size::Sm)
            .variant(kumo::ButtonVariant::Ghost)
            .ink(if enabled {
                t.text_subtle
            } else {
                t.text_inactive
            })
            .disabled(!enabled)
            .render(t)
            .debug_selector(move || id.into())
            .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
                a.pdf_flip(&path, delta, false);
                cx.notify();
            }))
    };
    let zoom = |id: &'static str, icon: &'static str, up: bool, cx: &mut Context<JadeApp>| {
        let path = path.to_path_buf();
        kumo::Button::icon_only((id, idx), icon)
            .size(kumo::Size::Sm)
            .variant(kumo::ButtonVariant::Ghost)
            .ink(t.text_subtle)
            .render(t)
            .debug_selector(move || id.into())
            .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
                a.pdf_zoom_step(&path, up);
                cx.notify();
            }))
    };
    let percent = st
        .layout()
        .map(|l| format!("{:.0}%", l.scale * 100.0))
        .unwrap_or_default();
    // The label keeps its width through the pages of one document.
    let digits = count.to_string().len() as f32;
    let prev = flip("pdf-prev", "chevron-left", -1, cx);
    let next = flip("pdf-next", "chevron-right", 1, cx);
    let out = zoom("pdf-zoom-out", "minus", false, cx);
    let in_ = zoom("pdf-zoom-in", "plus", true, cx);
    let mut row = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(scale::SPACE_1)
        .h(px(BAR_H))
        .px(scale::SPACE_2)
        .child(prev)
        .child(next)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_none()
                .justify_center()
                .gap(scale::SPACE_1)
                .min_w(px(digits * 14.0 + 22.0))
                .font_family(crate::fonts::mono_family())
                .child(format!("{}", st.page + 1))
                .child(div().text_color(t.text_subtle).child(format!("/ {count}"))),
        );
    row = if count > 1 {
        row.child(track(st, path, idx, theme, cx))
    } else {
        row.child(div().flex_1())
    };
    row.child(out)
        .child(
            div()
                .flex_none()
                .w(px(40.))
                .flex()
                .justify_center()
                .font_family(crate::fonts::mono_family())
                .text_color(t.text_subtle)
                .child(percent),
        )
        .child(in_)
        .child(fit_toggle(
            st,
            path,
            idx,
            "Fit page",
            PdfZoom::FitPage,
            theme,
            cx,
        ))
        .child(fit_toggle(
            st,
            path,
            idx,
            "Fit width",
            PdfZoom::FitWidth,
            theme,
            cx,
        ))
}

/// The flipper track: a hairline as long as the document with a mark at the
/// current page. A press or a drag goes to the page under the pointer.
fn track(
    st: &PdfDocState,
    path: &Path,
    idx: usize,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> impl IntoElement {
    let t = &theme.kumo;
    let share = st.page as f32 / (st.page_count() - 1).max(1) as f32;
    let store = st.track.clone();
    let measure = canvas(
        move |_, _, _| {},
        move |b: Bounds<Pixels>, _, _window, _cx| {
            *store.lock().unwrap_or_else(|e| e.into_inner()) =
                Some([f32::from(b.origin.x), f32::from(b.size.width)]);
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full();
    let path = path.to_path_buf();
    // The mark is 2px wide; the rail ends 1px in, so the mark stays inside.
    div()
        .id(("pdf-track", idx))
        .flex_1()
        .h_full()
        .min_w(px(24.))
        .px(scale::SPACE_2)
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |a: &mut JadeApp, e: &MouseDownEvent, _w, cx| {
                a.pdf.scrub = Some(path.clone());
                a.pdf_scrub_to(f32::from(e.position.x));
                cx.notify();
            }),
        )
        .child(
            div()
                .debug_selector(|| "pdf-track".into())
                .relative()
                .size_full()
                .child(measure)
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .top(px(BAR_H / 2.0))
                        .h(px(1.))
                        .bg(t.line),
                )
                .child(
                    div()
                        .absolute()
                        .left(relative(share))
                        .ml(px(-1.))
                        .top(px(BAR_H / 2.0 - 5.0))
                        .w(px(2.))
                        .h(px(11.))
                        .bg(t.brand),
                ),
        )
}

/// One side of the fit pair: an underline trigger in the dress of a tab.
fn fit_toggle(
    st: &PdfDocState,
    path: &Path,
    idx: usize,
    label: &'static str,
    zoom: PdfZoom,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> impl IntoElement {
    let t = &theme.kumo;
    let on = st.zoom == zoom;
    let hover_bg = t.tint;
    let path = path.to_path_buf();
    let mut b = div()
        .id((label, idx))
        .debug_selector(move || label.into())
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .h_full()
        .px(scale::SPACE_2)
        .cursor_pointer()
        .text_color(if on { t.text_default } else { t.text_subtle })
        .on_click(cx.listener(move |a: &mut JadeApp, _e, _w, cx| {
            a.pdf_set_zoom(&path, zoom);
            cx.notify();
        }))
        .child(label);
    if on {
        b = b.font_weight(gpui::FontWeight::MEDIUM).child(
            div()
                .absolute()
                .bottom_0()
                .left_0()
                .right_0()
                .h(px(2.))
                .bg(t.brand),
        );
    } else {
        b = b.hover(move |s| s.bg(hover_bg));
    }
    b
}

/// The page on the canvas. The view measures itself at each paint, because
/// the size of the page box comes from the size of the view.
fn page_view(
    st: Option<&PdfDocState>,
    path: &Path,
    idx: usize,
    theme: &Theme,
    cx: &mut Context<JadeApp>,
) -> impl IntoElement {
    let t = &theme.kumo;
    let mut view = div()
        .id(("pdf-view", idx))
        .debug_selector(|| "pdf-view".into())
        .relative()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .overflow_hidden();
    let Some(st) = st else {
        return view;
    };
    let store = st.view.clone();
    view = view.child(
        canvas(
            move |_, _, _| {},
            move |b: Bounds<Pixels>, _, window: &mut Window, _cx| {
                let now = [
                    f32::from(b.origin.x),
                    f32::from(b.origin.y),
                    f32::from(b.size.width),
                    f32::from(b.size.height),
                ];
                let old = store.lock().unwrap_or_else(|e| e.into_inner()).replace(now);
                // The page box follows the view: a new size paints again.
                let same =
                    old.is_some_and(|o| (o[2] - now[2]).abs() < 0.5 && (o[3] - now[3]).abs() < 0.5);
                if !same {
                    window.request_animation_frame();
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full(),
    );
    if let Some(message) = st.error() {
        return view.child(
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(scale::SPACE_1)
                .child(
                    div()
                        .text_color(t.text_default)
                        .child("Jade cannot show this PDF."),
                )
                .child(div().text_color(t.text_subtle).child(message.to_string())),
        );
    }
    let Some(lay) = st.layout() else {
        return view;
    };
    // The paper is white in each theme: a PDF page has no background of its
    // own. The hairline is around the page box, not in it.
    let mut paper = div()
        .debug_selector(|| "pdf-page".into())
        .absolute()
        .left(px(lay.left - 1.0))
        .top(px(lay.top - 1.0))
        .w(px(lay.w + 2.0))
        .h(px(lay.h + 2.0))
        .border_1()
        .border_color(t.line)
        .bg(rgb(0xFFFFFF));
    if let Some(image) = st.shown_image() {
        paper = paper.child(
            gpui::img(image.clone())
                .w(px(lay.w))
                .h(px(lay.h))
                .object_fit(gpui::ObjectFit::Fill),
        );
    }
    let wheel_path = path.to_path_buf();
    let pinch_path = path.to_path_buf();
    view.child(paper)
        .on_scroll_wheel(
            cx.listener(move |a: &mut JadeApp, e: &ScrollWheelEvent, _w, cx| {
                let (dx, dy, precise) = match e.delta {
                    ScrollDelta::Pixels(p) => (f32::from(p.x), f32::from(p.y), true),
                    // A slow notch of a mouse wheel is a part of a line. Each
                    // notch counts as one line or more, so one notch flips.
                    ScrollDelta::Lines(l) => {
                        let line = |v: f32| {
                            if v == 0.0 {
                                0.0
                            } else {
                                v.signum() * v.abs().max(1.0) * WHEEL_LINE_PX
                            }
                        };
                        (line(l.x), line(l.y), false)
                    }
                };
                if e.modifiers.platform || e.modifiers.control {
                    a.pdf_zoom_by(&wheel_path, (dy * 0.005).exp());
                } else {
                    let started = e.touch_phase == TouchPhase::Started;
                    a.pdf_wheel(&wheel_path, dx, dy, precise, started);
                }
                cx.stop_propagation();
                cx.notify();
            }),
        )
        .on_pinch(
            cx.listener(move |a: &mut JadeApp, e: &gpui::PinchEvent, _w, cx| {
                a.pdf_zoom_by(&pinch_path, 1.0 + e.delta);
                cx.notify();
            }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    const LETTER: (f32, f32) = (612.0, 792.0);

    #[test]
    fn fit_page_puts_the_whole_page_in_the_middle() {
        // A wide view: the height sets the scale.
        let l = layout(LETTER, (1000.0, 824.0), PdfZoom::FitPage, (0.0, 0.0));
        assert_eq!(l.scale, 1.0);
        assert_eq!((l.w, l.h), (612.0, 792.0));
        assert_eq!((l.left, l.top), (194.0, 16.0));
        assert_eq!(l.max_scroll, (0.0, 0.0));
        // A narrow view: the width sets the scale.
        let l = layout(LETTER, (338.0, 2000.0), PdfZoom::FitPage, (50.0, 50.0));
        assert_eq!(l.scale, 0.5);
        assert_eq!((l.w, l.h), (306.0, 396.0));
        assert_eq!(l.scroll, (0.0, 0.0), "a page that fits does not scroll");
        assert_eq!((l.left, l.top), (16.0, 802.0));
    }

    #[test]
    fn fit_width_scrolls_down_the_page() {
        let l = layout(LETTER, (644.0, 400.0), PdfZoom::FitWidth, (0.0, 100.0));
        assert_eq!(l.scale, 1.0);
        assert_eq!(l.max_scroll, (0.0, 792.0 + 32.0 - 400.0));
        assert_eq!((l.left, l.top), (16.0, 16.0 - 100.0));
        // An infinite offset is the bottom of the page.
        let l = layout(
            LETTER,
            (644.0, 400.0),
            PdfZoom::FitWidth,
            (0.0, f32::INFINITY),
        );
        assert_eq!(l.scroll.1, 424.0);
        assert_eq!(l.top + l.h + MARGIN, 400.0);
        let l = layout(LETTER, (644.0, 400.0), PdfZoom::FitWidth, (f32::NAN, -5.0));
        assert_eq!(l.scroll, (0.0, 0.0));
    }

    #[test]
    fn a_scale_has_limits() {
        assert_eq!(
            scale_for(LETTER, (800.0, 600.0), PdfZoom::Scale(100.0)),
            MAX_SCALE
        );
        assert_eq!(
            scale_for(LETTER, (800.0, 600.0), PdfZoom::Scale(0.0)),
            MIN_SCALE
        );
        // A view smaller than the margins still gives a page.
        let l = layout(LETTER, (10.0, 10.0), PdfZoom::FitPage, (0.0, 0.0));
        assert!(l.w >= 1.0 && l.h >= 1.0);
    }

    #[test]
    fn the_bitmap_matches_the_display_up_to_the_cap() {
        assert_eq!(pixel_size(612.0, 792.0, 2.0), (1224, 1584));
        assert_eq!(pixel_size(612.0, 792.0, 1.0), (612, 792));
        // 8x zoom of a letter page on a 2x display is over the cap.
        let (w, h) = pixel_size(4896.0, 6336.0, 2.0);
        assert!(w as f64 * h as f64 <= MAX_PIXELS * 1.001);
        assert!((w as f32 / h as f32 - 612.0 / 792.0).abs() < 0.001);
        // A very long strip keeps each side inside the texture limit.
        let (w, h) = pixel_size(100.0, 40_000.0, 2.0);
        assert!(h as f64 <= MAX_SIDE && w >= 1);
    }

    #[test]
    fn the_zoom_buttons_step_through_the_ladder() {
        assert_eq!(zoom_step(1.0, true), 1.25);
        assert_eq!(zoom_step(1.0, false), 0.9);
        assert_eq!(zoom_step(0.86, true), 0.9);
        assert_eq!(zoom_step(0.86, false), 0.75);
        assert_eq!(zoom_step(8.0, true), MAX_SCALE);
        assert_eq!(zoom_step(0.1, false), MIN_SCALE);
    }

    #[test]
    fn the_track_maps_the_pointer_to_a_page() {
        assert_eq!(scrub_page(100.0, 100.0, 200.0, 11), 0);
        assert_eq!(scrub_page(300.0, 100.0, 200.0, 11), 10);
        assert_eq!(scrub_page(200.0, 100.0, 200.0, 11), 5);
        assert_eq!(scrub_page(-50.0, 100.0, 200.0, 11), 0);
        assert_eq!(scrub_page(900.0, 100.0, 200.0, 11), 10);
        assert_eq!(scrub_page(200.0, 100.0, 200.0, 1), 0);
        assert_eq!(scrub_page(200.0, 100.0, 0.0, 11), 0);
    }

    #[test]
    fn a_trackpad_gesture_flips_one_page() {
        let mut w = WheelFlip::default();
        // The page fits, so the whole delta is a push. The flip comes when
        // the push is long enough.
        assert_eq!(w.feed(false, 20.0, true, true, 1000), 0);
        assert_eq!(w.feed(false, 20.0, true, false, 1016), 0);
        assert_eq!(w.feed(false, 20.0, true, false, 1032), 1);
        // The momentum of the same gesture does not flip again.
        for i in 0..20 {
            assert_eq!(w.feed(false, 30.0, true, false, 1048 + i * 16), 0);
        }
        // A new gesture flips again, and back.
        assert_eq!(w.feed(false, 60.0, true, true, 1400), 1);
        assert_eq!(w.feed(false, -60.0, true, true, 1500), -1);
        // With no start event, a pause is the start of a gesture.
        assert_eq!(w.feed(false, 60.0, true, false, 1516), 0);
        assert_eq!(w.feed(false, 60.0, true, false, 1800), 1);
    }

    #[test]
    fn a_gesture_that_moves_in_the_page_does_not_flip() {
        let mut w = WheelFlip::default();
        // The page moves, comes to its end, and the push goes on.
        assert_eq!(w.feed(true, 0.0, true, true, 1000), 0);
        assert_eq!(w.feed(true, 40.0, true, false, 1016), 0);
        assert_eq!(w.feed(false, 200.0, true, false, 1032), 0);
        // The next gesture starts at the end of the page: it flips.
        assert_eq!(w.feed(false, 60.0, true, true, 1300), 1);
    }

    #[test]
    fn a_change_of_direction_starts_the_push_again() {
        let mut w = WheelFlip::default();
        assert_eq!(w.feed(false, 40.0, true, true, 1000), 0);
        assert_eq!(w.feed(false, -40.0, true, false, 1016), 0);
        assert_eq!(w.feed(false, -10.0, true, false, 1032), -1);
    }

    #[test]
    fn each_notch_of_a_mouse_wheel_flips() {
        let mut w = WheelFlip::default();
        assert_eq!(w.feed(false, 48.0, false, false, 1000), 1);
        assert_eq!(w.feed(false, 48.0, false, false, 1030), 1);
        assert_eq!(w.feed(false, -48.0, false, false, 1060), -1);
        // A wheel moves down the page and then flips, with no pause.
        assert_eq!(w.feed(true, 0.0, false, false, 1090), 0);
        assert_eq!(w.feed(true, 30.0, false, false, 1120), 0);
        assert_eq!(w.feed(false, 48.0, false, false, 1150), 1);
    }
}
