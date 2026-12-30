//! Live tests: a REAL `lldb` runs a small C++ program that `clang++` compiles
//! here. `tests/fake_lldb.rs` and `src/driver_tests.rs` have the tests that
//! start no process under lldb.
//!
//! When the Developer mode of macOS is off, each start under lldb opens a
//! password dialog. So these tests run only when macOS gives the permission
//! without a dialog, or with `JADE_LLDB_LIVE=1`. If not, they print a note.

use std::path::PathBuf;
use std::process::Command;

use jade_debug::{Breakpoint, DebugEvent, LaunchSpec, LldbDriver, LocalVariable, StackFrame};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{sleep, timeout, Duration};

/// `compute` has a line for a breakpoint where `a` is live.
const PROGRAM: &str = r#"int compute(int seed) {
  int a = seed + 1;
  int b = a * 2;      // BREAKPOINT (line 3)
  return b;
}

int main() {
  int r = compute(40);
  return r > 0 ? 0 : 1;
}
"#;
const BREAK_LINE: u32 = 3;

/// One peer of a distributed program: `prog NAME MODE`.
const PEER: &str = r#"#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <pthread.h>
#include <vector>

struct Matrix {
  uint32_t rows, cols;
  size_t elem_size;
  std::vector<char> matrix;
};

int check(const Matrix &m, int rank) {
  int first = m.matrix[0];
  return first + rank; // BREAKPOINT
}

void wait_for_peer(int rank) {
  pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
  pthread_cond_t ready = PTHREAD_COND_INITIALIZER;
  pthread_mutex_lock(&lock);
  puts("waits for a peer");
  fflush(stdout);
  while (rank >= 0)
    pthread_cond_wait(&ready, &lock); // WAIT
}

int main(int argc, char **argv) {
  const char *name = argc > 1 ? argv[1] : "";
  const char *mode = argc > 2 ? argv[2] : "";
  const char *peers = getenv("JADE_PEERS");
  printf("name=[%s] peers=[%s]\n", name, peers ? peers : "");
  fflush(stdout);
  if (!strcmp(mode, "wait"))
    wait_for_peer(7);
  if (!strcmp(mode, "crash"))
    *(volatile int *)16 = 1; // CRASH

  float a[3][4];
  float *p = (float *)malloc(12 * sizeof(float));
  for (int i = 0; i < 12; i++)
    p[i] = a[i / 4][i % 4] = i + 0.5f;
  Matrix local = {512, 512, 1, std::vector<char>(512 * 512, 7)};
  int result = check(local, 2);
  free(p);
  return result;
}
"#;

fn line_of(source: &str, mark: &str) -> u32 {
    let index = source.lines().position(|line| line.contains(mark));
    index.expect("the mark is in the source") as u32 + 1
}

