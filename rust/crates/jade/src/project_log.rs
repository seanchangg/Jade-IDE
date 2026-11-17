//! The project log: Jade captures, Notion shows.
//!
//! This module is the glue between the app and `jade-log`. It has no panel.
//! The app shows three things only: the quick note field (⌘L), the "Log
//! this?" prompt for a decision that nobody could make, and one status bar
//! item for the Notion state.
//!
//! What feeds it:
//! - every finished build, run and debug session ([`JadeApp::log_outcome`]),
//! - the quick note ([`JadeApp::note_save`]),
//! - the Claude Code session files of the workspace ([`JadeApp::log_tick`]).
//!
//! What comes out is a [`Page`] in the outbox, and a sync pass to Notion.
//!
//! Slow work never runs on the UI thread: git runs on a blocking thread, the
//! model and Notion on the tokio runtime. Each sends one [`LogEvent`] back
//! through the app channel. Under test (`inline`), git runs in place and the
//! model and Notion do not run at all; a test feeds their events by hand.

use std::collections::VecDeque;
use std::path::Path;
use std::time::{Duration, Instant};

use gpui::{Bounds, Context, FocusHandle, Pixels, UTF16Selection};
use jade_ai::{ChatBackend, ChatDelta, ChatRequest, Effort, Lane, LocalStatus};
use jade_log::outbox::{META_DATABASE_ID, META_DATABASE_URL, META_DAY, META_INCIDENT};
use jade_log::{
    decide, incident, notion, rules, snapshot, time, transcript, DayStats, Decision, Diff,
    Incident, Keep, Kind, NoteContext, NotionClient, Outbox, Page, Phase, RunOutcome, Session,
    Status, SyncReport, Verdict,
};

use super::{AppEvent, JadeApp, ToastKind};
use crate::log_prefs::LogPrefs;
use crate::note_popup::{NoteKey, NoteState};

/// How long the "Log this?" prompt waits for an answer.
pub const ASK_TIMEOUT: Duration = Duration::from_secs(30);
/// A Claude Code session with no new line for this long becomes a page.
pub const SESSION_IDLE_S: i64 = 600;
/// A session with fewer questions is not worth a page.
const MIN_SESSION_TURNS: usize = 2;
/// How long a decision waits for the local model before the user is asked.
const MODEL_WAIT: Duration = Duration::from_secs(60);
/// An open incident older than this at startup is abandoned.
const STALE_INCIDENT_S: i64 = 6 * 3600;
/// How often the session files are read.
const TRANSCRIPT_POLL: Duration = Duration::from_secs(20);
/// How often [`JadeApp::log_tick`] runs (the driver is in `JadeApp::new`).
pub const TICK: Duration = Duration::from_secs(2);
/// Lines of the output panel that an incident keeps.
const OUTPUT_TAIL_LINES: usize = 30;
/// `meta` key: the checkpoint of the last note, the base of the next diff.
const META_LAST_CHECKPOINT: &str = "last_checkpoint";
/// `meta` key: present when the target is a page that Jade appends to.
const META_JOURNAL: &str = "notion_journal";
/// `meta` key: the local date of the last journal entry.
const META_JOURNAL_DAY: &str = "notion_journal_day";
/// `meta` key: the name of the database's title column.
const META_TITLE_PROP: &str = "notion_title_prop";
/// `meta` key: the id in the Notion URL that the database was prepared from.
const META_DATABASE_PARENT: &str = "notion_database_parent";
/// `meta` key: the session files of this workspace were scanned once.
const META_SESSIONS_PRIMED: &str = "sessions_primed";

/// The result of background work, applied by [`JadeApp::on_log_event`].
pub enum LogEvent {
    /// The checkpoint for a new incident is taken.
    Opened {
        signature: String,
        sha: Option<String>,
        excerpt: Option<String>,
    },
    /// The fix diff for a closed incident is computed.
    Closed {
        incident: Incident,
        closed_epoch: i64,
        diff: Option<Diff>,
    },
    /// The checkpoint and the diff for a quick note are taken.
    NoteSaved {
        page: Page,
        checkpoint: Option<String>,
    },
    /// The model answered (or did not) for decision job `job`.
    Decision { job: u64, reply: Option<String> },
    Synced(SyncReport),
}

/// What a decision is about.
enum Subject {
    Incident {
        incident: Incident,
        closed_epoch: i64,
        diff: Option<Diff>,
    },
    Chat { session: Session },
}

impl Subject {
    fn fallback_title(&self) -> String {
        match self {
            Subject::Incident { incident, .. } => jade_log::clip(&incident.headline, 90),
            Subject::Chat { session } => session
                .title
                .clone()
                .or_else(|| session.turns.first().map(|t| jade_log::clip(&t.prompt, 90)))
                .unwrap_or_else(|| "Claude Code session".to_string()),
        }
    }

    /// The page for this subject. `keep` is the answer: `None` means that
    /// nobody answered, and the page goes out for review in Notion.
    fn page(&self, decision: Option<&Decision>, keep: Option<bool>) -> Page {
        let notable = keep == Some(true);
        match self {
            Subject::Incident {
                incident,
                closed_epoch,
                diff,
            } => {
                let status = if keep.is_none() { Status::Review } else { Status::Solved };
                jade_log::incident_page(incident, Some(*closed_epoch), diff.as_ref(), decision, notable, status)
            }
            Subject::Chat { session } => jade_log::chat_page(session, decision, notable, keep.is_none()),
        }
    }
}

