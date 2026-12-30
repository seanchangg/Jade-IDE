//! Protocol tests with a fake lldb: a shell script that acts like lldb on
//! pipes. It echoes each command when it reads it, and it has no prompt while
//! it waits. These tests start no process under a debugger, so they always run.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jade_debug::{Breakpoint, DebugEvent, LaunchSpec, LldbDriver};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;

/// The common part of each script. A test gives the function `on_command`.
const PRELUDE: &str = r##"#!/bin/bash
echo $$ > "$0.pid"
prompt='(lldb) '
stopped() {
  printf 'Process 71 stopped\n* thread #1, queue = '\''com.apple.main-thread'\'', stop reason = %s\n    frame #0: 0x0000000100000f2c prog`main at prog.cpp:5:3\nTarget 0: (prog) stopped.\n' "$1"
}
backtrace() {
  printf '* thread #1, queue = '\''com.apple.main-thread'\'', stop reason = %s\n' "$1"
  printf '  * frame #0: 0x0000000100000f2c prog`work(n=3) at prog.cpp:5:3\n'
  printf '    frame #1: 0x0000000100000f80 prog`main at prog.cpp:9:3\n    frame #2: 0x0000000196ffdd54 dyld`start + 7184\n'
}
launched() { echo "Process 71 launched: '/tmp/prog' (arm64)"; }
exited() { echo "Process 71 exited with status = $1 (0x0000000$1) $2"; }
"##;

