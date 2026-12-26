//! Embedded mode in the app (`docs/embedded-mode.md` §3.1, §3.5 to §3.11).
//!
//! The engine is `jade_build::embedded`. This module connects it to the app:
//!
//! - Detection on each change of the active file (§3.1).
//! - Build, Run, Upload only, Monitor, and Configure through the driver
//!   (§3.5 to §3.7). The jobs run on the tokio runtime and report through
//!   [`AppEvent`]s, as the host build does.
//! - The serial monitor and menuconfig in terminal tabs.
//! - The clangd flags, the compile database job that runs before the first
//!   build (§3.10), and the read-only rule for tool chain files (§3.8).
//! - The state behind the BOARD section of the runtime panel (§3.11). The
//!   renderer is `panels::board_section`.
//!
//! The module is a child of `app` (declared with `#[path]`, as `dim_input`
//! is), so it can read the private fields of [`JadeApp`].

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{Context, FocusHandle};
use jade_build::embedded::{
    self as engine, BoardEntry, BoardOption, DriverId, EmbeddedDriver, EmbeddedRequest,
    MonitorCommand, PortChoice, PortEntry, ToolStatus, UploadError,
};
use jade_build::{BuildResult, EmbeddedSettings, OutputSink};
use jade_term::TermId;
use tokio::sync::mpsc::UnboundedSender;

use super::{AppEvent, AppMode, BottomView, JadeApp, ToastKind};
use crate::panels::terminal_panel::{self, TermSession};

/// The title of the terminal tab that runs IDF menuconfig (§3.7).
pub const CONFIGURE_TITLE: &str = "menuconfig";

/// The build output shows this once per session, when an embedded project
/// has no compile database and no board, so that the index cannot run (§3.10).
pub const INDEX_NOTICE: &str =
    "clangd: choose a board in the BOARD section to index the target headers.";

/// After the app stops a monitor, the upload waits this long. The terminal
/// reaper sends SIGHUP at once and SIGTERM 500 ms later, and the serial port
/// stays busy until the monitor process exits.
const MONITOR_RELEASE: Duration = Duration::from_millis(600);

/// The longest time a job waits for its output forwarder to drain.
const DRAIN_LIMIT: Duration = Duration::from_secs(2);

/// The number of catalog rows that the board search shows.
pub const BOARD_MATCHES: usize = 8;

/// The title of the terminal tab that runs the serial monitor (§3.7).
pub fn monitor_title(port: &str) -> String {
    format!("monitor {port}")
}

/// The embedded job in flight. The app runs one at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddedTask {
    /// Build only (§3.5).
    Build,
    /// Build, stop the monitor, upload, start the monitor (§3.7).
    Run,
    /// Stop the monitor, upload, start the monitor. No build.
    Upload,
}

impl EmbeddedTask {
    /// The word that the BOARD section shows while the job runs.
    pub fn label(self) -> &'static str {
        match self {
            EmbeddedTask::Build => "build in progress",
            EmbeddedTask::Run => "upload in progress: build, upload, monitor",
            EmbeddedTask::Upload => "upload in progress: no build",
        }
    }
}

/// The UI state of the BOARD section that is not a setting.
#[derive(Default)]
pub struct BoardUi {
    /// Focus of the section's text inputs (board search, monitor baud).
    /// Made on the first render; `None` headless.
    pub focus: Option<FocusHandle>,
    /// The project that the lazy load ran for. A different project loads again.
    pub loaded: Option<(DriverId, PathBuf)>,
    /// True while a port scan runs.
    pub ports_scanning: bool,
    /// True while the port list shows under the Port row.
    pub port_picker_open: bool,
    /// The key of the board option whose value list shows, if any.
    pub option_open: Option<String>,
    /// The monitor baud text while the user types it. `None` when not in edit.
    pub baud_edit: Option<String>,
    /// One line of feedback under the section (for example "command copied").
    pub status: Option<String>,
}

/// The rows of `catalog` that match `query`, best first, at most `n` (§3.3).
/// A row matches when each word of the query is in its name or its id. The
/// match ignores case. A name that starts with the query comes first, then the
/// installed boards, then the catalog order.
pub fn board_matches<'a>(catalog: &'a [BoardEntry], query: &str, n: usize) -> Vec<&'a BoardEntry> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let words: Vec<&str> = q.split_whitespace().collect();
    let mut hits: Vec<(usize, &BoardEntry)> = catalog
        .iter()
        .enumerate()
        .filter(|(_, b)| {
            let name = b.name.to_lowercase();
            let id = b.id.to_lowercase();
            words.iter().all(|w| name.contains(w) || id.contains(w))
        })
        .collect();
    hits.sort_by_key(|(i, b)| {
        // Only the name counts here: each FQBN of a core starts with the same
        // vendor text, so an id prefix does not rank a board.
        let starts = b.name.to_lowercase().starts_with(&q);
        (!starts, !b.installed, *i)
    });
    hits.into_iter().take(n).map(|(_, b)| b).collect()
}

