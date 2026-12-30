//! Version history of one file, from git.
//!
//! This module reads the commits that changed a file (it follows renames),
//! reads the file text at a commit, and makes a line diff with word-level
//! marks. It also makes the date and time labels for the version list.
//! It has no UI. The functions that run `git` block, so call them off the
//! UI thread.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jade_log::time::local;

/// The maximum number of commits that `load_history` reads.
pub const MAX_VERSIONS: usize = 500;
/// The smallest share of equal text that makes a new file the rename of a
/// deleted file. This is the default of git.
const MIN_SIMILARITY: f64 = 0.5;
/// The maximum number of deleted files that the search for a rename reads.
const MAX_RENAME_CANDIDATES: usize = 64;

/// One commit that changed the file.
#[derive(Debug, Clone, PartialEq)]
pub struct Version {
    /// The full commit sha.
    pub sha: String,
    /// The first 7 characters of `sha`.
    pub short: String,
    pub author: String,
    /// The author time, in unix seconds.
    pub time: i64,
    pub subject: String,
    /// The repo-relative path of the file at this commit. It follows renames.
    pub path: PathBuf,
}

/// The commits that changed one file.
#[derive(Debug, Clone, PartialEq)]
pub struct FileHistory {
    /// The absolute, canonical root of the work tree.
    pub repo_root: PathBuf,
    /// The repo-relative path of the file now.
    pub rel_path: PathBuf,
    /// The repo-relative path of the file in the last commit, when a rename
    /// of the file is not committed.
    pub renamed_from: Option<PathBuf>,
    /// Newest first. Empty when git does not track the file.
    pub versions: Vec<Version>,
}

impl FileHistory {
    /// The old name of a file with a rename that is not committed. It is the
    /// repo-relative path when the file also moved to another directory.
    pub fn old_name(&self) -> Option<String> {
        let old = self.renamed_from.as_ref()?;
        let shown = match old.file_name() {
            Some(name) if old.parent() == self.rel_path.parent() => Path::new(name),
            _ => old,
        };
        Some(shown.display().to_string())
    }
}

/// A `git` command that runs in `dir` and takes no optional locks.
fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// The canonical path of `file`. When the file does not exist, the parent
/// directory is canonical and the file name stays as it is.
fn canonical_file(file: &Path) -> Option<PathBuf> {
    if let Ok(p) = file.canonicalize() {
        return Some(p);
    }
    let parent = file.parent()?.canonicalize().ok()?;
    Some(parent.join(file.file_name()?))
}

