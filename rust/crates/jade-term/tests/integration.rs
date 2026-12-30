//! Integration tests for `jade-term`.
//!
//! These run a real PTY + shell — no GUI. To keep them deterministic and
//! independent of the developer's login shell, tests spawn `/bin/sh`
//! explicitly via `create_with_shell`. Production code still defaults to
//! `$SHELL`/`/bin/zsh` (see `TermManager::create`).

use std::path::Path;
use std::time::{Duration, Instant};

use jade_term::{Color, TermEvent, TermManager};
use tokio::sync::mpsc::UnboundedReceiver;

const SH: &str = "/bin/sh";

/// Poll `snapshot` until `pred` holds or `timeout` elapses.
async fn wait_for_snapshot<F>(
    manager: &TermManager,
    id: u32,
    timeout: Duration,
    mut pred: F,
) -> bool
where
    F: FnMut(&jade_term::GridSnapshot) -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(snap) = manager.snapshot(id) {
            if pred(&snap) {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

/// Await a specific `Exited` event (draining Damaged events) or time out.
async fn wait_for_exit(
    events: &mut UnboundedReceiver<TermEvent>,
    id: u32,
    timeout: Duration,
) -> Option<Option<i32>> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Some(TermEvent::Exited { id: eid, code })) if eid == id => return Some(code),
            Ok(Some(_)) => continue, // Damaged / other-instance events
            Ok(None) => return None,
            Err(_) => return None, // timed out
        }
    }
}

/// (a) Spawn with cwd=/tmp, write `printf 'hello-jade-term\n'`, and poll
/// snapshots until the text appears in the grid.
#[tokio::test]
async fn spawn_and_capture_output() {
    let manager = TermManager::new();
    let id = manager
        .create_with_shell(Path::new("/tmp"), Path::new(SH))
        .expect("PTY should be available on this machine");
    assert_eq!(id, 1, "ids start at 1");

    manager.write(id, b"printf 'hello-jade-term\\n'\n");

    let found = wait_for_snapshot(&manager, id, Duration::from_secs(10), |snap| {
        snap.contains_text("hello-jade-term")
    })
    .await;
    assert!(found, "expected 'hello-jade-term' to appear in the grid");

    manager.destroy(id);
}

/// (b) Resize 80x24 -> 120x40 is reflected in snapshot dimensions.
#[tokio::test]
async fn resize_reflected_in_snapshot() {
    let manager = TermManager::new();
    let id = manager
        .create_with_shell(Path::new("/tmp"), Path::new(SH))
        .expect("PTY available");

    let snap = manager.snapshot(id).expect("snapshot");
    assert_eq!((snap.cols, snap.rows), (80, 24), "initial geometry is 80x24");
    assert_eq!(snap.cells.len(), 24);
    assert!(snap.cells.iter().all(|r| r.len() == 80));

    manager.resize(id, 120, 40);

    // Resize is synchronous on the grid, but read via a short poll to be safe.
    let ok = wait_for_snapshot(&manager, id, Duration::from_secs(5), |snap| {
        snap.cols == 120 && snap.rows == 40
    })
    .await;
    assert!(ok, "snapshot should reflect 120x40");

    let snap = manager.snapshot(id).unwrap();
    assert_eq!(snap.cells.len(), 40);
    assert!(snap.cells.iter().all(|r| r.len() == 120));

    manager.destroy(id);
}

/// (c) `exit\n` produces an Exited event with code 0.
#[tokio::test]
async fn exit_reports_code_zero() {
    let manager = TermManager::new();
    let mut events = manager.take_events().expect("event stream");
    let id = manager
        .create_with_shell(Path::new("/tmp"), Path::new(SH))
        .expect("PTY available");

    manager.write(id, b"exit 0\n");

    let code = wait_for_exit(&mut events, id, Duration::from_secs(10)).await;
    assert_eq!(code, Some(Some(0)), "shell exit 0 should report code 0");
}

/// (d) Two instances get ids 1 and 2; destroy(1) leaves 2 usable.
#[tokio::test]
async fn two_instances_ids_and_destroy() {
    let manager = TermManager::new();
    let id1 = manager
        .create_with_shell(Path::new("/tmp"), Path::new(SH))
        .expect("PTY available");
    let id2 = manager
        .create_with_shell(Path::new("/tmp"), Path::new(SH))
        .expect("PTY available");
    assert_eq!(id1, 1);
    assert_eq!(id2, 2);

    manager.destroy(id1);
    assert!(!manager.contains(id1), "instance 1 destroyed");
    assert!(manager.contains(id2), "instance 2 still alive");

    // Instance 2 is still usable.
    manager.write(id2, b"printf 'second-term-ok\\n'\n");
    let found = wait_for_snapshot(&manager, id2, Duration::from_secs(10), |snap| {
        snap.contains_text("second-term-ok")
    })
    .await;
    assert!(found, "instance 2 should still produce output after destroy(1)");

    manager.destroy(id2);
}

