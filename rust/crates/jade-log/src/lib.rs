//! `jade-log` — the capture side of the project log. No GUI dependencies.
//!
//! The user asks for an entry (⌘L in Jade). Jade collects what it knows, a
//! model writes a draft from that, the user speaks or types to adjust it, and
//! Notion gets the result. Nothing is recorded without that request. This
//! crate holds every part that needs no window:
//! - [`draft`] — the prompts and the reply parser for the draft.
//! - [`snapshot`] — git checkpoints and the diff between two of them. Never
//!   touches the work tree or the index.
//! - [`transcript`] — reads the Claude Code session files of a workspace.
//! - [`outbox`] — the pages that wait for Notion, in `.jade/log.db`.
//! - [`notion`] — the Notion API client and the sync loop.
//!
//! The unit of output is a [`Page`]: one row of the Notion database, with a
//! body made of [`Section`]s. [`entry_page`] turns an [`Entry`] and its
//! [`Context`] into a page.

pub mod draft;
pub mod notion;
pub mod outbox;
pub mod snapshot;
pub mod time;
pub mod transcript;

use serde::{Deserialize, Serialize};

pub use notion::{Database, NotionClient, SyncReport, Target};
pub use outbox::{Outbox, Pending};
pub use snapshot::Diff;
pub use transcript::Turn;

/// The `Kind` select of the Notion database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Milestone,
    Note,
    Problem,
    Solution,
}

impl Kind {
    /// Every kind, in the Tab order of the entry field.
    pub const ALL: [Kind; 4] = [Kind::Milestone, Kind::Note, Kind::Problem, Kind::Solution];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Milestone => "Milestone",
            Kind::Note => "Note",
            Kind::Problem => "Problem",
            Kind::Solution => "Solution",
        }
    }

    /// The kind that `label` names, without regard to case.
    pub fn from_label(label: &str) -> Option<Kind> {
        Kind::ALL
            .into_iter()
            .find(|k| k.label().eq_ignore_ascii_case(label.trim()))
    }
}

/// The `Status` select of the Notion database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Open,
    Solved,
}

impl Status {
    pub const ALL: [Status; 2] = [Status::Open, Status::Solved];

