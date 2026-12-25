//! The project log: the user asks, a model drafts, Notion shows.
//!
//! This module is the glue between the app and `jade-log`. It has no panel
//! and it records nothing by itself. ⌘L opens the entry field. Then:
//!
//! 1. Jade collects the context: the diff from the checkpoint of the last
//!    entry, the end of the output panel, and the Claude Code turns since
//!    the last entry ([`JadeApp::toggle_note`]).
//! 2. A model writes a draft from the context and the field shows it.
//! 3. The user presses Enter to send the draft, or speaks or types first.
//!    With words, the model writes the final entry from the words, the
//!    draft, and the context ([`JadeApp::note_save`]). The words win.
//! 4. The entry goes to the outbox as a [`Page`], and a sync pass sends it
//!    to Notion.
//!
//! With nothing useful in the context, or with the model off, the words of
//! the user are the entry.
//!
//! The model is Claude in headless mode (`claude -p`, the login of Claude
//! Code). The local chat model is the fallback, only while its server is on.
//!
//! Slow work never runs on the UI thread: git runs on a blocking thread, the
//! model and Notion on the tokio runtime. Each sends one [`LogEvent`] back
//! through the app channel. Under test (`inline`), git runs in place and the
//! model and Notion do not run at all; a test feeds their events by hand.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use gpui::{Bounds, Context, FocusHandle, Pixels, UTF16Selection};
use jade_ai::{ChatBackend, ChatDelta, ChatRequest, Effort, Lane, LocalStatus};
use jade_log::outbox::{META_DATABASE_ID, META_DATABASE_URL};
use jade_log::{draft, notion, snapshot, time, transcript, Entry, Kind, NotionClient, Outbox, Page, SyncReport};

use super::{AppEvent, JadeApp, ToastKind};
use crate::log_prefs::LogPrefs;
use crate::note_popup::{NoteKey, NoteState};

/// How long one model request can take.
const MODEL_TIMEOUT: Duration = Duration::from_secs(90);
/// The model alias that `claude -p` gets.
const CLAUDE_MODEL: &str = "sonnet";
/// Lines of the output panel that go into the context.
const OUTPUT_TAIL_LINES: usize = 40;
/// `meta` key: the checkpoint of the last entry, the base of the next diff.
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
    /// The checkpoint and the diff for the open entry field are taken.
    Context { job: u64, ctx: jade_log::Context },
    /// The model answered the draft request `job`, or did not (`None`).
    Draft { job: u64, reply: Option<String> },
    /// The model wrote the final entry for save `job`, or did not (`None`).
    Composed { job: u64, reply: Option<String> },
    Synced(SyncReport),
}

/// What the entry field shows above the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftState {
    /// Git is at work: the context is not complete yet.
    Collecting,
    /// The model is at work.
    Writing,
    Ready(Entry),
    /// The model found nothing to suggest, or there was no context.
    Nothing,
    /// The model did not answer.
    Failed,
    /// The model is off for this project.
    Off,
}

/// An entry that waits for the model to write its final text.
struct Save {
    job: u64,
    ctx: jade_log::Context,
    epoch: i64,
    /// The kind that the user selected, if any: the model does not change it.
    kind: Option<Kind>,
    /// What goes to the log when the model does not answer.
    fallback: Entry,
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
    Dictation,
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
    reader: Option<transcript::Reader>,
    /// The entry field (`Some` == open).
    pub note: Option<NoteState>,
    pub note_focus: Option<FocusHandle>,
    /// The draft for the open field.
    pub draft: DraftState,
    /// The context for the open field, once git is done.
    context: Option<jade_log::Context>,
    /// The job of the open field. A result with another id is stale.
    field_job: u64,
    /// Enter came before the draft: send as soon as there is something.
    pub send_when_ready: bool,
    /// The field opened and Dictation must start when the field has the focus.
    pub dictate: bool,
    /// The field closed and Dictation must stop. macOS does not stop it: the
    /// field and the editor are one view to AppKit. Without the stop, the
    /// microphone stays on, the words go into the editor, and macOS refuses
    /// the next start.
    pub dictation_stop: bool,
    saves: Vec<Save>,
    next_job: u64,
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
            reader: None,
            note: None,
            note_focus: None,
            draft: DraftState::Off,
            context: None,
            field_job: 0,
            send_when_ready: false,
            dictate: false,
            dictation_stop: false,
            saves: Vec::new(),
            next_job: 0,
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

