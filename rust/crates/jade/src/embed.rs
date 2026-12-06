//! Inline embeds: pictures and diagrams that the editor shows below a comment.
//!
//! A comment line is the anchor. The buffer text does not change; the editor
//! adds display rows below the anchor row and paints the picture there (see
//! [`crate::editor_view::DisplayRow`]). Two comment forms make an embed:
//!
//! ```text
//! // ![caption](docs/img/pipeline.png)      a file: png jpg gif webp bmp tiff svg mmd
//!
//! // ```mermaid                             a diagram, written in the comment
//! // flowchart LR
//! //   A --> B
//! // ```
//! ```
//!
//! The pipeline has three steps, and a new kind of content adds one arm to
//! each: [`scan`] finds the marks (pure text), [`Source`] names where the
//! content comes from, and [`Cache::resolve`] turns each source into a
//! [`Content`] with a size. Every source ends as one `gpui::Image`, so the
//! view has one paint path.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use gpui::{Image, ImageFormat};

use crate::theme::Theme;

/// The editor line height. An embed takes a whole number of these rows.
const ROW_H: f32 = 20.0;
/// The largest box a picture gets. A larger picture scales down to fit.
pub const MAX_W: f32 = 720.0;
pub const MAX_H: f32 = 360.0;
/// Space above the picture, inside its first row.
pub const PAD_Y: f32 = 4.0;
/// A file above this size shows a note, not a picture.
const MAX_BYTES: u64 = 32 * 1024 * 1024;
/// How many folders above the source file the path search goes.
const MAX_ANCESTORS: usize = 8;

/// Where an embed's content comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// `![caption](target)`: a path to a picture or to a diagram text file.
    File(String),
    /// A fenced block in comments: the language tag and the block text.
    Diagram { lang: String, text: String },
}

/// One embed that [`scan`] found in the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    /// The buffer row the embed shows below (0-based).
    pub row: usize,
    /// The comment's indent in display columns; the picture starts there.
    pub indent: usize,
    pub source: Source,
}

/// What the editor paints for one embed.
#[derive(Clone)]
pub enum Content {
    /// A picture at its display size in px.
    Picture { image: Arc<Image>, w: f32, h: f32 },
    /// One muted line: the file is missing, or the diagram has an error.
    Note(String),
}

/// A resolved embed, ready to paint.
#[derive(Clone)]
pub struct Embed {
    pub indent: usize,
    pub content: Content,
    /// Display rows the embed takes below its anchor row.
    pub rows: usize,
    /// Stable through edits and restarts: the target of a file, or
    /// `diagram:<n>` for the n-th block. The closed state is kept by this.
    pub id: String,
}

impl Embed {
    fn new(indent: usize, content: Content, id: String) -> Embed {
        let rows = match &content {
            Content::Picture { h, .. } => ((h + 2.0 * PAD_Y) / ROW_H).ceil().max(1.0) as usize,
            Content::Note(_) => 1,
        };
        Embed {
            indent,
            content,
            rows,
            id,
        }
    }
}

/// The text after the comment leader, with the comment's indent in display
/// columns. `None` when the line is not a line comment.
fn comment_body(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    let indent = crate::editor_view::line_display_cols(&line[..line.len() - trimmed.len()]);
    ["///", "//!", "//", "#", "--", ";", "%", "/*", "*"]
        .iter()
        .find_map(|lead| trimmed.strip_prefix(lead))
        .map(|body| (indent, body))
}

/// The target of a `![caption](target)` comment body. A title after the
/// path (`"..."`) is dropped.
fn image_target(body: &str) -> Option<String> {
    let rest = body.trim().strip_prefix("![")?;
    let open = rest.find("](")?;
    let rest = &rest[open + 2..];
    let close = rest.find(')')?;
    let target = rest[..close].split('"').next().unwrap_or("").trim();
    (!target.is_empty()).then(|| target.to_string())
}

