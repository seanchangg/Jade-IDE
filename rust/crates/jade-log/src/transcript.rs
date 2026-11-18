//! The Claude Code sessions of a workspace.
//!
//! Claude Code appends every session to one JSONL file in
//! `~/.claude/projects/<workspace path, every non-alphanumeric char as "-">/`.
//! The format is not a public interface: [`parse_line`] takes the three
//! line types it knows (a typed prompt, a text reply, the session title)
//! and ignores every line it cannot read.
//!
//! [`Reader`] reads each file incrementally and keeps the turns of each
//! session until a log entry uses them ([`Reader::mark_logged`]). The caller
//! stores the returned offsets, so a restart reads only the lines that came
//! after the last entry.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;


/// One question and the last text that the assistant wrote in reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub epoch: i64,
    pub prompt: String,
    pub reply: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Session {
    pub id: String,
    /// The title that Claude Code gave the session, when it wrote one.
    pub title: Option<String>,
    pub turns: Vec<Turn>,
    pub last_epoch: i64,
}

/// One transcript line, reduced to what the log uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    Prompt { epoch: i64, text: String },
    Reply { epoch: i64, text: String },
    Title(String),
    Other,
}

/// The directory that holds the sessions of `workspace`.
pub fn project_dir(claude_projects: &Path, workspace: &Path) -> PathBuf {
    let slug: String = workspace
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    claude_projects.join(slug)
}

/// `~/.claude/projects`, `None` without a home directory.
pub fn default_projects_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude").join("projects"))
}

pub fn parse_line(line: &str) -> Line {
    // A session file is mostly large request records. Skip them before the
    // JSON parse.
    if !(line.contains("\"type\":\"user\"")
        || line.contains("\"type\":\"assistant\"")
        || line.contains("\"type\":\"ai-title\""))
    {
        return Line::Other;
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Line::Other;
    };
    let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "ai-title" {
        return match v.get("aiTitle").and_then(Value::as_str) {
            Some(t) if !t.trim().is_empty() => Line::Title(t.trim().to_string()),
            _ => Line::Other,
        };
    }
    // A sidechain is a subagent: its prompts are not the user's questions.
    let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
    if flag("isSidechain") || flag("isMeta") {
        return Line::Other;
    }
    let epoch = v
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(crate::time::parse_iso_utc)
        .unwrap_or(0);
    let content = v.get("message").and_then(|m| m.get("content"));
    let text = match content {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Array(blocks)) => {
            // A tool result comes back as a "user" line. It is not a prompt.
            if blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")) {
                return Line::Other;
            }
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string()
        }
        _ => String::new(),
    };
    if text.is_empty() {
        return Line::Other;
    }
    let text = redact(&text);
    match kind {
        // Command output, hook text and interrupts arrive as user lines that
        // start with a tag or a bracket.
        "user" if text.starts_with('<') || text.starts_with("[Request interrupted") => Line::Other,
        "user" => Line::Prompt { epoch, text },
        "assistant" => Line::Reply { epoch, text },
        _ => Line::Other,
    }
}

/// The prefixes of the API tokens that people paste into a chat.
const SECRET_PREFIXES: [&str; 9] = [
    "ntn_", "secret_", "sk-", "ghp_", "gho_", "github_pat_", "xoxb-", "xoxp-", "AKIA",
];

/// `text` with every word that looks like an API token replaced. A session
/// becomes a Notion page, and a token that was pasted into a prompt must not
/// travel with it.
fn redact(text: &str) -> String {
    let is_secret = |word: &str| {
        let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        word.len() >= 20 && SECRET_PREFIXES.iter().any(|p| word.starts_with(p))
    };
    if !text.split_whitespace().any(is_secret) {
        return text.to_string();
    }
    text.split_inclusive(char::is_whitespace)
        .map(|piece| {
            let word = piece.trim_end();
            if is_secret(word) {
                format!("[secret]{}", &piece[word.len()..])
            } else {
                piece.to_string()
            }
        })
        .collect()
}

#[derive(Debug, Default)]
struct FileState {
    /// Bytes read so far. Always at a line start.
    read: u64,
    session: Session,
}

/// Reads every session file of one workspace incrementally.
#[derive(Debug)]
pub struct Reader {
    dir: PathBuf,
    /// Where a file seen for the first time is read from: its start
    /// (`true`) or its end. Always `true` after the first poll.
    from_start: bool,
    files: HashMap<String, FileState>,
}

