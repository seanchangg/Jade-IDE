//! The edit journal: a per-session log of what the user did in the editor.
//!
//! The log is the training data for the next-edit model (`ml/README.md`):
//! a model that reads the last few edits and predicts the next one. The
//! journal records every text mutation with the removed text and the
//! inserted text, the selections around it, and the action that caused it
//! (typing, paste, cut, ghost accept, undo, ...). An edit that the Ask agent
//! made has the action `agent`: it is not an edit of the user. Copies and saves are
//! recorded too, so a copy-paste pattern is visible end to end.
//!
//! # Storage
//! One JSONL file per app session in `~/.config/jade/journal/`, named by the
//! session start time and the process id. Tests get the directory next to
//! their telemetry prefs file instead. Each line is one event with a short
//! key `k`:
//!
//! | `k`       | fields                                        | when |
//! |-----------|-----------------------------------------------|------|
//! | `session` | `v`, `unix_ms`, `pid`                         | first line |
//! | `file`    | `f` (id), `p` (path)                          | first event on a path |
//! | `snap`    | `f`, `v` (version), `text`                    | the buffer text before the first edit, and again after the text changed outside the journal (a reload from disk) |
//! | `e`       | `f`, `v`, `a` (action), `ops`, `b`, `s`, `dt` | every mutation |
//! | `copy`    | `f`, `r` (byte range)                         | ⌘C and ⌘X |
//! | `save`    | `f`, `h` (FNV-1a 64 of the text, hex)         | ⌘S |
//!
//! `t` is on every line after the first: milliseconds since app start. `ops`
//! is a list of `[start, old, new]` in forward order; each `start` is a byte
//! offset in the text that the earlier ops of the same entry produced. `b`
//! and `s` are the selections before and after as `[anchor, head]` pairs.
//!
//! # Data efficiency
//! A typing burst is one line, not one line per key. Consecutive single-key
//! inserts at the caret merge into one op, and `dt` keeps the gap between
//! keys in milliseconds, so no timing is lost. Backspace runs merge the same
//! way. Everything else (a paste, a replace, a multi-cursor edit) is its own
//! line. A snapshot is taken once per file per session, and again only when
//! the version sequence breaks, which means the text changed outside the
//! journal's view. Navigation is not logged on its own: the selection before
//! each edit and each copy already says where the caret went.
//!
//! `ml/journal_replay.py` replays a session from the snapshots and the ops
//! and checks the FNV hash at every save.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use jade_buffer::{Buffer, JournalEntry, JournalKind, Selection};

/// Journal format version, written on the `session` line.
pub const FORMAT_VERSION: u32 = 1;

/// A key more than this long after the previous one starts a new typing run.
pub const RUN_GAP_MS: u64 = 3000;

/// An insert longer than this is not a keystroke (a paste that lost its tag,
/// an auto-indented newline with a long indent) and never joins a run.
const MAX_KEY_BYTES: usize = 16;

/// What caused an edit. `Type` and `Delete` are inferred from the edit's
/// shape when the caller passes no tag; the rest are tagged at the call site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Type,
    Delete,
    Edit,
    Paste,
    Cut,
    Ghost,
    GhostWord,
    Complete,
    Replace,
    Sync,
    Format,
    /// The Ask agent wrote the file, and the buffer took the new text. The
    /// user did not make this edit.
    Agent,
    Undo,
    Redo,
}

impl Action {
    fn tag(self) -> &'static str {
        match self {
            Action::Type => "type",
            Action::Delete => "del",
            Action::Edit => "edit",
            Action::Paste => "paste",
            Action::Cut => "cut",
            Action::Ghost => "ghost",
            Action::GhostWord => "ghost_word",
            Action::Complete => "complete",
            Action::Replace => "replace",
            Action::Sync => "sync",
            Action::Format => "format",
            Action::Agent => "agent",
            Action::Undo => "undo",
            Action::Redo => "redo",
        }
    }

    /// The action an untagged entry implies.
    fn infer(entry: &JournalEntry) -> Action {
        match entry.kind {
            JournalKind::Undo => Action::Undo,
            JournalKind::Redo => Action::Redo,
            JournalKind::Edit => match entry.ops.as_slice() {
                [op] if op.old.is_empty() && op.new.len() <= MAX_KEY_BYTES => Action::Type,
                [op] if op.new.is_empty() && op.old.len() <= MAX_KEY_BYTES => Action::Delete,
                _ => Action::Edit,
            },
        }
    }
}