/// Find every embed mark in `text`.
pub fn scan(text: &str) -> Vec<Mark> {
    let mut marks = Vec::new();
    // An open fence: (indent, language, lines so far).
    let mut fence: Option<(usize, String, Vec<String>)> = None;
    for (row, line) in text.split('\n').enumerate() {
        // The cheap reject: most lines of a source file are not comments.
        let Some((indent, body)) = comment_body(line) else {
            fence = None;
            continue;
        };
        if let Some((start_indent, lang, lines)) = &mut fence {
            if body.trim() == "```" {
                marks.push(Mark {
                    row,
                    indent: *start_indent,
                    source: Source::Diagram {
                        lang: std::mem::take(lang),
                        text: lines.join("\n"),
                    },
                });
                fence = None;
            } else {
                lines.push(body.strip_prefix(' ').unwrap_or(body).to_string());
            }
            continue;
        }
        if let Some(lang) = body.trim().strip_prefix("```") {
            if !lang.is_empty() && lang.chars().all(|c| c.is_ascii_alphanumeric()) {
                fence = Some((indent, lang.to_string(), Vec::new()));
            }
        } else if let Some(target) = image_target(body) {
            marks.push(Mark {
                row,
                indent,
                source: Source::File(target),
            });
        }
    }
    marks
}

/// Find `target` on disk: an absolute path as it is, else relative to the
/// source file's folder, then to each folder above it. The search stops at
/// the repository root (the folder that holds `.git`).
pub fn locate(target: &str, source_file: &Path) -> Option<PathBuf> {
    let target_path = Path::new(target);
    if target_path.is_absolute() {
        return target_path.is_file().then(|| target_path.to_path_buf());
    }
    for dir in source_file.parent()?.ancestors().take(MAX_ANCESTORS) {
        let candidate = dir.join(target_path);
        if candidate.is_file() {
            return Some(candidate);
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    None
}

/// The picture format for a file extension.
fn format_for(path: &Path) -> Option<ImageFormat> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "gif" => ImageFormat::Gif,
        "webp" => ImageFormat::Webp,
        "bmp" => ImageFormat::Bmp,
        "tif" | "tiff" => ImageFormat::Tiff,
        "ico" => ImageFormat::Ico,
        "svg" => ImageFormat::Svg,
        _ => return None,
    })
}

/// The diagram language for a text file extension.
fn diagram_lang(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "mmd" | "mermaid" => Some("mermaid"),
        _ => None,
    }
}

/// The file extension for a picture from the clipboard.
pub fn extension_for(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpg",
        ImageFormat::Webp => "webp",
        ImageFormat::Gif => "gif",
        ImageFormat::Svg => "svg",
        ImageFormat::Bmp => "bmp",
        ImageFormat::Tiff => "tiff",
        ImageFormat::Ico => "ico",
        ImageFormat::Pnm => "pnm",
    }
}

/// Device pixels for each display px, from a PNG `pHYs` chunk. A Retina
/// screenshot records 144 dpi, so it shows at half its pixel size. 1.0 when
/// the chunk is absent.
fn png_density(bytes: &[u8]) -> f32 {
    let mut at = 8;
    while at + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        let kind = &bytes[at + 4..at + 8];
        let data = at + 8;
        if kind == b"IDAT" {
            break;
        }
        if kind == b"pHYs" && data + 9 <= bytes.len() && bytes[data + 8] == 1 {
            let per_meter = u32::from_be_bytes([
                bytes[data],
                bytes[data + 1],
                bytes[data + 2],
                bytes[data + 3],
            ]);
            // 72 dpi is 2835 pixels for each meter.
            return (per_meter as f32 / 2835.0).round().clamp(1.0, 4.0);
        }
        at = data + len as usize + 4;
    }
    1.0
}

/// The value of attribute `name` in the root `<svg ...>` tag.
fn svg_attr<'a>(root: &'a str, name: &str) -> Option<&'a str> {
    let mut search = root;
    loop {
        let at = search.find(name)?;
        let before_ok = search[..at]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace);
        let rest = search[at + name.len()..].trim_start();
        if before_ok {
            if let Some(rest) = rest.strip_prefix('=') {
                let rest = rest.trim_start();
                let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''))?;
                let value = &rest[1..];
                return value.find(quote).map(|end| &value[..end]);
            }
        }
        search = &search[at + name.len()..];
    }
}

/// The natural size of an SVG document in px: `width`/`height` when they are
/// plain lengths, else the `viewBox` size.
fn svg_size(text: &str) -> Option<(f32, f32)> {
    let start = text.find("<svg")?;
    let root = &text[start..start + text[start..].find('>')?];
    let length = |name: &str| -> Option<f32> {
        let v = svg_attr(root, name)?.trim();
        v.strip_suffix("px").unwrap_or(v).parse::<f32>().ok()
    };
    if let (Some(w), Some(h)) = (length("width"), length("height")) {
        return Some((w, h));
    }
    let mut nums = svg_attr(root, "viewBox")?
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<f32>().ok());
    let (_, _, w, h) = (nums.next()??, nums.next()??, nums.next()??, nums.next()??);
    Some((w, h))
}