/// (f) Terminal queries are answered: a DSR cursor-position query (`ESC[6n`)
/// must produce a reply on the PTY (`ESC[<row>;<col>R`), or interactive TUIs
/// (Ink/Claude Code, vim) hang or mis-layout. `dd` blocks until the 6 reply
/// bytes arrive, so `DSR-OK` only prints if the answerback path works.
#[tokio::test]
async fn dsr_cursor_position_query_is_answered() {
    let manager = TermManager::new();
    let id = manager
        .create_with_shell(Path::new("/tmp"), Path::new(SH))
        .expect("PTY available");

    // Raw-ish mode (`-icanon`) like a real TUI, or the line discipline holds
    // the newline-less reply back from dd. The echoed command line contains
    // "DSR-'OK'" (with quotes), so matching on DSR-OK only hits echo's output.
    manager.write(
        id,
        b"stty -icanon -echo; printf '\\033[6n'; dd bs=1 count=6 >/dev/null 2>&1; stty icanon echo; echo DSR-'OK'\n",
    );

    let found = wait_for_snapshot(&manager, id, Duration::from_secs(10), |snap| {
        snap.contains_text("DSR-OK")
    })
    .await;
    assert!(found, "DSR query should be answered so dd unblocks and DSR-OK prints");

    manager.destroy(id);
}

/// (e) ANSI color: red output yields a cell with fg = Named(1) / Indexed(1).
///
/// We use octal `\033` for the ESC byte, which every POSIX `printf` (and
/// `/bin/sh`) handles identically — the task's `\x1b` is bash-specific.
#[tokio::test]
async fn ansi_red_foreground() {
    let manager = TermManager::new();
    let id = manager
        .create_with_shell(Path::new("/tmp"), Path::new(SH))
        .expect("PTY available");

    manager.write(id, b"printf '\\033[31mred\\033[0m\\n'\n");

    // Find a cell whose foreground is the ANSI "red" slot. The echoed command
    // line also contains "red" but with default fg, so we key on the color.
    let is_red = |c: &Color| matches!(c, Color::Named(1) | Color::Indexed(1));
    let found = wait_for_snapshot(&manager, id, Duration::from_secs(10), |snap| {
        let rows = snap.cells.iter().chain(snap.scrollback.iter());
        rows.flat_map(|r| r.iter()).any(|cell| cell.ch == 'r' && is_red(&cell.fg))
    })
    .await;
    assert!(found, "expected a red-foreground 'r' cell from the ANSI sequence");

    manager.destroy(id);
}

/// A line longer than the width wraps, and the snapshot marks the wrap on the
/// last cell of the first row so a reader can join the two rows again.
#[tokio::test]
async fn wrapped_row_carries_the_wrap_flag() {
    let manager = TermManager::new();
    let id = manager.create_with_shell(Path::new("/tmp"), Path::new(SH)).unwrap();
    manager.resize(id, 40, 10);
    // 30 'a' + 30 'b' = 60 cells at 40 columns: row one ends inside the b's.
    let line = format!("{}{}", "a".repeat(30), "b".repeat(30));
    manager.write(id, format!("printf '%s\\n' {line}\r").as_bytes());
    let found = wait_for_snapshot(&manager, id, Duration::from_secs(10), |snap| {
        snap.scrollback
            .iter()
            .chain(snap.cells.iter())
            .any(|row| row.iter().map(|c| c.ch).collect::<String>().ends_with("bbbbbbbbbb"))
    })
    .await;
    assert!(found, "the printed line never showed up");
    let snap = manager.snapshot(id).unwrap();
    let rows: Vec<&Vec<jade_term::Cell>> = snap.scrollback.iter().chain(snap.cells.iter()).collect();
    // The first printed row (not the echoed command) is all a's then b's and
    // fills every column; it must carry the wrap flag on its last cell.
    let first = rows
        .iter()
        .position(|row| {
            let s: String = row.iter().map(|c| c.ch).collect();
            s.starts_with(&"a".repeat(30)) && s.ends_with("bbbbbbbbbb")
        })
        .expect("first printed row");
    assert!(rows[first][39].flags.wrap, "the last cell of a wrapped row is marked");
    // The continuation row holds the rest and is not itself wrapped.
    let next: String = rows[first + 1].iter().map(|c| c.ch).collect();
    assert!(next.starts_with(&"b".repeat(20)));
    assert!(!rows[first + 1].iter().any(|c| c.flags.wrap));
    // The echoed command line is short and carries no wrap flag anywhere.
    manager.destroy(id);
}

