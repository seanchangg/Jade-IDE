//! Process helpers for the embedded drivers: program lookup, a streamed run
//! with merged stdout and stderr, and captured runs with a timeout.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

use crate::compile::OutputSink;

/// Environment variables to set on a child, on top of the inherited ones.
pub(crate) type Env = Vec<(String, String)>;

/// The captured result of a short tool run. stderr is read but not kept.
pub(crate) struct Captured {
    pub code: i32,
    pub stdout: String,
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Find `name` in the directories of `path_var`, then in `fallbacks` (full
/// paths). The GUI app does not get the shell PATH, so the fallbacks matter.
pub(crate) fn find_program(
    name: &str,
    path_var: Option<&OsStr>,
    fallbacks: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(path_var) = path_var {
        for dir in std::env::split_paths(path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    fallbacks.iter().find(|p| is_executable(p)).cloned()
}

/// Read one line from a pipe. `None` at the end of the pipe. Invalid UTF-8
/// does not stop the read, so the child never blocks on a full pipe.
///
/// A `select!` can cancel this call. The bytes that the cancelled call read
/// stay in `buf`, and a later call that gets EOF returns `Ok(0)` for them.
/// Thus the decision uses `buf`, not the byte count.
async fn next_chunk<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut Vec<u8>,
) -> Option<String> {
    let _ = reader.read_until(b'\n', buf).await;
    if buf.is_empty() {
        return None;
    }
    let mut line = String::from_utf8_lossy(buf).into_owned();
    buf.clear();
    if !line.ends_with('\n') {
        line.push('\n');
    }
    Some(line)
}

/// Run `program`, stream merged stdout and stderr to `out` line by line, and
/// return the exit code and the full output. A start failure gives code -1.
pub(crate) async fn run_streaming(
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
    out: &OutputSink,
) -> (i32, String) {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("Failed to start {}: {e}\n", program.display());
            let _ = out.send(msg.clone());
            return (-1, msg);
        }
    };
    let mut so = BufReader::new(child.stdout.take().expect("piped"));
    let mut se = BufReader::new(child.stderr.take().expect("piped"));
    let (mut so_buf, mut se_buf) = (Vec::new(), Vec::new());
    let (mut so_done, mut se_done) = (false, false);
    let mut output = String::new();

    // `read_until` keeps partial bytes in the buffer when the other branch
    // wins, so the buffers persist across the loop.
    while !(so_done && se_done) {
        let line = tokio::select! {
            l = next_chunk(&mut so, &mut so_buf), if !so_done => {
                if l.is_none() { so_done = true; }
                l
            }
            l = next_chunk(&mut se, &mut se_buf), if !se_done => {
                if l.is_none() { se_done = true; }
                l
            }
        };
        if let Some(line) = line {
            output.push_str(&line);
            let _ = out.send(line);
        }
    }

    let code = child.wait().await.ok().and_then(|s| s.code()).unwrap_or(-1);
    (code, output)
}

/// Run `program` and capture its output. `None` when it does not start or
/// runs longer than `timeout` (the child is then killed).
pub(crate) async fn run_capture(
    program: &Path,
    args: &[String],
    cwd: Option<&Path>,
    env: &[(String, String)],
    timeout: Duration,
) -> Option<Captured> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let child = cmd.spawn().ok()?;
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    Some(Captured {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    })
}

/// The blocking form of [`run_capture`], for the sync trait methods.
pub(crate) fn run_capture_blocking(
    program: &Path,
    args: &[String],
    env: &[(String, String)],
    timeout: Duration,
) -> Option<Captured> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null());
    let output = crate::util::output_with_timeout(cmd, timeout)?;
    Some(Captured {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_program_uses_path_then_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("tool");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path_var = std::env::join_paths([Path::new("/nonexistent"), dir.path()]).unwrap();
        assert_eq!(
            find_program("tool", Some(&path_var), &[]),
            Some(tool.clone())
        );
        assert_eq!(
            find_program(
                "tool",
                None,
                &[PathBuf::from("/nonexistent/tool"), tool.clone()]
            ),
            Some(tool)
        );
        assert_eq!(find_program("absent", Some(&path_var), &[]), None);
    }

    #[tokio::test]
    async fn streaming_merges_both_pipes() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let args = vec![
            "-c".to_string(),
            "echo out; echo err 1>&2; printf 'no newline'; exit 3".to_string(),
        ];
        let (code, output) =
            run_streaming(Path::new("/bin/sh"), &args, Path::new("/"), &[], &tx).await;
        assert_eq!(code, 3);
        assert!(output.contains("out\n"));
        assert!(output.contains("err\n"));
        assert!(output.contains("no newline\n"));
        drop(tx);
        let mut lines = Vec::new();
        while let Some(l) = rx.recv().await {
            lines.push(l);
        }
        assert_eq!(lines.len(), 3);
    }
}