/// The natural display size of a picture, before the fit to the box.
fn natural_size(format: ImageFormat, bytes: &[u8]) -> Option<(f32, f32)> {
    if format == ImageFormat::Svg {
        return svg_size(std::str::from_utf8(bytes).ok()?);
    }
    let (w, h) = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    let density = if format == ImageFormat::Png {
        png_density(bytes)
    } else {
        1.0
    };
    Some((w as f32 / density, h as f32 / density))
}

/// Scale `(w, h)` down to fit the embed box. A small picture keeps its size.
fn fit(w: f32, h: f32) -> (f32, f32) {
    let k = (MAX_W / w).min(MAX_H / h).min(1.0);
    ((w * k).round().max(1.0), (h * k).round().max(1.0))
}

fn picture(format: ImageFormat, bytes: Vec<u8>) -> Content {
    match natural_size(format, &bytes) {
        Some((w, h)) if w > 0.0 && h > 0.0 => {
            let (w, h) = fit(w, h);
            Content::Picture {
                image: Arc::new(Image::from_bytes(format, bytes)),
                w,
                h,
            }
        }
        _ => Content::Note("the picture has no size that Jade can read".into()),
    }
}

/// Diagram colors from the editor theme: one ink for the lines and the
/// text, on the editor surface.
fn mermaid_theme(dark: bool) -> mermaid_render::MermaidTheme {
    let theme = if dark {
        Theme::jade_dark()
    } else {
        Theme::jade_light()
    };
    let c = |v: u32| -> gpui::Hsla { gpui::rgb(v).into() };
    let (bg, panel, line, text) = (c(theme.bg), c(theme.panel), c(theme.muted), c(theme.text));
    let border = c(theme.border);
    mermaid_render::MermaidTheme {
        dark_mode: dark,
        font_family: "ui-sans-serif, system-ui, -apple-system, sans-serif".into(),
        background: bg,
        primary_color: panel,
        primary_text_color: text,
        primary_border_color: line,
        secondary_color: panel,
        tertiary_color: bg,
        line_color: line,
        text_color: text,
        edge_label_background: bg,
        cluster_background: bg,
        cluster_border: border,
        note_background: panel,
        note_border: border,
        actor_background: panel,
        actor_border: line,
        activation_background: panel,
        activation_border: line,
        git_branch_colors: [line; 8],
        git_branch_label_colors: [bg; 8],
        er_attr_bg_odd: panel,
        er_attr_bg_even: bg,
        error_color: c(theme.red),
        warning_color: c(theme.amber),
        accent_colors: Vec::new(),
    }
}

/// Draw diagram text as a picture. A new diagram language adds an arm here.
fn render_diagram(lang: &str, text: &str, dark: bool) -> Result<Content, String> {
    match lang {
        "mermaid" => {
            // The layout engine is third-party code that reads free text; a
            // panic there must not take the editor down.
            let theme = mermaid_theme(dark);
            let svg = std::panic::catch_unwind(|| mermaid_render::render_to_svg(text, &theme))
                .map_err(|_| "mermaid: the diagram did not render".to_string())?
                .map_err(|e| {
                    let msg = format!("{e:#}");
                    format!("mermaid: {}", msg.lines().next().unwrap_or("error"))
                })?;
            match picture(ImageFormat::Svg, svg.into_bytes()) {
                Content::Note(msg) => Err(format!("mermaid: {msg}")),
                content => Ok(content),
            }
        }
        other => Err(format!("no renderer for a `{other}` block")),
    }
}

/// A loaded file, with the facts that tell when the file changed.
struct FileEntry {
    modified: Option<SystemTime>,
    len: u64,
    content: Content,
}

/// Resolved content, kept between edits. Each [`resolve`](Self::resolve)
/// pass keeps only the entries it used, so the cache cannot grow while the
/// user types in a diagram block.
#[derive(Default)]
pub struct Cache {
    files: HashMap<PathBuf, FileEntry>,
    /// Drawn diagrams by the hash of (language, text, dark).
    diagrams: HashMap<u64, Content>,
    /// The last good picture of the n-th diagram block. While the user types
    /// in a block, the text is often not valid; the editor then keeps the
    /// last picture, so the rows below do not jump.
    last_good: HashMap<usize, Content>,
}

