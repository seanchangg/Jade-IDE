//! Code snapshots through git, without a change to the work tree or the
//! index.
//!
//! A checkpoint is the commit that `git stash create` builds from the
//! tracked files as they are on disk. The command writes objects only: no
//! stash entry, no reset. [`pin`] then points a ref in `refs/jade/checkpoints/`
//! at the commit so that `git gc` keeps it and the user can check it out
//! later. Untracked files are not part of a checkpoint.
//!
//! Every function shells out to `git` and blocks; call them off the UI
//! thread.

use std::path::Path;
use std::process::Command;

/// The longest diff text that a page carries.
pub const MAX_DIFF_BYTES: usize = 16 * 1024;

/// The change between two checkpoints.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Diff {
    pub from: Option<String>,
    pub to: Option<String>,
    /// `git diff --stat`, complete.
    pub stat: String,
    /// The patch, cut at [`MAX_DIFF_BYTES`].
    pub text: String,
    /// Added plus removed lines, over every file.
    pub lines: usize,
    pub files: Vec<String>,
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(root).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The commit of the tracked files as they are on disk now: a new dangling
/// commit when the tree is dirty, else `HEAD`. `None` outside a repository
/// and in a repository without a commit.
pub fn checkpoint(root: &Path) -> Option<String> {
    let stash = git(root, &["stash", "create", "jade checkpoint"])?;
    let sha = stash.trim();
    if !sha.is_empty() {
        return Some(sha.to_string());
    }
    let head = git(root, &["rev-parse", "HEAD"])?;
    let head = head.trim();
    (!head.is_empty()).then(|| head.to_string())
}

/// The commit that `HEAD` names. The base of the first diff of a project:
/// with it, the first entry shows the work that is not committed yet.
pub fn head(root: &Path) -> Option<String> {
    let head = git(root, &["rev-parse", "HEAD"])?;
    let head = head.trim();
    (!head.is_empty()).then(|| head.to_string())
}

/// Keep `sha` alive as `refs/jade/checkpoints/<name>`.
pub fn pin(root: &Path, name: &str, sha: &str) -> bool {
    let reference = format!("refs/jade/checkpoints/{name}");
    git(root, &["update-ref", &reference, sha]).is_some()
}

/// The change from commit `from` to commit `to`. `None` when git fails;
/// an empty diff is `Some` with no files.
pub fn diff(root: &Path, from: &str, to: &str) -> Option<Diff> {
    let numstat = git(root, &["diff", "--numstat", from, to])?;
    let mut lines = 0;
    let mut files = Vec::new();
    for row in numstat.lines() {
        let mut cols = row.splitn(3, '\t');
        // A binary file has `-` in both count columns.
        let added = cols.next().and_then(|c| c.parse::<usize>().ok()).unwrap_or(0);
        let removed = cols.next().and_then(|c| c.parse::<usize>().ok()).unwrap_or(0);
        lines += added + removed;
        if let Some(path) = cols.next() {
            files.push(path.to_string());
        }
    }
    let stat = git(root, &["diff", "--stat", from, to])?;
    let text = git(root, &["diff", "--no-color", from, to])?;
    Some(Diff {
        from: Some(from.to_string()),
        to: Some(to.to_string()),
        stat: stat.trim_end().to_string(),
        text: cut(&text, MAX_DIFF_BYTES),
        lines,
        files,
    })
}

/// `text` cut at a line end at or before `max` bytes, with a note of how
/// much is missing.
fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.trim_end().to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let end = text[..end].rfind('\n').unwrap_or(end);
    let missing = text[end..].lines().count();
    format!("{}\n… {missing} more lines", &text[..end])
}

/// The `radius` lines each side of 1-based `line` in `path`, with line
/// numbers. For a workspace that has no git history to diff.
pub fn excerpt(path: &Path, line: u32, radius: u32) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let first = line.saturating_sub(radius).max(1);
    let last = line.saturating_add(radius);
    let out: Vec<String> = text
        .lines()
        .enumerate()
        .map(|(i, l)| (i as u32 + 1, l))
        .filter(|(n, _)| (first..=last).contains(n))
        .map(|(n, l)| format!("{n:>5} {} {l}", if n == line { '>' } else { ' ' }))
        .collect();
    (!out.is_empty()).then(|| out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        run(&["init", "-q"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "user.email", "t@t"]);
        std::fs::write(dir.path().join("a.cpp"), "int a = 1;\nint b = 2;\n").unwrap();
        run(&["add", "a.cpp"]);
        run(&["commit", "-q", "-m", "init"]);
        dir
    }

    #[test]
    fn checkpoint_and_diff_leave_the_tree_alone() {
        let dir = repo();
        let root = dir.path();
        let clean = checkpoint(root).expect("HEAD for a clean tree");
        assert_eq!(clean, git(root, &["rev-parse", "HEAD"]).unwrap().trim());

        std::fs::write(root.join("a.cpp"), "int a = 1;\nint b = 3;\nint c = 4;\n").unwrap();
        let status_before = git(root, &["status", "--porcelain"]).unwrap();
        let dirty = checkpoint(root).expect("a commit for the dirty tree");
        assert_ne!(dirty, clean);
        assert!(pin(root, "7", &dirty));

        assert_eq!(git(root, &["status", "--porcelain"]).unwrap(), status_before);
        assert_eq!(git(root, &["stash", "list"]).unwrap(), "", "no stash entry");
        assert_eq!(
            std::fs::read_to_string(root.join("a.cpp")).unwrap(),
            "int a = 1;\nint b = 3;\nint c = 4;\n"
        );
        let pinned = git(root, &["rev-parse", "refs/jade/checkpoints/7"]).unwrap();
        assert_eq!(pinned.trim(), dirty);

        let d = diff(root, &clean, &dirty).unwrap();
        assert_eq!(d.files, vec!["a.cpp".to_string()]);
        assert_eq!(d.lines, 3, "one line removed, two added");
        assert!(d.text.contains("+int c = 4;"));
        assert!(d.stat.contains("a.cpp"));
    }

    #[test]
    fn no_repository_gives_no_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(checkpoint(dir.path()), None);
    }

    #[test]
    fn excerpt_marks_the_error_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.cpp");
        std::fs::write(&path, "a\nb\nc\nd\ne\n").unwrap();
        let x = excerpt(&path, 3, 1).unwrap();
        assert_eq!(x, "    2   b\n    3 > c\n    4   d");
    }

    #[test]
    fn long_diffs_are_cut_at_a_line() {
        let text = "line\n".repeat(10_000);
        let out = cut(&text, 100);
        assert!(out.len() < 140);
        assert!(out.ends_with("more lines"));
    }
}