/// The catalog name of the board `id`, if the catalog has it.
pub fn board_name<'a>(catalog: &'a [BoardEntry], id: &str) -> Option<&'a str> {
    catalog
        .iter()
        .find(|b| !id.is_empty() && b.id == id)
        .map(|b| b.name.as_str())
}

/// The command that installs the core of a board that is not installed.
pub fn core_install_command(core: &str) -> String {
    format!("arduino-cli core install {core}")
}

/// One output line per port candidate, for a failed auto-detection (§3.4).
pub fn candidate_lines(candidates: &[PortEntry]) -> Vec<String> {
    candidates
        .iter()
        .map(|p| {
            if p.description.is_empty() {
                format!("  {}", p.path)
            } else {
                format!("  {}  {}", p.path, p.description)
            }
        })
        .collect()
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// The global config file of the Electron app:
/// `~/Library/Application Support/Jade/jade-config.json`.
fn electron_config_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/Jade/jade-config.json"))
}

/// The ESP-IDF directory (§2.3). The setting is `idfPath` in the global
/// `jade-config.json`, when that file sets it. Then `$IDF_PATH`, then
/// `~/esp/esp-idf`.
fn resolve_idf_dir() -> Option<PathBuf> {
    let setting = electron_config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("idfPath").and_then(|x| x.as_str()).map(PathBuf::from));
    engine::resolve_idf_path(setting.as_deref(), &home_dir())
}

/// A sink for driver output and the task that forwards it as
/// [`AppEvent::BuildOutput`] lines. Drop the sink, then await the task, so
/// that every line arrives before the next event.
fn output_sink(tx: &UnboundedSender<AppEvent>) -> (OutputSink, tokio::task::JoinHandle<()>) {
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let ftx = tx.clone();
    let forward = tokio::spawn(async move {
        while let Some(line) = out_rx.recv().await {
            let _ = ftx.send(AppEvent::BuildOutput(line));
        }
    });
    (out_tx, forward)
}

/// Close `out` and wait for its forwarder. The wait has a limit, because a
/// driver can keep a clone of the sink in a background task.
async fn drain(out: OutputSink, forward: tokio::task::JoinHandle<()>) {
    drop(out);
    let _ = tokio::time::timeout(DRAIN_LIMIT, forward).await;
}

/// The Build, Run, and Upload job (§3.5 to §3.7). It runs on the tokio
/// runtime and reports through `tx`.
async fn embedded_job(
    task: EmbeddedTask,
    driver: Arc<dyn EmbeddedDriver>,
    req: EmbeddedRequest,
    tx: UnboundedSender<AppEvent>,
) {
    // Step 1: build. The UI ends a Run when the build fails.
    if task != EmbeddedTask::Upload {
        let (out, forward) = output_sink(&tx);
        let res = driver.build(&req, &out).await;
        drain(out, forward).await;
        let ok = res.success;
        let _ = tx.send(AppEvent::BuildDone(res));
        if task == EmbeddedTask::Build || !ok {
            return;
        }
    }

    // Step 2: stop the previous monitor. The UI thread owns the terminals.
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    if tx.send(AppEvent::EmbeddedStopMonitor(ack_tx)).is_err() {
        return;
    }
    if ack_rx.await.unwrap_or(false) {
        tokio::time::sleep(MONITOR_RELEASE).await;
    }

    // Step 3: resolve the port, then upload.
    let port = match engine::resolve_port(&req.settings.port, &req.settings.board).await {
        Ok(port) => port,
        Err(e) => {
            if let UploadError::NoPort { candidates } = &e {
                for line in candidate_lines(candidates) {
                    let _ = tx.send(AppEvent::BuildOutput(line));
                }
            }
            let _ = tx.send(AppEvent::EmbeddedUpload(Err(e.to_string())));
            return;
        }
    };
    let (out, forward) = output_sink(&tx);
    let result = driver.upload(&req, &port, &out).await;
    drain(out, forward).await;
    if let Err(e) = result {
        let _ = tx.send(AppEvent::EmbeddedUpload(Err(e.to_string())));
        return;
    }
    let _ = tx.send(AppEvent::EmbeddedUpload(Ok(port.clone())));

    // Step 4: start the monitor. The IDF command can source `export.sh`,
    // which blocks, so it runs on a blocking thread.
    send_monitor(driver, req, port, tx).await;
}