/// One decision that waits for the model.
struct Job {
    id: u64,
    subject: Subject,
    /// The rules already said "keep": the model only writes the summary.
    keep: bool,
}

/// One decision that waits for the user.
pub struct Ask {
    pub title: String,
    /// `Incident` or `Chat`, for the prompt's label.
    pub kind: Kind,
    subject: Subject,
    decision: Option<Decision>,
    shown_at: Option<Instant>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncState {
    /// No token or no parent page: pages wait in the outbox.
    Off,
    Idle,
    Syncing,
    Failed(String),
}

enum Token {
    Unresolved,
    Known(Option<String>),
}

/// A text field of the settings menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsField {
    Url,
    Token,
}

/// A switch of the settings menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogSwitch {
    Enabled,
    UseModel,
    Sessions,
    Backfill,
}

/// The settings menu for the open project (`Some` on [`LogState`] == open).
/// The two fields are captured-keystroke buffers, like Quick Open's.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SettingsState {
    /// The field that takes the keys, if any.
    pub field: Option<SettingsField>,
    pub url: String,
    /// A new token, typed or pasted. Never the stored one.
    pub token: String,
    /// Why the last token could not be stored.
    pub error: Option<String>,
}

pub struct LogState {
    /// The prefs in effect: the global file with the workspace file over it.
    pub prefs: LogPrefs,
    /// The global file alone, the base for the next workspace.
    global: LogPrefs,
    outbox: Option<Outbox>,
    incident: Option<Incident>,
    day: DayStats,
    /// Stop was pressed: the next outcome is neither a failure nor a fix.
    stop_requested: bool,
    reader: Option<transcript::Reader>,
    last_poll: Option<Instant>,
    jobs: VecDeque<Job>,
    in_flight: Option<Job>,
    next_job: u64,
    /// The front entry is the prompt on screen.
    pub asks: VecDeque<Ask>,
    /// The quick note field (`Some` == open).
    pub note: Option<NoteState>,
    pub note_focus: Option<FocusHandle>,
    /// The settings menu (`Some` == open).
    pub settings: Option<SettingsState>,
    pub settings_focus: Option<FocusHandle>,
    pub sync: SyncState,
    sync_again: bool,
    token: Token,
    pub database_url: Option<String>,
    last_checkpoint: Option<String>,
    /// Test mode: see the module doc.
    inline: bool,
}

impl LogState {
    /// `test` is true when the app runs under a test harness: no keychain,
    /// no `~/.claude`, no background threads.
    pub fn new(workspace_root: &Path, opened: bool, prefs: LogPrefs, test: bool) -> Self {
        let mut state = LogState {
            prefs: prefs.clone(),
            global: prefs,
            outbox: None,
            incident: None,
            day: DayStats::default(),
            stop_requested: false,
            reader: None,
            last_poll: None,
            jobs: VecDeque::new(),
            in_flight: None,
            next_job: 0,
            asks: VecDeque::new(),
            note: None,
            note_focus: None,
            settings: None,
            settings_focus: None,
            sync: SyncState::Off,
            sync_again: false,
            token: if test { Token::Known(None) } else { Token::Unresolved },
            database_url: None,
            last_checkpoint: None,
            inline: test,
        };
        state.open(workspace_root, opened);
        state
    }

    /// Point the log at a workspace: its outbox, its open incident, its
    /// session files. Everything that waited on the old workspace is dropped.
    pub fn open(&mut self, workspace_root: &Path, opened: bool) {
        let claude_dir = if self.inline { None } else { transcript::default_projects_dir() };
        self.outbox = None;
        self.incident = None;
        self.day = DayStats::default();
        self.reader = None;
        self.jobs.clear();
        self.in_flight = None;
        self.asks.clear();
        self.database_url = None;
        self.last_checkpoint = None;
        self.sync = SyncState::Off;
        // `<workspace>/.jade/log.json` overrides the global prefs per key.
        self.prefs = self.global.for_workspace(workspace_root);
        if !opened || !self.prefs.enabled {
            return;
        }
        let Ok(outbox) = Outbox::open(workspace_root) else {
            eprintln!("[jade] project log unavailable: cannot open .jade/log.db");
            return;
        };
        self.day = outbox.meta_json(META_DAY).unwrap_or_default();
        self.database_url = outbox.meta(META_DATABASE_URL);
        self.last_checkpoint = outbox.meta(META_LAST_CHECKPOINT);
        // An incident from the last session: continue it, unless it is old.
        // Then the user gave up or fixed it elsewhere; a hard-fought one
        // still gets its page, marked open.
        if let Some(inc) = outbox.meta_json::<Incident>(META_INCIDENT) {
            if time::now_epoch() - inc.last_epoch < STALE_INCIDENT_S {
                self.incident = Some(inc);
            } else {
                if rules::keep_abandoned(&inc) {
                    let page = jade_log::incident_page(&inc, None, None, None, true, Status::Open);
                    let _ = outbox.enqueue(&page);
                }
                outbox.clear_meta(META_INCIDENT);
            }
        }
        if let (true, Some(dir)) = (self.prefs.claude_transcripts, claude_dir) {
            // Claude Code names the directory after the real path.
            let real = std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
            // Once the workspace is primed, every older session file has an
            // offset, so a file without one started while Jade was closed.
            let primed = outbox.meta(META_SESSIONS_PRIMED).is_some();
            let mut reader = transcript::Reader::new(
                transcript::project_dir(&dir, &real),
                self.prefs.transcript_backfill || primed,
            );
            for (file, offset) in outbox.offsets() {
                reader.seed(&file, offset);
            }
            for (file, offset) in reader.poll() {
                outbox.set_offset(&file, offset);
            }
            outbox.set_meta(META_SESSIONS_PRIMED, "1");
            self.reader = Some(reader);
        }
        self.outbox = Some(outbox);
    }