    pub fn label(self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::Solved => "solved",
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
    pub files: Vec<String>,
    pub commit: Option<String>,
    pub sections: Vec<Section>,
}

impl Page {
    fn new(kind: Kind, title: impl Into<String>, created_epoch: i64) -> Self {
        Page {
            kind,
            title: clip(&title.into(), 200),
            created_epoch,
            status: None,
            files: Vec::new(),
            commit: None,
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

/// What Jade knew at the moment the user asked for an entry. The model
/// writes the draft from this; the page keeps the code parts of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Context {
    /// The file and the line of the caret, relative to the workspace.
    pub file: Option<String>,
    pub line: Option<u32>,
    pub selection: Option<String>,
    /// The checkpoint taken for this entry.
    pub checkpoint: Option<String>,
    /// The change from the checkpoint of the last entry.
    pub diff: Option<Diff>,
    /// The end of the output panel: the last build or run.
    pub output: String,
    /// The Claude Code turns since the last entry, oldest first.
    pub turns: Vec<Turn>,
}

impl Context {
    /// Whether there is something that a draft can come from.
    pub fn has_material(&self) -> bool {
        self.diff.is_some() || !self.turns.is_empty() || !self.output.trim().is_empty()
    }
}

/// The text of one log entry, written like a commit message: a title line
/// and a short body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    pub title: String,
    pub body: String,
    /// The program output is evidence for this entry: keep it on the page.
    pub with_output: bool,
}

impl Entry {
    /// The entry for words that go to the log as they are: the first line
    /// is the title, the other lines are the body.
    pub fn from_words(kind: Kind, words: &str) -> Entry {
        let words = words.trim();
        let mut lines = words.lines();
        let first = lines.next().unwrap_or("").trim();
        let rest = lines.collect::<Vec<_>>().join("\n");
        // One long line is a body, not a title: keep all of it readable.
        let (title, body) = if rest.trim().is_empty() && first.chars().count() > 120 {
            (clip(first, 120), first.to_string())
        } else {
            (clip(first, 120), rest.trim().to_string())
        };
        Entry {
            kind,
            title,
            body,
            with_output: false,
        }
    }
}

/// The page of one entry.
pub fn entry_page(entry: &Entry, epoch: i64, ctx: &Context) -> Page {
    let mut p = Page::new(entry.kind, entry.title.clone(), epoch);
    p.status = match entry.kind {
        Kind::Problem => Some(Status::Open),
        Kind::Solution => Some(Status::Solved),
        _ => None,
    };
    p.commit = ctx.checkpoint.clone();
    match &ctx.diff {
        Some(d) => p.files = d.files.clone(),
        // With no change to show, the open file says where the note is from.
        None => p.files = ctx.file.iter().cloned().collect(),
    }
    if !entry.body.trim().is_empty() {
        p.sections.push(Section::Text(entry.body.trim().to_string()));
    }
    if let Some(sel) = &ctx.selection {
        let at = match (&ctx.file, ctx.line) {
            (Some(f), Some(l)) => format!("Selected code ({f}:{l})"),
            _ => "Selected code".to_string(),
        };
        p.code(&at, "plain text", &clip(sel, 4000));
    }
    if entry.with_output {
        p.code("Output", "plain text", &ctx.output);
    }
    if let Some(d) = &ctx.diff {
        p.code("Changed since the last entry", "plain text", &d.stat);
        p.code("Diff", "diff", &d.text);
    }
    if p.sections.is_empty() {
        if let (Some(f), Some(l)) = (&ctx.file, ctx.line) {
            p.text("Where", &format!("{f}:{l}"));
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_split_into_a_title_and_a_body() {
        let e = Entry::from_words(Kind::Milestone, "first token out\nwith the KV cache\n");
        assert_eq!(e.title, "first token out");
        assert_eq!(e.body, "with the KV cache");
        let long = "a ".repeat(100);
        let e = Entry::from_words(Kind::Note, &long);
        assert!(e.title.ends_with('…'));
        assert_eq!(e.body, long.trim());
    }

    #[test]
    fn a_page_keeps_the_diff_and_takes_the_output_only_on_request() {
        let ctx = Context {
            file: Some("src/a.cpp".into()),
            line: Some(4),
            checkpoint: Some("abc123".into()),
            diff: Some(Diff {
                stat: " src/kv.cpp | 2 +-".into(),
                text: "-old\n+new".into(),
                files: vec!["src/kv.cpp".into()],
                ..Diff::default()
            }),
            output: "loss 0.31".into(),
            ..Context::default()
        };
        let mut entry = Entry::from_words(Kind::Solution, "KV cache offsets were stale\nReset them at each prompt.");
        let p = entry_page(&entry, 10, &ctx);
        assert_eq!(p.status, Some(Status::Solved));
        assert_eq!(p.files, vec!["src/kv.cpp".to_string()]);
        assert_eq!(p.commit.as_deref(), Some("abc123"));
        assert!(p.sections.iter().any(|s| matches!(s, Section::Code { lang, .. } if lang == "diff")));
        assert!(!p.sections.contains(&Section::Heading("Output".into())));
        entry.with_output = true;
        assert!(entry_page(&entry, 10, &ctx).sections.contains(&Section::Heading("Output".into())));

        // No diff: the page says where the caret was.
        let bare = Context {
            diff: None,
            ..ctx
        };
        let p = entry_page(&Entry::from_words(Kind::Note, "check the sampler"), 10, &bare);
        assert_eq!(p.files, vec!["src/a.cpp".to_string()]);
        assert!(p.sections.contains(&Section::Text("src/a.cpp:4".into())));
    }
}