/// The compile database job (§3.10). It runs on the tokio runtime and
/// reports through `tx`. A failure is one output line; the build output
/// holds the tool text.
async fn index_job(
    driver: Arc<dyn EmbeddedDriver>,
    req: EmbeddedRequest,
    tx: UnboundedSender<AppEvent>,
) {
    let (out, forward) = output_sink(&tx);
    let res = driver.compile_database(&req, &out).await;
    if let Err(e) = &res {
        let _ = out.send(format!("[jade] clangd: no compile database: {e}\n"));
    }
    drain(out, forward).await;
    let _ = tx.send(AppEvent::EmbeddedIndexed {
        root: req.root,
        board: req.settings.board,
        ok: res.is_ok(),
    });
}

/// Make the monitor command for `port` and send it to the UI thread.
async fn send_monitor(
    driver: Arc<dyn EmbeddedDriver>,
    req: EmbeddedRequest,
    port: String,
    tx: UnboundedSender<AppEvent>,
) {
    let p = port.clone();
    if let Ok(command) = tokio::task::spawn_blocking(move || driver.monitor_command(&req, &p)).await
    {
        let _ = tx.send(AppEvent::EmbeddedMonitor { port, command });
    }
}

impl JadeApp {
    // ── Detection (§3.1) ─────────────────────────────────────────────────────

    /// Detect the embedded project of the active file and keep the driver in
    /// step (§3.1). Call it after each change of `active_file`. A repeat call
    /// with the same file, root, and mode does no disk work.
    ///
    /// With no active file, the workspace root is the start of the walk, so a
    /// sketch folder with no open tab is still a project. Hardware mode never
    /// detects.
    pub fn refresh_embedded_project(&mut self) {
        let probe = (
            self.active_file.clone(),
            self.workspace_root.clone(),
            self.mode,
        );
        if self.embedded_probe.as_ref() == Some(&probe) {
            return;
        }
        self.embedded_probe = Some(probe);
        let found = if self.mode == AppMode::Hardware {
            None
        } else {
            let home = home_dir();
            match &self.active_file {
                Some(file) => engine::detect(file, &home),
                None if self.workspace_opened => engine::detect(&self.workspace_root, &home),
                None => None,
            }
        };
        self.set_embedded_project(found);
    }

    /// Apply a detection result. The user's `driver` setting wins over the
    /// detected driver. With no setting, detection writes one.
    fn set_embedded_project(&mut self, found: Option<(DriverId, PathBuf)>) {
        let Some((detected, root)) = found else {
            self.embedded_project = None;
            self.embedded_driver = None;
            return;
        };
        let settings = self.embedded.get_or_insert_with(EmbeddedSettings::default);
        if settings.driver.is_none() {
            settings.driver = Some(detected.as_str().to_string());
        }
        let id = settings
            .driver
            .as_deref()
            .and_then(DriverId::parse)
            .unwrap_or(detected);
        let project = (id, root);
        if self.embedded_project.as_ref() == Some(&project) && self.embedded_driver.is_some() {
            return;
        }
        if self.embedded_idf_path.is_none() {
            self.embedded_idf_path = resolve_idf_dir();
        }
        if self.embedded_driver.as_ref().map(|d| d.id()) != Some(id) {
            self.embedded_driver = Some(engine::driver_for(id, self.embedded_idf_path.clone()));
        }
        if self.board_ui.loaded.as_ref() != Some(&project) {
            // The catalog and the options belong to the old project.
            self.embedded_tool = None;
            self.board_catalog.clear();
            self.board_options.clear();
            self.board_ui.option_open = None;
        }
        self.embedded_project = Some(project);
        self.ensure_compile_database(false);
    }

    /// The request for a driver call, from the project, the active file, and
    /// the settings.
    pub fn embedded_request(&self) -> Option<EmbeddedRequest> {
        let (_, root) = self.embedded_project.as_ref()?;
        Some(EmbeddedRequest {
            root: root.clone(),
            file: self.active_file.clone().unwrap_or_else(|| root.clone()),
            settings: self.embedded.clone().unwrap_or_default(),
            idf_path: self.embedded_idf_path.clone(),
        })
    }

    /// The embedded settings. Empty defaults when the workspace has none.
    pub fn embedded_settings(&self) -> EmbeddedSettings {
        self.embedded.clone().unwrap_or_default()
    }

    /// The compile database of the embedded project (§3.5).
    fn embedded_compile_db(&self) -> Option<PathBuf> {
        let driver = self.embedded_driver.as_ref()?;
        let (_, root) = self.embedded_project.as_ref()?;
        Some(driver.build_dir(root).join("compile_commands.json"))
    }

    /// The extra clangd arguments for the embedded project (§3.10). Empty for
    /// a host project.
    pub(crate) fn embedded_clangd_args(&self) -> Vec<String> {
        match (&self.embedded_driver, &self.embedded_project) {
            (Some(driver), Some((_, root))) => vec![
                format!(
                    "--compile-commands-dir={}",
                    driver.build_dir(root).display()
                ),
                format!("--query-driver={}", driver.query_driver_glob()),
            ],
            _ => Vec::new(),
        }
    }