const MAIN_LOOP: &str = r##"
echo '(lldb) target create "prog"'
echo "Current executable set to 'prog' (arm64)."
while IFS= read -r line; do
  printf '%s%s\n' "$prompt" "$line"
  printf '%s\n' "$line" >> "$0.log"
  case "$line" in
    'settings set prompt '*) prompt='JADE_LLDB> ' ;;
    '#'* | 'settings '*) ;;
    quit) exit 0 ;;
    *)
      if [[ $line =~ ^process\ launch\ -i\ \"([^\"]+)\" ]]; then tty=${BASH_REMATCH[1]}; fi
      on_command "$line" ;;
  esac
done
"##;

/// A script in its own directory. The drop removes the directory.
struct Fake {
    dir: PathBuf,
    script: PathBuf,
}

impl Fake {
    fn new(name: &str, on_command: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("jade-fake-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("lldb");
        std::fs::write(&script, format!("{PRELUDE}{on_command}{MAIN_LOOP}")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        Fake { dir, script }
    }

    fn driver(&self) -> (LldbDriver, UnboundedReceiver<DebugEvent>) {
        LldbDriver::with_program(self.script.display().to_string())
    }

    fn spec(&self) -> LaunchSpec {
        LaunchSpec {
            program: "prog".to_string(),
            cwd: self.dir.display().to_string(),
            ..LaunchSpec::default()
        }
    }

    /// The commands that the script read, without the markers and settings.
    fn commands(&self) -> Vec<String> {
        std::fs::read_to_string(self.with("log"))
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.starts_with('#') && !line.starts_with("settings "))
            .map(str::to_string)
            .collect()
    }

    fn with(&self, extension: &str) -> PathBuf {
        self.script.with_extension(extension)
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn is_alive(pid_file: &Path) -> bool {
    let pid = std::fs::read_to_string(pid_file).unwrap();
    std::process::Command::new("ps")
        .args(["-p", pid.trim()])
        .output()
        .unwrap()
        .status
        .success()
}

/// Wait for the next `Stopped` or `Exited`. Returns the `Output` before it.
async fn next_event(rx: &mut UnboundedReceiver<DebugEvent>) -> (String, DebugEvent) {
    let mut output = String::new();
    loop {
        let event = timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("an event must arrive")
            .expect("the channel is open");
        match event {
            DebugEvent::Output(text) => output.push_str(&text),
            event => return (output, event),
        }
    }
}

/// All events until the driver is quiet, without `Output`.
async fn more_events(rx: &mut UnboundedReceiver<DebugEvent>) -> Vec<DebugEvent> {
    let mut events = Vec::new();
    while let Ok(Some(event)) = timeout(Duration::from_millis(400), rx.recv()).await {
        if !matches!(event, DebugEvent::Output(_)) {
            events.push(event);
        }
    }
    events
}

fn reason(event: &DebugEvent) -> &str {
    match event {
        DebugEvent::Stopped { reason, .. } => reason,
        other => panic!("expected a stop, got {other:?}"),
    }
}

/// Slow replies must not mix. The program text and the asynchronous text of
/// lldb are the only output.
#[tokio::test]
async fn slow_replies_stay_with_their_commands() {
    let fake = Fake::new(
        "slow",
        r#"
on_command() {
  case "$1" in
    'process launch'*)
      launched
      printf 'program €\nno line break' > "$tty"
      (sleep 0.3; stopped 'breakpoint 1.1') & ;;
    bt*) sleep 0.3; echo '* thread #1, stop reason = breakpoint 1.1'; sleep 0.4
      echo '  * frame #0: 0x1 prog`work(n=3) at prog.cpp:5:3'; sleep 0.3 ;;
    'frame variable -T') sleep 0.4; echo '(int) n = 3'; sleep 0.4; echo '(float *) p = 0x0000600000010000' ;;
    next) (sleep 0.2; stopped 'step over') & ;;
  esac
}"#,
    );
    let (mut driver, mut events) = fake.driver();
    let mut spec = fake.spec();
    spec.breakpoints = vec![Breakpoint::new("/a b/prog.cpp", 5)];
    driver.launch(&spec).await.unwrap();

    let (output, event) = next_event(&mut events).await;
    // The two sources of the text have no order.
    let (program, lldb) = ("program €\nno line break", "Process 71 stopped\n");
    assert!(
        output.contains(program) && output.contains(lldb),
        "{output}"
    );
    for noise in [
        "JADE_LLDB",
        "jade-done",
        "settings",
        "launched",
        "bt",
        "(int)",
    ] {
        assert!(!output.contains(noise), "{noise} in {output}");
    }
    let DebugEvent::Stopped {
        reason,
        file,
        line,
        frames,
        locals,
    } = event
    else {
        panic!("expected a stop, got {event:?}");
    };
    assert_eq!(reason, "breakpoint 1.1");
    assert_eq!((file.as_str(), line, frames.len()), ("prog.cpp", 5, 1));
    let names: Vec<_> = locals.iter().map(|local| local.name.as_str()).collect();
    assert_eq!(names, ["n", "p"]);

    driver.step_over().await;
    assert_eq!(next_event(&mut events).await.1, {
        DebugEvent::Stopped {
            reason: "breakpoint 1.1".to_string(),
            file,
            line,
            frames,
            locals,
        }
    });
    assert_eq!(more_events(&mut events).await, []);
    assert_eq!(
        fake.commands()[0],
        r#"breakpoint set --file "/a b/prog.cpp" --line 5"#
    );
    driver.stop().await;
}

/// A stop in the reply of another command gives one event, and the reply is
/// still correct.
#[tokio::test]
async fn a_stop_in_another_reply_gives_one_event() {
    let fake = Fake::new(
        "stop-in-reply",
        r#"
on_command() {
  case "$1" in
    'process launch'*) launched ;;
    'breakpoint list') echo 'Current breakpoints:'; stopped 'signal SIGABRT'
      echo "4: file = '/a/prog.cpp', line = 7, exact_match = 0, locations = 1" ;;
    bt*) backtrace 'signal SIGABRT' ;;
    'frame select'*) echo '* thread #1, stop reason = signal SIGABRT'; echo '    frame #1: 0x1 prog`main at prog.cpp:9:3' ;;
    'frame variable -T') echo '(const char *) s = 0x0000000100000fa0 "Process 71 stopped"' ;;
  esac
}"#,
    );
    let (mut driver, mut events) = fake.driver();
    driver.launch(&fake.spec()).await.unwrap();
    driver.remove_breakpoint("/a/prog.cpp", 7).await;
    let (output, event) = next_event(&mut events).await;
    assert_eq!(reason(&event), "signal SIGABRT");
    assert!(output.ends_with("Target 0: (prog) stopped.\n"), "{output}");
    assert_eq!(driver.select_frame(1).await.len(), 1);
    assert_eq!(more_events(&mut events).await, []);
    assert!(fake.commands().contains(&"breakpoint delete 4".to_string()));
    driver.stop().await;
}