    /// Read session files from `dir` (test seam; the GUI finds `~/.claude`).
    #[cfg(test)]
    pub fn set_transcript_dir(&mut self, dir: std::path::PathBuf, backfill: bool) {
        self.reader = Some(transcript::Reader::new(dir, backfill));
    }

    pub fn enabled(&self) -> bool {
        self.outbox.is_some()
    }

    /// Whether a Notion token is known (never the token itself). False
    /// until the first lookup.
    pub fn has_token(&self) -> bool {
        matches!(self.token, Token::Known(Some(_)))
    }

    pub fn pending_count(&self) -> usize {
        self.outbox.as_ref().map_or(0, Outbox::pending_count)
    }

    /// The pages in the outbox (test seam).
    #[cfg(test)]
    pub fn pending_pages(&self) -> Vec<Page> {
        self.outbox
            .as_ref()
            .and_then(|o| o.pending().ok())
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.page)
            .collect()
    }

    pub fn open_incident(&self) -> Option<&Incident> {
        self.incident.as_ref()
    }

    /// The id of the decision that waits for the model (test seam).
    #[cfg(test)]
    pub fn job_in_flight(&self) -> Option<u64> {
        self.in_flight.as_ref().map(|j| j.id)
    }

    /// The status bar text, and whether it reports a problem.
    pub fn status_label(&self) -> (String, bool) {
        let pending = self.pending_count();
        match &self.sync {
            SyncState::Failed(_) => (format!("Notion error · {pending} pending"), true),
            SyncState::Syncing => ("Syncing".to_string(), false),
            SyncState::Off if pending > 0 => (format!("Notion off · {pending} pending"), false),
            SyncState::Off => ("Notion off".to_string(), false),
            SyncState::Idle if pending > 0 => (format!("{pending} pending"), false),
            SyncState::Idle => ("Synced".to_string(), false),
        }
    }

    fn persist_incident(&self) {
        let Some(outbox) = &self.outbox else { return };
        match &self.incident {
            Some(inc) => outbox.set_meta_json(META_INCIDENT, inc),
            None => outbox.clear_meta(META_INCIDENT),
        }
    }

    /// Give the front prompt its clock when it has none yet.
    fn arm_ask(&mut self) {
        if let Some(ask) = self.asks.front_mut() {
            ask.shown_at.get_or_insert_with(Instant::now);
        }
    }
}

impl JadeApp {
    // ── Capture: builds and runs ─────────────────────────────────────────────

    /// A build, run or debug session is starting: a Stop from before it no
    /// longer applies.
    pub(crate) fn log_started(&mut self) {
        self.log.stop_requested = false;
    }

    pub(crate) fn log_stop_requested(&mut self) {
        self.log.stop_requested = true;
    }

    fn log_output_tail(&self) -> String {
        let from = self.output.len().saturating_sub(OUTPUT_TAIL_LINES);
        self.output[from..].join("\n")
    }