impl Cache {
    /// Turn `marks` into paintable embeds by anchor row. `source_file` is the
    /// file the marks come from; `dark` selects the diagram colors.
    pub fn resolve(
        &mut self,
        marks: Vec<Mark>,
        source_file: &Path,
        dark: bool,
    ) -> BTreeMap<usize, Embed> {
        let mut files = HashMap::new();
        let mut diagrams = HashMap::new();
        let mut last_good = HashMap::new();
        let mut out = BTreeMap::new();
        let mut ordinal = 0;
        for mark in marks {
            // The identity that the open/closed state follows through edits:
            // the target of a file, or the place of a block among the blocks.
            let id = match &mark.source {
                Source::File(target) => target.clone(),
                Source::Diagram { .. } => format!("diagram:{ordinal}"),
            };
            let content = match &mark.source {
                Source::File(target) => match locate(target, source_file) {
                    None => Content::Note(format!("not found: {target}")),
                    Some(path) => {
                        let entry = self.load_file(&path, dark);
                        let content = entry.content.clone();
                        files.insert(path, entry);
                        content
                    }
                },
                Source::Diagram { lang, text } => {
                    let key = {
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        (lang, text, dark).hash(&mut h);
                        h.finish()
                    };
                    let drawn = match self.diagrams.remove(&key) {
                        Some(content) => content,
                        None => match render_diagram(lang, text, dark) {
                            Ok(content) => content,
                            Err(msg) => Content::Note(msg),
                        },
                    };
                    diagrams.insert(key, drawn.clone());
                    let shown = match (&drawn, self.last_good.remove(&ordinal)) {
                        (Content::Note(_), Some(previous)) => previous,
                        _ => drawn,
                    };
                    if matches!(shown, Content::Picture { .. }) {
                        last_good.insert(ordinal, shown.clone());
                    }
                    ordinal += 1;
                    shown
                }
            };
            out.insert(mark.row, Embed::new(mark.indent, content, id));
        }
        self.files = files;
        self.diagrams = diagrams;
        self.last_good = last_good;
        out
    }

    /// The content of `path`: from the cache while the file is the same on
    /// disk (one `stat`), else read again.
    fn load_file(&mut self, path: &Path, dark: bool) -> FileEntry {
        let meta = std::fs::metadata(path).ok();
        let modified = meta.as_ref().and_then(|m| m.modified().ok());
        let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        if let Some(entry) = self.files.remove(path) {
            if entry.modified == modified && entry.len == len {
                return entry;
            }
        }
        let content = if len > MAX_BYTES {
            Content::Note("the file is larger than 32 MB".into())
        } else if let Some(lang) = diagram_lang(path) {
            match std::fs::read_to_string(path) {
                Ok(text) => render_diagram(lang, &text, dark).unwrap_or_else(Content::Note),
                Err(e) => Content::Note(format!("cannot read the file: {e}")),
            }
        } else if let Some(format) = format_for(path) {
            match std::fs::read(path) {
                Ok(bytes) => picture(format, bytes),
                Err(e) => Content::Note(format!("cannot read the file: {e}")),
            }
        } else {
            Content::Note("Jade cannot show this kind of file".into())
        };
        FileEntry {
            modified,
            len,
            content,
        }
    }
}

/// The embeds the user closed: source file → embed ids. One store for the
/// process, because the same file can be open in more than one pane, and a
/// closed embed must stay closed after its tab closes. The app loads the
/// store from the project state and saves it there
/// ([`crate::workspace_state::WorkspaceUi::closed_embeds`]).
static CLOSED: Mutex<BTreeMap<PathBuf, BTreeSet<String>>> = Mutex::new(BTreeMap::new());

fn closed_store() -> std::sync::MutexGuard<'static, BTreeMap<PathBuf, BTreeSet<String>>> {
    CLOSED.lock().unwrap_or_else(|e| e.into_inner())
}

/// The ids of the closed embeds in `file`.
pub fn closed_in(file: &Path) -> BTreeSet<String> {
    closed_store().get(file).cloned().unwrap_or_default()
}

/// Replace the closed embeds of `file`.
pub fn set_closed(file: &Path, ids: BTreeSet<String>) {
    let mut store = closed_store();
    if ids.is_empty() {
        store.remove(file);
    } else {
        store.insert(file.to_path_buf(), ids);
    }
}