/// The locals belong to the first frame with source.
#[tokio::test]
async fn a_pause_in_a_system_call_selects_the_first_frame_with_source() {
    let fake = Fake::new(
        "pause",
        r#"
frame=0
on_command() {
  case "$1" in
    'process launch'*) launched ;;
    'process interrupt') (sleep 0.2; stopped 'signal SIGSTOP') & ;;
    continue) echo 'Process 71 resuming'; (sleep 0.2; stopped 'signal SIGSTOP') & ;;
    bt*) frame=0
      echo '* thread #1, stop reason = signal SIGSTOP'
      echo '  * frame #0: 0x0000000196ffdd54 libsystem_kernel.dylib`__psynch_cvwait + 8'
      echo '    frame #1: 0x0000000196ffdd54 libsystem_pthread.dylib`_pthread_cond_wait + 984'
      echo '    frame #2: 0x0000000100000f80 prog`wait_for_peer(rank=1) at prog.cpp:21:3 [opt]'
      echo '    frame #3: 0x0000000100000f90 prog`main at prog.cpp:40:3' ;;
    'frame select '*) frame=${1#frame select }; echo "frame #$frame: 0x1 prog\`f at prog.cpp:21:3" ;;
    'frame variable -T') echo "(int) of_frame = $frame" ;;
  esac
}"#,
    );
    let (mut driver, mut events) = fake.driver();
    driver.launch(&fake.spec()).await.unwrap();
    driver.pause().await;
    let DebugEvent::Stopped {
        reason: why,
        file,
        line,
        frames,
        locals,
    } = next_event(&mut events).await.1
    else {
        panic!("expected a stop");
    };
    assert_eq!(why, "paused");
    assert_eq!((file.as_str(), line, frames[0].index), ("prog.cpp", 21, 2));
    assert_eq!(locals[0].value, "2");
    assert_eq!(driver.select_frame(3).await[0].value, "3");

    // A pause of a stopped program does nothing.
    driver.pause().await;
    assert_eq!(more_events(&mut events).await, []);

    // The same signal without an interrupt of the driver is not a pause.
    driver.continue_().await;
    assert_eq!(reason(&next_event(&mut events).await.1), "signal SIGSTOP");
    driver.stop().await;
}

/// `Exited` comes once per launch, with the text of the program before it.
#[tokio::test]
async fn each_launch_gives_one_exit() {
    let fake = Fake::new(
        "exit",
        r#"
on_command() {
  case "$1" in
    'process launch'*) launched; stopped 'breakpoint 1.1' ;;
    bt*) backtrace 'breakpoint 1.1' ;;
    continue) printf 'the end' > "$tty"; echo 'Process 71 resuming'; exited 3 '' ;;
  esac
}"#,
    );
    let (mut driver, mut events) = fake.driver();
    for _ in 0..2 {
        driver.launch(&fake.spec()).await.unwrap();
        assert_eq!(reason(&next_event(&mut events).await.1), "breakpoint 1.1");
        driver.continue_().await;
        let (output, event) = next_event(&mut events).await;
        assert_eq!(event, DebugEvent::Exited(3));
        assert!(output.contains("the end"), "{output}");

        // All methods are no-ops now, and they return.
        let calls = async {
            driver.continue_().await;
            driver.pause().await;
            driver.set_breakpoint("prog.cpp", 1).await;
            assert!(driver.select_frame(0).await.is_empty());
            assert!(driver.read_buffer("m", 16).await.is_err());
        };
        timeout(Duration::from_secs(3), calls).await.unwrap();
        assert_eq!(more_events(&mut events).await, []);
    }
    driver.stop().await;
    assert_eq!(more_events(&mut events).await, []);
}

#[tokio::test]
async fn a_failed_launch_gives_the_error_and_a_new_launch_works() {
    let fake = Fake::new(
        "failed",
        r#"
on_command() {
  case "$1" in
    'process launch'*)
      if [ -e "$0.ok" ]; then launched; else
        sleep 0.4
        echo 'error: process exited with status -1 (Not allowed to attach to process.' >&2
        echo 'Look in the console messages.)' >&2
      fi ;;
  esac
}"#,
    );
    let (mut driver, mut events) = fake.driver();
    let error = driver.launch(&fake.spec()).await.unwrap_err().to_string();
    assert_eq!(
        error,
        "process exited with status -1 (Not allowed to attach to process.\nLook in the console messages.)"
    );
    assert!(driver.read_buffer("m", 16).await.is_err());
    std::fs::write(fake.with("ok"), "").unwrap();
    driver.launch(&fake.spec()).await.unwrap();
    driver.stop().await;
    // Only the second launch gives an exit.
    assert_eq!(more_events(&mut events).await, [DebugEvent::Exited(0)]);

    let mut spec = fake.spec();
    spec.args = vec!["a\nprocess kill".to_string()];
    let error = driver.launch(&spec).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