    pub(crate) fn log_build_done(&mut self, res: &jade_build::BuildResult) {
        if !self.log.enabled() {
            return;
        }
        let errors: Vec<&jade_build::BuildError> = res
            .errors
            .iter()
            .filter(|e| e.severity == jade_build::Severity::Error)
            .collect();
        let first = errors.first();
        // A page reads better with `src/model.cpp` than with the full path.
        // The compiler may report the real path of a symlinked root.
        let root = self.workspace_root.clone();
        let real_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        let rel = |p: &Path| {
            p.strip_prefix(&root)
                .or_else(|_| p.strip_prefix(&real_root))
                .unwrap_or(p)
                .to_string_lossy()
                .into_owned()
        };
        let error_text = if errors.is_empty() {
            self.log_output_tail()
        } else {
            errors
                .iter()
                .map(|e| format!("{}:{}:{}: {}", rel(&e.file), e.line, e.column, e.message))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let outcome = RunOutcome {
            phase: Phase::Build,
            ok: res.success,
            stopped: std::mem::take(&mut self.log.stop_requested),
            signal: None,
            headline: first.map_or_else(|| "Build failed".to_string(), |e| e.message.clone()),
            file: first.map(|e| rel(&e.file)),
            line: first.map(|e| e.line),
            error_text,
            output_tail: self.log_output_tail(),
            epoch: time::now_epoch(),
        };
        self.log_outcome(outcome);
    }

    /// A run (`Phase::Run`) or a debug session (`Phase::Debug`) ended.
    pub(crate) fn log_run_done(&mut self, phase: Phase, exit_code: i32, signal: Option<i32>, stderr: Option<&str>) {
        if !self.log.enabled() {
            return;
        }
        let stderr = stderr.unwrap_or("");
        // A Python traceback names the place of the error; a native run does not.
        let frame = (self.python_run && phase == Phase::Run)
            .then(|| jade_build::python::traceback_frame(stderr, &self.workspace_root))
            .flatten();
        let root = self.workspace_root.clone();
        let real_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        let rel = |p: &Path| {
            p.strip_prefix(&root)
                .or_else(|_| p.strip_prefix(&real_root))
                .unwrap_or(p)
                .to_string_lossy()
                .into_owned()
        };
        let outcome = RunOutcome {
            phase,
            ok: exit_code == 0 && signal.is_none(),
            stopped: std::mem::take(&mut self.log.stop_requested),
            signal,
            headline: incident::headline_from_stderr(stderr, exit_code, signal),
            file: frame.as_ref().map(|(file, _)| rel(file)),
            line: frame.as_ref().map(|(_, line)| *line),
            error_text: stderr.to_string(),
            output_tail: self.log_output_tail(),
            epoch: time::now_epoch(),
        };
        self.log_outcome(outcome);
    }

    /// Record one finished build or run: the day counters, then the incident
    /// state machine.
    pub fn log_outcome(&mut self, o: RunOutcome) {
        let Some(outbox) = &self.log.outbox else { return };
        if let Some(done) = self.log.day.record(o.epoch, o.phase, o.ok || o.stopped) {
            let _ = outbox.upsert(&done.key(), &jade_log::day_page(&done));
        }
        let _ = outbox.upsert(&self.log.day.key(), &jade_log::day_page(&self.log.day));
        outbox.set_meta_json(META_DAY, &self.log.day);

        let step = incident::step(&mut self.log.incident, &o);
        if let Some(closed) = step.closed {
            self.log_close(closed, o.epoch);
        }
        if step.opened {
            self.log_snapshot_open();
        }
        self.log.persist_incident();
    }

    /// Run `work` off the UI thread and apply its event (in place under test).
    fn log_blocking(&mut self, work: impl FnOnce() -> LogEvent + Send + 'static) {
        if self.log.inline {
            let event = work();
            self.on_log_event(event);
            return;
        }
        let tx = self.app_tx.clone();
        self.runtime.spawn_blocking(move || {
            let _ = tx.send(AppEvent::Log(work()));
        });
    }

    /// Take the checkpoint that the fix diff will start from.
    fn log_snapshot_open(&mut self) {
        let Some(inc) = &self.log.incident else { return };
        let root = self.workspace_root.clone();
        let signature = inc.signature.clone();
        let name = format!("{}-open", inc.opened_epoch);
        let at = inc.file.clone().zip(inc.line);
        self.log_blocking(move || {
            let sha = snapshot::checkpoint(&root);
            if let Some(sha) = &sha {
                snapshot::pin(&root, &name, sha);
            }
            // No git history to diff later: keep the code at the error now.
            let excerpt = match (&sha, at) {
                (None, Some((file, line))) => snapshot::excerpt(&root.join(&file), line, 20),
                _ => None,
            };
            LogEvent::Opened { signature, sha, excerpt }
        });
    }

    /// An incident ended at `epoch`: collect the questions asked meanwhile,
    /// then compute the fix diff.
    fn log_close(&mut self, mut incident: Incident, epoch: i64) {
        if let Some(reader) = &mut self.log.reader {
            reader.poll();
            incident.questions = reader.questions_between(incident.opened_epoch, epoch);
        }
        let root = self.workspace_root.clone();
        self.log_blocking(move || {
            let diff = incident.open_sha.clone().and_then(|from| {
                let to = snapshot::checkpoint(&root)?;
                snapshot::pin(&root, &format!("{}-fix", incident.opened_epoch), &to);
                snapshot::diff(&root, &from, &to)
            });
            LogEvent::Closed {
                incident,
                closed_epoch: epoch,
                diff,
            }
        });
    }

    // ── Background results ───────────────────────────────────────────────────

    pub(crate) fn on_log_event(&mut self, event: LogEvent) {
        match event {
            LogEvent::Opened { signature, sha, excerpt } => {
                if let Some(inc) = self.log.incident.as_mut().filter(|i| i.signature == signature) {
                    inc.open_sha = sha;
                    inc.excerpt = excerpt;
                    self.log.persist_incident();
                }
            }
            LogEvent::Closed {
                incident,
                closed_epoch,
                diff,
            } => {
                let verdict = rules::judge(&incident, closed_epoch, diff.as_ref().map(|d| d.lines));
                let subject = Subject::Incident {
                    incident,
                    closed_epoch,
                    diff,
                };
                match verdict {
                    Verdict::Discard => {}
                    Verdict::Keep => self.log_decide(subject, true),
                    Verdict::Ask => self.log_decide(subject, false),
                }
            }
            LogEvent::NoteSaved { page, checkpoint } => {
                if let (Some(sha), Some(outbox)) = (&checkpoint, &self.log.outbox) {
                    outbox.set_meta(META_LAST_CHECKPOINT, sha);
                    self.log.last_checkpoint = checkpoint;
                }
                let label = page.kind.label();
                self.push_toast(ToastKind::Success, format!("Logged · {label}"));
                self.log_emit(page);
            }
            LogEvent::Decision { job, reply } => self.on_log_decision(job, reply),
            LogEvent::Synced(report) => self.on_log_synced(report),
        }
    }

    // ── Decisions ────────────────────────────────────────────────────────────

    /// Decide `subject`. `keep` is true when the rules already kept it and
    /// the model is wanted for the summary only.
    fn log_decide(&mut self, subject: Subject, keep: bool) {
        if self.log.prefs.use_model {
            self.log.next_job += 1;
            self.log.jobs.push_back(Job {
                id: self.log.next_job,
                subject,
                keep,
            });
            self.log_pump_jobs();
        } else if keep {
            self.log_emit(subject.page(None, Some(true)));
        } else if matches!(subject, Subject::Chat { .. }) {
            // A prompt for every session would be noise: review it in Notion.
            self.log_emit(subject.page(None, None));
        } else {
            self.log_ask(subject, None);
        }
    }

    /// Start the next decision when the lane is free.
    fn log_pump_jobs(&mut self) {
        if self.log.in_flight.is_some() {
            return;
        }
        let Some(job) = self.log.jobs.pop_front() else { return };
        let (system, user, schema) = match &job.subject {
            Subject::Incident {
                incident,
                closed_epoch,
                diff,
            } => (
                decide::INCIDENT_SYSTEM,
                decide::incident_prompt(incident, *closed_epoch, diff.as_ref()),
                decide::incident_schema(),
            ),
            Subject::Chat { session } => (decide::CHAT_SYSTEM, decide::chat_prompt(session), decide::chat_schema()),
        };
        let id = job.id;
        self.log.in_flight = Some(job);
        if self.log.inline {
            return;
        }
        let req = ChatRequest {
            system: system.to_string(),
            user,
            max_tokens: 400,
            effort: Effort::Low,
            json_schema: Some(schema),
            timeout: Duration::from_secs(90),
        };
        let chat = self.chat.clone();
        let tx = self.app_tx.clone();
        self.runtime.spawn(async move {
            let reply = ask_local(chat, req).await;
            let _ = tx.send(AppEvent::Log(LogEvent::Decision { job: id, reply }));
        });
    }

    fn on_log_decision(&mut self, job: u64, reply: Option<String>) {
        if self.log.in_flight.as_ref().map(|j| j.id) != Some(job) {
            return; // from a workspace that is no longer open
        }
        let Some(job) = self.log.in_flight.take() else { return };
        let decision = reply.as_deref().and_then(decide::parse);
        let keep = if job.keep {
            Keep::Yes
        } else {
            decision.as_ref().map_or(Keep::Unsure, |d| d.keep)
        };
        match keep {
            Keep::Yes => self.log_emit(job.subject.page(decision.as_ref(), Some(true))),
            Keep::No => self.log_emit(job.subject.page(decision.as_ref(), Some(false))),
            Keep::Unsure => self.log_ask(job.subject, decision),
        }
        self.log_pump_jobs();
    }

    fn log_ask(&mut self, subject: Subject, decision: Option<Decision>) {
        let title = decision
            .as_ref()
            .map(|d| d.title.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| subject.fallback_title());
        let kind = match subject {
            Subject::Incident { .. } => Kind::Incident,
            Subject::Chat { .. } => Kind::Chat,
        };
        self.log.asks.push_back(Ask {
            title,
            kind,
            subject,
            decision,
            shown_at: None,
        });
        self.log.arm_ask();
    }

    /// Answer the prompt on screen: `Some(true)` keep, `Some(false)` skip,
    /// `None` when it timed out.
    pub fn log_answer(&mut self, keep: Option<bool>) {
        let Some(ask) = self.log.asks.pop_front() else { return };
        self.log_emit(ask.subject.page(ask.decision.as_ref(), keep));
        self.log.arm_ask();
    }

    // ── The periodic tick ────────────────────────────────────────────────────

    /// Expire the prompt and read the session files. Returns true when
    /// something on screen changed.
    pub fn log_tick(&mut self) -> bool {
        self.log_tick_at(time::now_epoch(), Instant::now())
    }

    pub fn log_tick_at(&mut self, now_epoch: i64, now: Instant) -> bool {
        if !self.log.enabled() {
            return false;
        }
        let mut changed = false;
        let expired = self
            .log
            .asks
            .front()
            .and_then(|a| a.shown_at)
            .is_some_and(|t| now.duration_since(t) >= ASK_TIMEOUT);
        if expired {
            self.log_answer(None);
            changed = true;
        }
        let due = self
            .log
            .last_poll
            .is_none_or(|t| now.duration_since(t) >= TRANSCRIPT_POLL);
        if due && self.log.reader.is_some() {
            self.log.last_poll = Some(now);
            changed |= self.log_poll_sessions(now_epoch);
        }
        changed
    }

    /// Read the session files and turn each quiet session into a page.
    fn log_poll_sessions(&mut self, now_epoch: i64) -> bool {
        let (Some(reader), Some(outbox)) = (&mut self.log.reader, &self.log.outbox) else {
            return false;
        };
        for (file, offset) in reader.poll() {
            outbox.set_offset(&file, offset);
        }
        // An open incident wants the questions of its time on its own page.
        // They stay in the reader until it closes.
        if self.log.incident.is_some() {
            return false;
        }
        let flushed = reader.take_idle(now_epoch, SESSION_IDLE_S);
        for f in &flushed {
            outbox.set_offset(&f.file, f.offset);
        }
        let mut changed = false;
        for f in flushed {
            if f.session.turns.len() >= MIN_SESSION_TURNS {
                self.log_decide(Subject::Chat { session: f.session }, false);
                changed = true;
            }
        }
        changed
    }

    // ── Notion ───────────────────────────────────────────────────────────────

    fn log_emit(&mut self, page: Page) {
        if let Some(outbox) = &self.log.outbox {
            let _ = outbox.enqueue(&page);
        }
        self.log_sync();
    }

    fn log_token(&mut self) -> Option<String> {
        if let Token::Unresolved = self.log.token {
            let token = jade_ai::chat::key::resolve_notion().map(|k| k.expose().to_string());
            self.log.token = Token::Known(token);
        }
        match &self.log.token {
            Token::Known(t) => t.clone(),
            Token::Unresolved => None,
        }
    }

    /// Push the outbox to Notion. One pass runs at a time; a call during a
    /// pass queues one more.
    pub fn log_sync(&mut self) {
        if self.log.sync == SyncState::Syncing {
            self.log.sync_again = true;
            return;
        }
        let token = self.log_token();
        let Some(outbox) = &self.log.outbox else { return };
        let mut database = outbox.meta(META_DATABASE_ID).map(|id| notion::Database {
            id,
            url: outbox.meta(META_DATABASE_URL).unwrap_or_default(),
            title_prop: outbox.meta(META_TITLE_PROP).unwrap_or_else(|| "Title".to_string()),
            journal: outbox.meta(META_JOURNAL).is_some(),
        });
        let parent = self.log.prefs.notion_url.trim().to_string();
        // The database belongs to the URL it was prepared from. When the
        // settings name another one, the next pass prepares that; the old
        // database stays in Notion as it is.
        let parent_id = notion::normalize_id(&parent);
        let moved = match (&parent_id, outbox.meta(META_DATABASE_PARENT)) {
            (Some(want), Some(have)) => *want != have,
            _ => false,
        };
        // The same holds when the journal setting flips for a page URL: a
        // journal page becomes a database below it, or the reverse. A
        // database that the URL names itself has no journal form.
        let want_journal = self.log.prefs.journal;
        let flipped = database.as_ref().is_some_and(|db| {
            let below_a_page = notion::normalize_id(&db.id) != parent_id;
            (db.journal && !want_journal) || (!db.journal && want_journal && below_a_page)
        });
        if database.is_some() && (moved || flipped) {
            outbox.clear_meta(META_DATABASE_ID);
            outbox.clear_meta(META_DATABASE_URL);
            outbox.clear_meta(META_JOURNAL);
            outbox.clear_meta(META_JOURNAL_DAY);
            outbox.forget_notion_pages();
            self.log.database_url = None;
            database = None;
        }
        let Some(token) = token.filter(|_| database.is_some() || !parent.is_empty()) else {
            self.log.sync = SyncState::Off;
            return;
        };
        let items = outbox.pending().unwrap_or_default();
        if items.is_empty() {
            self.log.sync = SyncState::Idle;
            return;
        }
        let journal_day = outbox.meta(META_JOURNAL_DAY);
        let name = self
            .workspace_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "project".to_string());
        let target = notion::Target {
            url: parent,
            database_title: format!("{name} dev log"),
            journal: want_journal,
        };
        self.log.sync = SyncState::Syncing;
        let tx = self.app_tx.clone();
        self.runtime.spawn(async move {
            let client = NotionClient::new(token);
            let report = notion::sync(&client, database, &target, journal_day, items).await;
            let _ = tx.send(AppEvent::Log(LogEvent::Synced(report)));
        });
    }

