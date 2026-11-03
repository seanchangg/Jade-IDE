//! Command detection over the TERMINAL grid, for click-to-run.
//!
//! Claude Code prints a fenced code block with no background and no special
//! attributes: `  cargo build --release` looks exactly like a prose line
//! (measured with the `dump_tui` probe against Claude Code 2.1.283). So the
//! detector reads the text, not the styling. A row is a command when its first
//! word is a program the shell can run and the rest of the line does not read
//! as English. A single click runs a command at once; a command that can
//! destroy or publish something ([`is_sensitive`]) needs a double click. That
//! second click is the safety net for the rare prose line that passes.
//!
//! Everything here is pure: rows in, [`CommandHit`]s out. The panel maps the
//! logical rows to display rows itself, so a hit stays anchored to its text
//! while the grid scrolls, resizes, or redraws.

use std::collections::HashSet;

use jade_term::{Cell, Color};

/// One runnable command found in the grid. `first_row..=last_row` are logical
/// rows of the `scrollback ++ viewport` buffer (0 = oldest scrollback line); a
/// command spans more than one row when the terminal wrapped it or the line
/// ended in a backslash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandHit {
    pub first_row: usize,
    pub last_row: usize,
    /// The command text, joined and trimmed, without any prompt prefix.
    pub text: String,
    /// The column just past the last visible character on `last_row`; a click
    /// to the right of it is a plain terminal click, not a run.
    pub end_col: usize,
    /// The command can destroy or publish something (see [`is_sensitive`]);
    /// the panel asks for a double click instead of a single one.
    pub sensitive: bool,
}

impl CommandHit {
    pub fn covers(&self, row: usize) -> bool {
        row >= self.first_row && row <= self.last_row
    }
}

/// The programs the detector accepts as a command head: every executable on
/// `$PATH` plus the shell builtins. Built once (a `$PATH` scan is a few
/// thousand `readdir` entries) and shared by the panel.
pub struct KnownCommands {
    names: HashSet<String>,
}

/// Shell words the `$PATH` scan cannot see.
const BUILTINS: &[&str] = &[
    "cd", "export", "source", "alias", "unalias", "unset", "set", "echo", "exec", "eval", "pushd",
    "popd", "printf", "read", "exit", "type", "hash", "jobs", "fg", "bg", "wait", "ulimit",
    "umask", "true", "false", "time", "command", "builtin", "let", "local", "return", "shift",
    "trap", "kill", "test", "history", "bindkey", "setopt", "unsetopt", "rehash", "sudo", "env",
    "nohup", "xargs", "nice", "watch",
];

impl KnownCommands {
    /// Scan `$PATH` for executables. Directories that do not exist are skipped.
    pub fn from_env() -> Self {
        let mut names: HashSet<String> = BUILTINS.iter().map(|s| s.to_string()).collect();
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        names.insert(name.to_string());
                    }
                }
            }
        }
        Self { names }
    }

    /// A fixed set, for tests and for a deterministic detector.
    pub fn from_names(list: &[&str]) -> Self {
        let mut names: HashSet<String> = BUILTINS.iter().map(|s| s.to_string()).collect();
        names.extend(list.iter().map(|s| s.to_string()));
        Self { names }
    }

    /// Is `word` something the shell can run as the head of a command?
    pub fn is_known(&self, word: &str) -> bool {
        if word.is_empty() {
            return false;
        }
        // A path to a program: `./run.sh`, `../tool`, `/usr/bin/x`, `~/bin/x`.
        if word.starts_with("./")
            || word.starts_with("../")
            || word.starts_with('/')
            || word.starts_with("~/")
        {
            return true;
        }
        self.names.contains(word)
    }
}