/// `create_with_command` runs one program (no shell) in a PTY. The output of
/// a program that exits at once stays in the snapshot.
#[tokio::test]
async fn create_with_command_runs_a_program() {
    let manager = TermManager::new();
    let mut events = manager.take_events().unwrap();
    let id = manager
        .create_with_command(
            Path::new("/tmp"),
            "/bin/echo",
            &["hello-from-command".to_string()],
            &[],
        )
        .expect("PTY should be available on this machine");
    let code = wait_for_exit(&mut events, id, Duration::from_secs(10)).await;
    assert_eq!(code, Some(Some(0)), "echo exits with code 0");
    let found = wait_for_snapshot(&manager, id, Duration::from_secs(10), |snap| {
        snap.contains_text("hello-from-command")
    })
    .await;
    assert!(found, "expected the echo output to stay in the grid after exit");
    manager.destroy(id);
}

/// The `env` list of `create_with_command` reaches the child.
#[tokio::test]
async fn create_with_command_applies_env() {
    let manager = TermManager::new();
    let id = manager
        .create_with_command(
            Path::new("/tmp"),
            "/usr/bin/env",
            &[],
            &[("JADE_TERM_TEST_VAR".to_string(), "monitor-115200".to_string())],
        )
        .expect("PTY should be available on this machine");
    let found = wait_for_snapshot(&manager, id, Duration::from_secs(10), |snap| {
        snap.contains_text("JADE_TERM_TEST_VAR=monitor-115200")
    })
    .await;
    assert!(found, "expected env to print the custom variable");
    manager.destroy(id);
}

/// `cwd` follows a `cd` in the shell, and an unknown id has no directory.
#[tokio::test]
async fn cwd_follows_the_shell() {
    let start = std::env::temp_dir().canonicalize().unwrap();
    let next = Path::new("/usr/bin");
    let manager = TermManager::new();
    let id = manager.create_with_shell(&start, Path::new(SH)).expect("PTY available");
    let in_dir = |dir: &Path| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while manager.cwd(id).as_deref() != Some(dir) {
            assert!(Instant::now() < deadline, "not in {dir:?}: {:?}", manager.cwd(id));
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    in_dir(&start);
    manager.write(id, b"cd /usr/bin\n");
    in_dir(next);
    manager.destroy(id);
    assert_eq!(manager.cwd(id), None);
}

/// A program that another process starts (a debugger does that) uses the
/// device of `create_tty`: its text comes to the grid, it reads the keys, and
/// Ctrl-C does not close the terminal. The text stays after the program ends.
#[tokio::test]
async fn create_tty_serves_a_program_of_another_process() {
    use std::fs::OpenOptions;
    use std::process::{Command, Stdio};
    let manager = TermManager::new();
    let mut events = manager.take_events().unwrap();
    let (id, device) = manager.create_tty(Path::new("/tmp")).expect("a tty");
    assert!(device.starts_with("/dev"), "{device:?}");
    let open = || -> Stdio {
        OpenOptions::new().read(true).write(true).open(&device).unwrap().into()
    };
    let script = "test -t 1 && echo is-a-tty; read line; echo got-$line";
    let mut child = Command::new(SH)
        .args(["-c", script])
        .stdin(open())
        .stdout(open())
        .stderr(open())
        .spawn()
        .unwrap();
    let has = |text: &'static str| {
        move |snap: &jade_term::GridSnapshot| {
            snap.cells.iter().any(|row| {
                let line: String = row.iter().map(|c| c.ch).collect();
                line.trim_end() == text
            })
        }
    };
    assert!(wait_for_snapshot(&manager, id, Duration::from_secs(5), has("is-a-tty")).await);
    manager.write(id, b"hello\r");
    assert!(wait_for_snapshot(&manager, id, Duration::from_secs(5), has("got-hello")).await);
    assert!(child.wait().unwrap().success());

    manager.write(id, &[0x03]);
    assert_eq!(wait_for_exit(&mut events, id, Duration::from_millis(400)).await, None);
    assert!(has("got-hello")(&manager.snapshot(id).unwrap()));
    manager.destroy(id);
    assert!(!manager.contains(id));
}