    fn on_log_synced(&mut self, report: SyncReport) {
        if let Some(outbox) = &self.log.outbox {
            if let Some(db) = &report.database {
                outbox.set_meta(META_DATABASE_ID, &db.id);
                outbox.set_meta(META_DATABASE_URL, &db.url);
                outbox.set_meta(META_TITLE_PROP, &db.title_prop);
                if db.journal {
                    outbox.set_meta(META_JOURNAL, "1");
                } else {
                    outbox.clear_meta(META_JOURNAL);
                }
                if let Some(parent) = notion::normalize_id(&self.log.prefs.notion_url) {
                    outbox.set_meta(META_DATABASE_PARENT, &parent);
                }
                self.log.database_url = Some(db.url.clone());
            }
            if let Some(day) = &report.journal_day {
                outbox.set_meta(META_JOURNAL_DAY, day);
            }
            for (id, page_id) in &report.done {
                let _ = outbox.mark_synced(*id, page_id);
            }
        }
        self.log.sync = match report.error {
            Some(e) => SyncState::Failed(e),
            None => SyncState::Idle,
        };
        // Retry at once only after a clean pass: an error waits for the next
        // page or the next start.
        if std::mem::take(&mut self.log.sync_again) && self.log.sync == SyncState::Idle {
            self.log_sync();
        }
    }