impl Reader {
    /// `from_start` decides what the first [`poll`](Self::poll) does with a
    /// file that has no seeded offset. `false` skips what is already there:
    /// the right choice the first time a workspace is seen, or its whole
    /// history becomes pages. `true` reads it: the right choice once every
    /// older file has an offset, because an unknown file is then a session
    /// that started while Jade was closed. A file that appears after the
    /// first poll is a new session and is always read from its start.
    pub fn new(dir: PathBuf, from_start: bool) -> Self {
        Reader {
            dir,
            from_start,
            files: HashMap::new(),
        }
    }

    /// Continue `file` at `offset`, the value stored at its last flush.
    pub fn seed(&mut self, file: &str, offset: u64) {
        self.files.entry(file.to_string()).or_default().read = offset;
    }

    /// Read what Claude Code appended since the last call. Returns the
    /// files seen for the first time with their start offsets, for the
    /// caller to store.
    pub fn poll(&mut self) -> Vec<(String, u64)> {
        let mut new_files = Vec::new();
        let from_start = std::mem::replace(&mut self.from_start, true);
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return new_files;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
                continue;
            };
            let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if !self.files.contains_key(&name) {
                let start = if from_start { 0 } else { len };
                self.files.insert(
                    name.clone(),
                    FileState {
                        read: start,
                        session: Session::default(),
                    },
                );
                new_files.push((name.clone(), start));
            }
            let state = self.files.get_mut(&name).expect("inserted above");
            if state.session.id.is_empty() {
                state.session.id = name.trim_end_matches(".jsonl").to_string();
            }
            // A shorter file was replaced: start over from its end.
            if len < state.read {
                state.read = len;
            }
            if len == state.read {
                continue;
            }
            let Some(chunk) = read_from(&path, state.read) else {
                continue;
            };
            // Keep a partial last line for the next poll.
            let Some(complete) = chunk.rfind('\n').map(|i| i + 1) else {
                continue;
            };
            for line in chunk[..complete].lines() {
                apply(&mut state.session, parse_line(line));
            }
            state.read += complete as u64;
        }
        new_files
    }

    /// The turns that no log entry has used yet, over every session, in
    /// time order. The context of the next draft.
    pub fn turns(&self) -> Vec<Turn> {
        let mut turns: Vec<Turn> = self
            .files
            .values()
            .flat_map(|f| f.session.turns.iter().cloned())
            .collect();
        turns.sort_by_key(|t| t.epoch);
        turns
    }

    /// A log entry used the turns: forget them. Returns the offset of each
    /// file, for the caller to store.
    pub fn mark_logged(&mut self) -> Vec<(String, u64)> {
        let mut out: Vec<(String, u64)> = self
            .files
            .iter_mut()
            .map(|(name, state)| {
                state.session.turns.clear();
                (name.clone(), state.read)
            })
            .collect();
        out.sort();
        out
    }
}

fn apply(session: &mut Session, line: Line) {
    match line {
        Line::Prompt { epoch, text } => {
            session.last_epoch = session.last_epoch.max(epoch);
            session.turns.push(Turn {
                epoch,
                prompt: text,
                reply: String::new(),
            });
        }
        // The assistant writes text between tool calls. The last text is the
        // answer.
        Line::Reply { epoch, text } => {
            session.last_epoch = session.last_epoch.max(epoch);
            if let Some(turn) = session.turns.last_mut() {
                turn.reply = text;
            }
        }
        Line::Title(t) => session.title = Some(t),
        Line::Other => {}
    }
}