/// Add the saved state of a project to the store.
pub fn load_closed(saved: &HashMap<String, Vec<String>>) {
    let mut store = closed_store();
    for (file, ids) in saved {
        store.insert(PathBuf::from(file), ids.iter().cloned().collect());
    }
}

/// The closed embeds of the files below `root`, in the saved form.
pub fn closed_below(root: &Path) -> HashMap<String, Vec<String>> {
    closed_store()
        .iter()
        .filter(|(file, _)| file.starts_with(root))
        .map(|(file, ids)| (file.display().to_string(), ids.iter().cloned().collect()))
        .collect()
}

/// The folder that a pasted picture's path is relative to: the first folder
/// above `source_file` that is the project root or a repository root. This
/// is the same walk as [`locate`], so `locate` always finds the picture. A
/// repository below the project root gets the picture, not the project root.
pub fn paste_base(root: &Path, source_file: &Path) -> PathBuf {
    let Some(parent) = source_file.parent() else {
        return root.to_path_buf();
    };
    parent
        .ancestors()
        .take(MAX_ANCESTORS)
        .find(|dir| *dir == root || dir.join(".git").exists())
        .unwrap_or(parent)
        .to_path_buf()
}

/// Where a pasted picture goes: `<root>/docs/img/<stem>-<n>.<ext>`, with the
/// first `n` that is free. `stem` is the name of the source file.
pub fn paste_path(root: &Path, stem: &str, ext: &str) -> PathBuf {
    let dir = root.join("docs").join("img");
    let stem: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    (1..)
        .map(|n| dir.join(format!("{stem}-{n}.{ext}")))
        .find(|p| !p.exists())
        .expect("an unused file name exists")
}