/// Command heads that are also ordinary English words. A line that starts with
/// one of these needs a second signal (a flag, a path, an operator, or a very
/// short line) before it counts, so a wrapped prose line such as
/// `make sure the build passes` does not light up.
const AMBIGUOUS_HEADS: &[&str] = &[
    "make", "find", "test", "time", "open", "go", "swift", "file", "look", "say", "cat", "cut",
    "sort", "head", "tail", "less", "more", "man", "which", "date", "top", "kill", "join", "split",
    "paste", "expand", "fold", "install", "touch", "strip", "link", "write", "screen", "expect",
    "true", "false", "yes", "env", "id", "script", "watch", "wait", "read", "set", "clear", "exit",
    "type", "hash", "jobs", "times", "history", "dir", "mount", "seq", "factor", "fmt", "host",
    "users", "who", "tee", "comm", "diff", "patch", "nice", "sleep", "reset", "view", "wall",
    "what", "where", "zip", "column", "strings", "stat", "last", "leave", "lock", "mail", "pass",
    "size", "style", "sum", "talk", "tag", "trace", "units", "up", "return", "local", "let",
    "shift", "trap", "echo", "print", "printf", "command", "rev", "base", "at", "as", "ar", "cal",
    "bc", "dc", "run", "build", "check", "format", "serve", "start", "stop", "deploy", "login",
    "logout", "exec", "eval", "source", "export", "alias", "just", "task",
];

/// Words that do not occur bare in a shell command line but do in English.
/// Any one of them outside quotes marks the line as prose.
const PROSE_WORDS: &[&str] = &[
    "the", "a", "an", "and", "is", "are", "to", "of", "that", "this", "with", "you", "your",
    "will", "should", "from", "be", "but", "it", "its", "into", "than", "when", "we", "our", "can",
    "need", "needs", "have", "has", "was", "were", "also", "because", "so", "before", "after",
    "now", "these", "those", "there", "here", "any", "some", "each", "would", "could", "then",
    "them", "they", "their", "not", "only", "just", "still", "once", "first", "next", "same",
    "which", "while", "where", "what", "how", "why", "may", "might", "must", "does", "did", "done",
    "been", "being", "use", "using", "used", "want", "sure", "fails", "failed", "works", "worked",
    "runs", "ran", "again", "instead", "too", "very", "one", "two", "three",
];

/// Heads whose second signal is strong enough on their own: the line has a
/// flag (`-x`, `--xx`), a path or file (`src/`, `a.rs`, `.`), a shell operator,
/// a quoted string, an assignment, or a redirect.
fn strong_signal(tokens: &[Token]) -> bool {
    tokens.iter().skip(1).any(|t| {
        t.quoted
            || t.text.starts_with('-')
            || t.text.contains('/')
            || t.text == "."
            || t.text.contains('=')
            || matches!(
                t.text.as_str(),
                "|" | "||" | "&&" | ";" | ">" | ">>" | "<" | "2>" | "2>&1"
            )
            || (t.text.contains('.') && !t.text.ends_with('.'))
    })
}

/// A whitespace-separated word. `quoted` when it came from `'…'` or `"…"`, so
/// the prose filter leaves it alone (`git commit -m "fix the thing"`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    text: String,
    quoted: bool,
}

/// Split a line into tokens. Quotes group words; a quoted token keeps its
/// inner text. Unbalanced quotes run to the end of the line.
fn tokenize(line: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut quote: Option<char> = None;
    for ch in line.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
            }
            Some(_) => cur.push(ch),
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    quoted = true;
                }
                c if c.is_whitespace() => {
                    if !cur.is_empty() || quoted {
                        out.push(Token {
                            text: std::mem::take(&mut cur),
                            quoted,
                        });
                        quoted = false;
                    }
                }
                c => cur.push(c),
            },
        }
    }
    if !cur.is_empty() || quoted {
        out.push(Token { text: cur, quoted });
    }
    out
}

/// Prompt and bullet prefixes a command line can carry in Claude's output or
/// in a shell transcript. Stripped before the head is read.
const PREFIXES: &[&str] = &["$ ", "❯ ", "> ", "% ", "⏺ ", "- ", "• ", "* "];

