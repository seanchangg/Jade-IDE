//! The Instances window: many programs at the same time, each in its own pane.
//!
//! A program with many processes (the peers of a network, the ranks of a
//! distributed job) cannot run in the RUN and DEBUG panels, because these hold
//! one program. Each pane here has its own program, its own terminal, and, in
//! debug mode, its own debugger. The breakpoints are those of the editor, and
//! they apply to each debugger.
//!
//! # What a pane starts
//! - A C or C++ file with flags. Jade builds the program of the file one time
//!   and starts it in each pane that has the file
//!   (`jade_build::BuildEngine::build_instance`).
//! - A terminal command. In run mode the shell of the user gets the text. In
//!   debug mode the debugger starts the program, so shell syntax has no effect.
//!
//! The text can have `{i}`, the number of the pane, and `{n}`, the number of
//! panes. So `--world-size {n} --name node{i}` is correct in each pane.
//!
//! # Life of a launch
//! [`Phase`] shows where a pane is. Each launch has a new number
//! ([`Instance::run`]). A build, a debugger, or a terminal of an older launch
//! can still send events, and the number tells the app to drop them.
//!
//! The window is `panels::instances_view`. The keys are in the table there.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use gpui::{prelude::*, px, Axis, Bounds, Context, FocusHandle, WindowHandle};
use jade_debug::{DebugEvent, LaunchSpec, LldbDriver};
use jade_term::{TermEvent, TermId};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::AbortHandle;

use crate::app::{AppEvent, JadeApp};
use crate::debug::{DebugSession, DebugStatus};
use crate::debug_control::{DebugStep, DebugTarget, SharedDriver};
use crate::line_edit::LineEdit;
use crate::panels::instances_view::InstancesWindow;
use crate::panels::term_panes::{Node, SavedNode, Side, TermDividerDrag};
use crate::panels::terminal_panel::TermSession;

/// The number of a pane. The layout tree of the terminal panel is the layout
/// here too, so it has the type of a terminal id. It is not one.
pub type InstanceId = TermId;

/// The most lines of build output that a pane keeps.
const LOG_MAX: usize = 400;

/// What a pane starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Program {
    /// The program of a source file.
    #[default]
    File,
    /// A terminal command.
    Command,
}

/// Where a launch is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Building,
    /// The debugger starts the program.
    Starting,
    Live,
    /// The program ended, or the user stopped it (`None`).
    Ended(Option<i32>),
    Failed(String),
}

/// One pane.
pub struct Instance {
    pub id: InstanceId,
    pub program: Program,
    pub file: Option<PathBuf>,
    /// The flags for the program of the file.
    pub args: LineEdit,
    pub command: LineEdit,
    pub debug_mode: bool,

    pub phase: Phase,
    /// The number of the launch.
    pub run: u64,
    pub term: Option<TermSession>,
    /// The output of the build.
    pub log: Vec<String>,
    pub debug: DebugSession,
    pub driver: Option<SharedDriver>,
    /// The start of the debugger. It can wait for a password dialog.
    starting: Option<AbortHandle>,
    /// The lower part of the pane shows the matrix, not the variables.
    pub show_matrix: bool,
}

impl Instance {
    fn new(id: InstanceId) -> Self {
        Instance {
            id,
            program: Program::File,
            file: None,
            args: LineEdit::default(),
            command: LineEdit::default(),
            debug_mode: false,
            phase: Phase::Idle,
            run: 0,
            term: None,
            log: Vec::new(),
            debug: DebugSession::new(),
            driver: None,
            starting: None,
            show_matrix: false,
        }
    }

    /// A new pane with the settings of this one.
    fn copy(&self, id: InstanceId) -> Self {
        Instance {
            program: self.program,
            file: self.file.clone(),
            args: LineEdit::new(self.args.text()),
            command: LineEdit::new(self.command.text()),
            debug_mode: self.debug_mode,
            ..Instance::new(id)
        }
    }

    /// The text field of the pane: the flags, or the command.
    pub fn text(&self) -> &LineEdit {
        match self.program {
            Program::File => &self.args,
            Program::Command => &self.command,
        }
    }

    pub fn text_mut(&mut self) -> &mut LineEdit {
        match self.program {
            Program::File => &mut self.args,
            Program::Command => &mut self.command,
        }
    }

    /// True from the start of the build to the end of the program.
    pub fn is_busy(&self) -> bool {
        matches!(self.phase, Phase::Building | Phase::Starting | Phase::Live)
    }

    pub fn is_paused(&self) -> bool {
        self.debug.status == DebugStatus::Paused
    }

    fn fail(&mut self, text: impl Into<String>) {
        self.phase = Phase::Failed(text.into());
    }
}

/// The part of the window that takes the keys of the front pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Input {
    #[default]
    Terminal,
    /// The flags or the command.
    Text,
    /// The filter of the program menu.
    Menu,
}

/// The program menu of the front pane.
#[derive(Clone, Debug, Default)]
pub struct ProgramMenu {
    pub filter: LineEdit,
    pub selected: usize,
}