    /// Record, at clangd start, whether clangd gets the embedded flags with a
    /// compile database on disk. After the first build makes the database, a
    /// clangd without it restarts.
    pub(super) fn note_lsp_embedded_index(&mut self, extra_args: &[String]) {
        self.lsp_embedded_index =
            !extra_args.is_empty() && self.embedded_compile_db().is_some_and(|p| p.is_file());
    }

    /// Stop clangd and start it again. Each open tab sends `didOpen` again
    /// when the new session is ready.
    fn restart_lsp(&mut self) {
        self.lsp = None;
        self.lsp_init_started = false;
        for tab in self.all_tabs_mut() {
            tab.lsp_opened = false;
        }
        self.status_line("[jade] clangd: restart with the target compile database");
        self.ensure_lsp();
    }

    // ── Compile database before the first build (§3.10) ─────────────────────

    /// Start the compile database job for the embedded project when the
    /// project has no database, or always with `again`. The job needs a
    /// board. Without one, the index notice shows once per session. No job
    /// starts while a build, an upload, or another index runs.
    pub fn ensure_compile_database(&mut self, again: bool) {
        if self.mode != AppMode::Software {
            return;
        }
        let (Some(driver), Some(req)) = (self.embedded_driver.clone(), self.embedded_request())
        else {
            return;
        };
        if self.embedded_busy.is_some() || self.embedded_indexing.is_some() {
            return;
        }
        let db = driver.build_dir(&req.root).join("compile_commands.json");
        if req.settings.board.trim().is_empty() {
            if !db.is_file() && !self.embedded_index_notice {
                self.embedded_index_notice = true;
                self.status_line(INDEX_NOTICE);
            }
            return;
        }
        if db.is_file() && !again {
            return;
        }
        let board = req.settings.board.clone();
        self.status_line(&format!(
            "[jade] clangd: indexing the headers of {board}..."
        ));
        self.embedded_indexing = Some((req.root.clone(), board));
        let tx = self.app_tx.clone();
        self.runtime.spawn(index_job(driver, req, tx));
    }

    /// The end of the compile database job. clangd restarts with the new
    /// database. A board change during the job starts the job again.
    pub(super) fn on_embedded_indexed(&mut self, root: PathBuf, board: String, ok: bool) {
        if self
            .embedded_indexing
            .as_ref()
            .is_some_and(|(r, _)| r == &root)
        {
            self.embedded_indexing = None;
        }
        let same_project = self
            .embedded_project
            .as_ref()
            .is_some_and(|(_, r)| r == &root);
        if !same_project {
            return;
        }
        if ok {
            let db = self.embedded_compile_db().is_some_and(|p| p.is_file());
            if db && self.lsp_init_started {
                self.restart_lsp();
            } else if db {
                self.status_line("[jade] clangd: the target headers are indexed");
            }
        }
        if self.embedded_settings().board != board {
            self.ensure_compile_database(true);
        }
    }

    // ── Build, Run, Upload (§3.5 to §3.7) ────────────────────────────────────

    /// Start an embedded job. Returns false when the job cannot start now: no
    /// embedded project, hardware mode, or another job in flight.
    pub fn start_embedded(&mut self, task: EmbeddedTask) -> bool {
        if self.mode == AppMode::Hardware {
            return false;
        }
        let (Some(driver), Some(req)) = (self.embedded_driver.clone(), self.embedded_request())
        else {
            self.status_line("[jade] No embedded project for the active file");
            return false;
        };
        if let Some(busy) = self.embedded_busy {
            // Stop does not cancel a driver job, so the job must end first.
            self.status_line(&format!("[jade] Wait: {}", busy.label()));
            return false;
        }
        if self.embedded_indexing.is_some() {
            self.status_line("[jade] Wait: the header index is in progress");
            return false;
        }
        if self.building || self.running || self.debugging {
            return false;
        }
        self.embedded_busy = Some(task);
        self.output_visible = true;
        self.bottom_closing = false;
        self.bottom_view = BottomView::Output;
        if task != EmbeddedTask::Build {
            // A fresh OUTPUT per run, as the host Run does.
            self.output.clear();
            self.output_stick = true;
            self.running = true;
            self.run_started = Some(Instant::now());
        }
        let name = req
            .root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if task == EmbeddedTask::Upload {
            self.status_line(&format!("[jade] Uploading {name}..."));
        } else {
            self.building = true;
            self.mem.reset();
            self.embedded_build_root = Some((req.root.clone(), driver.clone()));
            let board = if req.settings.board.is_empty() {
                "no board".to_string()
            } else {
                req.settings.board.clone()
            };
            self.status_line(&format!(
                "[jade] Building {name} ({}, {board})...",
                driver.id().as_str()
            ));
        }
        let tx = self.app_tx.clone();
        self.runtime.spawn(embedded_job(task, driver, req, tx));
        true
    }