/// Blocking (runs `git`). None when the file is not in a git work tree or
/// git fails to start.
pub fn load_history(file: &Path) -> Option<FileHistory> {
    let file = canonical_file(file)?;
    let dir = file.parent()?;
    let out = git(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let top = String::from_utf8(out.stdout).ok()?;
    let repo_root = Path::new(top.trim_end_matches(['\n', '\r'])).canonicalize().ok()?;
    let rel_path = file.strip_prefix(&repo_root).ok()?.to_path_buf();

    // Git records a rename only at a commit. Before that, the log of the
    // new path is empty, so read the log of the path that the last commit has.
    let renamed_from = if in_head(&repo_root, &rel_path) {
        None
    } else {
        uncommitted_rename(&repo_root, &file, &rel_path)
    };
    let versions = log_versions(&repo_root, renamed_from.as_ref().unwrap_or(&rel_path));
    Some(FileHistory { repo_root, rel_path, renamed_from, versions })
}

/// Blocking. The commits that changed `rel_path`, newest first.
fn log_versions(repo_root: &Path, rel_path: &Path) -> Vec<Version> {
    let out = git(repo_root)
        .args([
            "log",
            "--follow",
            "--no-color",
            "--no-show-signature",
            "-z",
            "--name-only",
            "--format=%x1e%H%x1f%an%x1f%at%x1f%s",
        ])
        .arg(format!("-n{MAX_VERSIONS}"))
        .arg("--")
        .arg(rel_path)
        .output();
    // A repo with no commits makes `git log` fail. The file then has no
    // versions, but it is still in a work tree.
    match out {
        Ok(out) if out.status.success() => {
            parse_log(&String::from_utf8_lossy(&out.stdout), rel_path)
        }
        _ => Vec::new(),
    }
}

/// The git object name of `rel_path` at `rev`. Git always uses "/" as the
/// separator.
fn object_name(rev: &str, rel_path: &Path) -> String {
    let rel = rel_path
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    format!("{rev}:{rel}")
}

/// Blocking. True when the last commit has `rel_path`.
fn in_head(repo_root: &Path, rel_path: &Path) -> bool {
    git(repo_root)
        .args(["cat-file", "-e"])
        .arg(object_name("HEAD", rel_path))
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Blocking. The path that `file` has in the last commit, when a rename of
/// it is not committed. The candidates are the files that the last commit
/// has and the work tree does not. The most similar one is the answer, if it
/// is as similar as git needs for a rename. It works for a staged rename and
/// for a rename that is not staged.
fn uncommitted_rename(repo_root: &Path, file: &Path, rel_path: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(file).ok()?;
    let out = git(repo_root)
        .args(["diff", "--no-renames", "--name-only", "--diff-filter=D", "-z", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let deleted = String::from_utf8_lossy(&out.stdout);
    let mut paths: Vec<&Path> =
        deleted.split('\0').filter(|p| !p.is_empty()).map(Path::new).collect();
    // The likely ones first: a file that moved keeps its name, and a file
    // with a new name stays in its directory.
    paths.sort_by_key(|p| {
        (p.file_name() != rel_path.file_name(), p.parent() != rel_path.parent())
    });
    let mut best: Option<(f64, &Path)> = None;
    for path in paths.into_iter().take(MAX_RENAME_CANDIDATES) {
        let Some(old) = content_at(repo_root, "HEAD", path) else {
            continue;
        };
        let score = similarity(&old, &text);
        if score >= MIN_SIMILARITY && best.is_none_or(|(b, _)| score > b) {
            best = Some((score, path));
        }
        if score == 1.0 {
            break;
        }
    }
    best.map(|(_, p)| p.to_path_buf())
}

/// The share of the text that `old` and `new` have in common, from 0 to 1.
/// It counts the bytes of the equal lines in any order, against the longer
/// text. Git measures a rename in the same way.
fn similarity(old: &str, new: &str) -> f64 {
    let longer = old.len().max(new.len());
    if longer == 0 {
        return 0.0;
    }
    let mut lines: HashMap<&str, usize> = HashMap::new();
    for line in old.split_inclusive('\n') {
        *lines.entry(line).or_default() += 1;
    }
    let mut common = 0;
    for line in new.split_inclusive('\n') {
        if let Some(n) = lines.get_mut(line).filter(|n| **n > 0) {
            *n -= 1;
            common += line.len();
        }
    }
    common as f64 / longer as f64
}

/// Parses the output of `git log -z --name-only` with the format of
/// `log_versions`. Each record is "\x1e" + header + "\0\n" + path + "\0".
/// A merge commit has no path. It gets the path of the newer version.
fn parse_log(text: &str, rel_path: &Path) -> Vec<Version> {
    let mut versions: Vec<Version> = Vec::new();
    for record in text.split('\x1e').filter(|r| !r.is_empty()) {
        let (header, rest) = record.split_once('\0').unwrap_or((record, ""));
        let mut fields = header.splitn(4, '\x1f');
        let (Some(sha), Some(author), Some(time), subject) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let sha = sha.trim();
        if sha.is_empty() {
            continue;
        }
        let rest = rest.strip_prefix('\n').unwrap_or(rest);
        let path = match rest.split('\0').find(|p| !p.is_empty()) {
            Some(p) => PathBuf::from(p),
            None => versions
                .last()
                .map(|v| v.path.clone())
                .unwrap_or_else(|| rel_path.to_path_buf()),
        };
        versions.push(Version {
            sha: sha.to_string(),
            short: sha.chars().take(7).collect(),
            author: author.to_string(),
            time: time.trim().parse().unwrap_or(0),
            subject: subject.unwrap_or("").to_string(),
            path,
        });
    }
    versions
}

/// Blocking. The count of (added, removed) lines that each version changed
/// in the file, by full sha. A version with a binary change has no entry.
pub fn load_stats(history: &FileHistory) -> HashMap<String, (usize, usize)> {
    let out = git(&history.repo_root)
        .args([
            "log",
            "--follow",
            "--no-color",
            "--no-show-signature",
            "--numstat",
            "--format=%x1e%H",
        ])
        .arg(format!("-n{MAX_VERSIONS}"))
        .arg("--")
        .arg(history.renamed_from.as_ref().unwrap_or(&history.rel_path))
        .output();
    match out {
        Ok(out) if out.status.success() => parse_numstat(&String::from_utf8_lossy(&out.stdout)),
        _ => HashMap::new(),
    }
}

/// Parses the output of `git log --numstat` with the format of `load_stats`.
/// Each record is "\x1e" + sha, then a line "added\tremoved\tpath".
fn parse_numstat(text: &str) -> HashMap<String, (usize, usize)> {
    let mut stats = HashMap::new();
    for record in text.split('\x1e').filter(|r| !r.is_empty()) {
        let mut lines = record.lines();
        let Some(sha) = lines.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let counts = lines.find_map(|l| {
            let mut fields = l.split('\t');
            let added = fields.next()?.parse().ok()?;
            let removed = fields.next()?.parse().ok()?;
            Some((added, removed))
        });
        if let Some(counts) = counts {
            stats.insert(sha.to_string(), counts);
        }
    }
    stats
}

/// Blocking. The file text at `sha` (`git show sha:path`). None when the
/// path does not exist at that commit, or the blob is not valid UTF-8 /
/// looks binary (a NUL byte).
pub fn content_at(repo_root: &Path, sha: &str, rel_path: &Path) -> Option<String> {
    // `cat-file blob` gives the raw bytes. It runs no textconv filter.
    let out = git(repo_root)
        .args(["cat-file", "blob"])
        .arg(object_name(sha, rel_path))
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.contains(&0) {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// The kind of one line in a diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Same,
    Added,
    Removed,
}

/// One line of a diff.
#[derive(Debug, Clone, PartialEq)]
pub struct DiffLine {
    pub kind: LineKind,
    /// The line without its newline.
    pub text: String,
    /// The 1-based line number in old, for Same/Removed.
    pub old_no: Option<usize>,
    /// The 1-based line number in new, for Same/Added.
    pub new_no: Option<usize>,
    /// Byte ranges in `text` that changed inside a modified line (word
    /// level). Empty for Same lines and for Added/Removed lines that have no
    /// counterpart. Ranges are sorted, do not overlap, and fall on char
    /// boundaries.
    pub spans: Vec<Range<usize>>,
}

/// The lines of `text` without their "\n" or "\r\n". A final newline does
/// not make an empty last line.
fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    body.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

/// Line diff from `old` to `new`. Output follows the new file order; inside
/// each changed hunk, all Removed lines come before the Added lines that
/// replace them (like a unified diff). Removed and Added lines in a hunk are
/// paired by position, and each pair gets word-level `spans`. A pair where
/// more than 60% of the bytes changed gets no spans.
pub fn diff_lines(old: &str, new: &str) -> Vec<DiffLine> {
    let a = split_lines(old);
    let b = split_lines(new);

    // Give each distinct line a small id, so the diff compares integers.
    // Only the lines between the common prefix and suffix need an id.
    let prefix = common_prefix(&a, &b);
    let suffix = common_suffix(&a[prefix..], &b[prefix..]);
    fn intern<'a>(ids: &mut HashMap<&'a str, u32>, lines: &[&'a str]) -> Vec<u32> {
        lines
            .iter()
            .map(|l| {
                let next = ids.len() as u32;
                *ids.entry(*l).or_insert(next)
            })
            .collect()
    }
    let mut ids = HashMap::new();
    let a_ids = intern(&mut ids, &a[prefix..a.len() - suffix]);
    let b_ids = intern(&mut ids, &b[prefix..b.len() - suffix]);

    let mut matches: Vec<(usize, usize)> = (0..prefix).map(|i| (i, i)).collect();
    for (i, j) in lcs_matches(&a_ids, &b_ids) {
        matches.push((i + prefix, j + prefix));
    }
    let (a_tail, b_tail) = (a.len() - suffix, b.len() - suffix);
    matches.extend((0..suffix).map(|k| (a_tail + k, b_tail + k)));

    let mut out = Vec::with_capacity(a.len().max(b.len()));
    let (mut i, mut j) = (0, 0);
    // A sentinel match at the end flushes the last hunk.
    for (mi, mj) in matches.into_iter().chain(std::iter::once((a.len(), b.len()))) {
        push_hunk(&mut out, &a[i..mi], i, &b[j..mj], j);
        if mi < a.len() && mj < b.len() {
            out.push(DiffLine {
                kind: LineKind::Same,
                text: b[mj].to_string(),
                old_no: Some(mi + 1),
                new_no: Some(mj + 1),
                spans: Vec::new(),
            });
        }
        i = mi + 1;
        j = mj + 1;
    }
    out
}

/// Pushes one changed hunk: the removed lines, then the added lines. It
/// pairs them by position and adds word spans to each pair.
fn push_hunk(out: &mut Vec<DiffLine>, removed: &[&str], old_at: usize, added: &[&str], new_at: usize) {
    let pairs = removed.len().min(added.len());
    let spans: Vec<(Vec<Range<usize>>, Vec<Range<usize>>)> = (0..pairs)
        .map(|k| word_spans(removed[k], added[k]))
        .collect();
    for (k, line) in removed.iter().enumerate() {
        out.push(DiffLine {
            kind: LineKind::Removed,
            text: line.to_string(),
            old_no: Some(old_at + k + 1),
            new_no: None,
            spans: spans.get(k).map(|s| s.0.clone()).unwrap_or_default(),
        });
    }
    for (k, line) in added.iter().enumerate() {
        out.push(DiffLine {
            kind: LineKind::Added,
            text: line.to_string(),
            old_no: None,
            new_no: Some(new_at + k + 1),
            spans: spans.get(k).map(|s| s.1.clone()).unwrap_or_default(),
        });
    }
}

/// Counts of (added, removed) lines in a diff.
pub fn diff_stats(diff: &[DiffLine]) -> (usize, usize) {
    diff.iter().fold((0, 0), |(add, rem), l| match l.kind {
        LineKind::Added => (add + 1, rem),
        LineKind::Removed => (add, rem + 1),
        LineKind::Same => (add, rem),
    })
}

/// The changed hunks of a diff. Each range covers the Removed and Added
/// lines that are adjacent, with no Same line between them.
pub fn hunks(diff: &[DiffLine]) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for (i, line) in diff.iter().enumerate() {
        if line.kind == LineKind::Same {
            continue;
        }
        match out.last_mut() {
            Some(r) if r.end == i => r.end = i + 1,
            _ => out.push(i..i + 1),
        }
    }
    out
}

/// The byte offset of the start of each line of `text`. A final newline
/// does not start a line, as in `split_lines`.
fn line_starts(text: &str) -> Vec<usize> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut starts = vec![0];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' && i + 1 < text.len() {
            starts.push(i + 1);
        }
    }
    starts
}

/// The edit that puts one hunk back: the byte range of `new` to replace,
/// and the text that goes there. `diff` must be `diff_lines(old, new)` and
/// `hunk` must be one range of `hunks(diff)`. After the edit, `new` has the
/// old lines of that hunk. The text keeps its line ending ("\r\n" or "\n").
pub fn revert_edit(diff: &[DiffLine], hunk: Range<usize>, new: &str) -> Option<(Range<usize>, String)> {
    let lines = diff.get(hunk.clone())?;
    let removed: Vec<&str> = lines
        .iter()
        .filter(|l| l.kind == LineKind::Removed)
        .map(|l| l.text.as_str())
        .collect();
    let added = lines.iter().filter(|l| l.kind == LineKind::Added).count();
    // The number of new lines before the hunk is the row where it starts.
    let first = diff[..hunk.start].iter().rev().find_map(|l| l.new_no).unwrap_or(0);
    let last = first + added;
    let starts = line_starts(new);
    let total = starts.len();
    if last > total {
        return None;
    }
    let eol = if new.contains("\r\n") { "\r\n" } else { "\n" };
    let whole_lines = || removed.iter().flat_map(|l| [*l, eol]).collect::<String>();
    let start_of = |row: usize| starts.get(row).copied().unwrap_or(new.len());

    if last < total {
        return Some((start_of(first)..starts[last], whole_lines()));
    }
    // The hunk goes to the end of the text.
    if new.is_empty() || new.ends_with('\n') {
        return Some((start_of(first)..new.len(), whole_lines()));
    }
    // The last line has no newline. Keep it that way.
    if first == total {
        return Some((new.len()..new.len(), format!("{eol}{}", removed.join(eol))));
    }
    if removed.is_empty() && first > 0 {
        // Remove the newline before the lines, so no empty line stays.
        let mut start = starts[first] - 1;
        if new[..start].ends_with('\r') {
            start -= 1;
        }
        return Some((start..new.len(), String::new()));
    }
    Some((starts[first]..new.len(), removed.join(eol)))
}

/// The tokens of a line: runs of word chars, runs of whitespace, and single
/// punctuation chars. Each token is a byte range in `line`.
fn tokenize(line: &str) -> Vec<Range<usize>> {
    #[derive(PartialEq)]
    enum Class {
        Word,
        Space,
        Punct,
    }
    let class = |c: char| {
        if c.is_alphanumeric() || c == '_' {
            Class::Word
        } else if c.is_whitespace() {
            Class::Space
        } else {
            Class::Punct
        }
    };
    let mut tokens: Vec<Range<usize>> = Vec::new();
    let mut last: Option<Class> = None;
    for (at, c) in line.char_indices() {
        let cls = class(c);
        let end = at + c.len_utf8();
        match tokens.last_mut() {
            Some(t) if cls != Class::Punct && last.as_ref() == Some(&cls) => t.end = end,
            _ => tokens.push(at..end),
        }
        last = Some(cls);
    }
    tokens
}

/// The changed byte ranges in `old` and in `new`, from a diff of their
/// tokens. Both are empty when more than 60% of the bytes changed.
fn word_spans(old: &str, new: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let a = tokenize(old);
    let b = tokenize(new);
    let a_text: Vec<&str> = a.iter().map(|r| &old[r.clone()]).collect();
    let b_text: Vec<&str> = b.iter().map(|r| &new[r.clone()]).collect();
    let matches = lcs_matches(&a_text, &b_text);
    let mut a_same = vec![false; a.len()];
    let mut b_same = vec![false; b.len()];
    for (i, j) in matches {
        a_same[i] = true;
        b_same[j] = true;
    }
    let a_spans = changed_ranges(&a, &a_same);
    let b_spans = changed_ranges(&b, &b_same);
    let changed: usize = a_spans.iter().chain(&b_spans).map(|r| r.len()).sum();
    let total = old.len() + new.len();
    if changed * 10 > total * 6 {
        return (Vec::new(), Vec::new());
    }
    (join_across_space(old, a_spans), join_across_space(new, b_spans))
}

/// Joins two spans when only whitespace separates them, so that "qux quux"
/// shows as one change and not as two.
fn join_across_space(line: &str, spans: Vec<Range<usize>>) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::with_capacity(spans.len());
    for s in spans {
        match out.last_mut() {
            Some(r) if line[r.end..s.start].chars().all(char::is_whitespace) => r.end = s.end,
            _ => out.push(s),
        }
    }
    out
}