/// A row of the program menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgramChoice {
    Command,
    File(PathBuf),
}

/// An event from a task of a pane.
#[derive(Debug)]
pub enum InstanceEvent {
    /// The C and C++ files of the workspace that have a `main` function.
    Programs(Vec<PathBuf>),
    BuildOutput {
        of: Launches,
        line: String,
    },
    Built {
        of: Launches,
        result: Result<Built, String>,
    },
    /// The debugger started the program.
    Started(InstanceId, u64),
    StartFailed(InstanceId, u64, String),
    Debug(InstanceId, u64, DebugEvent),
}

/// The panes that wait for one build, with the number of the launch of each.
pub type Launches = Arc<[(InstanceId, u64)]>;

/// A program that is ready to start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Built {
    pub exe: PathBuf,
    /// The folder that the program runs in.
    pub cwd: PathBuf,
}

/// The state of the window. It stays while the window is closed.
#[derive(Default)]
pub struct Instances {
    /// The layout. `None` before the window opens for the first time.
    pub root: Option<Node>,
    panes: Vec<Instance>,
    /// The pane that has the keyboard.
    pub front: InstanceId,
    /// Only the front pane is on screen.
    pub zoomed: bool,
    pub divider: Option<TermDividerDrag>,
    pub window: Option<WindowHandle<InstancesWindow>>,
    pub focus: Option<FocusHandle>,
    pub input: Input,
    /// The keys go to `input`, and not to the matrix view of a pane. The window
    /// sets it on each paint.
    pub has_keys: bool,
    pub menu: Option<ProgramMenu>,
    pub programs: Vec<PathBuf>,
    /// The pane where the pointer selects text.
    pub selecting: Option<InstanceId>,
    /// The width and the height of the panes (two f32), from the last paint.
    pub size: Arc<AtomicU64>,
    /// The workspace of the settings. The window can stay open while the main
    /// window goes to another workspace.
    pub workspace: PathBuf,
    last_id: InstanceId,
    /// One build at a time: two builds must not write the same folder.
    builds: Arc<AsyncMutex<()>>,
    /// One debugger start at a time. macOS asks for a password before the
    /// first one, and the others then need no dialog.
    starts: Arc<AsyncMutex<()>>,
    /// The folder of the programs, or `None` for the standard one.
    pub cache: Option<PathBuf>,
    /// The debugger program, or `None` for `lldb`. For tests.
    pub lldb: Option<String>,
}

impl Instances {
    pub fn get(&self, id: InstanceId) -> Option<&Instance> {
        self.panes.iter().find(|i| i.id == id)
    }

    pub fn get_mut(&mut self, id: InstanceId) -> Option<&mut Instance> {
        self.panes.iter_mut().find(|i| i.id == id)
    }

    pub fn front_pane(&self) -> Option<&Instance> {
        self.get(self.front)
    }

    pub fn front_pane_mut(&mut self) -> Option<&mut Instance> {
        self.get_mut(self.front)
    }