    /// The end of an embedded build. `on_build_done` calls it in place of the
    /// host bookkeeping, so that host Run never launches a target image.
    pub(super) fn on_embedded_build_done(
        &mut self,
        root: PathBuf,
        driver: Arc<dyn EmbeddedDriver>,
        res: BuildResult,
    ) {
        // §3.9: the memory bar shows flash and RAM in place of the heap.
        self.mem.set_static_size(driver.size_report(&root));
        // §3.10: a clangd that started without the compile database restarts
        // once the database exists.
        let db = driver.build_dir(&root).join("compile_commands.json");
        let same_project = self
            .embedded_project
            .as_ref()
            .is_some_and(|(_, r)| r == &root);
        if res.success
            && same_project
            && db.is_file()
            && self.lsp_init_started
            && !self.lsp_embedded_index
        {
            self.restart_lsp();
        }
        match self.embedded_busy {
            Some(EmbeddedTask::Build) => self.embedded_busy = None,
            Some(EmbeddedTask::Run) if !res.success => {
                self.embedded_busy = None;
                self.running = false;
                self.run_started = None;
                self.status_line("[jade] Run stopped: the build failed. Jade did not upload.");
            }
            _ => {}
        }
        self.embedded_last_build = Some(res);
    }

    /// The end of an upload: the port on success, else the message.
    pub(super) fn on_embedded_upload(&mut self, res: Result<String, String>) {
        self.running = false;
        self.building = false;
        self.run_started = None;
        self.embedded_busy = None;
        match res {
            Ok(port) => {
                self.status_line(&format!("[jade] Upload done on {port}"));
                self.push_toast(ToastKind::Success, format!("Uploaded · {port}"));
            }
            Err(message) => {
                self.status_line(&format!("[jade] Upload stopped: {message}"));
                self.push_toast(ToastKind::Error, "Upload failed");
            }
        }
    }

    /// The action bar's Upload button (§3.7): build, stop the monitor, upload,
    /// start the monitor. The host Run button does the same for an embedded
    /// project, so one job type serves both.
    pub fn action_upload(&mut self) {
        self.start_embedded(EmbeddedTask::Run);
    }

    /// Upload only (§3.7): stop the monitor, upload the last build, start the
    /// monitor. No build.
    pub fn action_upload_only(&mut self) {
        self.start_embedded(EmbeddedTask::Upload);
    }

    /// Monitor: stop the old monitor, resolve the port, open a new monitor.
    pub fn action_monitor(&mut self) {
        if self.mode == AppMode::Hardware {
            return;
        }
        let (Some(driver), Some(req)) = (self.embedded_driver.clone(), self.embedded_request())
        else {
            self.status_line("[jade] No embedded project for the active file");
            return;
        };
        if matches!(
            self.embedded_busy,
            Some(EmbeddedTask::Run | EmbeddedTask::Upload)
        ) {
            self.status_line("[jade] An upload is in progress. The monitor starts after it.");
            return;
        }
        self.stop_monitor();
        let tx = self.app_tx.clone();
        self.runtime.spawn(async move {
            match engine::resolve_port(&req.settings.port, &req.settings.board).await {
                Ok(port) => send_monitor(driver, req, port, tx).await,
                Err(e) => {
                    if let UploadError::NoPort { candidates } = &e {
                        for line in candidate_lines(candidates) {
                            let _ = tx.send(AppEvent::BuildOutput(line));
                        }
                    }
                    let _ = tx.send(AppEvent::BuildOutput(format!("[jade] Monitor: {e}")));
                }
            }
        });
    }

    /// Configure (§3.7, IDF only): open `idf.py menuconfig` in a terminal tab.
    pub fn action_configure(&mut self) {
        let (Some(driver), Some(req)) = (self.embedded_driver.clone(), self.embedded_request())
        else {
            self.status_line("[jade] No embedded project for the active file");
            return;
        };
        if driver.id() != DriverId::Idf {
            self.status_line("[jade] Configure applies to ESP-IDF projects only");
            return;
        }
        let tx = self.app_tx.clone();
        self.runtime.spawn(async move {
            let command = tokio::task::spawn_blocking(move || driver.config_command(&req)).await;
            if let Ok(Some(command)) = command {
                let _ = tx.send(AppEvent::EmbeddedConfigure(command));
            }
        });
    }

    // ── Terminals: the monitor and menuconfig ────────────────────────────────

