//! `jade-log` — the capture side of the project log. No GUI dependencies.
//!
//! Jade records what happened in a workspace and Notion shows it. This crate
//! holds every part that needs no window:
//! - [`incident`] — pairs a failed build or run with the run that fixed it.
//! - [`rules`] — decides the clear cases without a model.
//! - [`decide`] — the prompts and the reply parser for the unclear cases.
//! - [`snapshot`] — git checkpoints and the fix diff. Never touches the work
//!   tree or the index.
//! - [`transcript`] — reads the Claude Code session files of a workspace.
//! - [`outbox`] — the pages that wait for Notion, in `.jade/log.db`.
//! - [`notion`] — the Notion API client and the sync loop.
//!
//! The unit of output is a [`Page`]: one row of the Notion database, with a
//! body made of [`Section`]s. The builders at the end of this file turn an
//! incident, a note, a chat session or a day into a page.

pub mod decide;
pub mod incident;
pub mod notion;
pub mod outbox;
pub mod rules;
pub mod snapshot;
pub mod time;
pub mod transcript;

use serde::{Deserialize, Serialize};

pub use decide::{Decision, Keep};
pub use incident::{Incident, Phase, Question, RunOutcome, Step};
pub use notion::{Database, NotionClient, SyncReport, Target};
pub use outbox::{Outbox, Pending};
pub use rules::Verdict;
pub use snapshot::Diff;
pub use transcript::{Session, Turn};

/// The `Kind` select of the Notion database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Milestone,
    Note,
    Problem,
    Solution,
    Incident,
    Chat,
    Day,
}

impl Kind {
    /// The kinds a quick note cycles through, in Tab order.
    pub const NOTE_KINDS: [Kind; 4] = [Kind::Milestone, Kind::Note, Kind::Problem, Kind::Solution];

    pub const ALL: [Kind; 7] = [
        Kind::Milestone,
        Kind::Note,
        Kind::Problem,
        Kind::Solution,
        Kind::Incident,
        Kind::Chat,
        Kind::Day,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Milestone => "Milestone",
            Kind::Note => "Note",
            Kind::Problem => "Problem",
            Kind::Solution => "Solution",
            Kind::Incident => "Incident",
            Kind::Chat => "Chat",
            Kind::Day => "Day",
        }
    }
}

/// The `Status` select of the Notion database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Open,
    Solved,
    /// Nobody answered the "Log this?" prompt: decide in Notion.
    Review,
}

impl Status {
    pub const ALL: [Status; 3] = [Status::Open, Status::Solved, Status::Review];

    pub fn label(self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::Solved => "solved",
            Status::Review => "review",
        }
    }
}

/// One block of a page body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Section {
    Heading(String),
    Text(String),
    Bullets(Vec<String>),
    Code { lang: String, text: String },
}

/// One row of the Notion database and its body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub kind: Kind,
    pub title: String,
    pub created_epoch: i64,
    pub status: Option<Status>,
    pub notable: bool,
    pub attempts: Option<u32>,
    /// Minutes, the `Time spent` number.
    pub minutes: Option<i64>,
    pub files: Vec<String>,
    pub commit: Option<String>,
    /// `Builds`, `Runs`, `Failures`: a day page only.
    pub counts: Option<[u32; 3]>,
    pub sections: Vec<Section>,
}

impl Page {
    fn new(kind: Kind, title: impl Into<String>, created_epoch: i64) -> Self {
        Page {
            kind,
            title: clip(&title.into(), 200),
            created_epoch,
            status: None,
            notable: false,
            attempts: None,
            minutes: None,
            files: Vec::new(),
            commit: None,
            counts: None,
            sections: Vec::new(),
        }
    }

    fn text(&mut self, heading: &str, body: &str) {
        if !body.trim().is_empty() {
            self.sections.push(Section::Heading(heading.to_string()));
            self.sections.push(Section::Text(body.trim().to_string()));
        }
    }

    fn code(&mut self, heading: &str, lang: &str, body: &str) {
        if !body.trim().is_empty() {
            self.sections.push(Section::Heading(heading.to_string()));
            self.sections.push(Section::Code {
                lang: lang.to_string(),
                text: body.trim_end().to_string(),
            });
        }
    }
}

/// The first `max` characters of `s`, with an ellipsis when it was longer.
pub fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The first line of `s` as a page title.
fn title_of(s: &str) -> String {
    clip(s.lines().find(|l| !l.trim().is_empty()).unwrap_or(""), 120)
}