    /// The panes in reading order. The place of a pane is its `{i}`.
    pub fn order(&self) -> Vec<InstanceId> {
        self.root.as_ref().map(Node::panes).unwrap_or_default()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Instance> {
        self.panes.iter()
    }

    /// The debuggers of the programs that run.
    pub fn live_drivers(&self) -> impl Iterator<Item = &SharedDriver> {
        self.panes.iter().filter_map(|i| i.driver.as_ref())
    }

    fn by_term(&mut self, id: TermId) -> Option<&mut Instance> {
        self.panes
            .iter_mut()
            .find(|i| i.term.as_ref().is_some_and(|t| t.id == id))
    }

    fn launch_mut(&mut self, id: InstanceId, run: u64) -> Option<&mut Instance> {
        self.get_mut(id).filter(|i| i.run == run)
    }

    fn new_id(&mut self) -> InstanceId {
        self.last_id += 1;
        self.last_id
    }

    /// Find the part of the window that has the keyboard, to draw its caret.
    pub fn note_focus(&mut self, window: &gpui::Window) {
        self.has_keys = self.focus.as_ref().is_some_and(|f| f.is_focused(window));
        for pane in &mut self.panes {
            pane.debug.note_focus(window);
        }
    }

    /// The rows of the program menu that agree with its filter.
    pub fn choices(&self) -> Vec<ProgramChoice> {
        let Some(menu) = &self.menu else {
            return Vec::new();
        };
        let filter = menu.filter.text().trim().to_lowercase();
        let has = |text: &str| text.to_lowercase().contains(&filter);
        let command = has("terminal command").then_some(ProgramChoice::Command);
        let mut out: Vec<_> = command.into_iter().collect();
        out.extend(
            self.programs
                .iter()
                .filter(|p| has(&relative(p, &self.workspace)))
                .cloned()
                .map(ProgramChoice::File),
        );
        // A path that the menu does not list.
        let typed = Path::new(menu.filter.text().trim());
        if out.is_empty() && is_source(typed) && typed.is_file() {
            out.push(ProgramChoice::File(typed.to_path_buf()));
        }
        out
    }

    // ── Settings in a file ────────────────────────────────────────────────────

    /// The settings of the panes, for `workspace.json`.
    pub fn save(&self) -> Option<SavedInstances> {
        let root = self.root.as_ref()?;
        let order = root.panes();
        let index = |id| order.iter().position(|p| *p == id).unwrap_or(0);
        Some(SavedInstances {
            layout: root.save(&index),
            panes: order
                .iter()
                .filter_map(|id| self.get(*id))
                .map(|i| SavedInstance {
                    program: i.program,
                    file: i.file.clone(),
                    args: i.args.text().to_string(),
                    command: i.command.text().to_string(),
                    debug: i.debug_mode,
                })
                .collect(),
        })
    }

    /// Replace all panes with those of a file. False when the file has none,
    /// or when its layout is not correct.
    fn restore(&mut self, saved: &SavedInstances) -> bool {
        let first = self.last_id + 1;
        let id = |i: usize| first + i as InstanceId;
        let Some(root) = Node::load(&saved.layout, &id) else {
            return false;
        };
        let mut panes = root.panes();
        panes.sort_unstable();
        if panes.is_empty() || panes != (0..saved.panes.len()).map(id).collect::<Vec<_>>() {
            return false;
        }
        self.panes = saved
            .panes
            .iter()
            .zip(&panes)
            .map(|(s, id)| Instance {
                program: s.program,
                file: s.file.clone(),
                args: LineEdit::new(s.args.as_str()),
                command: LineEdit::new(s.command.as_str()),
                debug_mode: s.debug,
                ..Instance::new(*id)
            })
            .collect();
        self.last_id += panes.len() as InstanceId;
        self.front = root.panes()[0];
        self.root = Some(root);
        true
    }
}

/// The settings of the window in `workspace.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedInstances {
    pub layout: SavedNode,
    pub panes: Vec<SavedInstance>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedInstance {
    pub program: Program,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    pub args: String,
    pub command: String,
    pub debug: bool,
}

/// `path` without the folder `root`.
pub fn relative(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

// ── The command line ──────────────────────────────────────────────────────────

/// Put the number of the pane and the number of panes into a command line.
pub fn expand(text: &str, index: usize, count: usize) -> String {
    text.replace("{i}", &index.to_string())
        .replace("{n}", &count.to_string())
}

/// Split a command line into words, as a shell does for plain text: quotes and
/// a backslash keep spaces.
pub fn split_words(text: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            // In double quotes a backslash is a character, except before one
            // of these.
            (Some('"'), '\\') if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) => {
                word.get_or_insert_default().extend(chars.next());
            }
            (Some(_), c) => word.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, '\\') => word.get_or_insert_default().extend(chars.next()),
            (None, c) if c.is_whitespace() => words.extend(word.take()),
            (None, c) => word.get_or_insert_default().push(c),
        }
    }
    if let Some(q) = quote {
        return Err(format!("The text has no closing {q}"));
    }
    words.extend(word);
    Ok(words)
}

/// Take the `NAME=value` words from the front of a command line. A flag of a
/// program can look the same, so only a name in capital letters counts there.
pub fn split_env(words: Vec<String>, capitals: bool) -> (Vec<(String, String)>, Vec<String>) {
    let is_env = |word: &String| {
        word.split_once('=').is_some_and(|(name, _)| {
            let letter = |c: char| match capitals {
                true => c.is_ascii_uppercase(),
                false => c.is_ascii_alphabetic(),
            };
            name.chars().next().is_some_and(|c| letter(c) || c == '_')
                && name
                    .chars()
                    .all(|c| letter(c) || c == '_' || c.is_ascii_digit())
        })
    };
    let count = words.iter().take_while(|w| is_env(w)).count();
    let mut words = words.into_iter();
    let env = words
        .by_ref()
        .take(count)
        .filter_map(|w| {
            w.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect();
    (env, words.collect())
}

/// The program file for the first word of a command. The debugger needs a
/// file, and it cannot debug a script.
pub fn resolve_program(name: &str, cwd: &Path, path: &str) -> Result<PathBuf, String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let found = if let Some(rest) = name.strip_prefix("~/") {
        Path::new(&home).join(rest)
    } else if name.contains('/') {
        cwd.join(name)
    } else {
        std::env::split_paths(path)
            .map(|dir| dir.join(name))
            .find(|p| p.is_file())
            .ok_or_else(|| format!("There is no program with the name {name}"))?
    };
    if !found.is_file() {
        return Err(format!("There is no program at {}", found.display()));
    }
    let mut head = [0u8; 2];
    let read =
        std::fs::File::open(&found).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head));
    if read.is_ok() && &head == b"#!" {
        return Err(format!(
            "{name} is a script. The debugger needs a program: select Run, \
             or give the program of the script here."
        ));
    }
    Ok(found)
}

/// True for a C or C++ source file.
fn is_source(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    matches!(ext, "cpp" | "cc" | "cxx" | "c" | "mm" | "m" | "C")
}