    /// Stop the serial monitor that Jade started, if any: remove its tab and
    /// kill its process. Returns true when the monitor process was still
    /// running, so the caller waits for the port to come free.
    pub fn stop_monitor(&mut self) -> bool {
        let Some(id) = self.monitor_term.take() else {
            return false;
        };
        let running = self
            .terms
            .iter()
            .find(|s| s.id == id)
            .is_some_and(|s| !s.exited);
        self.remove_term_session(id);
        self.term.destroy(id);
        running
    }

    /// Remove the tab of terminal `id` and keep `term_index` on a valid tab.
    fn remove_term_session(&mut self, id: TermId) {
        let Some(i) = self.terms.iter().position(|s| s.id == id) else {
            return;
        };
        self.terms.remove(i);
        if self.terms.is_empty() {
            self.term_index = 0;
        } else if i < self.term_index {
            self.term_index -= 1;
        } else if i == self.term_index {
            self.select_terminal_index(i.min(self.terms.len() - 1));
        }
    }

    /// Open the serial monitor for `port` in a new terminal tab titled
    /// `monitor <port>` (§3.7 step 4). The new monitor replaces the old one.
    pub fn open_monitor(&mut self, port: &str, command: &MonitorCommand) -> Option<TermId> {
        self.stop_monitor();
        let id = self.open_command_terminal(command, monitor_title(port))?;
        self.monitor_term = Some(id);
        Some(id)
    }

    /// Run `command` in a new terminal tab named `title`. The tab becomes the
    /// active one and the bottom panel shows the TERMINAL view.
    pub fn open_command_terminal(
        &mut self,
        command: &MonitorCommand,
        title: String,
    ) -> Option<TermId> {
        let cwd = if command.cwd.as_os_str().is_empty() {
            self.embedded_project
                .as_ref()
                .map(|(_, root)| root.clone())
                .unwrap_or_else(|| self.workspace_root.clone())
        } else {
            command.cwd.clone()
        };
        match self
            .term
            .create_with_command(&cwd, &command.program, &command.args, &command.env)
        {
            Ok(id) => {
                let used: Vec<usize> = self.terms.iter().map(|s| s.color).collect();
                let color = terminal_panel::next_color(&used, self.theme.series.len());
                let mut session = TermSession::new(id, title, color);
                session.snapshot = self.term.snapshot(id);
                self.terms.push(session);
                self.term_index = self.terms.len() - 1;
                // Fit the new PTY to the panel on the next paint.
                self.term_last_size.store(0, Ordering::Relaxed);
                self.bottom_view = BottomView::Terminal;
                self.output_visible = true;
                self.bottom_closing = false;
                Some(id)
            }
            Err(e) => {
                self.status_line(&format!(
                    "[jade] {title}: cannot start {}: {e}",
                    command.program
                ));
                None
            }
        }
    }

    // ── Error parsing rule (§3.8) ────────────────────────────────────────────

    /// Open the `path:line` target of a clicked OUTPUT row. A file under the
    /// tool chain is read-only, so the click does not open it (§3.8).
    pub fn open_output_target(&mut self, path: PathBuf, line: usize) {
        if engine::is_toolchain_path(&path, &home_dir(), self.embedded_idf_path.as_deref()) {
            self.status_line(&format!(
                "[jade] read-only tool chain file: {}",
                path.display()
            ));
            return;
        }
        self.open_file(path);
        self.reveal_line(line);
    }

    // ── BOARD section state (§3.11) ──────────────────────────────────────────

    /// The focus handle of the BOARD section inputs, made on the first call.
    pub fn board_handle(&mut self, cx: &mut Context<Self>) -> FocusHandle {
        self.board_ui
            .focus
            .get_or_insert_with(|| cx.focus_handle())
            .clone()
    }

    /// True while the user types in a BOARD section input.
    pub fn board_input_active(&self) -> bool {
        self.board_search_editing || self.board_ui.baud_edit.is_some()
    }

    /// Load what the BOARD section shows, once per project: the tool status,
    /// the board catalog, the options of the chosen board, and a port scan.
    /// The work runs on the tokio runtime. The results come back as events.
    /// The render calls this; it does nothing after the first call.
    pub fn board_section_prepare(&mut self) {
        if self.mode != AppMode::Software || !self.runtime_visible {
            return;
        }
        let (Some(driver), Some(project)) =
            (self.embedded_driver.clone(), self.embedded_project.clone())
        else {
            return;
        };
        if self.board_ui.loaded.as_ref() == Some(&project) {
            return;
        }
        self.board_ui.loaded = Some(project.clone());
        let root = project.1;
        let tx = self.app_tx.clone();
        self.runtime.spawn(async move {
            // The first `tool_status` call can run the tool for a few seconds.
            let d = driver.clone();
            let tool = tokio::task::spawn_blocking(move || d.tool_status())
                .await
                .unwrap_or_else(|_| ToolStatus::Missing {
                    install_hint: String::new(),
                });
            let boards = if matches!(tool, ToolStatus::Found { .. }) {
                driver.boards().await
            } else {
                Vec::new()
            };
            let _ = tx.send(AppEvent::EmbeddedCatalog { root, tool, boards });
        });
        self.fetch_board_options();
        self.scan_ports();
    }