/// Merges the tokens that did not match into sorted, disjoint ranges.
fn changed_ranges(tokens: &[Range<usize>], same: &[bool]) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for (t, _) in tokens.iter().zip(same).filter(|(_, s)| !**s) {
        match out.last_mut() {
            Some(r) if r.end == t.start => r.end = t.end,
            _ => out.push(t.clone()),
        }
    }
    out
}

fn common_prefix<T: PartialEq>(a: &[T], b: &[T]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

fn common_suffix<T: PartialEq>(a: &[T], b: &[T]) -> usize {
    a.iter().rev().zip(b.iter().rev()).take_while(|(x, y)| x == y).count()
}

/// The index pairs (i, j) with `a[i] == b[j]` of a longest common
/// subsequence, in increasing order. It uses the linear-space Myers O(ND)
/// diff: it finds the middle snake and recurses on each side.
fn lcs_matches<T: PartialEq>(a: &[T], b: &[T]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    matches_into(a, b, 0, 0, &mut out);
    out
}

fn matches_into<T: PartialEq>(a: &[T], b: &[T], a_off: usize, b_off: usize, out: &mut Vec<(usize, usize)>) {
    let p = common_prefix(a, b);
    out.extend((0..p).map(|k| (a_off + k, b_off + k)));
    let (a, b) = (&a[p..], &b[p..]);
    let s = common_suffix(a, b);
    let (a_mid, b_mid) = (&a[..a.len() - s], &b[..b.len() - s]);
    let (a_off, b_off) = (a_off + p, b_off + p);
    if !a_mid.is_empty() && !b_mid.is_empty() {
        if let Some((x, y)) = middle_snake(a_mid, b_mid) {
            matches_into(&a_mid[..x], &b_mid[..y], a_off, b_off, out);
            matches_into(&a_mid[x..], &b_mid[y..], a_off + x, b_off + y, out);
        }
    }
    let (a_tail, b_tail) = (a_off + a_mid.len(), b_off + b_mid.len());
    out.extend((0..s).map(|k| (a_tail + k, b_tail + k)));
}

/// The split point (x, y) on a shortest edit path from `a` to `b`, where the
/// forward and the reverse searches meet. None when the inputs have nothing
/// in common, or when the split does not divide the problem.
fn middle_snake<T: PartialEq>(a: &[T], b: &[T]) -> Option<(usize, usize)> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max_d = (n + m + 1) / 2;
    let offset = max_d;
    let len = (2 * max_d + 2) as usize;
    let mut v1 = vec![-1isize; len];
    let mut v2 = vec![-1isize; len];
    v1[(offset + 1) as usize] = 0;
    v2[(offset + 1) as usize] = 0;
    let delta = n - m;
    // When delta is odd, the forward search finds the overlap. Otherwise
    // the reverse search finds it.
    let front = delta % 2 != 0;
    let (mut k1_start, mut k1_end, mut k2_start, mut k2_end) = (0, 0, 0, 0);
    let split = |x: isize, y: isize| {
        let (x, y) = (x as usize, y as usize);
        let whole = (x == 0 && y == 0) || (x == a.len() && y == b.len());
        (!whole).then_some((x, y))
    };
    for d in 0..max_d {
        let mut k1 = -d + k1_start;
        while k1 <= d - k1_end {
            let k1_at = (offset + k1) as usize;
            let mut x1 = if k1 == -d || (k1 != d && v1[k1_at - 1] < v1[k1_at + 1]) {
                v1[k1_at + 1]
            } else {
                v1[k1_at - 1] + 1
            };
            let mut y1 = x1 - k1;
            while x1 < n && y1 < m && a[x1 as usize] == b[y1 as usize] {
                x1 += 1;
                y1 += 1;
            }
            v1[k1_at] = x1;
            if x1 > n {
                k1_end += 2;
            } else if y1 > m {
                k1_start += 2;
            } else if front {
                let k2_at = offset + delta - k1;
                if k2_at >= 0 && (k2_at as usize) < len && v2[k2_at as usize] != -1 {
                    let x2 = n - v2[k2_at as usize];
                    if x1 >= x2 {
                        return split(x1, y1);
                    }
                }
            }
            k1 += 2;
        }
        let mut k2 = -d + k2_start;
        while k2 <= d - k2_end {
            let k2_at = (offset + k2) as usize;
            let mut x2 = if k2 == -d || (k2 != d && v2[k2_at - 1] < v2[k2_at + 1]) {
                v2[k2_at + 1]
            } else {
                v2[k2_at - 1] + 1
            };
            let mut y2 = x2 - k2;
            while x2 < n && y2 < m && a[(n - x2 - 1) as usize] == b[(m - y2 - 1) as usize] {
                x2 += 1;
                y2 += 1;
            }
            v2[k2_at] = x2;
            if x2 > n {
                k2_end += 2;
            } else if y2 > m {
                k2_start += 2;
            } else if !front {
                let k1_at = offset + delta - k2;
                if k1_at >= 0 && (k1_at as usize) < len && v1[k1_at as usize] != -1 {
                    let x1 = v1[k1_at as usize];
                    let y1 = offset + x1 - k1_at;
                    if x1 >= n - x2 {
                        return split(x1, y1);
                    }
                }
            }
            k2 += 2;
        }
    }
    None
}