/// The page of a closed (or abandoned) incident.
///
/// `closed_epoch` is `None` for an incident that never got a passing run.
/// `decision` supplies the title and the summary when the model wrote them.
pub fn incident_page(
    inc: &Incident,
    closed_epoch: Option<i64>,
    diff: Option<&Diff>,
    decision: Option<&Decision>,
    notable: bool,
    status: Status,
) -> Page {
    let title = decision
        .map(|d| d.title.trim())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| title_of(&inc.headline));
    let mut p = Page::new(Kind::Incident, title, inc.opened_epoch);
    p.status = Some(status);
    p.notable = notable;
    p.attempts = Some(inc.attempts);
    let end = closed_epoch.unwrap_or(inc.last_epoch);
    p.minutes = Some(((end - inc.opened_epoch).max(0) + 59) / 60);
    p.commit = diff.and_then(|d| d.to.clone()).or_else(|| inc.open_sha.clone());
    if let Some(d) = diff {
        p.files = d.files.clone();
    } else if let Some(f) = &inc.file {
        p.files = vec![f.clone()];
    }

    if let Some(d) = decision {
        p.text("Problem", &d.problem);
        p.text("Solution", &d.solution);
    }
    let failed = match inc.phase {
        Phase::Build => "build",
        Phase::Run => "run",
        Phase::Debug => "debug run",
    };
    let mut facts = format!(
        "{} failed {} time{} over {}.",
        capitalize(failed),
        inc.attempts,
        if inc.attempts == 1 { "" } else { "s" },
        time::span(end - inc.opened_epoch)
    );
    if let Some(sig) = inc.signal {
        facts.push_str(&format!(" The process ended with signal {sig}."));
    }
    if let (Some(f), Some(l)) = (&inc.file, inc.line) {
        facts.push_str(&format!(" First error at {f}:{l}."));
    }
    p.text("What happened", &facts);
    p.code("Error", "plain text", &inc.error_text);
    p.code("Output", "plain text", &inc.output_tail);
    if !inc.questions.is_empty() {
        p.sections.push(Section::Heading("Asked Claude".to_string()));
        for q in &inc.questions {
            p.sections.push(Section::Bullets(vec![clip(&q.prompt, 500)]));
            if !q.reply.trim().is_empty() {
                p.sections.push(Section::Text(clip(&q.reply, 700)));
            }
        }
    }
    match diff {
        Some(d) => {
            p.code("Changed files", "plain text", &d.stat);
            p.code("Fix", "diff", &d.text);
        }
        None => {
            if let Some(x) = &inc.excerpt {
                p.code("Code at the error", "plain text", x);
            }
        }
    }
    p
}

/// What the editor showed when a quick note was saved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NoteContext {
    pub file: Option<String>,
    pub line: Option<u32>,
    pub selection: Option<String>,
    pub checkpoint: Option<String>,
}

/// The page of a quick note. `diff` is the change since the last checkpoint.
pub fn note_page(kind: Kind, text: &str, epoch: i64, ctx: &NoteContext, diff: Option<&Diff>) -> Page {
    let mut p = Page::new(kind, title_of(text), epoch);
    p.notable = true;
    p.status = match kind {
        Kind::Problem => Some(Status::Open),
        Kind::Solution => Some(Status::Solved),
        _ => None,
    };
    p.commit = ctx.checkpoint.clone();
    if let Some(d) = diff {
        p.files = d.files.clone();
    }
    if let Some(f) = &ctx.file {
        if !p.files.contains(f) {
            p.files.insert(0, f.clone());
        }
    }
    if text.trim().lines().count() > 1 || text.trim().chars().count() > 120 {
        p.sections.push(Section::Text(text.trim().to_string()));
    }
    if let Some(sel) = &ctx.selection {
        let at = match (&ctx.file, ctx.line) {
            (Some(f), Some(l)) => format!("Selected code ({f}:{l})"),
            _ => "Selected code".to_string(),
        };
        p.code(&at, "c++", &clip(sel, 4000));
    } else if let (Some(f), Some(l)) = (&ctx.file, ctx.line) {
        p.text("Where", &format!("{f}:{l}"));
    }
    if let Some(d) = diff {
        p.code("Changed since the last checkpoint", "plain text", &d.stat);
        p.code("Diff", "diff", &d.text);
    }
    p
}