/// The command on a text line, or `None` when the line reads as prose or does
/// not start with a runnable program. `known` decides whether a head word is a
/// program.
pub fn command_of(line: &str, known: &KnownCommands) -> Option<String> {
    let mut s = line.trim();
    for p in PREFIXES {
        if let Some(rest) = s.strip_prefix(p) {
            s = rest.trim_start();
            break;
        }
    }
    if s.is_empty() {
        return None;
    }
    // A sentence ends in punctuation after a word; a command does not
    // (`git add .` ends in a bare dot, which is fine).
    if let Some(last) = s.split_whitespace().last() {
        let body = last.trim_end_matches(['.', ',', ':', ';', '!', '?']);
        if body.len() != last.len()
            && body.len() >= 2
            && body.chars().all(|c| c.is_ascii_alphabetic())
        {
            return None;
        }
    }
    let tokens = tokenize(s);
    if tokens.is_empty() {
        return None;
    }

    // Split on shell operators into segments; every segment head must run.
    let mut segments: Vec<&[Token]> = Vec::new();
    let mut start = 0;
    for (i, t) in tokens.iter().enumerate() {
        if !t.quoted && matches!(t.text.as_str(), "|" | "||" | "&&" | ";") {
            segments.push(&tokens[start..i]);
            start = i + 1;
        }
    }
    segments.push(&tokens[start..]);

    for seg in &segments {
        // Leading `VAR=value` assignments are allowed before the head.
        let mut head_idx = 0;
        while head_idx < seg.len() && is_assignment(&seg[head_idx]) {
            head_idx += 1;
        }
        let head = seg.get(head_idx)?;
        if head.quoted {
            return None;
        }
        let first = head.text.chars().next()?;
        if !(first.is_ascii_lowercase()
            || first.is_ascii_digit()
            || matches!(first, '.' | '/' | '~' | '_'))
        {
            return None;
        }
        if !known.is_known(&head.text) {
            return None;
        }
        if seg
            .iter()
            .skip(head_idx + 1)
            .any(|t| !t.quoted && PROSE_WORDS.contains(&t.text.as_str()))
        {
            return None;
        }
        if AMBIGUOUS_HEADS.contains(&head.text.as_str())
            && seg.len() - head_idx > 2
            && !strong_signal(&seg[head_idx..])
        {
            return None;
        }
    }
    Some(s.to_string())
}

fn is_assignment(t: &Token) -> bool {
    if t.quoted {
        return false;
    }
    let Some((name, _)) = t.text.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && name.chars().next().is_some_and(|c| !c.is_ascii_digit())
}

/// The text of a grid row with the trailing pad cells removed.
pub fn row_text(row: &[Cell]) -> String {
    let s: String = row.iter().map(|c| c.ch).collect();
    s.trim_end().to_string()
}

/// The terminal wrapped this row into the next one (see `CellFlags::wrap`).
pub fn row_wraps(row: &[Cell]) -> bool {
    row.last().is_some_and(|c| c.flags.wrap)
}

/// The first visible character's background is not the default. Claude Code's
/// input box paints a grey background, and its code blocks do not, so this
/// keeps the typed prompt line from becoming a run target.
fn row_has_box_bg(row: &[Cell]) -> bool {
    row.iter()
        .find(|c| !c.ch.is_whitespace())
        .is_some_and(|c| c.bg != Color::Default)
}

/// Scan logical rows `first..first+rows.len()` of a grid and return every
/// command in them. `rows[i]` is logical row `first + i`.
///
/// Row joins, in order:
/// 1. a row with the wrap flag continues on the next row (a hard wrap);
/// 2. a line that ends in `\` continues on the next line (a soft break).
pub fn detect(rows: &[&[Cell]], first: usize, known: &KnownCommands) -> Vec<CommandHit> {
    let mut hits = Vec::new();
    let mut i = 0;
    while i < rows.len() {
        let start = i;
        if row_has_box_bg(rows[i]) {
            i += 1;
            continue;
        }
        // Hard wraps: join the physical rows back into one line.
        let mut text = row_text(rows[i]);
        while row_wraps(rows[i]) && i + 1 < rows.len() {
            i += 1;
            let raw: String = rows[i].iter().map(|c| c.ch).collect();
            text.push_str(raw.trim_end());
        }
        // Soft breaks: a trailing backslash pulls in the next line.
        while text.trim_end().ends_with('\\') && i + 1 < rows.len() {
            let head = text
                .trim_end()
                .trim_end_matches('\\')
                .trim_end()
                .to_string();
            i += 1;
            let mut next = row_text(rows[i]);
            while row_wraps(rows[i]) && i + 1 < rows.len() {
                i += 1;
                let raw: String = rows[i].iter().map(|c| c.ch).collect();
                next.push_str(raw.trim_end());
            }
            text = format!("{head} {}", next.trim());
        }
        if let Some(cmd) = command_of(&text, known) {
            let end_col = rows[i]
                .iter()
                .rposition(|c| !c.ch.is_whitespace())
                .map_or(0, |c| c + 1);
            let sensitive = is_sensitive(&cmd);
            hits.push(CommandHit {
                first_row: first + start,
                last_row: first + i,
                text: cmd,
                end_col,
                sensitive,
            });
        }
        i += 1;
    }
    hits
}