/// True when the text of a source file has a `main` function.
fn has_main(source: &str) -> bool {
    source.match_indices("main").any(|(at, word)| {
        let before = source[..at].chars().next_back();
        let line = source[..at].rsplit('\n').next().unwrap_or("");
        let after = source[at + word.len()..].trim_start();
        after.starts_with('(')
            && before.is_some_and(char::is_whitespace)
            && !line.trim_start().starts_with("//")
            // `return main (…)` or `x = main (…)` is a call.
            && line.trim().chars().all(|c| c.is_alphanumeric() || c == '_' || c == ' ')
            && !line.contains("return")
    })
}

// ── The window and its panes ──────────────────────────────────────────────────

impl JadeApp {
    /// Open the window, or bring it to the front.
    pub fn open_instances(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.instances.window {
            if handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
            {
                return;
            }
        }
        self.load_instances();
        self.scan_programs();
        if self.instances.focus.is_none() {
            self.instances.focus = Some(cx.focus_handle());
        }
        let entity = cx.entity();
        // `open_window` draws at once and reads this entity, so it must run
        // after the current update (see `open_metric_popout`).
        cx.defer(move |cx| {
            let bounds = Bounds::centered(None, gpui::size(px(1280.), px(820.)), cx);
            let options = gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("Jade — Instances".into()),
                    appears_transparent: false,
                    traffic_light_position: None,
                }),
                window_min_size: Some(gpui::size(px(560.), px(360.))),
                window_background: gpui::WindowBackgroundAppearance::Opaque,
                ..Default::default()
            };
            let app = entity.clone();
            let opened = cx.open_window(options, move |window, cx| {
                cx.new(|cx| InstancesWindow::new(app, window, cx))
            });
            if let Ok(handle) = opened {
                entity.update(cx, |app, cx| {
                    app.instances.window = Some(handle);
                    cx.notify();
                });
            }
        });
    }

    /// Get the panes of the current workspace. They stay when the window opens
    /// again in the same workspace.
    pub(crate) fn load_instances(&mut self) {
        let same = self.instances.workspace == self.workspace_root;
        if same && self.instances.root.is_some() {
            return;
        }
        self.instances.workspace = self.workspace_root.clone();
        self.instances.zoomed = false;
        self.instances.input = Input::Text;
        let saved = self.saved_instances.clone();
        if saved.is_some_and(|s| self.instances.restore(&s)) {
            return;
        }
        let id = self.instances.new_id();
        let file = self.active_file.clone().filter(|f| is_source(f));
        self.instances.panes = vec![Instance {
            file,
            ..Instance::new(id)
        }];
        self.instances.root = Some(Node::Pane(id));
        self.instances.front = id;
    }

    /// The user closed the window: end all programs and keep the settings.
    pub fn close_instances(&mut self, cx: &mut Context<Self>) {
        self.stop_instances();
        self.instances.window = None;
        self.instances.menu = None;
        self.instances.divider = None;
        self.instances.selecting = None;
        self.save_instances(cx);
        cx.notify();
    }

    /// Write the settings after a change.
    pub(crate) fn save_instances(&mut self, cx: &mut Context<Self>) {
        let saved = self.instances.save();
        if self.instances.workspace == self.workspace_root {
            self.saved_instances = saved;
            self.schedule_ui_save(cx);
        } else {
            // The main window shows another workspace.
            let mut ui = crate::workspace_state::load(&self.instances.workspace);
            ui.instances = saved;
            crate::workspace_state::save(&self.instances.workspace, &ui);
        }
    }

    /// Find the files that have a `main` function, for the program menu.
    fn scan_programs(&mut self) {
        let files: Vec<PathBuf> = self
            .workspace_files()
            .iter()
            .map(|f| f.path.clone())
            .filter(|p| is_source(p))
            .collect();
        let tx = self.app_tx.clone();
        let find = move || {
            let main = |p: &PathBuf| std::fs::read_to_string(p).is_ok_and(|s| has_main(&s));
            files.into_iter().filter(main).collect::<Vec<_>>()
        };
        self.runtime.spawn(async move {
            if let Ok(found) = tokio::task::spawn_blocking(find).await {
                let _ = tx.send(AppEvent::Instance(InstanceEvent::Programs(found)));
            }
        });
    }

    /// Give the keyboard to a pane.
    pub fn select_instance(&mut self, id: InstanceId, input: Input) {
        if self.instances.get(id).is_none() {
            return;
        }
        if self.instances.front != id {
            self.instances.front = id;
            // The editor follows the front pane.
            self.reveal_debug_location(DebugTarget::Instance(id));
        }
        self.instances.input = input;
        if input != Input::Menu {
            self.instances.menu = None;
        }
    }

    /// Add a pane with the settings of pane `from`, next to it.
    pub fn split_instance(&mut self, from: InstanceId, axis: Axis, cx: &mut Context<Self>) {
        let new = self.instances.new_id();
        let Some(pane) = self.instances.get(from).map(|i| i.copy(new)) else {
            return;
        };
        let Some(root) = self.instances.root.as_mut() else {
            return;
        };
        root.split(from, axis, new);
        self.instances.panes.push(pane);
        self.instances.zoomed = false;
        self.select_instance(new, Input::Text);
        self.save_instances(cx);
    }

    /// Add a pane in the largest place, with the settings of the front pane.
    pub fn add_instance(&mut self, cx: &mut Context<Self>) {
        let packed = self.instances.size.load(Ordering::Relaxed);
        let (w, h) = (
            f32::from_bits((packed >> 32) as u32).max(1.0),
            f32::from_bits(packed as u32).max(1.0),
        );
        let Some((at, axis)) = self.instances.root.as_ref().map(|r| r.largest(w, h)) else {
            return;
        };
        let front = self.instances.front;
        self.split_instance(at, axis, cx);
        let new = self.instances.front;
        if let Some(pane) = self.instances.get(front).map(|i| i.copy(new)) {
            if let Some(slot) = self.instances.get_mut(new) {
                *slot = pane;
            }
        }
        self.save_instances(cx);
    }

    /// End the program of a pane and remove the pane. The last pane stays.
    pub fn close_instance(&mut self, id: InstanceId, cx: &mut Context<Self>) {
        if self.instances.order().len() < 2 {
            return;
        }
        self.stop_instance(id);
        let next = self.instances.root.as_mut().and_then(|r| r.remove(id));
        self.instances.panes.retain(|i| i.id != id);
        self.instances.zoomed = false;
        if self.instances.front == id {
            let next = next.or_else(|| self.instances.order().first().copied());
            if let Some(next) = next {
                self.select_instance(next, Input::Terminal);
            }
        }
        self.save_instances(cx);
    }

    /// Go to the pane on one side of the front pane.
    pub fn instance_neighbor(&mut self, side: Side) {
        let front = self.instances.front;
        let next = self
            .instances
            .root
            .as_ref()
            .and_then(|r| r.neighbor(front, side));
        if let Some(next) = next {
            let input = self.instances.input;
            self.select_instance(next, input);
        }
    }

    pub fn toggle_instance_zoom(&mut self) {
        self.instances.zoomed = !self.instances.zoomed && self.instances.order().len() > 1;
    }

    pub fn set_instance_debug(&mut self, id: InstanceId, debug: bool, cx: &mut Context<Self>) {
        if let Some(pane) = self.instances.get_mut(id) {
            pane.debug_mode = debug;
        }
        self.save_instances(cx);
    }

    // ── The program menu ──────────────────────────────────────────────────────

    pub fn toggle_program_menu(&mut self, id: InstanceId) {
        let open = self.instances.menu.is_some() && self.instances.front == id;
        self.select_instance(id, if open { Input::Text } else { Input::Menu });
        if !open {
            self.instances.menu = Some(ProgramMenu::default());
            self.scan_programs();
        }
    }

    /// Give a program to the front pane.
    pub fn choose_program(&mut self, choice: ProgramChoice, cx: &mut Context<Self>) {
        if let Some(pane) = self.instances.front_pane_mut() {
            match choice {
                ProgramChoice::Command => pane.program = Program::Command,
                ProgramChoice::File(file) => {
                    pane.program = Program::File;
                    pane.file = Some(file);
                }
            }
        }
        self.select_instance(self.instances.front, Input::Text);
        self.save_instances(cx);
    }

    // ── Start and stop ────────────────────────────────────────────────────────

    /// Start the programs of `ids`. A program that runs starts again.
    pub fn launch_instances(&mut self, ids: &[InstanceId]) {
        let mut builds: Vec<(PathBuf, Vec<(InstanceId, u64)>)> = Vec::new();
        for &id in ids {
            self.stop_instance(id);
            let Some(pane) = self.instances.get_mut(id) else {
                continue;
            };
            pane.log.clear();
            pane.term = None;
            let run = pane.run;
            match (pane.program, pane.file.clone()) {
                (Program::Command, _) => self.start_instance(id, None),
                (Program::File, None) => pane.fail("Select a C++ file or a terminal command."),
                (Program::File, Some(file)) => {
                    pane.phase = Phase::Building;
                    match builds.iter_mut().find(|(f, _)| *f == file) {
                        Some((_, panes)) => panes.push((id, run)),
                        None => builds.push((file, vec![(id, run)])),
                    }
                }
            }
        }
        for (file, of) in builds {
            self.build_instances(file, of.into());
        }
    }

    pub fn launch_all_instances(&mut self) {
        self.launch_instances(&self.instances.order());
    }

    /// Build the program of `file` one time for all panes of `of`.
    fn build_instances(&self, file: PathBuf, of: Launches) {
        let engine = self.engine.clone();
        let tx = self.app_tx.clone();
        let one = self.instances.builds.clone();
        let cache = self
            .instances
            .cache
            .clone()
            .unwrap_or_else(jade_build::instance_cache);
        self.runtime.spawn(async move {
            let _one = one.lock().await;
            let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let (line_tx, line_of) = (tx.clone(), of.clone());
            let forward = tokio::spawn(async move {
                while let Some(line) = out_rx.recv().await {
                    let of = line_of.clone();
                    let _ =
                        line_tx.send(AppEvent::Instance(InstanceEvent::BuildOutput { of, line }));
                }
            });
            let built = engine.build_instance(&file, &cache, &out_tx).await;
            drop(out_tx);
            // Each line comes before the result.
            let _ = forward.await;
            let result = match (built.success, built.executable) {
                (true, Some(exe)) => {
                    let folder = file.parent().unwrap_or(Path::new("/")).to_path_buf();
                    Ok(Built {
                        exe,
                        cwd: built.project_root.unwrap_or(folder),
                    })
                }
                _ => Err(match built.errors.first() {
                    Some(e) => format!("The build failed: {}", e.message),
                    None => "The build failed.".to_string(),
                }),
            };
            let _ = tx.send(AppEvent::Instance(InstanceEvent::Built { of, result }));
        });
    }

    /// Start the program of a pane. `built` is the program of its file.
    fn start_instance(&mut self, id: InstanceId, built: Option<&Built>) {
        if let Err(e) = self.try_start(id, built) {
            if let Some(pane) = self.instances.get_mut(id) {
                pane.fail(e);
            }
        }
    }

    fn try_start(&mut self, id: InstanceId, built: Option<&Built>) -> Result<(), String> {
        let order = self.instances.order();
        let index = order.iter().position(|p| *p == id).unwrap_or(0);
        let workspace = self.instances.workspace.clone();
        let pane = self.instances.get(id).ok_or("The pane is closed.")?;
        let text = expand(pane.text().text(), index, order.len());
        let debug = pane.debug_mode;
        let (program, args, env, cwd) = match built {
            Some(built) => {
                let (env, args) = split_env(split_words(&text)?, true);
                let exe = built.exe.display().to_string();
                (exe, args, env, built.cwd.clone())
            }
            None if debug => {
                let (env, mut words) = split_env(split_words(&text)?, false);
                if words.is_empty() {
                    return Err("Type the command that starts the program.".into());
                }
                let path = std::env::var("PATH").unwrap_or_default();
                let exe = resolve_program(&words.remove(0), &workspace, &path)?;
                (exe.display().to_string(), words, env, workspace)
            }
            None => {
                let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
                // With no command the pane is a terminal.
                let args = match text.trim() {
                    "" => vec!["-l".to_string()],
                    _ => vec!["-c".to_string(), text],
                };
                (shell, args, Vec::new(), workspace)
            }
        };
        if debug {
            return self.start_debugger(id, program, args, env, cwd);
        }
        let term = self
            .term
            .create_with_command(&cwd, &program, &args, &env)
            .map_err(|e| format!("The program did not start: {e}"))?;
        if let Some(pane) = self.instances.get_mut(id) {
            pane.term = Some(TermSession::new(term, program));
            pane.phase = Phase::Live;
        }
        Ok(())
    }

    /// Start a program under its own debugger. The program uses the terminal
    /// of the pane, and the debugger talks to Jade.
    fn start_debugger(
        &mut self,
        id: InstanceId,
        program: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        cwd: PathBuf,
    ) -> Result<(), String> {
        let (term, device) = self
            .term
            .create_tty(&cwd)
            .map_err(|e| format!("There is no terminal for the program: {e}"))?;
        let spec = LaunchSpec {
            program: program.clone(),
            args,
            cwd: cwd.display().to_string(),
            env,
            breakpoints: self.breakpoints.all(),
            tty: Some(device.display().to_string()),
        };
        let (driver, mut events) = match &self.instances.lldb {
            Some(program) => LldbDriver::with_program(program),
            None => LldbDriver::new(),
        };
        let driver: SharedDriver = Arc::new(AsyncMutex::new(driver));
        let Some(pane) = self.instances.get_mut(id) else {
            self.term.destroy(term);
            return Ok(());
        };
        let run = pane.run;
        pane.term = Some(TermSession::new(term, program));
        pane.phase = Phase::Starting;
        pane.driver = Some(driver.clone());

        let tx = self.app_tx.clone();
        self.runtime.spawn(async move {
            while let Some(event) = events.recv().await {
                let event = InstanceEvent::Debug(id, run, event);
                if tx.send(AppEvent::Instance(event)).is_err() {
                    break;
                }
            }
        });
        let tx = self.app_tx.clone();
        let one = self.instances.starts.clone();
        let start = self.runtime.spawn(async move {
            let _one = one.lock().await;
            let event = match driver.lock().await.launch(&spec).await {
                Ok(()) => InstanceEvent::Started(id, run),
                Err(e) => InstanceEvent::StartFailed(id, run, e.to_string()),
            };
            let _ = tx.send(AppEvent::Instance(event));
        });
        if let Some(pane) = self.instances.get_mut(id) {
            pane.starting = Some(start.abort_handle());
        }
        Ok(())
    }

    /// End the program of a pane. The text of its terminal stays.
    pub fn stop_instance(&mut self, id: InstanceId) {
        let Some(pane) = self.instances.get_mut(id) else {
            return;
        };
        if pane.is_busy() {
            pane.phase = Phase::Ended(None);
        }
        // Each event of this launch that comes now is late.
        pane.run += 1;
        pane.debug.on_stopped_by_user();
        self.release_debugger(id);
        self.release_terminal(id);
    }

    pub fn stop_instances(&mut self) {
        for id in self.instances.order() {
            self.stop_instance(id);
        }
    }

    /// End the debugger of a pane.
    fn release_debugger(&mut self, id: InstanceId) {
        let Some(pane) = self.instances.get_mut(id) else {
            return;
        };
        if let Some(start) = pane.starting.take() {
            start.abort();
        }
        if let Some(driver) = pane.driver.take() {
            self.runtime.spawn(async move {
                driver.lock().await.stop().await;
            });
        }
    }

    /// End the terminal of a pane. Its last text stays on screen.
    fn release_terminal(&mut self, id: InstanceId) {
        let Some(pane) = self.instances.get_mut(id) else {
            return;
        };
        let term = pane.term.as_mut().filter(|t| !t.exited).map(|t| {
            t.exited = true;
            t.id
        });
        if let Some(term) = term {
            if let (Some(t), Some(last)) = (pane.term.as_mut(), self.term.snapshot(term)) {
                t.show(last);
            }
            self.term.destroy(term);
        }
    }

    /// Step, continue, or pause each program that can do it now.
    pub fn step_instances(&mut self, step: DebugStep) {
        for id in self.instances.order() {
            self.debug_step(DebugTarget::Instance(id), step);
        }
    }

    /// Show the matrix view of a pane. A new view starts with the first
    /// buffer of the frame.
    pub fn show_instance_matrix(&mut self, id: InstanceId, cx: &mut Context<Self>) {
        let Some(pane) = self.instances.get_mut(id) else {
            return;
        };
        pane.show_matrix = true;
        if pane.debug.matrix.is_none() {
            let first = pane.debug.locals.iter().find_map(crate::matrix::target);
            let expr = first.unwrap_or_default().to_string();
            self.open_matrix(DebugTarget::Instance(id), &expr, cx);
        }
    }

    // ── Events ────────────────────────────────────────────────────────────────

    pub(crate) fn on_instance_event(&mut self, event: InstanceEvent) {
        match event {
            InstanceEvent::Programs(files) => self.instances.programs = files,
            InstanceEvent::BuildOutput { of, line } => {
                let line = crate::output::strip_ansi(&line);
                for (id, run) in of.iter() {
                    let Some(pane) = self.instances.launch_mut(*id, *run) else {
                        continue;
                    };
                    let lines = line.trim_end_matches('\n').split('\n');
                    pane.log.extend(lines.map(|l| l.trim_end().to_string()));
                    let extra = pane.log.len().saturating_sub(LOG_MAX);
                    pane.log.drain(..extra);
                }
            }
            InstanceEvent::Built { of, result } => {
                for (id, run) in of.iter() {
                    let Some(pane) = self.instances.launch_mut(*id, *run) else {
                        continue;
                    };
                    match &result {
                        Ok(built) => self.start_instance(*id, Some(built)),
                        Err(e) => pane.fail(e.clone()),
                    }
                }
            }
            InstanceEvent::Started(id, run) => {
                if let Some(pane) = self.instances.launch_mut(id, run) {
                    pane.starting = None;
                    // A stop or the end of the program can come before this.
                    if pane.phase == Phase::Starting {
                        pane.phase = Phase::Live;
                        pane.debug.on_running();
                    }
                }
            }
            InstanceEvent::StartFailed(id, run, text) => {
                if let Some(pane) = self.instances.launch_mut(id, run) {
                    pane.fail(text);
                    pane.starting = None;
                    self.release_debugger(id);
                    self.release_terminal(id);
                }
            }
            InstanceEvent::Debug(id, run, event) => self.on_instance_debug(id, run, event),
        }
    }

    fn on_instance_debug(&mut self, id: InstanceId, run: u64, event: DebugEvent) {
        let alone = !self.instances.iter().any(Instance::is_paused);
        let Some(pane) = self.instances.launch_mut(id, run) else {
            return;
        };
        let target = DebugTarget::Instance(id);
        match event {
            DebugEvent::Output(text) => {
                pane.debug.push_console(&text);
            }
            DebugEvent::Stopped {
                reason,
                file,
                line,
                frames,
                locals,
            } => {
                pane.phase = Phase::Live;
                self.debug_stopped(target, reason, file, line, frames, locals);
                // The first program that stops comes to the front. After that
                // the user selects the pane, and the editor stays with it.
                if alone && self.instances.menu.is_none() && self.instances.input != Input::Text {
                    self.instances.front = id;
                }
                if self.instances.front == id {
                    self.reveal_debug_location(target);
                }
            }
            DebugEvent::Exited(code) => {
                pane.phase = Phase::Ended(Some(code));
                pane.debug.on_exited(code);
                // The terminal stays: its last text can come after this event.
                self.release_debugger(id);
            }
        }
    }

    /// Take a terminal event of a pane. False when the terminal is not here.
    pub(crate) fn on_instance_term(&mut self, event: &TermEvent) -> bool {
        let (TermEvent::Damaged { id } | TermEvent::Exited { id, .. }) = event;
        let Some(pane) = self.instances.by_term(*id) else {
            return false;
        };
        let Some(term) = pane.term.as_mut() else {
            return false;
        };
        if let Some(snapshot) = self.term.snapshot(*id) {
            term.show(snapshot);
        }
        if let TermEvent::Exited { code, .. } = event {
            term.exited = true;
            term.exit_code = *code;
            // The terminal of a debugged program does not end with it.
            if pane.driver.is_none() && pane.phase == Phase::Live {
                pane.phase = Phase::Ended(*code);
            }
            self.term.destroy(*id);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        split_words(text).unwrap()
    }

    #[test]
    fn each_pane_gets_its_own_flags() {
        let text = "--world-size {n} --name node{i}";
        let all: Vec<_> = (0..4).map(|i| expand(text, i, 4)).collect();
        assert_eq!(all[0], "--world-size 4 --name node0");
        assert_eq!(all[3], "--world-size 4 --name node3");
        assert_eq!(expand("--json {a} {}", 1, 2), "--json {a} {}");
    }

    #[test]
    fn words_follow_the_rules_of_a_shell() {
        assert_eq!(words("  --a  1\t--b=2 "), ["--a", "1", "--b=2"]);
        assert_eq!(
            words(r#"'a b' "c d" e\ f x"y z"w"#),
            ["a b", "c d", "e f", "xy zw"]
        );
        assert_eq!(
            words(r#""a\"b" "a\nb" '' 'a\b'"#),
            ["a\"b", "a\\nb", "", "a\\b"]
        );
        assert!(words("").is_empty());
        assert!(split_words("--name 'node").unwrap_err().contains('\''));
    }

    #[test]
    fn environment_comes_from_the_front_of_the_line() {
        let env = |text: &str, capitals| split_env(words(text), capitals);
        let (vars, rest) = env("MASTER=10.0.0.1 RANK_0=1 --lr=2 X=3", true);
        assert_eq!(vars.len(), 2);
        assert_eq!(vars[0], ("MASTER".into(), "10.0.0.1".into()));
        assert_eq!(rest, ["--lr=2", "X=3"]);
        // A program can have `rank=0` as an argument.
        assert_eq!(env("rank=0", true), (vec![], vec!["rank=0".into()]));
        let (vars, rest) = env("rank=0 ./peer", false);
        assert_eq!((vars.len(), rest), (1, vec!["./peer".to_string()]));
        assert_eq!(env("=x 1A=2", false).0, vec![]);
    }

    #[test]
    fn a_debugged_command_needs_a_program_file() {
        let dir = std::env::temp_dir().join(format!("jade-inst-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run.sh"), "#!/bin/sh\n./peer\n").unwrap();
        std::fs::write(dir.join("peer"), [0xcf, 0xfa, 0xed, 0xfe]).unwrap();
        let path = dir.display().to_string();
        let find = |name| resolve_program(name, &dir, &path);
        assert_eq!(find("./peer").unwrap(), dir.join("./peer"));
        assert_eq!(find("peer").unwrap(), dir.join("peer"));
        assert!(find("./run.sh").unwrap_err().contains("script"));
        assert!(find("./none").is_err() && find("none").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_the_files_that_have_a_main_function() {
        for (yes, source) in [
            (true, "int main(int argc, char** argv) {"),
            (true, "#include <x>\nauto main () -> int {"),
            (true, "int\nmain(void)\n{"),
            (false, "// int main() is in peer.cpp\nvoid f();"),
            (false, "int domain(int x);"),
            (false, "void f() { return main (1); }"),
            (false, "int main_loop(int x);"),
        ] {
            assert_eq!(has_main(source), yes, "{source}");
        }
    }

    #[test]
    fn the_settings_come_back_from_a_file() {
        let mut a = Instances::default();
        let first = a.new_id();
        a.panes.push(Instance {
            file: Some("/w/peer.cpp".into()),
            args: LineEdit::new("--name node{i}"),
            debug_mode: true,
            ..Instance::new(first)
        });
        let mut root = Node::Pane(first);
        let second = a.new_id();
        root.split(first, Axis::Horizontal, second);
        a.panes.push(Instance {
            program: Program::Command,
            command: LineEdit::new("tail -f log"),
            ..Instance::new(second)
        });
        a.root = Some(root);

        let saved = a.save().unwrap();
        let json = serde_json::to_string(&saved).unwrap();
        let mut b = Instances {
            last_id: 7,
            ..Default::default()
        };
        assert!(b.restore(&serde_json::from_str(&json).unwrap()));
        assert_eq!(b.order(), [8, 9]);
        assert_eq!(b.front, 8);
        assert_eq!(b.save().unwrap(), saved);
        assert_eq!(b.new_id(), 10);
        // A pane that is not in the list, or that is in two places.
        for layout in [SavedNode::Pane(2), saved.layout.clone()] {
            let bad = SavedInstances {
                layout,
                panes: saved.panes[..1].to_vec(),
            };
            assert!(!Instances::default().restore(&bad));
        }
    }
}