    /// The status bar item was clicked: open the database, or say why there
    /// is none.
    pub fn log_status_clicked(&mut self, cx: &mut Context<Self>) {
        if let SyncState::Failed(e) = &self.log.sync {
            let message = jade_log::clip(e, 120);
            self.push_toast(ToastKind::Error, message);
            self.log_sync();
        } else if let Some(url) = self.log.database_url.clone().filter(|u| !u.is_empty()) {
            cx.open_url(&url);
        } else if self.log.sync == SyncState::Off {
            self.push_toast(
                ToastKind::Error,
                "Notion is off: set the URL and the token in the project log menu",
            );
        }
    }

    // ── The settings menu ────────────────────────────────────────────────────
    //
    // A project is its directory: everything here is written to
    // `<workspace>/.jade/log.json`. Only the token is not, because it is a
    // secret; it goes to the keychain and serves every project.

    pub fn toggle_log_settings(&mut self) {
        if self.log.settings.is_some() {
            self.close_log_settings();
            return;
        }
        // Look the token up now, so that the menu can say if there is one.
        self.log_token();
        let url = self.log.prefs.notion_url.clone();
        self.log.settings = Some(SettingsState {
            // An empty URL is the one thing to fill in: start there.
            field: url.is_empty().then_some(SettingsField::Url),
            url,
            ..SettingsState::default()
        });
    }