    /// Get the menu options of the chosen board (§3.3).
    fn fetch_board_options(&mut self) {
        let board = self.embedded_settings().board;
        let Some(driver) = self.embedded_driver.clone() else {
            return;
        };
        if board.trim().is_empty() {
            self.board_options.clear();
            return;
        }
        let tx = self.app_tx.clone();
        self.runtime.spawn(async move {
            let options = driver.board_options(&board).await;
            let _ = tx.send(AppEvent::EmbeddedOptions { board, options });
        });
    }

    /// Scan the serial ports (§3.4). The BOARD section calls this when it
    /// first shows and when the user presses Detect. Nothing polls.
    pub fn scan_ports(&mut self) {
        self.board_ui.ports_scanning = true;
        let tx = self.app_tx.clone();
        self.runtime.spawn(async move {
            let ports = engine::scan_ports().await;
            let _ = tx.send(AppEvent::EmbeddedPorts(ports));
        });
    }

    pub(super) fn on_embedded_catalog(
        &mut self,
        root: PathBuf,
        tool: ToolStatus,
        boards: Vec<BoardEntry>,
    ) {
        if self.embedded_project.as_ref().map(|(_, r)| r) != Some(&root) {
            return; // the result of a project that is not active now
        }
        self.embedded_tool = Some(tool);
        self.board_catalog = boards;
    }

    pub(super) fn on_embedded_options(&mut self, board: String, options: Vec<BoardOption>) {
        if self.embedded_settings().board != board {
            return; // the user chose another board while the query ran
        }
        self.board_options = options;
    }

    pub(super) fn on_embedded_ports(&mut self, ports: Vec<PortEntry>) {
        self.ports = ports;
        self.board_ui.ports_scanning = false;
    }

    /// The port that the next upload uses, and whether auto-detection chose
    /// it. `None` when no port is set and auto-detection finds none.
    pub fn effective_port(&self) -> Option<(String, bool)> {
        let s = self.embedded_settings();
        if !s.port.trim().is_empty() {
            return Some((s.port, false));
        }
        match engine::auto_detect(&self.ports, &s.board) {
            PortChoice::Port(p) => Some((p, true)),
            PortChoice::None { .. } => None,
        }
    }

    /// Choose a board (§3.3). The old option values go, and the options of the
    /// new board load.
    pub fn select_board(&mut self, id: &str, cx: &mut Context<Self>) {
        let settings = self.embedded.get_or_insert_with(EmbeddedSettings::default);
        settings.board = id.trim().to_string();
        settings.board_options.clear();
        self.board_options.clear();
        self.board_search.clear();
        self.board_search_editing = false;
        self.board_ui.option_open = None;
        self.board_ui.status = None;
        self.fetch_board_options();
        self.schedule_ui_save(cx);
        // The database holds the headers of the old board (§3.10).
        self.ensure_compile_database(true);
    }

    /// Set one board option (§3.3).
    pub fn set_board_option(&mut self, key: &str, value: &str, cx: &mut Context<Self>) {
        let settings = self.embedded.get_or_insert_with(EmbeddedSettings::default);
        settings
            .board_options
            .insert(key.to_string(), value.to_string());
        self.board_ui.option_open = None;
        self.schedule_ui_save(cx);
    }

    /// Show or hide the value list of one board option.
    pub fn toggle_board_option(&mut self, key: &str) {
        self.board_ui.option_open = match &self.board_ui.option_open {
            Some(open) if open == key => None,
            _ => Some(key.to_string()),
        };
    }

    /// Set the port. An empty port means auto-detect on each upload (§2.3).
    pub fn set_port(&mut self, port: &str, cx: &mut Context<Self>) {
        let settings = self.embedded.get_or_insert_with(EmbeddedSettings::default);
        settings.port = port.to_string();
        self.board_ui.port_picker_open = false;
        self.schedule_ui_save(cx);
    }

    /// Set the serial monitor rate (§2.3).
    pub fn set_monitor_baud(&mut self, baud: u32, cx: &mut Context<Self>) {
        let settings = self.embedded.get_or_insert_with(EmbeddedSettings::default);
        settings.monitor_baud = baud;
        self.schedule_ui_save(cx);
    }

    /// Start to type in the board search box.
    pub fn begin_board_search(&mut self) {
        self.board_search_editing = true;
        self.board_ui.baud_edit = None;
        self.counters.editing = false;
    }