fn tool_available(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// macOS permits a debugger without a dialog. Without the flag `-u`, this
/// command does not open one.
fn permitted_without_dialog() -> bool {
    Command::new("security")
        .args(["authorize", "system.privilege.taskport.debug"])
        .output()
        .is_ok_and(|output| {
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("YES")
        })
}

/// The gate of each live test. `false` after it printed the reason.
fn can_run_live() -> bool {
    if !tool_available("lldb") || !tool_available("clang++") {
        eprintln!("skipping: lldb or clang++ is not available");
        return false;
    }
    if std::env::var("JADE_LLDB_LIVE").is_ok_and(|value| value == "1") || permitted_without_dialog()
    {
        return true;
    }
    eprintln!("skipping: lldb would open a password dialog. Set JADE_LLDB_LIVE=1 to run.");
    false
}

/// A compiled program in its own directory. The drop removes the directory.
struct Program {
    dir: PathBuf,
}

impl Program {
    fn compile(name: &str, source: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("jade-debug-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The debug information has the real path, and `/var` is a link.
        let dir = dir.canonicalize().unwrap();
        std::fs::write(dir.join("prog.cpp"), source).unwrap();
        let status = Command::new("clang++")
            .args(["-O0", "-g", "-std=c++17", "-o", "prog", "prog.cpp"])
            .current_dir(&dir)
            .status()
            .expect("clang++ must start");
        assert!(status.success(), "clang++ must compile the program");
        Program { dir }
    }

    fn spec(&self, args: &[&str]) -> LaunchSpec {
        LaunchSpec {
            program: self.dir.join("prog").display().to_string(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            cwd: self.dir.display().to_string(),
            env: vec![("JADE_PEERS".to_string(), "one two".to_string())],
            breakpoints: vec![Breakpoint::new(
                self.dir.join("prog.cpp").display().to_string(),
                line_of(PEER, "// BREAKPOINT"),
            )],
            tty: None,
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Wait for the next `Stopped` or `Exited`. Returns the `Output` before it.
async fn next_event(rx: &mut UnboundedReceiver<DebugEvent>) -> (String, DebugEvent) {
    let mut output = String::new();
    loop {
        let event = timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("an event must arrive")
            .expect("the channel is open");
        match event {
            DebugEvent::Output(text) => output.push_str(&text),
            event => return (output, event),
        }
    }
}

struct Stop {
    output: String,
    reason: String,
    line: u32,
    frames: Vec<StackFrame>,
    locals: Vec<LocalVariable>,
}

async fn next_stop(rx: &mut UnboundedReceiver<DebugEvent>) -> Stop {
    match next_event(rx).await {
        (
            output,
            DebugEvent::Stopped {
                reason,
                file,
                line,
                frames,
                locals,
            },
        ) => {
            assert!(file.ends_with("prog.cpp"), "the stop is in {file:?}");
            Stop {
                output,
                reason,
                line,
                frames,
                locals,
            }
        }
        (output, other) => panic!("expected a stop, got {other:?} after {output}"),
    }
}

fn local<'a>(locals: &'a [LocalVariable], name: &str) -> &'a LocalVariable {
    let found = locals.iter().find(|local| local.name == name);
    found.unwrap_or_else(|| panic!("no local {name} in {locals:?}"))
}

fn floats(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|b| f32::from_ne_bytes(b.try_into().unwrap()))
        .collect()
}

#[tokio::test]
async fn lldb_end_to_end_breakpoint_step_continue_exit() {
    if !can_run_live() {
        return;
    }
    let program = Program::compile("steps", PROGRAM);
    let (mut driver, mut events) = LldbDriver::new();
    driver
        .start(
            &program.dir.join("prog").display().to_string(),
            &program.dir.display().to_string(),
            &[Breakpoint::new("prog.cpp", BREAK_LINE)],
            &[],
        )
        .await
        .expect("lldb must start the program");

    let stop = next_stop(&mut events).await;
    assert!(stop.reason.contains("breakpoint"), "{}", stop.reason);
    assert_eq!(stop.line, BREAK_LINE);
    assert_eq!(local(&stop.locals, "a").value, "41");

    driver.step_over().await;
    let stop = next_stop(&mut events).await;
    assert!(stop.line > BREAK_LINE, "the line is {}", stop.line);

    driver.continue_().await;
    assert_eq!(next_event(&mut events).await.1, DebugEvent::Exited(0));
    driver.stop().await;
}

#[tokio::test]
async fn lldb_reads_buffers_and_gives_the_terminal_to_the_program() {
    if !can_run_live() {
        return;
    }
    let program = Program::compile("buffers", PEER);
    let mut terminal = Terminal::open();
    let (mut driver, mut events) = LldbDriver::new();
    let mut spec = program.spec(&["node 0"]);
    spec.tty = Some(terminal.path.clone());
    driver
        .launch(&spec)
        .await
        .expect("lldb must start the program");

    let stop = next_stop(&mut events).await;
    assert_eq!(stop.line, line_of(PEER, "// BREAKPOINT"));
    assert_eq!(local(&stop.locals, "rank").value, "2");
    assert!(!stop.output.contains("name=["), "{}", stop.output);
    assert_eq!(terminal.read_line(), "name=[node 0] peers=[one two]");

    // A vector behind a reference.
    let vector = driver.read_buffer("m.matrix", 1 << 20).await.unwrap();
    assert_eq!(vector.bytes, vec![7; 512 * 512]);
    assert_eq!(vector.total_bytes, Some(512 * 512));
    assert_eq!(vector.elem_type.as_deref(), Some("char"));

    // The buffers of the caller.
    let caller = &stop.frames[1];
    assert!(caller.function_name.starts_with("main"), "{caller:?}");
    let locals = driver.select_frame(caller.index).await;
    assert_eq!(local(&locals, "result").type_, "int");
    let expected: Vec<f32> = (0..12).map(|i| i as f32 + 0.5).collect();

    let pointer = driver.read_buffer("p", 1 << 20).await.unwrap();
    assert_eq!(pointer.elem_type.as_deref(), Some("float"));
    assert_eq!(pointer.total_bytes, Some(48));
    assert_eq!(floats(&pointer.bytes), expected);

    let array = driver.read_buffer("a", 1 << 20).await.unwrap();
    assert_eq!(array.extents, [3, 4]);
    assert_eq!(array.total_bytes, Some(48));
    assert_eq!(floats(&array.bytes), expected);

    // An expression, and a pointer into a heap block.
    let part = driver.read_buffer("p + 4", 16).await.unwrap();
    assert_eq!(part.address, pointer.address + 16);
    assert_eq!(floats(&part.bytes), expected[4..8]);

    let error = driver.read_buffer("local", 16).await.unwrap_err();
    assert!(error.contains("has the type `Matrix`"), "{error}");

    driver.continue_().await;
    assert_eq!(next_event(&mut events).await.1, DebugEvent::Exited(9));
    driver.stop().await;
}

#[tokio::test]
async fn lldb_pauses_a_program_that_waits() {
    if !can_run_live() {
        return;
    }
    let program = Program::compile("pause", PEER);
    let (mut driver, mut events) = LldbDriver::new();
    driver
        .launch(&program.spec(&["node 1", "wait"]))
        .await
        .expect("lldb must start the program");

    // The driver gives the text of the program while the program runs.
    let mut output = String::new();
    while !output.contains("waits for a peer\n") {
        match timeout(Duration::from_secs(30), events.recv()).await {
            Ok(Some(DebugEvent::Output(text))) => output.push_str(&text),
            other => panic!("expected output, got {other:?} after {output}"),
        }
    }
    assert!(
        output.contains("name=[node 1] peers=[one two]\n"),
        "{output}"
    );
    sleep(Duration::from_millis(300)).await;

    // A breakpoint in a program that runs does not stop it.
    driver
        .set_breakpoint("prog.cpp", line_of(PEER, "free(p)"))
        .await;
    sleep(Duration::from_millis(500)).await;
    while let Ok(event) = events.try_recv() {
        assert!(matches!(event, DebugEvent::Output(_)), "{event:?}");
    }

    driver.pause().await;
    let stop = next_stop(&mut events).await;
    assert_eq!(stop.reason, "paused");
    assert!(stop.frames[0].index > 0, "{:?}", stop.frames);
    assert!(
        stop.frames[0].function_name.starts_with("wait_for_peer"),
        "{:?}",
        stop.frames
    );
    assert_eq!(local(&stop.locals, "rank").value, "7");

    // It runs again, and the stop of the session ends it.
    driver.continue_().await;
    sleep(Duration::from_millis(300)).await;
    driver.stop().await;
    let event = next_event(&mut events).await.1;
    assert!(matches!(event, DebugEvent::Exited(_)), "{event:?}");
}

#[tokio::test]
async fn lldb_reports_a_crash_as_a_stop() {
    if !can_run_live() {
        return;
    }
    let program = Program::compile("crash", PEER);
    let (mut driver, mut events) = LldbDriver::new();
    driver
        .launch(&program.spec(&["node 2", "crash"]))
        .await
        .expect("lldb must start the program");
    let stop = next_stop(&mut events).await;
    assert!(stop.reason.starts_with("EXC_BAD_ACCESS"), "{}", stop.reason);
    assert_eq!(stop.line, line_of(PEER, "// CRASH"));
    driver.stop().await;
    let event = next_event(&mut events).await.1;
    assert!(matches!(event, DebugEvent::Exited(_)), "{event:?}");
}

/// The purpose of the crate: some peers of one program at the same time. This
/// test never opens dialogs, because it would open four of them.
#[tokio::test]
async fn four_debuggers_run_one_program_at_the_same_time() {
    if !can_run_live() {
        return;
    }
    if !permitted_without_dialog() {
        eprintln!("skipping: lldb would open four password dialogs");
        return;
    }
    let program = Program::compile("four", PEER);
    let mut peers = Vec::new();
    for rank in 0..4 {
        let name = format!("node {rank}");
        let spec = program.spec(&[&name]);
        peers.push(tokio::spawn(async move {
            let (mut driver, mut events) = LldbDriver::new();
            driver
                .launch(&spec)
                .await
                .expect("lldb must start the program");
            let stop = next_stop(&mut events).await;
            assert!(
                stop.output.contains(&format!("name=[{name}]")),
                "{}",
                stop.output
            );
            let vector = driver.read_buffer("m.matrix", 1 << 20).await.unwrap();
            assert_eq!(vector.bytes, vec![7; 512 * 512]);
            driver.continue_().await;
            assert_eq!(next_event(&mut events).await.1, DebugEvent::Exited(9));
            driver.stop().await;
        }));
    }
    for peer in peers {
        peer.await.unwrap();
    }
}

/// The terminal of the caller.
struct Terminal {
    master: std::fs::File,
    /// Keeps the terminal alive when the program ends.
    _slave: std::fs::File,
    path: String,
}

impl Terminal {
    fn open() -> Self {
        use std::os::fd::FromRawFd;
        let (mut master, mut slave) = (-1, -1);
        let mut name = [0 as libc::c_char; 128];
        // SAFETY: the pointers are valid, and the null pointers select the
        // default modes and the default size.
        let status = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                name.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(status, 0, "openpty: {}", std::io::Error::last_os_error());
        // SAFETY: the descriptors are new, and `name` ends with a zero.
        unsafe {
            Terminal {
                master: std::fs::File::from_raw_fd(master),
                _slave: std::fs::File::from_raw_fd(slave),
                path: std::ffi::CStr::from_ptr(name.as_ptr())
                    .to_string_lossy()
                    .into_owned(),
            }
        }
    }

    /// The next line. The program wrote it before the call.
    fn read_line(&mut self) -> String {
        use std::io::Read;
        let mut line = Vec::new();
        let mut byte = [0];
        while !line.ends_with(b"\n") {
            self.master.read_exact(&mut byte).unwrap();
            line.push(byte[0]);
        }
        String::from_utf8(line).unwrap().trim_end().to_string()
    }
}

/// A driver without a session ignores the control calls. No lldb is necessary.
#[tokio::test]
async fn control_methods_noop_without_session() {
    let (mut driver, _events) = LldbDriver::new();
    driver.set_breakpoint("x.cpp", 1).await;
    driver.remove_breakpoint("x.cpp", 1).await;
    driver.continue_().await;
    driver.step_over().await;
    driver.step_into().await;
    driver.step_out().await;
    driver.pause().await;
    assert!(driver.select_frame(0).await.is_empty());
    assert!(driver.get_var_children("foo").await.is_empty());
    assert!(driver.read_buffer("foo", 16).await.is_err());
    driver.stop().await;
}

/// The futures must work on a task of tokio behind a shared lock.
#[test]
fn the_futures_are_send() {
    fn send<T: Send>(_: &T) {}
    let (driver, _events) = LldbDriver::new();
    let driver = std::sync::Arc::new(tokio::sync::Mutex::new(driver));
    send(&async move {
        let mut driver = driver.lock().await;
        let _ = driver.launch(&LaunchSpec::default()).await;
        driver.pause().await;
        driver.select_frame(0).await;
        let _ = driver.read_buffer("m", 1).await;
        driver.stop().await;
    });
}