/// The caller aborts the task while the password dialog is open.
#[tokio::test]
async fn a_cancelled_launch_kills_lldb() {
    let fake = Fake::new(
        "cancel",
        r#"
on_command() {
  case "$1" in
    'process launch'*) if [ -e "$0.ok" ]; then launched; else touch "$0.waits"; sleep 30; fi ;;
  esac
}"#,
    );
    let (driver, mut events) = fake.driver();
    let driver = std::sync::Arc::new(tokio::sync::Mutex::new(driver));
    let task = {
        let (driver, spec) = (driver.clone(), fake.spec());
        tokio::spawn(async move { driver.lock().await.launch(&spec).await })
    };
    while !fake.with("waits").exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(is_alive(&fake.with("pid")));
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let deadline = Instant::now() + Duration::from_secs(5);
    while is_alive(&fake.with("pid")) {
        assert!(Instant::now() < deadline, "lldb must die");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(more_events(&mut events).await, []);

    std::fs::write(fake.with("ok"), "").unwrap();
    let mut driver = driver.lock().await;
    driver.launch(&fake.spec()).await.unwrap();
    driver.stop().await;
}

/// The reply of a command with a timeout is not the reply of the next command.
#[tokio::test]
async fn a_late_reply_is_dropped() {
    let fake = Fake::new(
        "late",
        r#"
on_command() {
  case "$1" in
    'process launch'*) launched; stopped 'breakpoint 1.1' ;;
    bt*) backtrace 'breakpoint 1.1' ;;
    'frame variable -T -P 1 -- slow') sleep 1; echo '(int *) slow = 0x1 {'; echo '  (int) *slow = 1'; echo '}' ;;
    'frame variable -T -P 1 -- fast') echo '(int *) fast = 0x2 {'; echo '  (int) *fast = 2'; echo '}' ;;
  esac
}"#,
    );
    let (mut driver, mut events) = fake.driver();
    driver.set_timeouts(Duration::from_millis(700), Duration::from_secs(20));
    driver.launch(&fake.spec()).await.unwrap();
    next_event(&mut events).await;
    assert!(driver.get_var_children("slow").await.is_empty());
    let children = driver.get_var_children("fast").await;
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].value, "2");
    driver.stop().await;
}

/// lldb dies, or it does not answer: no method hangs.
#[tokio::test]
async fn a_dead_or_a_stuck_lldb_does_not_block_the_driver() {
    let fake = Fake::new(
        "dead",
        r#"
on_command() {
  case "$1" in
    'process launch'*) launched ;;
    next) kill -9 $$ ;;
    step) sleep 30 ;;
  esac
}"#,
    );
    let (mut driver, mut events) = fake.driver();
    driver.launch(&fake.spec()).await.unwrap();
    timeout(Duration::from_secs(3), driver.step_over())
        .await
        .unwrap();
    assert_eq!(next_event(&mut events).await.1, DebugEvent::Exited(-1));

    driver.launch(&fake.spec()).await.unwrap();
    let started = Instant::now();
    let _ = timeout(Duration::from_millis(200), driver.step_into()).await;
    driver.stop().await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(next_event(&mut events).await.1, DebugEvent::Exited(-1));
    assert_eq!(more_events(&mut events).await, []);
}

/// Much text of the program arrives fast, complete, and as valid text.
#[tokio::test]
async fn much_program_output_is_fast_and_complete() {
    let fake = Fake::new(
        "output",
        r#"
on_command() {
  case "$1" in
    'process launch'*) launched
      (awk 'BEGIN { for (i = 0; i < 100000; i++) print "line € " i }' > "$tty"; exited 0 '') & ;;
  esac
}"#,
    );
    let (mut driver, mut events) = fake.driver();
    let started = Instant::now();
    driver.launch(&fake.spec()).await.unwrap();
    let (output, event) = next_event(&mut events).await;
    assert_eq!(event, DebugEvent::Exited(0));
    let lines: Vec<_> = output
        .lines()
        .filter(|line| line.starts_with("line € "))
        .collect();
    assert_eq!(lines.len(), 100_000);
    assert_eq!(lines[99_999], "line € 99999");
    assert!(!output.contains(char::REPLACEMENT_CHARACTER));
    assert!(started.elapsed() < Duration::from_secs(10));
    driver.stop().await;
}

