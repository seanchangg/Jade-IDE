//! The controls of a debug session, for each place that has one: the DEBUG
//! panel of the main window, and each pane of the Instances window.
//!
//! A session has two parts. [`DebugSession`] is what the UI shows, and
//! `LldbDriver` talks to its own `lldb` process. [`DebugTarget`] says which
//! session a button, a key, or an answer belongs to. Each request to a driver
//! runs on the tokio runtime, and the answer comes back as an
//! [`AppEvent::DebugReply`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::Context;
use jade_debug::{BufferData, LldbDriver, LocalVariable};
use tokio::sync::Mutex as AsyncMutex;

use crate::app::{AppEvent, JadeApp};
use crate::debug::{BreakpointChange, DebugSession, DebugStatus};
use crate::instances::InstanceId;
use crate::matrix;
use crate::panels::matrix_view::MatrixPane;

pub type SharedDriver = Arc<AsyncMutex<LldbDriver>>;

/// The place of a debug session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugTarget {
    /// The DEBUG panel of the main window.
    Main,
    /// A pane of the Instances window.
    Instance(InstanceId),
}

impl DebugTarget {
    /// The first part of the element ids of its views.
    pub fn name(self) -> String {
        match self {
            DebugTarget::Main => "dbg".to_string(),
            DebugTarget::Instance(id) => format!("inst-{id}"),
        }
    }
}

/// What the debugger does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugStep {
    Continue,
    Pause,
    Over,
    Into,
    Out,
}

/// An answer of a driver.
#[derive(Debug)]
pub enum DebugReply {
    /// The children of the variable at an lldb path.
    Children {
        path: String,
        children: Vec<LocalVariable>,
    },
    /// The locals of the frame at an index of [`DebugSession::frames`].
    Locals {
        frame: usize,
        locals: Vec<LocalVariable>,
    },
    /// The bytes for the matrix view.
    Buffer {
        request: u64,
        /// The buffer that the driver read.
        expr: String,
        result: Result<BufferData, String>,
    },
}

impl JadeApp {
    pub fn debug_session(&self, target: DebugTarget) -> Option<&DebugSession> {
        match target {
            DebugTarget::Main => Some(&self.debug),
            DebugTarget::Instance(id) => self.instances.get(id).map(|i| &i.debug),
        }
    }

    pub fn debug_session_mut(&mut self, target: DebugTarget) -> Option<&mut DebugSession> {
        match target {
            DebugTarget::Main => Some(&mut self.debug),
            DebugTarget::Instance(id) => self.instances.get_mut(id).map(|i| &mut i.debug),
        }
    }

    fn driver_of(&self, target: DebugTarget) -> Option<SharedDriver> {
        match target {
            DebugTarget::Main => self.driver.clone(),
            DebugTarget::Instance(id) => self.instances.get(id)?.driver.clone(),
        }
    }

    /// Ask the driver of `target` for something, and send the answer to the
    /// app. An answer for an older stop of the program has no effect.
    fn debug_request<F, R>(&self, target: DebugTarget, ask: F)
    where
        F: FnOnce(SharedDriver) -> R + Send + 'static,
        R: std::future::Future<Output = DebugReply> + Send,
    {
        let (Some(driver), Some(session)) = (self.driver_of(target), self.debug_session(target))
        else {
            return;
        };
        let stop = session.stop;
        let tx = self.app_tx.clone();
        self.runtime.spawn(async move {
            let reply = ask(driver).await;
            let _ = tx.send(AppEvent::DebugReply {
                target,
                stop,
                reply,
            });
        });
    }