/// Per-file bookkeeping.
struct FileState {
    id: u32,
    /// The buffer version after the last journaled mutation. `None` before
    /// the first one.
    last_version: Option<u64>,
}

/// A typing or backspace run that has not been written yet.
struct TypedRun {
    file: u32,
    action: Action,
    /// Time of the first key.
    t0: u64,
    /// Time of the last key.
    t_last: u64,
    /// Buffer version after the last key.
    version: u64,
    start: usize,
    old: String,
    new: String,
    before: Vec<Selection>,
    after: Vec<Selection>,
    /// Gap in milliseconds between each key and the one before it.
    dt: Vec<u64>,
}

/// The session journal. Construct one per app; drop flushes it.
pub struct EditJournal {
    /// `None` disables the journal.
    dir: Option<PathBuf>,
    /// The output file, opened on the first event so a session with no
    /// edits leaves no file behind.
    out: Option<BufWriter<File>>,
    files: HashMap<PathBuf, FileState>,
    next_file_id: u32,
    pending: Option<TypedRun>,
    /// Set when a write failed; the journal then stays silent for the session.
    failed: bool,
}

impl EditJournal {
    /// A journal that writes to `dir`, or a disabled one when `dir` is `None`.
    pub fn new(dir: Option<PathBuf>) -> Self {
        EditJournal {
            dir,
            out: None,
            files: HashMap::new(),
            next_file_id: 0,
            pending: None,
            failed: false,
        }
    }

    /// A journal that never writes.
    pub fn disabled() -> Self {
        Self::new(None)
    }