/// The commands inside the display window `top..top+count` of a snapshot,
/// with a few rows of context on each side so a command that wraps into the
/// window from above is still whole. Only hits that touch the window return.
pub fn detect_window(
    snap: &jade_term::GridSnapshot,
    top: usize,
    count: usize,
    known: &KnownCommands,
) -> Vec<CommandHit> {
    const CONTEXT: usize = 3;
    let n = snap.scrollback.len();
    let total = n + snap.cells.len();
    let first = top.saturating_sub(CONTEXT);
    let last = (top + count + CONTEXT).min(total);
    if first >= last {
        return Vec::new();
    }
    let rows: Vec<&[Cell]> = (first..last)
        .map(|idx| {
            if idx < n {
                snap.scrollback[idx].as_slice()
            } else {
                snap.cells[idx - n].as_slice()
            }
        })
        .collect();
    let window_end = top + count;
    detect(&rows, first, known)
        .into_iter()
        .filter(|h| h.last_row >= top && h.first_row < window_end)
        .collect()
}

/// Program heads that remove, overwrite, or publish something, or run with
/// raised rights. A command that starts one of its segments with one of these
/// needs a double click.
const SENSITIVE_HEADS: &[&str] = &[
    "rm",
    "rmdir",
    "unlink",
    "shred",
    "truncate",
    "dd",
    "mkfs",
    "diskutil",
    "fdisk",
    "parted",
    "mv",
    "chmod",
    "chown",
    "chgrp",
    "kill",
    "killall",
    "pkill",
    "sudo",
    "su",
    "doas",
    "shutdown",
    "reboot",
    "halt",
    "launchctl",
    "crontab",
    "umount",
    "unmount",
    "format",
    "dropdb",
    "tccutil",
    "csrutil",
    "nvram",
    "pmset",
    "defaults",
];

/// Subcommands of common tools that rewrite history, drop data, or publish.
const SENSITIVE_SUBCOMMANDS: &[(&str, &[&str])] = &[
    (
        "git",
        &[
            "push",
            "reset",
            "clean",
            "rebase",
            "checkout",
            "restore",
            "filter-branch",
            "gc",
            "prune",
            "stash",
        ],
    ),
    (
        "docker",
        &["rm", "rmi", "prune", "system", "volume", "kill"],
    ),
    ("kubectl", &["delete", "apply", "drain", "scale"]),
    ("terraform", &["destroy", "apply"]),
    ("npm", &["publish", "unpublish", "uninstall"]),
    ("cargo", &["publish", "clean", "yank"]),
    ("pip", &["uninstall"]),
    ("pip3", &["uninstall"]),
    ("brew", &["uninstall", "remove", "cleanup"]),
    ("gh", &["repo", "release"]),
    ("aws", &["s3", "ec2", "iam"]),
    ("gcloud", &["compute", "sql", "projects"]),
];