/// Days from 1970-01-01 to a civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September",
    "October", "November", "December",
];

/// Group label for the version list, Google Docs style, in local time:
/// "Today", "Yesterday", "December 5" in the current year, "December 5,
/// 2025" in another year.
pub fn day_label(time: i64, now: i64) -> String {
    let t = local(time);
    let n = local(now);
    let t_day = days_from_civil(t.year as i64, t.month as i64, t.day as i64);
    let n_day = days_from_civil(n.year as i64, n.month as i64, n.day as i64);
    if t_day == n_day {
        return "Today".to_string();
    }
    if t_day + 1 == n_day {
        return "Yesterday".to_string();
    }
    let month = MONTHS[(t.month.clamp(1, 12) - 1) as usize];
    if t.year == n.year {
        format!("{month} {}", t.day)
    } else {
        format!("{month} {}, {}", t.day, t.year)
    }
}

/// Local clock time of `time`, 12-hour: "3:42 PM".
pub fn time_label(time: i64) -> String {
    let l = local(time);
    let hour = match l.hour % 12 {
        0 => 12,
        h => h,
    };
    let half = if l.hour < 12 { "AM" } else { "PM" };
    format!("{hour}:{:02} {half}", l.minute)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(diff: &[DiffLine]) -> Vec<(LineKind, &str)> {
        diff.iter().map(|l| (l.kind, l.text.as_str())).collect()
    }

    use LineKind::{Added, Removed, Same};

    #[test]
    fn identical_inputs_are_all_same() {
        let d = diff_lines("a\nb\nc\n", "a\nb\nc\n");
        assert_eq!(kinds(&d), vec![(Same, "a"), (Same, "b"), (Same, "c")]);
        assert_eq!(d[2].old_no, Some(3));
        assert_eq!(d[2].new_no, Some(3));
        assert_eq!(diff_stats(&d), (0, 0));
    }

    #[test]
    fn empty_inputs() {
        assert!(diff_lines("", "").is_empty());
        let d = diff_lines("", "x\ny\n");
        assert_eq!(kinds(&d), vec![(Added, "x"), (Added, "y")]);
        assert!(d.iter().all(|l| l.spans.is_empty()));
        let d = diff_lines("x\n", "");
        assert_eq!(kinds(&d), vec![(Removed, "x")]);
        assert_eq!(d[0].old_no, Some(1));
        assert_eq!(d[0].new_no, None);
    }

    #[test]
    fn pure_insert() {
        let d = diff_lines("a\nb\nc\n", "a\nb\nnew 1\nnew 2\nc\n");
        assert_eq!(
            kinds(&d),
            vec![(Same, "a"), (Same, "b"), (Added, "new 1"), (Added, "new 2"), (Same, "c")]
        );
        assert_eq!(d[2].new_no, Some(3));
        assert_eq!(d[3].new_no, Some(4));
        assert_eq!(d[2].old_no, None);
        assert_eq!((d[4].old_no, d[4].new_no), (Some(3), Some(5)));
        assert!(d[2].spans.is_empty());
        assert_eq!(diff_stats(&d), (2, 0));
    }

    #[test]
    fn pure_delete() {
        let d = diff_lines("a\nb\nc\nd\n", "a\nd\n");
        assert_eq!(kinds(&d), vec![(Same, "a"), (Removed, "b"), (Removed, "c"), (Same, "d")]);
        assert_eq!((d[1].old_no, d[2].old_no), (Some(2), Some(3)));
        assert_eq!((d[3].old_no, d[3].new_no), (Some(4), Some(2)));
        assert_eq!(diff_stats(&d), (0, 2));
    }

    #[test]
    fn modified_line_gets_word_spans() {
        let old = "fn main() {\n    let total = count + 1;\n}\n";
        let new = "fn main() {\n    let total = amount + 1;\n}\n";
        let d = diff_lines(old, new);
        assert_eq!(
            kinds(&d),
            vec![
                (Same, "fn main() {"),
                (Removed, "    let total = count + 1;"),
                (Added, "    let total = amount + 1;"),
                (Same, "}"),
            ]
        );
        let removed = &d[1];
        let added = &d[2];
        assert_eq!(removed.spans.len(), 1);
        assert_eq!(&removed.text[removed.spans[0].clone()], "count");
        assert_eq!(added.spans.len(), 1);
        assert_eq!(&added.text[added.spans[0].clone()], "amount");
        assert_eq!((removed.old_no, added.new_no), (Some(2), Some(2)));
    }

    #[test]
    fn spans_merge_and_respect_char_boundaries() {
        let d = diff_lines("héllo wörld foo bar baz\n", "héllo wörld qux quux baz\n");
        let added = d.iter().find(|l| l.kind == Added).unwrap();
        assert_eq!(added.spans.len(), 1);
        assert_eq!(&added.text[added.spans[0].clone()], "qux quux");
        for l in &d {
            for r in &l.spans {
                assert!(l.text.is_char_boundary(r.start) && l.text.is_char_boundary(r.end));
            }
        }
    }

    #[test]
    fn very_different_pair_has_no_spans() {
        let d = diff_lines("alpha beta gamma\n", "one two three\n");
        assert_eq!(kinds(&d), vec![(Removed, "alpha beta gamma"), (Added, "one two three")]);
        assert!(d.iter().all(|l| l.spans.is_empty()));
    }

    #[test]
    fn hunk_lists_removed_before_added_and_unpaired_lines_have_no_spans() {
        let d = diff_lines("keep\nx = 1\nend\n", "keep\nx = 2\ny = 3\nend\n");
        assert_eq!(
            kinds(&d),
            vec![(Same, "keep"), (Removed, "x = 1"), (Added, "x = 2"), (Added, "y = 3"), (Same, "end")]
        );
        assert_eq!(&d[2].text[d[2].spans[0].clone()], "2");
        assert!(d[3].spans.is_empty());
        assert_eq!(diff_stats(&d), (2, 1));
    }

    #[test]
    fn crlf_and_missing_final_newline() {
        let d = diff_lines("a\r\nb\r\n", "a\nb");
        assert_eq!(kinds(&d), vec![(Same, "a"), (Same, "b")]);
        let d = diff_lines("a\nb", "a\nb\nc");
        assert_eq!(kinds(&d), vec![(Same, "a"), (Same, "b"), (Added, "c")]);
        let d = diff_lines("one\r\ntwo\r\n", "one\r\nthree\r\n");
        assert_eq!(kinds(&d), vec![(Same, "one"), (Removed, "two"), (Added, "three")]);
        assert!(!d.iter().any(|l| l.text.contains('\r')));
    }

    #[test]
    fn line_numbers_follow_both_files() {
        let old = "1\n2\n3\n4\n5\n6\n";
        let new = "0\n1\n3\n4\nX\n6\n7\n";
        let d = diff_lines(old, new);
        for l in &d {
            match l.kind {
                Same => {
                    let (o, n) = (l.old_no.unwrap(), l.new_no.unwrap());
                    assert_eq!(old.lines().nth(o - 1), Some(l.text.as_str()));
                    assert_eq!(new.lines().nth(n - 1), Some(l.text.as_str()));
                }
                Removed => assert_eq!(old.lines().nth(l.old_no.unwrap() - 1), Some(l.text.as_str())),
                Added => assert_eq!(new.lines().nth(l.new_no.unwrap() - 1), Some(l.text.as_str())),
            }
        }
        // The new-side lines read back the new file in order.
        let rebuilt: Vec<&str> = d.iter().filter(|l| l.kind != Removed).map(|l| l.text.as_str()).collect();
        assert_eq!(rebuilt, new.lines().collect::<Vec<_>>());
        let rebuilt: Vec<&str> = d.iter().filter(|l| l.kind != Added).map(|l| l.text.as_str()).collect();
        assert_eq!(rebuilt, old.lines().collect::<Vec<_>>());
        assert_eq!(diff_stats(&d), (3, 2));
    }

    #[test]
    fn diff_is_minimal_on_shuffled_input() {
        // A simple LCS by dynamic programming gives the expected size.
        let old: Vec<String> = (0..60).map(|i| format!("l{}", (i * 7) % 13)).collect();
        let new: Vec<String> = (0..50).map(|i| format!("l{}", (i * 5) % 11)).collect();
        let (a, b) = (old.join("\n"), new.join("\n"));
        let d = diff_lines(&a, &b);
        let mut dp = vec![vec![0usize; new.len() + 1]; old.len() + 1];
        for i in (0..old.len()).rev() {
            for j in (0..new.len()).rev() {
                dp[i][j] = if old[i] == new[j] {
                    dp[i + 1][j + 1] + 1
                } else {
                    dp[i + 1][j].max(dp[i][j + 1])
                };
            }
        }
        let same = d.iter().filter(|l| l.kind == Same).count();
        assert_eq!(same, dp[0][0]);
        let (add, rem) = diff_stats(&d);
        assert_eq!((add, rem), (new.len() - same, old.len() - same));
    }

    #[test]
    fn hunks_cover_adjacent_changes() {
        let d = diff_lines("a\nb\nc\nd\ne\n", "a\nB\nc\nd\ne\nf\n");
        assert_eq!(hunks(&d), vec![1..3, 6..7]);
        assert!(hunks(&diff_lines("a\n", "a\n")).is_empty());
        assert_eq!(hunks(&diff_lines("", "x\ny\n")), vec![0..2]);
    }

    /// Puts each hunk back, from the last to the first, and gives the text.
    /// The edits of the later hunks do not move the earlier hunks.
    fn revert_all(old: &str, new: &str) -> String {
        let d = diff_lines(old, new);
        let mut text = new.to_string();
        for h in hunks(&d).into_iter().rev() {
            let (range, with) = revert_edit(&d, h, new).expect("an edit for each hunk");
            text.replace_range(range, &with);
        }
        text
    }

    #[test]
    fn revert_edit_puts_each_hunk_back() {
        let cases = [
            // A changed line, an added block, and a removed block.
            ("a\nb\nc\nd\ne\n", "a\nB\nc\nx\ny\nd\n"),
            // Changes at the first line and at the last line.
            ("first\nmid\nlast\n", "FIRST\nmid\nLAST\n"),
            ("a\nb\n", "a\nb\nc\nd\n"),
            ("a\nb\nc\nd\n", "a\nb\n"),
            ("a\nb\n", "x\na\nb\n"),
            ("x\na\nb\n", "a\nb\n"),
            // The text has no final newline.
            ("a\nb\nc", "a\nB\nc"),
            ("a\nb\nc", "a\nb\nC"),
            ("a\nb\nc", "a"),
            ("a", "a\nb\nc"),
            ("a\nb", "c\nd"),
            // The text becomes empty, and starts empty.
            ("", "a\nb\n"),
            ("a\nb\n", ""),
            // The line ending of the text stays.
            ("a\r\nb\r\nc\r\n", "a\r\nB\r\nc\r\nd\r\n"),
            ("a\r\nb\r\nc", "a\r\nb"),
            ("a\r\nb", "a\r\nb\r\nc"),
        ];
        for (old, new) in cases {
            assert_eq!(revert_all(old, new), old, "from {new:?} back to {old:?}");
        }
    }

    #[test]
    fn revert_edit_changes_one_hunk_only() {
        let (old, new) = ("a\nb\nc\nd\ne\n", "a\nB\nc\nd\nE\n");
        let d = diff_lines(old, new);
        let hs = hunks(&d);
        assert_eq!(hs.len(), 2);
        let (range, with) = revert_edit(&d, hs[0].clone(), new).unwrap();
        let mut text = new.to_string();
        text.replace_range(range, &with);
        assert_eq!(text, "a\nb\nc\nd\nE\n");
        // A range that is not in the diff gives no edit.
        assert_eq!(revert_edit(&d, 40..41, new), None);
    }

    #[test]
    fn parse_numstat_reads_counts_and_skips_binary() {
        let text = "\x1eaaa\n\n12\t3\tsrc/x.rs\n\x1ebbb\n\n-\t-\tblob.bin\n\x1eccc\n\n0\t7\told.rs => new.rs\n\x1eddd\n";
        let s = parse_numstat(text);
        assert_eq!(s.get("aaa"), Some(&(12, 3)));
        assert_eq!(s.get("bbb"), None);
        assert_eq!(s.get("ccc"), Some(&(0, 7)));
        assert_eq!(s.get("ddd"), None);
    }

    /// Unix seconds of a local wall-clock time, found through `local` so the
    /// test does not depend on the time zone of the machine.
    fn local_epoch(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        let guess = days_from_civil(y as i64, mo as i64, d as i64) * 86_400
            + (h * 3600 + mi * 60) as i64;
        let off = local(guess).gmtoff;
        let t = guess - off;
        // Correct once more for a change of offset (daylight time).
        guess - local(t).gmtoff
    }

    #[test]
    fn day_labels() {
        let now = local_epoch(2026, 12, 9, 15, 0);
        assert_eq!(day_label(local_epoch(2026, 12, 9, 0, 5), now), "Today");
        assert_eq!(day_label(local_epoch(2026, 12, 8, 23, 59), now), "Yesterday");
        assert_eq!(day_label(local_epoch(2026, 12, 5, 12, 0), now), "December 5");
        assert_eq!(day_label(local_epoch(2026, 1, 31, 12, 0), now), "January 31");
        assert_eq!(day_label(local_epoch(2025, 12, 5, 12, 0), now), "December 5, 2025");
        // "Yesterday" crosses a year boundary.
        let new_year = local_epoch(2027, 1, 1, 9, 0);
        assert_eq!(day_label(local_epoch(2026, 12, 31, 22, 0), new_year), "Yesterday");
    }

    #[test]
    fn time_labels() {
        assert_eq!(time_label(local_epoch(2026, 12, 9, 15, 42)), "3:42 PM");
        assert_eq!(time_label(local_epoch(2026, 12, 9, 0, 5)), "12:05 AM");
        assert_eq!(time_label(local_epoch(2026, 12, 9, 12, 0)), "12:00 PM");
        assert_eq!(time_label(local_epoch(2026, 12, 9, 9, 7)), "9:07 AM");
    }

    #[test]
    fn parse_log_handles_a_merge_without_a_path() {
        let text = "\x1eaaaaaaaaaa\x1fAnn\x1f100\x1fmerge\0\x1ebbbbbbbbbb\x1fBob\x1f90\x1fedit: a\x1fb\0\nsrc/x.rs\0";
        let v = parse_log(text, Path::new("src/y.rs"));
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].path, PathBuf::from("src/y.rs"));
        assert_eq!(v[0].short, "aaaaaaa");
        assert_eq!(v[1].subject, "edit: a\x1fb");
        assert_eq!(v[1].path, PathBuf::from("src/x.rs"));
        assert_eq!(v[1].time, 90);
    }

    /// A work tree in the temp dir that the test removes at the end.
    struct TempRepo(PathBuf);

    impl TempRepo {
        fn new() -> TempRepo {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir()
                .join(format!("jade-git-history-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let repo = TempRepo(dir);
            repo.git(&["init", "-q"]);
            repo
        }

        fn git(&self, args: &[&str]) {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&self.0)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?} failed");
        }

        fn commit(&self, message: &str) {
            self.git(&[
                "-c",
                "user.name=Jade Test",
                "-c",
                "user.email=test@jade.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-a",
                "-m",
                message,
            ]);
        }

        fn write(&self, name: &str, text: &str) {
            std::fs::write(self.0.join(name), text).unwrap();
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn history_follows_a_rename() {
        let repo = TempRepo::new();
        let first = "one\ntwo\nthree\nfour\nfive\n";
        let second = "one\ntwo\nthree\nfour\nfive\nsix\n";
        repo.write("old.txt", first);
        repo.git(&["add", "old.txt"]);
        repo.commit("first");
        repo.write("old.txt", second);
        repo.commit("second");
        repo.git(&["mv", "old.txt", "new.txt"]);
        repo.commit("rename");
        repo.write("new.txt", "one\ntwo\nthree\nfour\nfive\nsix\nseven\n");
        repo.commit("fourth");

        let h = load_history(&repo.0.join("new.txt")).expect("history");
        assert_eq!(h.repo_root, repo.0.canonicalize().unwrap());
        assert_eq!(h.rel_path, PathBuf::from("new.txt"));
        let subjects: Vec<&str> = h.versions.iter().map(|v| v.subject.as_str()).collect();
        assert_eq!(subjects, vec!["fourth", "rename", "second", "first"]);
        let paths: Vec<&Path> = h.versions.iter().map(|v| v.path.as_path()).collect();
        assert_eq!(
            paths,
            vec![Path::new("new.txt"), Path::new("new.txt"), Path::new("old.txt"), Path::new("old.txt")]
        );
        let v = &h.versions[3];
        assert_eq!(v.sha.len(), 40);
        assert_eq!(v.short, &v.sha[..7]);
        assert_eq!(v.author, "Jade Test");
        assert!(v.time > 0);

        assert_eq!(content_at(&h.repo_root, &v.sha, &v.path).as_deref(), Some(first));
        // The line counts follow the rename too.
        let stats = load_stats(&h);
        assert_eq!(stats.get(&h.versions[0].sha), Some(&(1, 0)));
        assert_eq!(stats.get(&h.versions[2].sha), Some(&(1, 0)));
        assert_eq!(stats.get(&h.versions[3].sha), Some(&(5, 0)));
        let v = &h.versions[2];
        assert_eq!(content_at(&h.repo_root, &v.sha, &v.path).as_deref(), Some(second));
        // The new name does not exist at the oldest commit.
        assert_eq!(content_at(&h.repo_root, &h.versions[3].sha, &h.rel_path), None);
    }

    /// A rename that is not committed keeps the versions of the old name,
    /// before and after `git add`. A file that moved to another directory
    /// keeps them too.
    #[test]
    fn history_follows_a_rename_that_is_not_committed() {
        let repo = TempRepo::new();
        let first = "one\ntwo\nthree\nfour\nfive\n";
        repo.write("old.txt", first);
        repo.write("other.txt", "red\ngreen\nblue\n");
        repo.git(&["add", "."]);
        repo.commit("first");
        repo.write("old.txt", "one\ntwo\nthree\nfour\nfive\nsix\n");
        repo.commit("second");
        // A second deleted file must not take the place of the correct one.
        std::fs::remove_file(repo.0.join("other.txt")).unwrap();
        std::fs::remove_file(repo.0.join("old.txt")).unwrap();
        repo.write("new.txt", "one\ntwo\nthree\nfour\nfive\nsix\nseven\n");

        let check = |file: &str, old_name: &str| {
            let h = load_history(&repo.0.join(file)).expect("history");
            assert_eq!(h.rel_path, PathBuf::from(file));
            assert_eq!(h.renamed_from, Some(PathBuf::from("old.txt")));
            assert_eq!(h.old_name().as_deref(), Some(old_name));
            let subjects: Vec<&str> = h.versions.iter().map(|v| v.subject.as_str()).collect();
            assert_eq!(subjects, vec!["second", "first"]);
            let v = &h.versions[1];
            assert_eq!(content_at(&h.repo_root, &v.sha, &v.path).as_deref(), Some(first));
            let stats = load_stats(&h);
            assert_eq!(stats.get(&h.versions[0].sha), Some(&(1, 0)));
            assert_eq!(stats.get(&v.sha), Some(&(5, 0)));
        };
        check("new.txt", "old.txt");
        repo.git(&["add", "-A"]);
        check("new.txt", "old.txt");
        std::fs::create_dir(repo.0.join("lib")).unwrap();
        repo.git(&["mv", "new.txt", "lib/new.txt"]);
        check("lib/new.txt", "old.txt");

        // After the commit, git follows the rename.
        repo.commit("rename");
        let h = load_history(&repo.0.join("lib/new.txt")).expect("history");
        assert_eq!(h.renamed_from, None);
        assert_eq!(h.versions.len(), 3);
    }

    /// A new file with other text does not get the versions of a deleted
    /// file. A copy of a file that is still there gets none either.
    #[test]
    fn a_new_file_is_not_a_rename() {
        let repo = TempRepo::new();
        repo.write("gone.txt", "one\ntwo\nthree\nfour\n");
        repo.write("stays.txt", "red\ngreen\nblue\n");
        repo.git(&["add", "."]);
        repo.commit("first");
        std::fs::remove_file(repo.0.join("gone.txt")).unwrap();
        repo.write("new.txt", "one\nalpha\nbeta\ngamma\ndelta\n");
        repo.write("copy.txt", "red\ngreen\nblue\n");
        for file in ["new.txt", "copy.txt"] {
            let h = load_history(&repo.0.join(file)).expect("in a work tree");
            assert_eq!(h.renamed_from, None, "{file}");
            assert!(h.versions.is_empty(), "{file}");
        }
    }

    #[test]
    fn similarity_counts_equal_lines() {
        assert_eq!(similarity("a\nb\n", "a\nb\n"), 1.0);
        assert_eq!(similarity("a\nb\n", "b\na\n"), 1.0);
        assert_eq!(similarity("a\nb\n", "a\nc\n"), 0.5);
        assert_eq!(similarity("a\n", "a\na\n"), 0.5);
        assert_eq!(similarity("a\n", "b\n"), 0.0);
        assert_eq!(similarity("", ""), 0.0);
    }

    #[test]
    fn untracked_binary_and_outside_files() {
        let repo = TempRepo::new();
        repo.write("tracked.txt", "a\n");
        repo.write("blob.bin", "a\0b");
        repo.git(&["add", "tracked.txt", "blob.bin"]);
        repo.commit("first");
        repo.write("loose.txt", "b\n");

        let h = load_history(&repo.0.join("loose.txt")).expect("in a work tree");
        assert!(h.versions.is_empty());
        let h = load_history(&repo.0.join("blob.bin")).expect("history");
        assert_eq!(h.versions.len(), 1);
        assert_eq!(content_at(&h.repo_root, &h.versions[0].sha, Path::new("blob.bin")), None);

        // A file in a directory with no repo has no history.
        let outside = TempRepo(repo.0.with_extension("plain"));
        std::fs::create_dir_all(&outside.0).unwrap();
        outside.write("x.txt", "x\n");
        assert_eq!(load_history(&outside.0.join("x.txt")), None);
    }

    #[test]
    fn empty_repo_has_no_versions() {
        let repo = TempRepo::new();
        repo.write("a.txt", "a\n");
        let h = load_history(&repo.0.join("a.txt")).expect("in a work tree");
        assert!(h.versions.is_empty());
    }
}