/// The page of one Claude Code session.
pub fn chat_page(session: &Session, decision: Option<&Decision>, notable: bool, review: bool) -> Page {
    let first = session.turns.first().map(|t| t.epoch).unwrap_or(session.last_epoch);
    let title = decision
        .map(|d| d.title.trim())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .or_else(|| session.title.clone())
        .unwrap_or_else(|| title_of(session.turns.first().map(|t| t.prompt.as_str()).unwrap_or("Claude Code session")));
    let mut p = Page::new(Kind::Chat, title, first);
    p.notable = notable;
    p.status = review.then_some(Status::Review);
    p.minutes = Some(((session.last_epoch - first).max(0) + 59) / 60);
    if let Some(d) = decision {
        if !d.points.is_empty() {
            p.sections.push(Section::Heading("Summary".to_string()));
            p.sections.push(Section::Bullets(d.points.clone()));
        }
    }
    p.sections.push(Section::Heading("Questions".to_string()));
    for t in &session.turns {
        p.sections.push(Section::Bullets(vec![clip(&t.prompt, 500)]));
        if !t.reply.trim().is_empty() {
            p.sections.push(Section::Text(clip(&t.reply, 700)));
        }
    }
    p
}

/// The counters of one work day, kept in the outbox between events.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayStats {
    /// Local date, `2026-11-16`.
    pub date: String,
    pub first_epoch: i64,
    pub last_epoch: i64,
    pub builds: u32,
    pub runs: u32,
    pub failures: u32,
    /// Seconds of work: the sum of the gaps between events that are shorter
    /// than [`DayStats::IDLE_GAP_S`].
    pub active_s: i64,
}

impl DayStats {
    /// A longer gap between two events is a break, not work.
    pub const IDLE_GAP_S: i64 = 300;

    /// Count one finished build or run. Starts a new day when the local date
    /// of `epoch` differs; the caller then gets the finished day back.
    pub fn record(&mut self, epoch: i64, phase: Phase, ok: bool) -> Option<DayStats> {
        let date = time::local_date(epoch);
        let finished = (self.date != date && !self.date.is_empty()).then(|| self.clone());
        if self.date != date {
            *self = DayStats {
                date,
                first_epoch: epoch,
                last_epoch: epoch,
                ..DayStats::default()
            };
        }
        let gap = epoch - self.last_epoch;
        if gap > 0 && gap < Self::IDLE_GAP_S {
            self.active_s += gap;
        }
        self.last_epoch = epoch;
        match phase {
            Phase::Build => self.builds += 1,
            Phase::Run | Phase::Debug => self.runs += 1,
        }
        if !ok {
            self.failures += 1;
        }
        finished
    }

    /// The outbox key of this day's page, so that an update replaces it.
    pub fn key(&self) -> String {
        format!("day:{}", self.date)
    }
}

/// The page of one work day. It has properties only, so that an update is
/// one request.
pub fn day_page(day: &DayStats) -> Page {
    let mut p = Page::new(Kind::Day, day.date.clone(), day.first_epoch);
    p.minutes = Some((day.active_s + 59) / 60);
    p.counts = Some([day.builds, day.runs, day.failures]);
    p
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_counts_and_rolls_over() {
        let mut day = DayStats::default();
        let t0 = 1_794_700_000;
        assert!(day.record(t0, Phase::Build, false).is_none());
        assert!(day.record(t0 + 60, Phase::Build, true).is_none());
        assert!(day.record(t0 + 4000, Phase::Run, true).is_none());
        assert_eq!((day.builds, day.runs, day.failures), (2, 1, 1));
        assert_eq!(day.active_s, 60, "the long gap is a break");
        let finished = day.record(t0 + 3 * 86_400, Phase::Run, true);
        assert_eq!(finished.map(|d| d.builds), Some(2));
        assert_eq!((day.builds, day.runs), (0, 1));
    }

    #[test]
    fn note_title_is_the_first_line() {
        let ctx = NoteContext {
            file: Some("src/a.cpp".into()),
            line: Some(4),
            ..NoteContext::default()
        };
        let p = note_page(Kind::Milestone, "first token out\nwith the KV cache", 10, &ctx, None);
        assert_eq!(p.title, "first token out");
        assert!(p.notable);
        assert_eq!(p.files, vec!["src/a.cpp".to_string()]);
        assert!(p.sections.iter().any(|s| matches!(s, Section::Text(t) if t.contains("KV cache"))));
    }
}