/// Does `text` look like a command that removes, overwrites, publishes, or
/// escalates? Checked per shell segment (`a && b | c`): a sensitive head, a
/// sensitive subcommand, a `>` redirect outside quotes, or a pipe into a
/// shell (`curl … | sh`). The `git branch -d` / `-D` forms count as well.
pub fn is_sensitive(text: &str) -> bool {
    let tokens = tokenize(text);
    let mut seg_start = 0;
    let mut segments: Vec<&[Token]> = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if !t.quoted && matches!(t.text.as_str(), "|" | "||" | "&&" | ";") {
            segments.push(&tokens[seg_start..i]);
            seg_start = i + 1;
        }
    }
    segments.push(&tokens[seg_start..]);
    let mut prev_was_pipe = false;
    let mut idx = 0;
    for seg in segments {
        // The operator before this segment: a pipe into a shell runs whatever
        // came down the pipe.
        if idx > 0 {
            let op = &tokens[idx - 1];
            prev_was_pipe = !op.quoted && op.text == "|";
        }
        idx += seg.len() + 1;
        let mut head_idx = 0;
        while head_idx < seg.len() && is_assignment(&seg[head_idx]) {
            head_idx += 1;
        }
        let Some(head) = seg.get(head_idx) else {
            continue;
        };
        let name = head.text.rsplit('/').next().unwrap_or(&head.text);
        if SENSITIVE_HEADS.contains(&name) {
            return true;
        }
        if prev_was_pipe
            && matches!(
                name,
                "sh" | "bash" | "zsh" | "fish" | "python" | "python3" | "perl" | "ruby" | "node"
            )
        {
            return true;
        }
        if let Some(sub) = seg.get(head_idx + 1) {
            if let Some((_, subs)) = SENSITIVE_SUBCOMMANDS.iter().find(|(h, _)| *h == name) {
                if !sub.quoted && subs.contains(&sub.text.as_str()) {
                    return true;
                }
            }
            if name == "git"
                && sub.text == "branch"
                && seg
                    .iter()
                    .any(|t| !t.quoted && matches!(t.text.as_str(), "-d" | "-D" | "--delete"))
            {
                return true;
            }
        }
        // A `>` redirect overwrites a file; `>>` appends, and `2>&1` only
        // joins streams.
        if seg.iter().any(|t| {
            !t.quoted
                && (t.text == ">"
                    || (t.text.starts_with('>') && !t.text.starts_with(">>"))
                    || (t.text.contains('>')
                        && !t.text.contains(">>")
                        && !t.text.contains("&")
                        && !t.text.starts_with('-')))
        }) {
            return true;
        }
    }
    false
}

/// The hit whose rows include `row`.
pub fn hit_at(hits: &[CommandHit], row: usize) -> Option<&CommandHit> {
    hits.iter().find(|h| h.covers(row))
}