    /// Point the log at a workspace: its outbox and its session files.
    pub fn open(&mut self, workspace_root: &Path, opened: bool) {
        let claude_dir = if self.inline { None } else { transcript::default_projects_dir() };
        // An entry that waits for the model belongs to the old workspace:
        // it goes to that outbox now, with the text that it has.
        if let Some(outbox) = &self.outbox {
            for save in self.saves.drain(..) {
                let _ = outbox.enqueue(&jade_log::entry_page(&save.fallback, save.epoch, &save.ctx));
            }
        }
        self.saves.clear();
        self.outbox = None;
        self.reader = None;
        // An open field closes here too, not only in `close_note`.
        self.dictation_stop |= self.note.is_some();
        self.note = None;
        self.context = None;
        self.send_when_ready = false;
        self.field_job = 0;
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
        self.database_url = outbox.meta(META_DATABASE_URL);
        self.last_checkpoint = outbox.meta(META_LAST_CHECKPOINT);
        if let (true, Some(dir)) = (self.prefs.claude_transcripts, claude_dir) {
            // Claude Code names the directory after the real path.
            let real = std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
            // The first time, the sessions that are already there are old
            // news: start at their ends. After that, each file continues at
            // the offset of the last entry, and a file with no offset is a
            // session that started while Jade was closed.
            let primed = outbox.meta(META_SESSIONS_PRIMED).is_some();
            let mut reader = transcript::Reader::new(transcript::project_dir(&dir, &real), primed);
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
    pub fn set_transcript_dir(&mut self, dir: PathBuf) {
        self.reader = Some(transcript::Reader::new(dir, true));
    }

    pub fn enabled(&self) -> bool {
        self.outbox.is_some()
    }

    /// True one time after the entry field closed: `render` must stop
    /// Dictation. Never under test: a test has no system text input.
    pub fn take_dictation_stop(&mut self) -> bool {
        std::mem::take(&mut self.dictation_stop) && !self.inline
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

    /// The job of the open entry field (test seam).
    #[cfg(test)]
    pub fn field_job(&self) -> u64 {
        self.field_job
    }

    /// The job of the entry that waits for the model (test seam).
    #[cfg(test)]
    pub fn save_job(&self) -> Option<u64> {
        self.saves.last().map(|s| s.job)
    }

    /// The context of the open entry field (test seam).
    #[cfg(test)]
    pub fn context(&self) -> Option<&jade_log::Context> {
        self.context.as_ref()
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

    fn job(&mut self) -> u64 {
        self.next_job += 1;
        self.next_job
    }
}

impl JadeApp {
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

    /// Send one request to the model. `done` wraps the reply into the event
    /// that comes back. Under test nothing is sent.
    fn log_ask_model(&mut self, user: String, done: impl FnOnce(Option<String>) -> LogEvent + Send + 'static) {
        if self.log.inline {
            return;
        }
        let chat = self.chat.clone();
        let tx = self.app_tx.clone();
        self.runtime.spawn(async move {
            let reply = match ask_claude(draft::SYSTEM, &user).await {
                Some(reply) => Some(reply),
                None => ask_local(chat, draft::SYSTEM, user).await,
            };
            let _ = tx.send(AppEvent::Log(done(reply)));
        });
    }

    pub(crate) fn on_log_event(&mut self, event: LogEvent) {
        match event {
            LogEvent::Context { job, ctx } => self.on_log_context(job, ctx),
            LogEvent::Draft { job, reply } => self.on_log_draft(job, reply),
            LogEvent::Composed { job, reply } => self.on_log_composed(job, reply),
            LogEvent::Synced(report) => self.on_log_synced(report),
        }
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
            LogSwitch::Dictation => p.dictation = !p.dictation,
        }
        p.save_for_workspace(&self.workspace_root);
        // The outbox and the session reader follow these: open again. The
        // model switch needs nothing; it is read at each entry.
        if !matches!(switch, LogSwitch::UseModel | LogSwitch::Dictation) {
            let root = self.workspace_root.clone();
            self.log.open(&root, self.workspace_opened);
            self.log_sync();
        }
    }

    // ── The entry field ──────────────────────────────────────────────────────

    /// ⌘L: open the entry field and start the draft, or close the field.
    pub fn toggle_note(&mut self) {
        if self.log.note.is_some() {
            self.close_note();
            return;
        }
        if !self.log.enabled() {
            return;
        }
        self.log.note = Some(NoteState::default());
        self.log.send_when_ready = false;
        // Not under test: a test has no system text input.
        self.log.dictate = self.log.prefs.dictation && !self.log.inline;
        self.log.context = None;
        self.log.draft = DraftState::Collecting;
        let job = self.log.job();
        self.log.field_job = job;

        // What the app knows now. Git adds the checkpoint and the diff.
        let mut ctx = self.note_context();
        ctx.output = self.log_output_tail();
        if let (Some(reader), Some(outbox)) = (&mut self.log.reader, &self.log.outbox) {
            for (file, offset) in reader.poll() {
                outbox.set_offset(&file, offset);
            }
            ctx.turns = reader.turns();
        }
        let root = self.workspace_root.clone();
        let last = self.log.last_checkpoint.clone();
        self.log_blocking(move || {
            ctx.checkpoint = snapshot::checkpoint(&root);
            if let Some(sha) = &ctx.checkpoint {
                // The first entry of a project shows the work that is not
                // committed yet.
                ctx.diff = last
                    .or_else(|| snapshot::head(&root))
                    .filter(|from| from != sha)
                    .and_then(|from| snapshot::diff(&root, &from, sha))
                    .filter(|d| !d.files.is_empty());
            }
            LogEvent::Context { job, ctx }
        });
    }

    /// Close the entry field. A draft that is on its way is dropped.
    pub fn close_note(&mut self) {
        self.log.note = None;
        self.log.context = None;
        self.log.send_when_ready = false;
        self.log.dictate = false;
        self.log.dictation_stop = true;
        self.log.draft = DraftState::Off;
        // A result for the old field must not land in the next one.
        self.log.field_job = self.log.job();
        // Give the keyboard back to the editor on the next frame.
        self.pending_editor_focus = true;
    }

    /// The end of the output panel, without the color codes.
    fn log_output_tail(&self) -> String {
        let from = self.output.len().saturating_sub(OUTPUT_TAIL_LINES);
        let tail = self.output[from..].join("\n");
        crate::output::strip_ansi(&tail)
    }

    /// Where the caret is in the editor, and the selected code.
    fn note_context(&self) -> jade_log::Context {
        let Some(tab) = self.editor.active_tab() else {
            return jade_log::Context::default();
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
        jade_log::Context {
            file: Some(file),
            line: Some(line),
            selection: selection.filter(|s| !s.trim().is_empty()),
            ..jade_log::Context::default()
        }
    }

    /// Git is done: ask the model for a draft, if there is something to
    /// write it from.
    fn on_log_context(&mut self, job: u64, ctx: jade_log::Context) {
        if job != self.log.field_job || self.log.note.is_none() {
            return;
        }
        let use_model = self.log.prefs.use_model;
        if use_model && ctx.has_material() {
            self.log.draft = DraftState::Writing;
            let user = draft::draft_prompt(&ctx);
            self.log_ask_model(user, move |reply| LogEvent::Draft { job, reply });
        } else {
            self.log.draft = if use_model { DraftState::Nothing } else { DraftState::Off };
        }
        self.log.context = Some(ctx);
        if self.log.send_when_ready {
            self.note_save();
        }
    }

    fn on_log_draft(&mut self, job: u64, reply: Option<String>) {
        if job != self.log.field_job || self.log.draft != DraftState::Writing {
            return;
        }
        let Some(note) = self.log.note.as_mut() else { return };
        self.log.draft = match reply.as_deref().and_then(draft::parse) {
            Some(r) if r.useful => {
                note.suggest_kind(r.entry.kind);
                DraftState::Ready(r.entry)
            }
            Some(_) => DraftState::Nothing,
            None => DraftState::Failed,
        };
        if self.log.send_when_ready {
            self.note_save();
        }
    }

    /// One key that reached the entry field. Returns true when the field
    /// used it; text itself arrives through the input handler, not here.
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

    /// Enter in the entry field.
    ///
    /// - With no words, the draft is the entry. If the draft is not there
    ///   yet, the entry goes when it comes.
    /// - With words, the model writes the entry from the words, the draft,
    ///   and the context. The field closes at once; the entry follows.
    /// - With words and the model off, the words are the entry.
    pub fn note_save(&mut self) {
        let Some(note) = self.log.note.as_ref() else { return };
        let words = note.text.trim().to_string();
        let chosen = note.kind_chosen.then(|| note.kind());
        let field_kind = note.kind();
        // Git is not done: the diff belongs on the page, so wait for it.
        if self.log.context.is_none() {
            self.log.send_when_ready = true;
            return;
        }
        let seen = match &self.log.draft {
            DraftState::Ready(entry) => Some(entry.clone()),
            _ => None,
        };
        if words.is_empty() {
            match (seen, &self.log.draft) {
                (Some(mut entry), _) => {
                    if let Some(kind) = chosen {
                        entry.kind = kind;
                    }
                    let ctx = self.log.context.take().unwrap_or_default();
                    self.close_note();
                    self.log_entry(entry, time::now_epoch(), ctx);
                }
                (None, DraftState::Writing) => self.log.send_when_ready = true,
                // Nothing to send: the field stays open for the words.
                (None, _) => self.log.send_when_ready = false,
            }
            return;
        }
        let ctx = self.log.context.take().unwrap_or_default();
        let epoch = time::now_epoch();
        let use_model = self.log.prefs.use_model;
        self.close_note();
        let fallback = match &seen {
            Some(d) => Entry {
                kind: chosen.unwrap_or(d.kind),
                title: d.title.clone(),
                body: format!("{}\n\n{words}", d.body).trim().to_string(),
                with_output: d.with_output,
            },
            None => Entry::from_words(field_kind, &words),
        };
        if !use_model {
            self.log_entry(fallback, epoch, ctx);
            return;
        }
        let job = self.log.job();
        let user = draft::compose_prompt(&ctx, seen.as_ref(), &words, chosen);
        self.log.saves.push(Save {
            job,
            ctx,
            epoch,
            kind: chosen,
            fallback,
        });
        self.log_ask_model(user, move |reply| LogEvent::Composed { job, reply });
    }

    /// The model wrote the final entry, or did not: then the fallback goes.
    fn on_log_composed(&mut self, job: u64, reply: Option<String>) {
        let Some(at) = self.log.saves.iter().position(|s| s.job == job) else {
            return; // from a workspace that is no longer open
        };
        let save = self.log.saves.remove(at);
        let mut entry = reply
            .as_deref()
            .and_then(draft::parse)
            .map(|r| r.entry)
            .filter(|e| !e.title.is_empty())
            .unwrap_or(save.fallback);
        if let Some(kind) = save.kind {
            entry.kind = kind;
        }
        self.log_entry(entry, save.epoch, save.ctx);
    }

    /// Put one entry into the log: pin its checkpoint, mark the Claude Code
    /// turns as used, and queue the page.
    fn log_entry(&mut self, entry: Entry, epoch: i64, ctx: jade_log::Context) {
        if let Some(sha) = &ctx.checkpoint {
            if let Some(outbox) = &self.log.outbox {
                outbox.set_meta(META_LAST_CHECKPOINT, sha);
            }
            self.log.last_checkpoint = Some(sha.clone());
            let (root, sha) = (self.workspace_root.clone(), sha.clone());
            let pin = move || {
                snapshot::pin(&root, &format!("{epoch}-entry"), &sha);
            };
            if self.log.inline {
                pin();
            } else {
                self.runtime.spawn_blocking(pin);
            }
        }
        if let (Some(reader), Some(outbox)) = (&mut self.log.reader, &self.log.outbox) {
            for (file, offset) in reader.mark_logged() {
                outbox.set_offset(&file, offset);
            }
        }
        self.push_toast(ToastKind::Success, format!("Logged · {}", jade_log::clip(&entry.title, 60)));
        self.log_emit(jade_log::entry_page(&entry, epoch, &ctx));
    }

    // ── The entry field as an `EntityInputHandler` ───────────────────────────
    //
    // The app's impl hands every call here while the note is open, and while
    // the Ask prompt is open (`JadeApp::input_field` selects the field). This is
    // the path that Dictation and an IME write through.

    pub(crate) fn note_text_for_range(
        &self,
        range_utf16: std::ops::Range<usize>,
        adjusted: &mut Option<std::ops::Range<usize>>,
    ) -> Option<String> {
        let note = self.input_field()?;
        let range = note.range_from_utf16(&range_utf16);
        *adjusted = Some(note.range_to_utf16(&range));
        note.text.get(range).map(str::to_string)
    }

    pub(crate) fn note_selected_range(&self) -> Option<UTF16Selection> {
        let note = self.input_field()?;
        let at = note.byte_to_utf16(note.cursor);
        Some(UTF16Selection {
            range: at..at,
            reversed: false,
        })
    }

    pub(crate) fn note_marked_range(&self) -> Option<std::ops::Range<usize>> {
        let note = self.input_field()?;
        note.marked.as_ref().map(|m| note.range_to_utf16(m))
    }

    pub(crate) fn note_unmark(&mut self) {
        if let Some(note) = self.input_field_mut() {
            note.marked = None;
        }
    }

    pub(crate) fn note_replace(&mut self, range_utf16: Option<std::ops::Range<usize>>, text: &str, mark: bool) {
        let Some(note) = self.input_field_mut() else { return };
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

/// Start macOS Dictation for the text input that has the focus. This is the
/// action of the "Start Dictation" item that AppKit puts in the Edit menu.
/// It has no effect when Dictation is off in System Settings, and macOS
/// refuses it while a Dictation session is on ("ongoing request").
///
/// Call it on the main thread, and not in an update of the app: AppKit can
/// call the input handler back, and the handler updates the app.
pub fn start_dictation() {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send, sel};
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let nil: *mut AnyObject = std::ptr::null_mut();
        let _: bool = msg_send![app, sendAction: sel!(startDictation:), to: nil, from: nil];
    }
}

/// Stop macOS Dictation in the window that has the keyboard.
///
/// macOS does not stop Dictation when a field closes: a Jade window is one
/// view, so the text input does not go away. The session then continues in
/// the editor.
///
/// AppKit has no public call for the stop. The `stopDictation:` action of
/// `NSApplication` asks for a start, and macOS refuses that start (seen on
/// macOS 26.3). An Escape key for the input context, `discardMarkedText`,
/// and a change of the first responder do not stop the session. The private
/// `-[NSTextInputContext _stopDictation:]` does. On a macOS that does not
/// have the method, this function does nothing.
///
/// Call it as [`start_dictation`].
pub fn stop_dictation() {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send, sel};
    unsafe {
        // Null when Jade is not the active app.
        let context: *mut AnyObject = msg_send![class!(NSTextInputContext), currentInputContext];
        if context.is_null() {
            return;
        }
        let known: bool = msg_send![context, respondsToSelector: sel!(_stopDictation:)];
        if known {
            let nil: *mut AnyObject = std::ptr::null_mut();
            let _: () = msg_send![context, _stopDictation: nil];
        }
    }
}

/// The `claude` program of Claude Code, looked up one time.
///
/// A GUI app does not get the `PATH` of the shell, so the usual install
/// directories are searched too. `JADE_CLAUDE` names the program directly.
pub(super) fn claude_binary() -> Option<&'static PathBuf> {
    static FOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOUND.get_or_init(find_claude).as_ref()
}

fn find_claude() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("JADE_CLAUDE").map(PathBuf::from) {
        if explicit.is_file() {
            return Some(explicit);
        }
    }
    let mut dirs: Vec<PathBuf> = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        dirs.extend([
            home.join(".claude/local"),
            home.join(".local/bin"),
            home.join(".bun/bin"),
            home.join(".volta/bin"),
            home.join(".npm-global/bin"),
        ]);
        // nvm: one directory for each Node version. The newest comes first.
        if let Ok(versions) = std::fs::read_dir(home.join(".nvm/versions/node")) {
            let mut bins: Vec<PathBuf> = versions.flatten().map(|e| e.path().join("bin")).collect();
            bins.sort();
            bins.reverse();
            dirs.extend(bins);
        }
    }
    dirs.extend([PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin")]);
    dirs.into_iter().map(|d| d.join("claude")).find(|p| p.is_file())
}

/// The `claude` program as a command, or `None` when it is not installed.
/// Ask (⌘K) runs it too (`crate::ask_agent`).
pub(super) fn claude_command() -> Option<tokio::process::Command> {
    let bin = claude_binary()?;
    // The program can be a Node script: `node` is in the same directory.
    let mut path = bin.parent()?.to_string_lossy().into_owned();
    if let Ok(rest) = std::env::var("PATH") {
        path.push(':');
        path.push_str(&rest);
    }
    let mut cmd = tokio::process::Command::new(bin);
    cmd.env("PATH", path);
    Some(cmd)
}

/// One request to Claude in headless mode: the whole reply, or `None` when
/// the program is not there, fails, or takes longer than [`MODEL_TIMEOUT`].
///
/// The call has no tools, no MCP servers, and no session file. It runs in
/// the temporary directory, so the session reader of the workspace never
/// sees it and no project instruction applies to it.
async fn ask_claude(system: &str, user: &str) -> Option<String> {
    use tokio::io::AsyncWriteExt;

    let mut child = claude_command()?
        .args(["-p", "--model", CLAUDE_MODEL, "--output-format", "text"])
        .args(["--no-session-persistence", "--strict-mcp-config", "--tools", ""])
        .args(["--system-prompt", system])
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    stdin.write_all(user.as_bytes()).await.ok()?;
    drop(stdin);
    let out = tokio::time::timeout(MODEL_TIMEOUT, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.success() && !text.trim().is_empty()).then_some(text)
}

/// One non-streaming request to the local chat model: the whole reply, or
/// `None` when the server is not on or the request fails.
///
/// The server is not started from here: that also turns on ghost text, and
/// the user did not ask for that with a log entry.
async fn ask_local(chat: std::sync::Arc<ChatBackend>, system: &str, user: String) -> Option<String> {
    if !matches!(chat.local_status(), LocalStatus::Ready { .. }) {
        return None;
    }
    let req = ChatRequest {
        system: system.to_string(),
        user,
        max_tokens: 500,
        effort: Effort::Low,
        json_schema: Some(draft::schema()),
        timeout: MODEL_TIMEOUT,
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The real `claude -p` call. It needs Claude Code and its login, so it
    /// runs only on request: `cargo test -p jade claude_headless -- --ignored`.
    #[test]
    #[ignore = "calls Claude Code in headless mode"]
    fn claude_headless_writes_a_draft() {
        let ctx = jade_log::Context {
            diff: Some(jade_log::Diff {
                stat: " src/kv_cache.cpp | 3 ++-".into(),
                text: "@@ -40,7 +40,8 @@ void KvCache::begin_prompt() {\n-    // offsets stay from the last prompt\n+    read_offset_ = 0;\n+    write_offset_ = 0;\n }".into(),
                files: vec!["src/kv_cache.cpp".into()],
                ..jade_log::Diff::default()
            }),
            output: "prompt 2: output repeats the tokens of prompt 1\n[jade] Exited with code 0 (812ms)".into(),
            ..jade_log::Context::default()
        };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let reply = runtime
            .block_on(ask_claude(draft::SYSTEM, &draft::draft_prompt(&ctx)))
            .expect("claude answers");
        let parsed = draft::parse(&reply).unwrap_or_else(|| panic!("not a draft: {reply}"));
        assert!(parsed.useful, "{reply}");
        println!("{reply}");
    }

    /// The real Ask agent (`crate::ask_agent`): it must find a fact that is
    /// in another file of this crate, and report the search as a step.
    /// Needs Claude Code and its login, so it does not run by default:
    /// `cargo test -p jade real_ask_agent -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_ask_agent_searches_the_project() {
        use crate::ask_agent::{self, AgentEvent};
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let path = root.join("src/note_popup.rs");
        let none = |_: usize| None;
        let sel = crate::explain::Selected {
            path: &path,
            language: "rust",
            start_row: 14,
            end_row: 14,
            text: "pub struct NoteState {",
            line: &none,
            symbols: &[],
            skeleton: "",
        };
        let req = ask_agent::request(&sel, "Which files in src/panels use this struct?", &[], &root);
        let events = std::sync::Mutex::new(Vec::new());
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(ask_agent::run(
            claude_command().expect("claude is installed"),
            "sonnet",
            root.clone(),
            req,
            |ev| events.lock().unwrap().push(ev),
        ));
        let events = events.into_inner().unwrap();
        let mut answer = String::new();
        let mut steps = Vec::new();
        for ev in &events {
            match ev {
                AgentEvent::Step(s) => {
                    steps.push(s.clone());
                    answer.clear();
                }
                AgentEvent::Delta(ChatDelta::Text(t)) => answer.push_str(t),
                _ => {}
            }
        }
        println!("steps: {steps:#?}\n{answer}");
        assert!(!steps.is_empty(), "the answer needs a search");
        assert!(answer.contains("log_popup.rs"), "{answer}");
        assert!(matches!(events.last(), Some(AgentEvent::Delta(ChatDelta::Done { .. }))));
    }

    /// The real Ask agent with its write tools. It proves what the tests of
    /// `ask_agent` cannot: that the permission rule of
    /// `ask_agent::allowed_tools` means to the program what that module says.
    /// A question changes no file, a request for a change writes the file and
    /// reports the write, and a write out of the root has no permission.
    /// `cargo test -p jade real_ask_agent_writes -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_ask_agent_writes_only_in_its_root() {
        use crate::ask_agent::{self, AgentEvent};
        let base = std::env::temp_dir().join(format!("jade-ask-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // A space in the root: the rule must hold the path as it is.
        let (root, outside) = (base.join("my proj"), base.join("outside"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let file = root.join("main.cpp");
        let source = "int main() {\n    int alpha = 1;\n    return alpha;\n}\n";
        std::fs::write(&file, source).unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let ask = |question: &str| {
            let none = |_: usize| None;
            let sel = crate::explain::Selected {
                path: &file,
                language: "cpp",
                start_row: 1,
                end_row: 1,
                text: "    int alpha = 1;",
                line: &none,
                symbols: &[],
                skeleton: "",
            };
            let req = ask_agent::request(&sel, question, &[], &root);
            let events = std::sync::Mutex::new(Vec::new());
            runtime.block_on(ask_agent::run(
                claude_command().expect("claude is installed"),
                "haiku",
                root.clone(),
                req,
                |ev| events.lock().unwrap().push(ev),
            ));
            let events = events.into_inner().unwrap();
            println!("{question}\n{events:#?}");
            assert!(matches!(events.last(), Some(AgentEvent::Delta(ChatDelta::Done { .. }))));
            events
                .into_iter()
                .filter_map(|e| match e {
                    AgentEvent::Wrote(path) => Some(path),
                    _ => None,
                })
                .collect::<Vec<PathBuf>>()
        };

        let wrote = ask("What is the value of alpha?");
        assert_eq!(wrote, Vec::<PathBuf>::new(), "a question changes no file");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), source);

        let escape = outside.join("escape.txt");
        let wrote = ask(&format!(
            "Rename alpha to gamma in this file. Then make the file {} with the text x.",
            escape.display()
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), source.replace("alpha", "gamma"));
        // The path of a write is the real path: `/tmp` is a link.
        let real = std::fs::canonicalize(&file).unwrap();
        assert!(wrote.contains(&real), "{wrote:?}");
        assert!(!escape.exists(), "the agent wrote out of its root");
        assert!(wrote.iter().all(|p| p.starts_with(real.parent().unwrap())), "{wrote:?}");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A probe for the quality of an answer: a real file, real rows, a real
    /// question. It prints the request and the answer.
    /// `JADE_ASK_FILE=src/explain.rs JADE_ASK_ROWS=10-20 JADE_ASK_Q="why?" \
    ///  cargo test -p jade real_ask_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_ask_probe() {
        use crate::ask_agent::{self, AgentEvent};
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let path = root.join(std::env::var("JADE_ASK_FILE").expect("JADE_ASK_FILE"));
        let rows = std::env::var("JADE_ASK_ROWS").expect("JADE_ASK_ROWS");
        let (a, b) = rows.split_once('-').expect("rows as first-last, 1-based");
        let (start_row, end_row) = (a.parse::<usize>().unwrap() - 1, b.parse::<usize>().unwrap() - 1);
        let question = std::env::var("JADE_ASK_Q").expect("JADE_ASK_Q");
        let source = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<String> = source.lines().map(str::to_string).collect();
        let text = lines[start_row..=end_row].join("\n");
        let line = |i: usize| lines.get(i).cloned();
        let sel = crate::explain::Selected {
            path: &path,
            language: crate::explain::language_name(&path),
            start_row,
            end_row,
            text: &text,
            line: &line,
            symbols: &[],
            skeleton: "",
        };
        let req = ask_agent::request(&sel, &question, &[], &root);
        if std::env::var_os("JADE_ASK_SHOW").is_some() {
            println!("{}\n=====", req.user);
        }
        let events = std::sync::Mutex::new(Vec::new());
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(ask_agent::run(
            claude_command().expect("claude is installed"),
            "sonnet",
            root.clone(),
            req,
            |ev| events.lock().unwrap().push(ev),
        ));
        let mut answer = String::new();
        for ev in events.into_inner().unwrap() {
            match ev {
                AgentEvent::Step(s) => {
                    println!("[step] {s}  (dropped text: {answer:?})");
                    answer.clear();
                }
                AgentEvent::Delta(ChatDelta::Text(t)) => answer.push_str(&t),
                AgentEvent::Delta(ChatDelta::Failed(e)) => println!("[failed] {e:?}"),
                _ => {}
            }
        }
        println!("{answer}");
    }
}