/// The comment leader for embed marks in `path`'s language.
pub fn comment_leader(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("py" | "sh" | "toml" | "yaml" | "yml" | "cmake" | "rb" | "tcl" | "sdc" | "qsf") => "#",
        Some("s" | "asm") => ";",
        Some("lua" | "sql" | "vhd" | "vhdl") => "--",
        Some("tex") => "%",
        _ => "//",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_finds_an_image_mark_in_each_comment_style() {
        let text = "int a;\n  // ![shot](docs/a.png)\n# ![](b.svg \"title\")\nx = ![a](b);\n";
        let marks = scan(text);
        assert_eq!(
            marks,
            vec![
                Mark {
                    row: 1,
                    indent: 2,
                    source: Source::File("docs/a.png".into())
                },
                Mark {
                    row: 2,
                    indent: 0,
                    source: Source::File("b.svg".into())
                },
            ]
        );
    }

    #[test]
    fn scan_reads_a_fenced_diagram_and_anchors_at_the_close() {
        let text = "void f();\n// ```mermaid\n// flowchart LR\n//   A --> B\n// ```\nint x;\n";
        let marks = scan(text);
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].row, 4);
        assert_eq!(
            marks[0].source,
            Source::Diagram {
                lang: "mermaid".into(),
                text: "flowchart LR\n  A --> B".into()
            }
        );
    }

    #[test]
    fn a_fence_that_code_interrupts_makes_no_embed() {
        assert!(scan("// ```mermaid\n// flowchart LR\nint x;\n// ```\n").is_empty());
    }

    #[test]
    fn fit_scales_down_and_never_up() {
        assert_eq!(fit(100.0, 50.0), (100.0, 50.0));
        assert_eq!(fit(1440.0, 360.0), (720.0, 180.0));
        assert_eq!(fit(400.0, 720.0), (200.0, 360.0));
    }

    #[test]
    fn svg_size_reads_lengths_then_the_view_box() {
        assert_eq!(
            svg_size("<svg width=\"120\" height='40px'>"),
            Some((120.0, 40.0))
        );
        assert_eq!(
            svg_size("<svg width=\"100%\" viewBox=\"0 0 300 150\" stroke-width=\"2\">"),
            Some((300.0, 150.0))
        );
        assert_eq!(svg_size("<svg>"), None);
    }

    /// A real PNG file of the given size. With `per_meter`, a pHYs chunk
    /// follows the header chunk.
    fn png(w: u32, h: u32, per_meter: Option<u32>) -> Vec<u8> {
        let mut b = Vec::new();
        image::RgbaImage::new(w, h)
            .write_to(&mut std::io::Cursor::new(&mut b), image::ImageFormat::Png)
            .unwrap();
        if let Some(ppm) = per_meter {
            let mut chunk = b"pHYs".to_vec();
            chunk.extend(ppm.to_be_bytes());
            chunk.extend(ppm.to_be_bytes());
            chunk.push(1);
            let mut crc = u32::MAX;
            for &byte in &chunk {
                crc ^= byte as u32;
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
                }
            }
            let mut full = 9u32.to_be_bytes().to_vec();
            full.extend(chunk);
            full.extend((!crc).to_be_bytes());
            // The signature (8 bytes) and the IHDR chunk (25 bytes) come first.
            b.splice(33..33, full);
        }
        b
    }

    #[test]
    fn a_retina_png_shows_at_half_its_pixel_size() {
        assert_eq!(png_density(&png(10, 10, None)), 1.0);
        assert_eq!(png_density(&png(10, 10, Some(2835))), 1.0);
        assert_eq!(png_density(&png(10, 10, Some(5669))), 2.0);
        assert_eq!(
            natural_size(ImageFormat::Png, &png(600, 200, Some(5669))),
            Some((300.0, 100.0))
        );
    }

    #[test]
    fn resolve_loads_a_file_and_reports_a_missing_one() {
        let dir = std::env::temp_dir().join(format!("jade-embed-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("shot.png"), png(200, 100, None)).unwrap();
        let source = dir.join("src").join("main.cpp");
        let mut cache = Cache::default();
        let marks = scan("// ![a](shot.png)\n// ![b](gone.png)\n");
        let embeds = cache.resolve(marks, &source, true);
        // 100 px + padding → 6 rows of 20 px.
        assert_eq!(embeds[&0].rows, 6);
        assert!(matches!(embeds[&0].content, Content::Picture { w, h, .. } if w == 200.0 && h == 100.0));
        assert!(matches!(&embeds[&1].content, Content::Note(m) if m == "not found: gone.png"));
        assert_eq!(embeds[&1].rows, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_mermaid_block_becomes_a_picture_and_keeps_it_through_a_bad_edit() {
        let mut cache = Cache::default();
        let file = Path::new("/x/f.cpp");
        let good = "// ```mermaid\n// flowchart LR\n//   A --> B\n// ```\n";
        let embeds = cache.resolve(scan(good), file, true);
        let Content::Picture { w, h, .. } = embeds[&3].content else {
            panic!("the diagram did not render");
        };
        assert!(w > 20.0 && h > 20.0, "{w}x{h}");
        let rows = embeds[&3].rows;

        let bad = "// ```mermaid\n// flowchart LR\n//   A --> \n// ```\n";
        let embeds = cache.resolve(scan(bad), file, true);
        assert_eq!(embeds[&3].rows, rows, "the last good picture stays");
    }

    /// A picture pasted in a repository below the project root must go where
    /// `locate` looks: `locate` stops at the repository root.
    #[test]
    fn paste_base_is_a_folder_that_locate_reaches() {
        let root = std::env::temp_dir().join(format!("jade-base-{}", std::process::id()));
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("examples")).unwrap();
        std::fs::create_dir_all(root.join("notes")).unwrap();

        let in_repo = repo.join("examples").join("a.py");
        assert_eq!(paste_base(&root, &in_repo), repo);
        let saved = paste_path(&repo, "a.py", "png");
        std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
        std::fs::write(&saved, b"x").unwrap();
        assert_eq!(locate("docs/img/a-py-1.png", &in_repo), Some(saved));

        // No repository: the project root.
        assert_eq!(paste_base(&root, &root.join("notes").join("b.py")), root);
        // Not in the project and not in a repository: the file's folder.
        let lone = std::env::temp_dir().join("jade-lone").join("c.py");
        assert_eq!(paste_base(&root, &lone), lone.parent().unwrap());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn paste_path_takes_the_first_free_number() {
        let dir = std::env::temp_dir().join(format!("jade-paste-{}", std::process::id()));
        let first = paste_path(&dir, "main.cpp", "png");
        assert_eq!(first, dir.join("docs/img/main-cpp-1.png"));
        std::fs::create_dir_all(first.parent().unwrap()).unwrap();
        std::fs::write(&first, b"x").unwrap();
        assert_eq!(
            paste_path(&dir, "main.cpp", "png"),
            dir.join("docs/img/main-cpp-2.png")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