    /// The default directory: `~/.config/jade/journal/`, or the
    /// `JADE_EDIT_JOURNAL_DIR` override.
    pub fn default_dir() -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("JADE_EDIT_JOURNAL_DIR") {
            return Some(PathBuf::from(dir));
        }
        let home = std::env::var_os("HOME")?;
        Some(PathBuf::from(home).join(".config/jade/journal"))
    }

    /// Whether the journal writes anything.
    pub fn is_enabled(&self) -> bool {
        self.dir.is_some() && !self.failed
    }

    /// The directory the journal writes to, when enabled.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Drain `buffer`'s undrained mutations into the journal. `action` tags
    /// every drained entry; `None` infers a tag from each entry's shape.
    /// Call after every mutation of the buffer behind `path`.
    pub fn record(&mut self, now: u64, path: &Path, buffer: &mut Buffer, action: Option<Action>) {
        if !self.is_enabled() {
            buffer.take_journal();
            return;
        }
        let entries = buffer.take_journal();
        if entries.is_empty() {
            return;
        }
        let file = self.file_id(now, path);
        // A snapshot is due before the first journaled edit of a file, and
        // whenever the version sequence breaks: the text changed without
        // passing through the journal (a reload from disk), so the ops alone
        // no longer reproduce it.
        let expected = self.files[path].last_version.map(|v| v + 1);
        if expected != Some(entries[0].version) {
            let text = pre_edit_text(&buffer.to_string(), &entries);
            self.flush_pending();
            self.write(&serde_json::json!({
                "k": "snap", "t": now, "f": file,
                "v": entries[0].version.saturating_sub(1), "text": text,
            }));
        }
        for entry in &entries {
            let act = action.unwrap_or_else(|| Action::infer(entry));
            if self.extend_run(now, file, entry, act) {
                continue;
            }
            self.flush_pending();
            if matches!(act, Action::Type | Action::Delete) && entry.ops.len() == 1 {
                let op = &entry.ops[0];
                self.pending = Some(TypedRun {
                    file,
                    action: act,
                    t0: now,
                    t_last: now,
                    version: entry.version,
                    start: op.start,
                    old: op.old.clone(),
                    new: op.new.clone(),
                    before: entry.before.clone(),
                    after: entry.after.clone(),
                    dt: Vec::new(),
                });
            } else {
                self.write_edit(now, file, entry, act);
            }
        }
        if let Some(state) = self.files.get_mut(path) {
            state.last_version = entries.last().map(|e| e.version);
        }
    }

    /// Record a copy of `range` from the buffer behind `path`.
    pub fn copy(&mut self, now: u64, path: &Path, range: Range<usize>) {
        if !self.is_enabled() {
            return;
        }
        let file = self.file_id(now, path);
        self.flush_pending();
        self.write(&serde_json::json!({
            "k": "copy", "t": now, "f": file, "r": [range.start, range.end],
        }));
    }

    /// Record a save of `path` with `text` on disk. The hash lets a replay
    /// check that the snapshots and the ops reproduce the saved text.
    pub fn save(&mut self, now: u64, path: &Path, text: &str) {
        if !self.is_enabled() {
            return;
        }
        let file = self.file_id(now, path);
        self.flush_pending();
        self.write(&serde_json::json!({
            "k": "save", "t": now, "f": file, "h": format!("{:016x}", fnv1a64(text.as_bytes())),
        }));
    }

    /// Write a typing run that has gone quiet. Call from a periodic tick so a
    /// run does not sit in memory across a long pause.
    pub fn idle(&mut self, now: u64) {
        let quiet = self
            .pending
            .as_ref()
            .is_some_and(|run| now.saturating_sub(run.t_last) > RUN_GAP_MS);
        if quiet {
            self.flush_pending();
        }
    }

    /// Write everything pending to disk.
    pub fn flush(&mut self) {
        self.flush_pending();
        if let Some(out) = self.out.as_mut() {
            let _ = out.flush();
        }
    }

    // ---- internals ------------------------------------------------------

    /// The id of `path`, registering it with a `file` line on first sight.
    fn file_id(&mut self, now: u64, path: &Path) -> u32 {
        if let Some(state) = self.files.get(path) {
            return state.id;
        }
        let id = self.next_file_id;
        self.next_file_id += 1;
        self.files.insert(
            path.to_path_buf(),
            FileState {
                id,
                last_version: None,
            },
        );
        self.flush_pending();
        self.write(&serde_json::json!({
            "k": "file", "t": now, "f": id, "p": path.to_string_lossy(),
        }));
        id
    }

    /// Try to append `entry` to the pending run. True when it joined.
    fn extend_run(&mut self, now: u64, file: u32, entry: &JournalEntry, act: Action) -> bool {
        let Some(run) = self.pending.as_mut() else {
            return false;
        };
        if run.file != file
            || run.action != act
            || entry.kind != JournalKind::Edit
            || entry.ops.len() != 1
            || entry.version != run.version + 1
            || now.saturating_sub(run.t_last) > RUN_GAP_MS
        {
            return false;
        }
        let op = &entry.ops[0];
        match act {
            // Typing continues at the end of what was typed.
            Action::Type if op.start == run.start + run.new.len() => {
                run.new.push_str(&op.new);
            }
            // Backspace takes the text before the run's start.
            Action::Delete if op.start + op.old.len() == run.start => {
                run.start = op.start;
                run.old.insert_str(0, &op.old);
            }
            // Forward delete takes the text at the run's start.
            Action::Delete if op.start == run.start => {
                run.old.push_str(&op.old);
            }
            _ => return false,
        }
        run.dt.push(now.saturating_sub(run.t_last));
        run.t_last = now;
        run.version = entry.version;
        run.after = entry.after.clone();
        true
    }

    fn flush_pending(&mut self) {
        let Some(run) = self.pending.take() else {
            return;
        };
        let mut line = serde_json::json!({
            "k": "e", "t": run.t0, "f": run.file, "v": run.version, "a": run.action.tag(),
            "ops": [[run.start, run.old, run.new]],
            "b": sel_pairs(&run.before), "s": sel_pairs(&run.after),
        });
        if !run.dt.is_empty() {
            line["dt"] = serde_json::json!(run.dt);
        }
        self.write(&line);
    }

    fn write_edit(&mut self, now: u64, file: u32, entry: &JournalEntry, act: Action) {
        let ops: Vec<serde_json::Value> = entry
            .ops
            .iter()
            .map(|op| serde_json::json!([op.start, op.old, op.new]))
            .collect();
        self.write(&serde_json::json!({
            "k": "e", "t": now, "f": file, "v": entry.version, "a": act.tag(),
            "ops": ops, "b": sel_pairs(&entry.before), "s": sel_pairs(&entry.after),
        }));
    }

    /// Append one line. Opens the session file on the first call. A failure
    /// turns the journal off for the rest of the session.
    fn write(&mut self, line: &serde_json::Value) {
        if self.failed {
            return;
        }
        if self.out.is_none() && !self.open() {
            return;
        }
        let Some(out) = self.out.as_mut() else {
            return;
        };
        let ok = serde_json::to_writer(&mut *out, line).is_ok()
            && out.write_all(b"\n").is_ok()
            && out.flush().is_ok();
        if !ok {
            self.failed = true;
        }
    }

    fn open(&mut self) -> bool {
        let Some(dir) = self.dir.clone() else {
            return false;
        };
        let unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let name = format!("{}-{}.jsonl", unix_ms, std::process::id());
        let opened = std::fs::create_dir_all(&dir).and_then(|_| {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(name))
        });
        match opened {
            Ok(f) => {
                self.out = Some(BufWriter::new(f));
                self.write(&serde_json::json!({
                    "k": "session", "v": FORMAT_VERSION, "unix_ms": unix_ms,
                    "pid": std::process::id(),
                }));
                true
            }
            Err(_) => {
                self.failed = true;
                false
            }
        }
    }
}