    /// Start to type the monitor baud.
    pub fn begin_baud_edit(&mut self) {
        let baud = self.embedded_settings().monitor_baud;
        self.board_ui.baud_edit = Some(baud.to_string());
        self.board_search_editing = false;
        self.counters.editing = false;
    }

    /// Apply one keystroke to the BOARD section input that has focus. In the
    /// search box, Enter takes the top installed match (or the typed id when
    /// the catalog is empty) and Esc leaves the box. In the baud field, Enter
    /// saves and Esc cancels. Returns true when the key was used.
    pub fn board_key(&mut self, ks: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        let m = ks.modifiers;
        let printable = ks.key_char.is_some() && !m.platform && !m.control && !m.alt && !m.function;
        if let Some(buf) = self.board_ui.baud_edit.as_mut() {
            match ks.key.as_str() {
                "enter" => {
                    let value = buf.parse::<u32>().ok().filter(|b| *b > 0);
                    self.board_ui.baud_edit = None;
                    if let Some(baud) = value {
                        self.set_monitor_baud(baud, cx);
                    }
                }
                "escape" => self.board_ui.baud_edit = None,
                "backspace" => {
                    buf.pop();
                }
                _ if printable => {
                    let ch = ks.key_char.as_deref().unwrap_or("");
                    if ch.chars().all(|c| c.is_ascii_digit()) && buf.len() < 8 {
                        buf.push_str(ch);
                    }
                }
                _ => return false,
            }
            return true;
        }
        if !self.board_search_editing {
            return false;
        }
        match ks.key.as_str() {
            "enter" => {
                let top = board_matches(&self.board_catalog, &self.board_search, BOARD_MATCHES)
                    .into_iter()
                    .find(|b| b.installed && !b.id.is_empty())
                    .map(|b| b.id.clone())
                    .or_else(|| {
                        let typed = self.board_search.trim();
                        (self.board_catalog.is_empty() && !typed.is_empty())
                            .then(|| typed.to_string())
                    });
                if let Some(id) = top {
                    self.select_board(&id, cx);
                }
            }
            "escape" => {
                self.board_search_editing = false;
                self.board_search.clear();
            }
            "backspace" => {
                self.board_search.pop();
            }
            _ if printable => {
                self.board_search
                    .push_str(ks.key_char.as_deref().unwrap_or(""));
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, id: &str, installed: bool) -> BoardEntry {
        BoardEntry {
            name: name.into(),
            id: id.into(),
            core: Some("esp32:esp32".into()),
            installed,
        }
    }

    #[test]
    fn board_matches_rank_prefix_then_installed() {
        let catalog = vec![
            entry("Adafruit ESP32 Feather", "esp32:esp32:featheresp32", true),
            entry("ESP32 Wroom DA Module", "esp32:esp32:esp32da", true),
            entry("ESP32 Dev Module", "", false),
            entry("Arduino Uno", "arduino:avr:uno", true),
        ];
        let names: Vec<&str> = board_matches(&catalog, "esp32", 8)
            .into_iter()
            .map(|b| b.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "ESP32 Wroom DA Module",
                "ESP32 Dev Module",
                "Adafruit ESP32 Feather"
            ]
        );
        // Each word must match, in the name or in the id.
        let da = board_matches(&catalog, "wroom esp32da", 8);
        assert_eq!(da.len(), 1);
        assert_eq!(da[0].id, "esp32:esp32:esp32da");
        assert!(board_matches(&catalog, "  ", 8).is_empty());
        assert_eq!(board_matches(&catalog, "esp32", 1).len(), 1);
    }

    #[test]
    fn helper_texts() {
        assert_eq!(
            monitor_title("/dev/cu.usbserial-110"),
            "monitor /dev/cu.usbserial-110"
        );
        assert_eq!(
            core_install_command("esp32:esp32"),
            "arduino-cli core install esp32:esp32"
        );
        let ports = vec![
            PortEntry {
                path: "/dev/cu.usbserial-110".into(),
                description: "USB Serial".into(),
                vid: None,
                pid: None,
                matched_board: None,
            },
            PortEntry {
                path: "/dev/cu.usbmodem1".into(),
                description: String::new(),
                vid: None,
                pid: None,
                matched_board: None,
            },
        ];
        assert_eq!(
            candidate_lines(&ports),
            ["  /dev/cu.usbserial-110  USB Serial", "  /dev/cu.usbmodem1"]
        );
        let catalog = vec![entry("ESP32 Wroom DA Module", "esp32:esp32:esp32da", true)];
        assert_eq!(
            board_name(&catalog, "esp32:esp32:esp32da"),
            Some("ESP32 Wroom DA Module")
        );
        assert_eq!(board_name(&catalog, ""), None);
    }
}