    /// Continue, pause, or step. A step or a continue needs a program that is
    /// paused, and a pause needs one that runs.
    pub fn debug_step(&mut self, target: DebugTarget, step: DebugStep) {
        let Some(driver) = self.driver_of(target) else {
            return;
        };
        let Some(session) = self.debug_session_mut(target) else {
            return;
        };
        let wants = match step {
            DebugStep::Pause => DebugStatus::Running,
            _ => DebugStatus::Paused,
        };
        if session.status != wants {
            return;
        }
        if step != DebugStep::Pause {
            session.on_resumed(step != DebugStep::Continue);
        }
        self.runtime.spawn(async move {
            let driver = driver.lock().await;
            match step {
                DebugStep::Continue => driver.continue_().await,
                DebugStep::Pause => driver.pause().await,
                DebugStep::Over => driver.step_over().await,
                DebugStep::Into => driver.step_into().await,
                DebugStep::Out => driver.step_out().await,
            }
        });
    }

    /// Apply a `Stopped` event to `target`: the new frames and variables, and
    /// a new request for each part that the user has open.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn debug_stopped(
        &mut self,
        target: DebugTarget,
        reason: String,
        file: String,
        line: u32,
        frames: Vec<jade_debug::StackFrame>,
        locals: Vec<LocalVariable>,
    ) {
        let Some(session) = self.debug_session_mut(target) else {
            return;
        };
        let expanded = session.on_stopped(reason, file, line, frames, locals);
        self.refresh_variables(target, expanded);
    }

    fn refresh_variables(&mut self, target: DebugTarget, expanded: Vec<String>) {
        for path in expanded {
            self.request_var_children(target, path);
        }
        if self
            .debug_session(target)
            .is_some_and(|s| s.matrix.is_some())
        {
            self.load_matrix(target);
        }
    }

    pub(crate) fn on_debug_reply(&mut self, target: DebugTarget, stop: u64, reply: DebugReply) {
        let Some(session) = self.debug_session_mut(target).filter(|s| s.stop == stop) else {
            return;
        };
        match reply {
            DebugReply::Children { path, children } => session.set_children(path, children),
            DebugReply::Locals { frame, locals } => {
                if session.active_frame == frame {
                    session.locals = locals;
                    session.children.clear();
                    let expanded = session.expanded.iter().cloned().collect();
                    self.refresh_variables(target, expanded);
                }
            }
            DebugReply::Buffer {
                request,
                expr,
                result,
            } => session.set_buffer(request, &expr, result),
        }
    }

    /// Select a stack frame: show its line in the editor and its variables in
    /// the panel.
    pub fn debug_select_frame(&mut self, target: DebugTarget, index: usize) {
        let Some(session) = self.debug_session_mut(target) else {
            return;
        };
        let Some(frame) = session.frames.get(index).map(|f| f.index) else {
            return;
        };
        session.select_frame(index);
        self.reveal_debug_location(target);
        self.debug_request(target, move |d: SharedDriver| async move {
            DebugReply::Locals {
                frame: index,
                locals: d.lock().await.select_frame(frame).await,
            }
        });
    }

    /// Toggle a variable's expansion; lazily fetch its children on expand.
    pub fn debug_toggle_var(&mut self, target: DebugTarget, path: &str) {
        let fetch = self
            .debug_session_mut(target)
            .and_then(|s| s.toggle_var(path));
        if let Some(path) = fetch {
            self.request_var_children(target, path);
        }
    }

    fn request_var_children(&self, target: DebugTarget, path: String) {
        self.debug_request(target, move |d: SharedDriver| async move {
            let children = d.lock().await.get_var_children(&path).await;
            DebugReply::Children { path, children }
        });
    }

    // ── The matrix view ───────────────────────────────────────────────────────

    /// Select the tab of the matrix view. The main panel has no tabs.
    fn matrix_tab(&mut self, target: DebugTarget, show: bool) {
        if let DebugTarget::Instance(id) = target {
            if let Some(pane) = self.instances.get_mut(id) {
                pane.show_matrix = show;
            }
        }
    }

    /// Show `expr` as a matrix in the session of `target`.
    pub fn open_matrix(&mut self, target: DebugTarget, expr: &str, cx: &mut Context<Self>) {
        let focus = cx.focus_handle();
        let Some(session) = self.debug_session_mut(target) else {
            return;
        };
        match &mut session.matrix {
            Some(pane) => pane.show(expr),
            None => session.matrix = Some(MatrixPane::new(expr, focus)),
        }
        self.matrix_tab(target, true);
        self.load_matrix(target);
    }

    pub fn close_matrix(&mut self, target: DebugTarget) {
        if let Some(session) = self.debug_session_mut(target) {
            session.matrix = None;
        }
        self.matrix_tab(target, false);
    }

    /// Read the buffer of the matrix view again.
    pub fn load_matrix(&mut self, target: DebugTarget) {
        let Some(session) = self
            .debug_session_mut(target)
            .filter(|s| s.status == DebugStatus::Paused)
        else {
            return;
        };
        let Some((request, expr)) = session.matrix.as_mut().and_then(MatrixPane::begin_load) else {
            return;
        };
        let expr = session.buffer_expr(&expr);
        self.debug_request(target, move |d: SharedDriver| async move {
            let result = d.lock().await.read_buffer(&expr, matrix::MAX_BYTES).await;
            DebugReply::Buffer {
                request,
                expr,
                result,
            }
        });
    }

    // ── Source locations ──────────────────────────────────────────────────────

    /// Show the selected frame of `target` in the editor of the main window.
    pub(crate) fn reveal_debug_location(&mut self, target: DebugTarget) {
        let Some((file, line)) = self
            .debug_session(target)
            .and_then(DebugSession::selected_location)
        else {
            return;
        };
        let near = match target {
            DebugTarget::Main => None,
            DebugTarget::Instance(id) => self.instances.get(id).and_then(|i| i.file.clone()),
        };
        // Code with no source here (a system library): the editor stays.
        let Some(path) = self.find_source(&file, near.as_deref()) else {
            return;
        };
        if self.active_file.as_deref() != Some(path.as_path()) {
            self.open_file(path);
        }
        self.reveal_line(line as usize);
    }

    /// The path of a file that lldb reports. The report has only the file name
    /// most of the time. `near` is a file of the same program.
    fn find_source(&mut self, reported: &str, near: Option<&Path>) -> Option<PathBuf> {
        let reported = Path::new(reported);
        if reported.is_absolute() {
            return reported.is_file().then(|| reported.to_path_buf());
        }
        let name = reported.file_name()?;
        let same = |p: &Path| p.file_name() == Some(name);
        if let Some(active) = self.active_file.clone().filter(|p| same(p)) {
            return Some(active);
        }
        if let Some(path) = near.map(|p| p.with_file_name(name)).filter(|p| p.is_file()) {
            return Some(path);
        }
        if let Some(tab) = self.editor.tabs.iter().find(|t| same(&t.path)) {
            return Some(tab.path.clone());
        }
        self.workspace_files()
            .iter()
            .find(|f| same(&f.path))
            .map(|f| f.path.clone())
    }

    /// The session whose line the editor marks: the main one while it is
    /// paused, or else the front pane of the Instances window.
    pub(crate) fn pointer_session(&self) -> Option<&DebugSession> {
        [
            DebugTarget::Main,
            DebugTarget::Instance(self.instances.front),
        ]
        .into_iter()
        .filter_map(|t| self.debug_session(t))
        .find(|s| s.has_pointer())
    }

    /// Tell each live debugger about a breakpoint that the user changed.
    pub(crate) fn sync_breakpoint(&self, file: &str, line: u32, change: BreakpointChange) {
        let drivers = self
            .driver
            .iter()
            .chain(self.instances.live_drivers())
            .cloned();
        for driver in drivers {
            let file = file.to_string();
            self.runtime.spawn(async move {
                let d = driver.lock().await;
                match change {
                    BreakpointChange::Added => d.set_breakpoint(&file, line).await,
                    BreakpointChange::Removed => d.remove_breakpoint(&file, line).await,
                }
            });
        }
    }
}