impl Drop for EditJournal {
    fn drop(&mut self) {
        self.flush();
    }
}

fn sel_pairs(sels: &[Selection]) -> Vec<[usize; 2]> {
    sels.iter().map(|s| [s.anchor, s.head]).collect()
}

/// The text before `entries` were applied to `post`: revert every op in
/// reverse order. Each op's inserted text sits at `[start, start + new.len())`
/// in the state its later ops built on, which is the same undo invariant the
/// buffer uses.
fn pre_edit_text(post: &str, entries: &[JournalEntry]) -> String {
    let mut text = post.to_string();
    for entry in entries.iter().rev() {
        for op in entry.ops.iter().rev() {
            let end = op.start + op.new.len();
            if end <= text.len() && text.is_char_boundary(op.start) && text.is_char_boundary(end) {
                text.replace_range(op.start..end, &op.old);
            }
        }
    }
    text
}

/// FNV-1a, 64-bit. Small, dependency-free, and easy to match in Python.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jade-journal-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn lines(dir: &Path) -> Vec<serde_json::Value> {
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
        assert_eq!(files.len(), 1, "one session file");
        let text = std::fs::read_to_string(files.remove(0).path()).unwrap();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Apply a journal's `snap` and `e` lines for one file and return the text.
    fn replay(lines: &[serde_json::Value], file: u64) -> String {
        let mut text = String::new();
        for l in lines {
            if l["f"].as_u64() != Some(file) {
                continue;
            }
            match l["k"].as_str().unwrap() {
                "snap" => text = l["text"].as_str().unwrap().to_string(),
                "e" => {
                    for op in l["ops"].as_array().unwrap() {
                        let start = op[0].as_u64().unwrap() as usize;
                        let old = op[1].as_str().unwrap();
                        let new = op[2].as_str().unwrap();
                        assert_eq!(&text[start..start + old.len()], old, "old text matches");
                        text.replace_range(start..start + old.len(), new);
                    }
                }
                _ => {}
            }
        }
        text
    }

    #[test]
    fn typing_merges_into_one_line_and_replays() {
        let dir = temp_dir("typing");
        let path = PathBuf::from("/x/a.cpp");
        let mut buf = Buffer::from_text("int x;\n");
        let mut j = EditJournal::new(Some(dir.clone()));
        buf.set_caret(6);
        let mut t = 1000;
        for ch in " // hi".chars() {
            buf.type_char(ch);
            j.record(t, &path, &mut buf, None);
            t += 100;
        }
        // Two backspaces, then a paste.
        buf.delete_backward();
        j.record(t, &path, &mut buf, None);
        buf.delete_backward();
        j.record(t + 50, &path, &mut buf, None);
        buf.insert_text("there");
        j.record(t + 100, &path, &mut buf, Some(Action::Paste));
        let final_text = buf.to_string();
        j.save(t + 200, &path, &final_text);
        drop(j);

        let ls = lines(&dir);
        let kinds: Vec<&str> = ls.iter().map(|l| l["k"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            ["session", "file", "snap", "e", "e", "e", "save"],
            "one typing run, one delete run, one paste: {kinds:?}"
        );
        assert_eq!(ls[2]["text"], "int x;\n");
        assert_eq!(ls[3]["a"], "type");
        assert_eq!(ls[3]["ops"], serde_json::json!([[6, "", " // hi"]]));
        assert_eq!(ls[3]["dt"], serde_json::json!([100, 100, 100, 100, 100]));
        assert_eq!(ls[4]["a"], "del");
        assert_eq!(ls[4]["ops"], serde_json::json!([[10, "hi", ""]]));
        assert_eq!(ls[5]["a"], "paste");
        assert!(ls[5].get("dt").is_none());
        assert_eq!(ls[6]["h"], format!("{:016x}", fnv1a64(final_text.as_bytes())));
        assert_eq!(replay(&ls, 0), final_text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_is_recorded_as_the_inverse_and_replays() {
        let dir = temp_dir("undo");
        let path = PathBuf::from("/x/b.cpp");
        let mut buf = Buffer::from_text("abc");
        let mut j = EditJournal::new(Some(dir.clone()));
        buf.set_caret(3);
        buf.insert_text("XYZ");
        j.record(10, &path, &mut buf, Some(Action::Paste));
        assert!(buf.undo());
        j.record(20, &path, &mut buf, Some(Action::Undo));
        assert!(buf.redo());
        j.record(30, &path, &mut buf, Some(Action::Redo));
        let final_text = buf.to_string();
        drop(j);

        let ls = lines(&dir);
        let acts: Vec<&str> = ls
            .iter()
            .filter(|l| l["k"] == "e")
            .map(|l| l["a"].as_str().unwrap())
            .collect();
        assert_eq!(acts, ["paste", "undo", "redo"]);
        assert_eq!(ls[4]["ops"], serde_json::json!([[3, "XYZ", ""]]));
        assert_eq!(replay(&ls, 0), final_text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_break_takes_a_fresh_snapshot() {
        let dir = temp_dir("snap");
        let path = PathBuf::from("/x/c.cpp");
        let mut j = EditJournal::new(Some(dir.clone()));
        let mut buf = Buffer::from_text("one\n");
        buf.set_caret(4);
        buf.type_char('a');
        j.record(1, &path, &mut buf, None);
        // The tab reloads from disk: a fresh buffer with a fresh version.
        let mut buf = Buffer::from_text("two\n");
        buf.set_caret(4);
        buf.type_char('b');
        j.record(2, &path, &mut buf, None);
        let final_text = buf.to_string();
        drop(j);

        let ls = lines(&dir);
        let snaps: Vec<&str> = ls
            .iter()
            .filter(|l| l["k"] == "snap")
            .map(|l| l["text"].as_str().unwrap())
            .collect();
        assert_eq!(snaps, ["one\n", "two\n"]);
        assert_eq!(replay(&ls, 0), final_text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_long_pause_splits_runs_and_idle_flushes() {
        let dir = temp_dir("pause");
        let path = PathBuf::from("/x/d.cpp");
        let mut buf = Buffer::from_text("");
        let mut j = EditJournal::new(Some(dir.clone()));
        buf.type_char('a');
        j.record(0, &path, &mut buf, None);
        buf.type_char('b');
        j.record(RUN_GAP_MS + 1, &path, &mut buf, None);
        j.idle(RUN_GAP_MS + 2);
        assert!(j.pending.is_some(), "a fresh run waits");
        j.idle(2 * RUN_GAP_MS + 3);
        assert!(j.pending.is_none(), "a quiet run is written");
        drop(j);
        let ls = lines(&dir);
        let edits: Vec<_> = ls.iter().filter(|l| l["k"] == "e").collect();
        assert_eq!(edits.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_journal_drains_and_writes_nothing() {
        let dir = temp_dir("off");
        let path = PathBuf::from("/x/e.cpp");
        let mut buf = Buffer::from_text("");
        let mut j = EditJournal::disabled();
        buf.type_char('a');
        j.record(0, &path, &mut buf, None);
        assert!(buf.journal_is_empty(), "entries are consumed either way");
        j.copy(1, &path, 0..1);
        j.save(2, &path, "a");
        drop(j);
        assert!(!dir.exists());
    }

    #[test]
    fn multi_cursor_edit_is_one_line_with_ordered_ops() {
        let dir = temp_dir("multi");
        let path = PathBuf::from("/x/f.cpp");
        let mut buf = Buffer::from_text("a a a");
        let mut j = EditJournal::new(Some(dir.clone()));
        buf.batch_edit(vec![(0..1, "bb".into()), (2..3, "bb".into()), (4..5, "bb".into())]);
        j.record(5, &path, &mut buf, Some(Action::Replace));
        let final_text = buf.to_string();
        drop(j);
        let ls = lines(&dir);
        assert_eq!(ls[3]["a"], "replace");
        assert_eq!(ls[3]["ops"].as_array().unwrap().len(), 3);
        assert_eq!(replay(&ls, 0), final_text);
        assert_eq!(final_text, "bb bb bb");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fnv_matches_reference_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf29ce484222325);
        assert_eq!(fnv1a64(b"a"), 0xaf63dc4c8601ec8c);
    }
}