/// The caller gives the terminal, so the driver does not read it.
#[tokio::test]
async fn the_program_gets_the_terminal_of_the_caller() {
    let fake = Fake::new(
        "tty",
        "on_command() { case \"$1\" in 'process launch'*) launched ;; esac; }",
    );
    let (mut driver, _events) = fake.driver();
    let mut spec = fake.spec();
    spec.tty = Some("/dev/ttys \"9".to_string());
    driver.launch(&spec).await.unwrap();
    assert_eq!(
        fake.commands(),
        [r#"process launch -i "/dev/ttys \"9" -o "/dev/ttys \"9" -e "/dev/ttys \"9""#]
    );
    driver.stop().await;
}

/// The commands that need a process. The static tests prove the other ones.
#[tokio::test]
async fn buffers_of_a_live_program() {
    let fake = Fake::new(
        "buffers",
        r#"
number=0
result() { echo "(unsigned long long) \$$number = $1"; number=$((number + 1)); }
on_command() {
  case "$1" in
    'process launch'*) launched; stopped 'breakpoint 1.1' ;;
    bt*) backtrace 'breakpoint 1.1' ;;
    'frame variable -d'*' -- data') echo '0x000000016fdfe7d8: (float *) data = 0x0000600000010000' ;;
    'frame variable -d'*' -- stack') echo '0x000000016fdfe7d8: (float *) stack = 0x000000016fdfe7d0' ;;
    'frame variable -d'*' -- buffer') echo '0x000000016fdfe7d8: (MTL::Buffer *) buffer = 0x0000600002f3c000' ;;
    'frame variable -d'*' -- private_buffer') echo '0x000000016fdfe7d8: (id<MTLBuffer>) private_buffer = 0x0000600002f3d000' ;;
    'frame variable -d'*' -- m.matrix') cat <<'END'
0x000000016fdfe7d8: (std::vector<char>) m.matrix = {
0x000000016fdfe7d8:   (std::vector<char>::pointer) __begin_ = 0x0000000138008000 "\U00000001"{...}
0x000000016fdfe7e0:   (std::vector<char>::pointer) __end_ = 0x0000000138048000 ""{...}
0x000000016fdfe7e8:   (std::vector<char>::(anonymous struct))  ={...}
}
END
      ;;
    'frame variable -d'*) echo "error: no variable named 'x' found in this frame" ;;
    *'malloc_size((const void *)0x600000010000)') result 48 ;;
    *'malloc_size('*) result 0 ;;
    'expression -l objc++'*0x600002f3c000*) echo '(unsigned long long[2]) $5 = ([0] = 4563402752, [1] = 64)' ;;
    'expression -l objc++'*) echo '(unsigned long long[2]) $6 = ([0] = 0, [1] = 64)' ;;
    'expression -d'*' -- x + 1') printf '      ^\n      error: use of undeclared identifier '\''x'\''\n' ;;
    'memory read'*)
      [[ $1 =~ --outfile\ \"([^\"]+)\"\ --count\ ([0-9]+)\ --\ (0x[0-9a-f]+)$ ]]
      file=${BASH_REMATCH[1]} count=${BASH_REMATCH[2]} address=${BASH_REMATCH[3]}
      if [ $address = 0x16fdfe7d0 ] && [ $count -gt 6192 ]; then
        echo "error: memory read failed for $address"
      else
        head -c $count /dev/zero > "$file"; echo "$count bytes written to '$file'"
      fi ;;
  esac
}"#,
    );
    let (mut driver, mut events) = fake.driver();
    driver.launch(&fake.spec()).await.unwrap();
    next_event(&mut events).await;

    let data = driver.read_buffer("data", 1024).await.unwrap();
    assert_eq!((data.address, data.bytes.len()), (0x6000_0001_0000, 48));
    assert_eq!(data.total_bytes, Some(48));
    assert_eq!(data.elem_type.as_deref(), Some("float"));

    // Not a heap block. The second read ends at the end of the page.
    let stack = driver.read_buffer("stack", 1 << 20).await.unwrap();
    assert_eq!((stack.bytes.len(), stack.total_bytes), (6192, None));

    let matrix = driver.read_buffer("m.matrix", 1 << 20).await.unwrap();
    assert_eq!(
        (matrix.address, matrix.bytes.len()),
        (0x1_3800_8000, 262_144)
    );
    assert_eq!(matrix.elem_type.as_deref(), Some("char"));

    let metal = driver.read_buffer("buffer", 1 << 20).await.unwrap();
    assert_eq!((metal.address, metal.bytes.len()), (4_563_402_752, 64));
    assert_eq!((metal.elem_type, metal.total_bytes), (None, Some(64)));
    let error = driver.read_buffer("private_buffer", 64).await.unwrap_err();
    assert!(error.contains("private storage"), "{error}");

    let error = driver.read_buffer("x\n+ 1", 16).await.unwrap_err();
    assert_eq!(error, "use of undeclared identifier 'x'");
    assert!(!fake.commands().contains(&"+ 1".to_string()));

    // The program runs again: the values are not current.
    driver.continue_().await;
    let error = driver.read_buffer("data", 16).await.unwrap_err();
    assert!(error.contains("Pause it"), "{error}");
    driver.stop().await;
}