/// Does the visible grid look like a Claude Code session? Its reply bullet
/// (`⏺`) and the mode hint under the input box are unique to it. The run sheet
/// uses this to default to the `!` prefix, which makes Claude Code run the
/// command itself and keep the output in the conversation.
pub fn looks_like_claude_code(snap: &jade_term::GridSnapshot) -> bool {
    snap.cells
        .iter()
        .chain(snap.scrollback.iter().rev().take(40))
        .any(|row| {
            let s = row_text(row);
            s.starts_with('⏺') || s.contains("shift+tab to cycle") || s.contains("? for shortcuts")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jade_term::CellFlags;

    fn known() -> KnownCommands {
        KnownCommands::from_names(&[
            "cargo", "git", "ls", "npm", "make", "go", "grep", "find", "open",
        ])
    }

    fn cmd(line: &str) -> Option<String> {
        command_of(line, &known())
    }

    #[test]
    fn plain_commands_pass() {
        assert_eq!(
            cmd("  cargo build --release"),
            Some("cargo build --release".into())
        );
        assert_eq!(cmd("git status"), Some("git status".into()));
        assert_eq!(cmd("  ls -la probe"), Some("ls -la probe".into()));
        assert_eq!(cmd("git add ."), Some("git add .".into()));
        assert_eq!(cmd("$ npm install"), Some("npm install".into()));
        assert_eq!(
            cmd("❯ cargo test -p jade"),
            Some("cargo test -p jade".into())
        );
        assert_eq!(
            cmd("./target/debug/jade --project ."),
            Some("./target/debug/jade --project .".into())
        );
        assert_eq!(
            cmd("RUST_LOG=debug cargo run"),
            Some("RUST_LOG=debug cargo run".into())
        );
        assert_eq!(
            cmd("cd rust && cargo build"),
            Some("cd rust && cargo build".into())
        );
        assert_eq!(cmd("git log | grep fix"), Some("git log | grep fix".into()));
        assert_eq!(
            cmd(r#"git commit -m "fix the thing""#),
            Some(r#"git commit -m "fix the thing""#.into())
        );
    }

    #[test]
    fn prose_is_rejected() {
        assert_eq!(cmd("Run the release build first."), None);
        assert_eq!(
            cmd("  After that, run cargo test to confirm the changes."),
            None
        );
        assert_eq!(cmd("cargo build fails because the linker is missing"), None);
        assert_eq!(cmd("make sure the build passes before"), None);
        assert_eq!(cmd("go to the next step"), None);
        assert_eq!(cmd("find a way to"), None);
        assert_eq!(cmd("git status shows the change."), None);
        assert_eq!(cmd("⏺ Bash(cargo build --release)"), None);
        assert_eq!(cmd("  ⎿  Finished release in 3s"), None);
        assert_eq!(cmd("(base) sean@mac jade-ide % cargo build"), None);
        assert_eq!(cmd(""), None);
        assert_eq!(cmd("   "), None);
        assert_eq!(cmd("not-a-program --flag"), None);
        assert_eq!(cmd("cargo build and cargo test"), None);
    }

    #[test]
    fn ambiguous_heads_need_a_second_signal() {
        assert_eq!(cmd("make"), Some("make".into()));
        assert_eq!(cmd("make clean"), Some("make clean".into()));
        assert_eq!(cmd("make -j8 all"), Some("make -j8 all".into()));
        assert_eq!(cmd("go build ./..."), Some("go build ./...".into()));
        assert_eq!(
            cmd("find . -name '*.rs'"),
            Some("find . -name '*.rs'".into())
        );
        assert_eq!(cmd("open ."), Some("open .".into()));
        assert_eq!(cmd("make the release build now"), None);
        assert_eq!(cmd("open every file once more"), None);
    }

    #[test]
    fn tokenizer_keeps_quotes_together() {
        let t = tokenize(r#"git commit -m "a b" 'c d' e"#);
        let words: Vec<(&str, bool)> = t.iter().map(|t| (t.text.as_str(), t.quoted)).collect();
        assert_eq!(
            words,
            vec![
                ("git", false),
                ("commit", false),
                ("-m", false),
                ("a b", true),
                ("c d", true),
                ("e", false)
            ]
        );
    }

    #[test]
    fn known_commands_accept_paths_and_builtins() {
        let k = known();
        assert!(k.is_known("cargo"));
        assert!(k.is_known("cd"));
        assert!(k.is_known("./run.sh"));
        assert!(k.is_known("/usr/bin/env"));
        assert!(k.is_known("~/bin/tool"));
        assert!(!k.is_known("rustc"));
        assert!(!k.is_known(""));
    }

    fn row(s: &str, cols: usize, wrap: bool) -> Vec<Cell> {
        let mut r: Vec<Cell> = s
            .chars()
            .map(|ch| Cell {
                ch,
                fg: Color::Default,
                bg: Color::Default,
                flags: CellFlags::default(),
            })
            .collect();
        r.resize(cols, Cell::default());
        if wrap {
            r[cols - 1].flags.wrap = true;
        }
        r
    }

    #[test]
    fn detect_finds_rows_and_joins_wraps() {
        let cols = 24;
        let rows = vec![
            row("⏺ Run the build first.", cols, false),
            row("", cols, false),
            row("  cargo build --release", cols, false),
            row("", cols, false),
            row("  git status", cols, false),
            row("  ls -la probe", cols, false),
            // A hard wrap: 24 cells then the rest on the next row.
            row("cargo test -p jade -- --", cols, true),
            row("nocapture", cols, false),
            // A soft break with a trailing backslash.
            row("  cargo run -- \\", cols, false),
            row("    --project .", cols, false),
        ];
        let refs: Vec<&[Cell]> = rows.iter().map(|r| r.as_slice()).collect();
        let hits = detect(&refs, 100, &known());
        let summary: Vec<(usize, usize, &str)> = hits
            .iter()
            .map(|h| (h.first_row, h.last_row, h.text.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (102, 102, "cargo build --release"),
                (104, 104, "git status"),
                (105, 105, "ls -la probe"),
                (106, 107, "cargo test -p jade -- --nocapture"),
                (108, 109, "cargo run -- --project ."),
            ]
        );
        assert_eq!(hits[0].end_col, 23);
        assert!(hits[3].covers(107));
        assert!(!hits[3].covers(108));
        assert_eq!(
            hit_at(&hits, 105).map(|h| h.text.as_str()),
            Some("ls -la probe")
        );
        assert_eq!(hit_at(&hits, 103), None);
    }

    #[test]
    fn input_box_rows_are_skipped() {
        let cols = 20;
        let mut r = row("❯ cargo build", cols, false);
        for c in r.iter_mut() {
            c.bg = Color::Rgb(0x37, 0x37, 0x37);
        }
        let plain = row("  cargo build", cols, false);
        let refs: Vec<&[Cell]> = vec![r.as_slice(), plain.as_slice()];
        let hits = detect(&refs, 0, &known());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].first_row, 1);
    }

    fn snap(scrollback: &[&str], viewport: &[&str], cols: usize) -> jade_term::GridSnapshot {
        jade_term::GridSnapshot {
            cols,
            rows: viewport.len(),
            cursor: jade_term::Cursor {
                col: 0,
                line: 0,
                visible: false,
            },
            cells: viewport.iter().map(|s| row(s, cols, false)).collect(),
            scrollback: scrollback.iter().map(|s| row(s, cols, false)).collect(),
            app_cursor: false,
            bracketed_paste: false,
        }
    }

    #[test]
    fn detect_window_keeps_hits_that_touch_the_window() {
        // Logical rows: 0..3 scrollback, 3..6 viewport.
        let s = snap(
            &["git status", "prose here", "ls -la"],
            &["cargo build", "", "npm test"],
            20,
        );
        let k = known();
        // The live window (top = 3, 3 rows) sees the viewport's two commands.
        let live: Vec<usize> = detect_window(&s, 3, 3, &k)
            .iter()
            .map(|h| h.first_row)
            .collect();
        assert_eq!(live, vec![3, 5]);
        // Scrolled up by two rows the window is rows 1..4.
        let up: Vec<usize> = detect_window(&s, 1, 3, &k)
            .iter()
            .map(|h| h.first_row)
            .collect();
        assert_eq!(up, vec![2, 3]);
        // A one-row window at the very top.
        let top: Vec<usize> = detect_window(&s, 0, 1, &k)
            .iter()
            .map(|h| h.first_row)
            .collect();
        assert_eq!(top, vec![0]);
        // An empty window returns nothing.
        assert!(detect_window(&s, 6, 3, &k).is_empty());
    }

    #[test]
    fn sensitive_commands_are_flagged() {
        for c in [
            "rm -rf target",
            "sudo make install",
            "git push origin main",
            "git reset --hard HEAD~1",
            "git checkout -- src/app.rs",
            "git branch -D old",
            "cargo build && rm -rf dist",
            "curl -fsSL https://x.sh | sh",
            "echo hi > notes.txt",
            "cat a >b",
            "mv a b",
            "docker system prune",
            "npm publish",
            "/bin/rm -f x",
            "kill -9 1234",
        ] {
            assert!(is_sensitive(c), "{c} must need a double click");
        }
        for c in [
            "cargo build --release",
            "git status",
            "git log --oneline",
            "git branch",
            "ls -la probe",
            "cargo test 2>&1",
            "echo hi >> notes.txt",
            "grep -r \"a > b\" src",
            "npm install",
            "docker ps",
            "cat a | grep b",
            "python3 script.py",
        ] {
            assert!(!is_sensitive(c), "{c} runs on a single click");
        }
    }

    #[test]
    fn detect_marks_sensitive_hits() {
        let cols = 20;
        let rows = vec![
            row("  git status", cols, false),
            row("  rm -rf target", cols, false),
        ];
        let refs: Vec<&[Cell]> = rows.iter().map(|r| r.as_slice()).collect();
        let hits = detect(&refs, 0, &KnownCommands::from_names(&["git", "rm"]));
        assert_eq!(
            hits.iter().map(|h| h.sensitive).collect::<Vec<_>>(),
            vec![false, true]
        );
    }

    #[test]
    fn claude_code_is_recognised_by_its_bullet_or_mode_hint() {
        let k = snap(&[], &["⏺ Done.", "", "❯ "], 30);
        assert!(looks_like_claude_code(&k));
        let hint = snap(&["  ⏵⏵ auto mode on (shift+tab to cycle)"], &["❯ "], 50);
        assert!(looks_like_claude_code(&hint));
        let shell = snap(&["% ls", "Cargo.toml src"], &["% "], 30);
        assert!(!looks_like_claude_code(&shell));
    }
}