fn read_from(path: &Path, offset: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn user(ts: &str, text: &str) -> String {
        format!(r#"{{"type":"user","timestamp":"{ts}","isSidechain":false,"message":{{"role":"user","content":"{text}"}}}}"#)
    }

    fn assistant(ts: &str, text: &str) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","isSidechain":false,"message":{{"content":[{{"type":"text","text":"{text}"}}]}}}}"#
        )
    }

    #[test]
    fn a_pasted_token_does_not_reach_a_page() {
        let line = user(
            "1970-01-01T00:00:10Z",
            "ntn_000000000000A1bc2dEFgHiJKlmnoPQ3Rs4TuV this is the notion api token, add it",
        );
        assert_eq!(
            parse_line(&line),
            Line::Prompt {
                epoch: 10,
                text: "[secret] this is the notion api token, add it".into()
            }
        );
        assert_eq!(redact("key: sk-ant-api03-abcdefghijklmnop."), "key: [secret]");
        assert_eq!(redact("the sk-learn docs and ntn_short stay"), "the sk-learn docs and ntn_short stay");
    }

    #[test]
    fn slug_matches_claude_code() {
        let dir = project_dir(Path::new("/h/.claude/projects"), Path::new("/Users/sean/projects/jade-ide"));
        assert_eq!(dir, PathBuf::from("/h/.claude/projects/-Users-sean-projects-jade-ide"));
    }

    #[test]
    fn parses_the_three_known_lines_and_nothing_else() {
        assert_eq!(
            parse_line(&user("1970-01-01T00:00:10Z", "why does it crash?")),
            Line::Prompt { epoch: 10, text: "why does it crash?".into() }
        );
        assert_eq!(
            parse_line(&assistant("1970-01-01T00:00:20Z", "The index is stale.")),
            Line::Reply { epoch: 20, text: "The index is stale.".into() }
        );
        assert_eq!(
            parse_line(r#"{"type":"ai-title","aiTitle":"Fix the crash","sessionId":"s"}"#),
            Line::Title("Fix the crash".into())
        );
        let tool_result = r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#;
        assert_eq!(parse_line(tool_result), Line::Other);
        let tool_use = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#;
        assert_eq!(parse_line(tool_use), Line::Other);
        let sidechain = r#"{"type":"user","isSidechain":true,"message":{"content":"search the repo"}}"#;
        assert_eq!(parse_line(sidechain), Line::Other);
        assert_eq!(parse_line(&user("1970-01-01T00:00:10Z", "<command-name>/clear</command-name>")), Line::Other);
        assert_eq!(parse_line("{\"type\":\"user\" broken"), Line::Other);
        assert_eq!(parse_line(""), Line::Other);
    }

    #[test]
    fn reads_incrementally_and_forgets_the_turns_of_an_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, "{}", user("1970-01-01T00:00:10Z", "old question")).unwrap();

        // Without backfill, the text that is already there is skipped.
        let mut r = Reader::new(dir.path().to_path_buf(), false);
        let seen = r.poll();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "abc.jsonl");
        assert!(r.turns().is_empty());

        writeln!(f, "{}", user("1970-01-01T00:16:40Z", "why does it crash?")).unwrap();
        writeln!(f, "{}", assistant("1970-01-01T00:16:50Z", "Let me look.")).unwrap();
        writeln!(f, "{}", assistant("1970-01-01T00:17:00Z", "The index is stale.")).unwrap();
        // A partial line stays for the next poll.
        write!(f, "{}", &user("1970-01-01T00:17:10Z", "and the fix?")[..30]).unwrap();
        f.flush().unwrap();
        assert!(r.poll().is_empty());

        let q = r.turns();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].reply, "The index is stale.");
        assert_eq!(r.turns().len(), 1, "a look does not use the turns");

        // An entry uses them. The offset is where the next reader starts.
        let offsets = r.mark_logged();
        assert_eq!(offsets.len(), 1);
        assert_eq!(offsets[0].0, "abc.jsonl");
        assert!(r.turns().is_empty(), "used once");

        // A session that starts after the first poll is read from its start.
        std::fs::write(
            dir.path().join("new.jsonl"),
            format!("{}\n", user("1970-01-01T00:20:00Z", "a new session")),
        )
        .unwrap();
        assert_eq!(r.poll(), vec![("new.jsonl".to_string(), 0)]);
        assert_eq!(r.turns()[0].prompt, "a new session");

        // A new reader that starts at the stored offset sees only the rest.
        writeln!(f, "{}", &user("1970-01-01T00:17:10Z", "and the fix?")[30..]).unwrap();
        let mut r2 = Reader::new(dir.path().to_path_buf(), true);
        r2.seed(&offsets[0].0, offsets[0].1);
        r2.seed("new.jsonl", u64::MAX);
        r2.poll();
        let rest = r2.turns();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].prompt, "and the fix?");
    }

    #[test]
    fn backfill_reads_a_new_file_from_the_start() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("s.jsonl"),
            format!("{}\n{}\n", user("1970-01-01T00:00:10Z", "a"), user("1970-01-01T00:00:20Z", "b")),
        )
        .unwrap();
        let mut r = Reader::new(dir.path().to_path_buf(), true);
        r.poll();
        assert_eq!(r.turns().len(), 2);
    }
}