    pub fn close_log_settings(&mut self) {
        self.log.settings = None;
        self.pending_editor_focus = true;
    }

    pub fn log_focus_field(&mut self, field: SettingsField) {
        if let Some(s) = &mut self.log.settings {
            s.field = Some(field);
        }
    }

    /// One key that reached the settings menu. Returns true when it was used.
    pub fn log_settings_key(
        &mut self,
        key: &str,
        key_char: Option<&str>,
        printable: bool,
        platform: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(s) = self.log.settings.as_mut() else {
            return false;
        };
        let Some(field) = s.field else {
            if key == "escape" {
                self.close_log_settings();
                return true;
            }
            return false;
        };
        let text = match field {
            SettingsField::Url => &mut s.url,
            SettingsField::Token => &mut s.token,
        };
        match key {
            "escape" => s.field = None,
            "enter" => self.log_settings_commit(field),
            "tab" => {
                s.field = Some(match field {
                    SettingsField::Url => SettingsField::Token,
                    SettingsField::Token => SettingsField::Url,
                })
            }
            "backspace" if platform => text.clear(),
            "backspace" => {
                text.pop();
            }
            "v" if platform => {
                if let Some(pasted) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    // A pasted URL or token is one line: drop the newline.
                    text.push_str(pasted.trim());
                }
            }
            _ if printable => text.push_str(key_char.unwrap_or("")),
            _ => return false,
        }
        true
    }

    /// Enter in a field: keep its value.
    pub fn log_settings_commit(&mut self, field: SettingsField) {
        let Some(s) = self.log.settings.as_mut() else { return };
        s.field = None;
        match field {
            SettingsField::Url => {
                let url = s.url.trim().to_string();
                s.url = url.clone();
                self.log.prefs.notion_url = url;
                self.log.prefs.save_for_workspace(&self.workspace_root);
            }
            SettingsField::Token => {
                let token = std::mem::take(&mut s.token).trim().to_string();
                if token.is_empty() {
                    return;
                }
                // Under test the keychain is never touched.
                let stored = if self.log.inline {
                    Ok(())
                } else {
                    jade_ai::chat::key::store_notion(&token)
                };
                s.error = stored.err();
                self.log.token = Token::Known(Some(token));
            }
        }
        self.log_sync();
    }

    /// Flip one switch for this project.
    pub fn log_toggle(&mut self, switch: LogSwitch) {
        let p = &mut self.log.prefs;
        match switch {
            LogSwitch::Enabled => p.enabled = !p.enabled,
            LogSwitch::UseModel => p.use_model = !p.use_model,
            LogSwitch::Sessions => p.claude_transcripts = !p.claude_transcripts,
            LogSwitch::Backfill => p.transcript_backfill = !p.transcript_backfill,
        }
        p.save_for_workspace(&self.workspace_root);
        // The outbox and the session reader follow these: open again. The
        // model switch needs nothing; it is read at each decision.
        if switch != LogSwitch::UseModel {
            let root = self.workspace_root.clone();
            self.log.open(&root, self.workspace_opened);
            self.log_sync();
        }
    }

    // ── The quick note ───────────────────────────────────────────────────────

    /// ⌘L: open the note field, or close it.
    pub fn toggle_note(&mut self) {
        if self.log.note.is_some() {
            self.close_note();
        } else if self.log.enabled() {
            self.log.note = Some(NoteState::default());
        }
    }

    pub fn close_note(&mut self) {
        self.log.note = None;
        // Give the keyboard back to the editor on the next frame.
        self.pending_editor_focus = true;
    }

    /// One key that reached the note field. Returns true when the field used
    /// it; text itself arrives through the input handler, not here.
    pub fn note_key(&mut self, key: &str, shift: bool, platform: bool, cx: &mut Context<Self>) -> bool {
        let Some(note) = self.log.note.as_mut() else {
            return false;
        };
        match note.on_key(key, shift, platform) {
            NoteKey::Ignored => return false,
            NoteKey::Handled => {}
            NoteKey::Cancel => self.close_note(),
            NoteKey::Save => self.note_save(),
            NoteKey::Paste => {
                if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    note.replace(None, &text);
                }
            }
        }
        true
    }

    /// Where the caret is in the editor, for the note's page.
    fn note_context(&self) -> NoteContext {
        let Some(tab) = self.editor.active_tab() else {
            return NoteContext::default();
        };
        let file = tab
            .path
            .strip_prefix(&self.workspace_root)
            .unwrap_or(&tab.path)
            .to_string_lossy()
            .into_owned();
        let sel = tab.buffer.selection();
        let line = tab.buffer.offset_to_point(sel.start()).row as u32 + 1;
        let selection = (!sel.is_empty()).then(|| {
            let text = tab.buffer.to_string();
            text.get(sel.range()).unwrap_or("").to_string()
        });
        NoteContext {
            file: Some(file),
            line: Some(line),
            selection: selection.filter(|s| !s.trim().is_empty()),
            checkpoint: None,
        }
    }

    /// Save the open note: take a checkpoint, diff from the last one, and
    /// queue the page.
    pub fn note_save(&mut self) {
        let Some(note) = self.log.note.take() else { return };
        self.pending_editor_focus = true;
        let mut ctx = self.note_context();
        let kind = note.kind();
        let text = note.text;
        let epoch = time::now_epoch();
        let root = self.workspace_root.clone();
        let last = self.log.last_checkpoint.clone();
        self.log_blocking(move || {
            let checkpoint = snapshot::checkpoint(&root);
            let mut diff = None;
            if let Some(sha) = &checkpoint {
                snapshot::pin(&root, &format!("{epoch}-note"), sha);
                diff = last
                    .filter(|from| from != sha)
                    .and_then(|from| snapshot::diff(&root, &from, sha))
                    .filter(|d| !d.files.is_empty());
            }
            ctx.checkpoint = checkpoint.clone();
            LogEvent::NoteSaved {
                page: jade_log::note_page(kind, &text, epoch, &ctx, diff.as_ref()),
                checkpoint,
            }
        });
    }

    // ── The note field's side of `EntityInputHandler` ────────────────────────
    //
    // The app's impl hands every call here while the note is open. This is
    // the path that Dictation and an IME write through.

    pub(crate) fn note_text_for_range(
        &self,
        range_utf16: std::ops::Range<usize>,
        adjusted: &mut Option<std::ops::Range<usize>>,
    ) -> Option<String> {
        let note = self.log.note.as_ref()?;
        let range = note.range_from_utf16(&range_utf16);
        *adjusted = Some(note.range_to_utf16(&range));
        note.text.get(range).map(str::to_string)
    }

    pub(crate) fn note_selected_range(&self) -> Option<UTF16Selection> {
        let note = self.log.note.as_ref()?;
        let at = note.byte_to_utf16(note.cursor);
        Some(UTF16Selection {
            range: at..at,
            reversed: false,
        })
    }

    pub(crate) fn note_marked_range(&self) -> Option<std::ops::Range<usize>> {
        let note = self.log.note.as_ref()?;
        note.marked.as_ref().map(|m| note.range_to_utf16(m))
    }

    pub(crate) fn note_unmark(&mut self) {
        if let Some(note) = &mut self.log.note {
            note.marked = None;
        }
    }

    pub(crate) fn note_replace(&mut self, range_utf16: Option<std::ops::Range<usize>>, text: &str, mark: bool) {
        let Some(note) = &mut self.log.note else { return };
        let range = range_utf16.map(|r| note.range_from_utf16(&r));
        if mark {
            note.replace_and_mark(range, text);
        } else {
            note.replace(range, text);
        }
    }

    /// Where the IME puts its candidate window: under the field.
    pub(crate) fn note_bounds(&self, element_bounds: Bounds<Pixels>) -> Option<Bounds<Pixels>> {
        Some(element_bounds)
    }
}

/// One non-streaming request to the local chat model: the whole reply, or
/// `None` when the model is not up within [`MODEL_WAIT`] or the request
/// fails.
///
/// The server is not started from here. A log decision is background work,
/// and starting the server also turns on ghost text; the user did not ask
/// for that by failing a build. Without the model, the user gets the prompt.
async fn ask_local(chat: std::sync::Arc<ChatBackend>, req: ChatRequest) -> Option<String> {
    let deadline = Instant::now() + MODEL_WAIT;
    while !matches!(chat.local_status(), LocalStatus::Ready { .. }) {
        if Instant::now() >= deadline || chat.local_status() == LocalStatus::Off {
            return None;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let generation = chat.start_local(Lane::Log, req, tx);
    let mut text = String::new();
    let mut ok = false;
    while let Some(delta) = rx.recv().await {
        match delta {
            ChatDelta::Text(t) => text.push_str(&t),
            ChatDelta::Done { .. } => {
                ok = true;
                break;
            }
            ChatDelta::Failed(_) => break,
            _ => {}
        }
    }
    chat.finished(Lane::Log, generation);
    ok.then_some(text)
}
