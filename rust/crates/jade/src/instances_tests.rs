//! Tests of the Instances window: the window with real keys and presses, a
//! real build with many real programs, and real debuggers.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{point, px, Bounds, Entity, Modifiers, Pixels, TestAppContext, VisualTestContext};
use jade_debug::{BufferData, DebugEvent, LldbDriver, LocalVariable, StackFrame};
use jade_term::GridSnapshot;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::Mutex as AsyncMutex;

use crate::app::{AppDeps, AppEvent, JadeApp};
use crate::debug::DebugStatus;
use crate::debug_control::{DebugReply, DebugStep, DebugTarget};
use crate::instances::{
    Input, InstanceEvent, InstanceId, Phase, Program, SavedInstance, SavedInstances,
};
use crate::interaction_tests::{test_deps, test_workspace};
use crate::matrix::{named_shape, Dtype, Matrix, Shape, MAX_BYTES};
use crate::panels::term_panes::SavedNode;

// ── The window ────────────────────────────────────────────────────────────────

/// The app with an open file, and its Instances window.
fn open(cx: &mut TestAppContext) -> (Entity<JadeApp>, VisualTestContext, PathBuf) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, main) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(main, |app, _w, cx| {
        app.open_file(file);
        app.open_instances(cx);
    });
    main.run_until_parked();
    let handle = app
        .read_with(main, |app, _| app.instances.window)
        .expect("the window is open");
    let window = VisualTestContext::from_window(handle.into(), cx);
    window.run_until_parked();
    (app, window, dir)
}

fn find(cx: &mut VisualTestContext, name: String) -> Option<Bounds<Pixels>> {
    cx.debug_bounds(Box::leak(name.into_boxed_str()))
}

fn click(cx: &mut VisualTestContext, name: impl Into<String>) {
    let name = name.into();
    let at = find(cx, name.clone()).unwrap_or_else(|| panic!("{name} is not on screen"));
    cx.simulate_click(at.center(), Modifiers::default());
    cx.run_until_parked();
}

fn order(app: &Entity<JadeApp>, cx: &VisualTestContext) -> Vec<InstanceId> {
    app.read_with(cx, |app, _| app.instances.order())
}

fn send(app: &Entity<JadeApp>, cx: &mut VisualTestContext, event: InstanceEvent) {
    app.update(cx, |app, cx| {
        app.apply_app_event(AppEvent::Instance(event));
        cx.notify();
    });
    cx.run_until_parked();
}

#[gpui::test]
fn panes_take_flags_split_and_come_back(cx: &mut TestAppContext) {
    let (app, mut win, dir) = open(cx);
    let cx = &mut win;
    // The first pane has the open file, and its flags have the keyboard.
    cx.simulate_input("--world-size {n} --name node{i}");
    let first = order(&app, cx)[0];
    app.read_with(cx, |app, _| {
        let pane = app.instances.get(first).unwrap();
        assert_eq!(pane.file, Some(dir.join("main.cpp")));
        assert_eq!(pane.args.text(), "--world-size {n} --name node{i}");
        assert!(!pane.debug_mode);
    });

    // Three more panes make a grid of 2 × 2, all with the same settings.
    cx.simulate_keystrokes("cmd-t cmd-t cmd-t");
    assert_eq!(order(&app, cx).len(), 4);
    let at: Vec<_> = (0..4)
        .map(|i| find(cx, format!("inst-pane-{i}")).unwrap())
        .collect();
    let columns = at.iter().filter(|b| b.origin.x < px(10.)).count();
    let rows = at.iter().filter(|b| b.origin.y < px(60.)).count();
    assert_eq!((columns, rows), (2, 2), "{at:?}");
    app.read_with(cx, |app, _| {
        let same = |i: &crate::instances::Instance| i.args.text().ends_with("node{i}");
        assert!(app.instances.iter().all(same));
    });

    // Each pane has its own mode.
    let ids = order(&app, cx);
    click(cx, format!("inst-{}-mode-debug", ids[1]));
    app.read_with(cx, |app, _| {
        let modes: Vec<_> = ids
            .iter()
            .map(|id| app.instances.get(*id).unwrap().debug_mode)
            .collect();
        assert_eq!(modes, [false, true, false, false]);
        assert_eq!(app.instances.front, ids[1]);
    });

    // The program menu, with the keyboard.
    cx.simulate_keystrokes("cmd-p");
    let peer = dir.join("net").join("peer.cpp");
    send(
        &app,
        cx,
        InstanceEvent::Programs(vec![dir.join("main.cpp"), peer.clone()]),
    );
    assert!(find(cx, "inst-menu".into()).is_some());
    cx.simulate_input("peer");
    cx.simulate_keystrokes("enter");
    assert!(find(cx, "inst-menu".into()).is_none());
    app.read_with(cx, |app, _| {
        assert_eq!(
            app.instances.get(ids[1]).unwrap().file.as_ref(),
            Some(&peer)
        );
        assert_eq!(app.instances.input, Input::Text);
    });
    // The same menu, with the mouse. The first row is the terminal command.
    click(cx, format!("inst-{}-program", ids[2]));
    click(cx, "inst-choice-0");
    cx.simulate_input("tail -f log");
    app.read_with(cx, |app, _| {
        let pane = app.instances.get(ids[2]).unwrap();
        assert_eq!(pane.program, Program::Command);
        assert_eq!(pane.command.text(), "tail -f log");
        assert!(pane.args.text().ends_with("node{i}"), "the flags stay");
    });

    // Zoom shows one pane. A closed pane gives its place to the others.
    cx.simulate_keystrokes("cmd-shift-enter");
    assert!(find(cx, "inst-pane-0".into()).is_none());
    cx.simulate_keystrokes("cmd-shift-enter cmd-w");
    assert_eq!(order(&app, cx).len(), 3);

    // The settings are in `workspace.json` and make the same panes again.
    app.read_with(cx, |app, _| app.save_ui_state());
    let saved = crate::workspace_state::load(&dir).instances.unwrap();
    assert_eq!(saved.panes.len(), 3);
    app.read_with(cx, |app, _| assert_eq!(app.instances.save(), Some(saved)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui::test]
fn a_divider_gives_space_to_a_pane(cx: &mut TestAppContext) {
    let (app, mut win, dir) = open(cx);
    let cx = &mut win;
    cx.simulate_keystrokes("cmd-d");
    let before = find(cx, "inst-pane-0".into()).unwrap();
    let divider = find(cx, "inst-divider-0".into()).unwrap().center();
    cx.simulate_mouse_down(divider, gpui::MouseButton::Left, Modifiers::default());
    let to = divider + point(px(120.), px(0.));
    cx.simulate_mouse_move(to, gpui::MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(to, gpui::MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    let after = find(cx, "inst-pane-0".into()).unwrap();
    let grown = f32::from(after.size.width - before.size.width);
    assert!((grown - 120.0).abs() < 2.0, "{grown}");
    app.read_with(cx, |app, _| assert!(app.instances.divider.is_none()));
    let _ = std::fs::remove_dir_all(&dir);
}

fn var(name: &str, type_: &str, value: &str, path: &str) -> LocalVariable {
    LocalVariable {
        name: name.into(),
        type_: type_.into(),
        value: value.into(),
        path: Some(path.into()),
        children: None,
        expandable: None,
    }
}

/// A stop in `main.cpp`. The frame has a matrix object with untyped bytes.
fn stop(line: u32) -> DebugEvent {
    let mut matrix = var("matrix", "Matrix", "{…}", "matrix");
    matrix.children = Some(vec![
        var("rows", "uint32_t", "2", "matrix.rows"),
        var("cols", "uint32_t", "3", "matrix.cols"),
        var("data", "std::vector<char>", "size=24 {…}", "matrix.data"),
    ]);
    DebugEvent::Stopped {
        reason: "breakpoint 1.1".into(),
        file: "main.cpp".into(),
        line,
        frames: vec![StackFrame {
            index: 0,
            function_name: "main".into(),
            file: "main.cpp".into(),
            line,
        }],
        locals: vec![var("i", "int", "7", "i"), matrix],
    }
}

/// Put a pane in the state after a start of the debugger. The driver has no
/// process, and the runtime of the test does not run its requests.
fn pretend_debug(app: &Entity<JadeApp>, cx: &mut VisualTestContext, id: InstanceId) -> u64 {
    app.update(cx, |app, _| {
        let pane = app.instances.get_mut(id).unwrap();
        pane.debug_mode = true;
        pane.driver = Some(Arc::new(AsyncMutex::new(LldbDriver::new().0)));
        pane.phase = Phase::Starting;
        pane.run
    })
}

#[gpui::test]
fn each_pane_has_its_own_debugger_and_matrix(cx: &mut TestAppContext) {
    let (app, mut win, dir) = open(cx);
    let cx = &mut win;
    cx.simulate_keystrokes("cmd-d escape");
    let ids = order(&app, cx);
    let runs: Vec<_> = ids.iter().map(|id| pretend_debug(&app, cx, *id)).collect();
    send(&app, cx, InstanceEvent::Started(ids[0], runs[0]));
    send(&app, cx, InstanceEvent::Started(ids[1], runs[1]));

    // The first stop brings its pane to the front and marks the line.
    send(&app, cx, InstanceEvent::Debug(ids[0], runs[0], stop(3)));
    app.read_with(cx, |app, _| {
        assert_eq!(app.instances.front, ids[0]);
        assert_eq!(app.exec_pointer_line(), Some(3));
        assert_eq!(app.debug.status, DebugStatus::Idle, "not the main panel");
    });
    // The second stop does not take the keyboard. The mark follows the pane
    // that the user selects.
    send(&app, cx, InstanceEvent::Debug(ids[1], runs[1], stop(2)));
    app.read_with(cx, |app, _| {
        assert_eq!(app.instances.front, ids[0]);
        assert_eq!(app.exec_pointer_line(), Some(3));
    });
    cx.simulate_keystrokes("cmd-alt-right");
    app.read_with(cx, |app, _| assert_eq!(app.exec_pointer_line(), Some(2)));

    // The button next to the matrix object shows its bytes with the shape of
    // `rows` and `cols`.
    click(cx, format!("inst-{}-show-matrix.data", ids[1]));
    let bytes: Vec<u8> = [0u32, 1, 2, 3, 4, 65535]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let reply = |stop, request| AppEvent::DebugReply {
        target: DebugTarget::Instance(ids[1]),
        stop,
        reply: DebugReply::Buffer {
            request,
            expr: "matrix.data".into(),
            result: Ok(BufferData {
                address: 0x1000,
                total_bytes: Some(24),
                bytes: bytes.clone(),
                elem_type: Some("char".into()),
                extents: vec![],
            }),
        },
    };
    app.update(cx, |app, cx| {
        let now = app.instances.get(ids[1]).unwrap().debug.stop;
        app.apply_app_event(reply(now - 1, 1));
        let matrix = |app: &JadeApp| {
            let pane = app.instances.get(ids[1]).unwrap();
            pane.debug.matrix.as_ref().unwrap().matrix.clone()
        };
        assert!(matrix(app).is_none(), "an answer for an older stop");
        app.apply_app_event(reply(now, 1));
        let m = matrix(app).unwrap();
        assert_eq!((m.rows, m.cols, m.dtype), (2, 3, Dtype::U32));
        assert_eq!(m.at(1, 2), Some(65535.0));
        cx.notify();
    });
    cx.run_until_parked();
    assert!(find(cx, format!("inst-{}-matrix-picture", ids[1])).is_some());
    let carets = |app: &JadeApp| {
        let pane = app.instances.get(ids[1]).unwrap();
        let matrix = pane.debug.matrix.as_ref().unwrap().has_keys;
        (app.instances.has_keys, matrix)
    };
    app.read_with(cx, |app, _| assert_eq!(carets(app), (true, false)));
    // The other pane keeps its variables.
    app.read_with(cx, |app, _| {
        assert!(app.instances.get(ids[0]).unwrap().debug.matrix.is_none());
    });
    // The user gives another shape in the field.
    click(cx, format!("inst-{}-matrix-cols", ids[1]));
    cx.simulate_input("2x");
    app.read_with(cx, |app, _| assert_eq!(carets(app), (false, true)));
    app.read_with(cx, |app, _| {
        let pane = app.instances.get(ids[1]).unwrap();
        let m = pane.debug.matrix.as_ref().unwrap().matrix.as_ref().unwrap();
        assert_eq!((m.rows, m.cols), (3, 2));
    });

    // "Step all" steps both. A program that runs has no mark.
    click(cx, "inst-step-all");
    app.read_with(cx, |app, _| {
        let runs = |i: &crate::instances::Instance| i.debug.status == DebugStatus::Running;
        assert!(app.instances.iter().all(runs));
        assert_eq!(app.exec_pointer_line(), None);
    });
    send(&app, cx, InstanceEvent::Debug(ids[1], runs[1], stop(4)));
    send(
        &app,
        cx,
        InstanceEvent::Debug(ids[0], runs[0], DebugEvent::Exited(3)),
    );
    app.read_with(cx, |app, _| {
        let phase = |i: usize| app.instances.get(ids[i]).unwrap().phase.clone();
        assert_eq!((phase(0), phase(1)), (Phase::Ended(Some(3)), Phase::Live));
    });
    // After a stop, the events of the old program have no effect.
    cx.simulate_keystrokes("cmd-shift-.");
    send(&app, cx, InstanceEvent::Debug(ids[1], runs[1], stop(5)));
    app.read_with(cx, |app, _| {
        let pane = app.instances.get(ids[1]).unwrap();
        assert_eq!(pane.phase, Phase::Ended(None));
        assert_eq!(pane.debug.status, DebugStatus::Idle);
        assert!(pane.driver.is_none());
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui::test]
fn the_main_panel_shows_a_matrix_too(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        app.driver = Some(Arc::new(AsyncMutex::new(LldbDriver::new().0)));
        app.debug_visible = true;
        app.debug.on_running();
        app.apply_app_event(AppEvent::Debug(stop(2)));
        assert_eq!(app.exec_pointer_line(), Some(2));
        cx.notify();
    });
    cx.run_until_parked();
    click(cx, "dbg-show-matrix.data");
    assert!(find(cx, "dbg-matrix-expr".into()).is_some());
    // The keys of the field do not go to the editor.
    click(cx, "dbg-matrix-expr");
    cx.simulate_input("[0]");
    app.read_with(cx, |app, _| {
        let pane = app.debug.matrix.as_ref().unwrap();
        assert_eq!(pane.expr.text(), "matrix.data[0]");
        assert!(!app.editor.tabs[0].buffer.is_dirty());
    });
    click(cx, "dbg-matrix-close");
    app.read_with(cx, |app, _| assert!(app.debug.matrix.is_none()));
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Real programs ─────────────────────────────────────────────────────────────

/// Four programs that depend on each other: each one waits until the others
/// have made their file.
const PEER: &str = r#"
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <sys/stat.h>
#include <unistd.h>
#include <vector>
struct Matrix {
    uint32_t rows, cols;
    std::vector<char> data;
};
int main(int argc, char** argv) {
    int world = 0;
    std::string name;
    for (int i = 1; i + 1 < argc; i += 2) {
        if (!strcmp(argv[i], "--world-size")) world = atoi(argv[i + 1]);
        if (!strcmp(argv[i], "--name")) name = argv[i + 1];
    }
    std::string dir = getenv("PEER_DIR");
    fclose(fopen((dir + "/" + name).c_str(), "w"));
    for (int i = 0; i < world; i++) {
        struct stat st;
        while (stat((dir + "/node" + std::to_string(i)).c_str(), &st)) usleep(10000);
    }
    uint32_t rank = name.back() - '0';
    Matrix matrix{4, 4, std::vector<char>(64)};
    for (uint32_t i = 0; i < 4; i++) {
        uint32_t value = 10 * rank + i + 1;
        memcpy(&matrix.data[(rank * 4 + i) * 4], &value, 4);
    }
    printf("%s sees %d peers\n", name.c_str(), world); // BREAK
    return rank;
}
"#;

/// An app with no window, its events, and a runtime that runs.
struct Live {
    app: JadeApp,
    app_rx: UnboundedReceiver<AppEvent>,
    terms: UnboundedReceiver<jade_term::TermEvent>,
    dir: PathBuf,
    _runtime: tokio::runtime::Runtime,
}

impl Live {
    /// Four panes with the program above.
    fn peers(debug: bool) -> Live {
        let (dir, _) = test_workspace();
        std::fs::write(dir.join("peer.cpp"), PEER).unwrap();
        std::fs::create_dir_all(dir.join("ready")).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (deps, app_rx) = test_deps(dir.clone());
        let deps = AppDeps {
            runtime: runtime.handle().clone(),
            ..deps
        };
        let terms = deps.term.take_events().unwrap();
        let mut app = JadeApp::assemble(deps);
        let flags = "--world-size {n} --name node{i}";
        let pane = SavedInstance {
            program: Program::File,
            file: Some(dir.join("peer.cpp")),
            args: format!("PEER_DIR={} {flags}", dir.join("ready").display()),
            debug,
            ..Default::default()
        };
        app.saved_instances = Some(SavedInstances {
            layout: SavedNode::Split {
                row: true,
                parts: (0..4).map(|i| (1.0, SavedNode::Pane(i))).collect(),
            },
            panes: vec![pane; 4],
        });
        app.load_instances();
        app.instances.cache = Some(dir.join("cache"));
        Live {
            app,
            app_rx,
            terms,
            dir,
            _runtime: runtime,
        }
    }

    /// Give events to the app until `done` is true.
    fn wait(&mut self, seconds: u64, done: impl Fn(&JadeApp) -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < end {
            while let Ok(event) = self.app_rx.try_recv() {
                self.app.apply_app_event(event);
            }
            while let Ok(event) = self.terms.try_recv() {
                self.app.apply_app_event(AppEvent::Term(event));
            }
            if done(&self.app) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn report(&self) -> String {
        let panes = self.app.instances.iter();
        let text = panes.map(|i| {
            let screen = i.term.as_ref().and_then(|t| t.snapshot.as_ref()).map(text);
            format!(
                "{:?} {:?} {screen:?} {:?}\n",
                i.phase, i.debug.status, i.log
            )
        });
        text.collect()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.app.stop_instances();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn text(snap: &GridSnapshot) -> String {
    let rows = snap.scrollback.iter().chain(&snap.cells);
    let lines = rows.map(|row| row.iter().map(|c| c.ch).collect::<String>());
    let lines: Vec<_> = lines.map(|l| l.trim_end().to_string()).collect();
    lines.join("\n").trim_end().to_string()
}

fn screen(app: &JadeApp, index: usize) -> String {
    let id = app.instances.order()[index];
    let term = app.instances.get(id).and_then(|i| i.term.as_ref());
    term.and_then(|t| t.snapshot.as_ref())
        .map(text)
        .unwrap_or_default()
}

fn phases(app: &JadeApp) -> Vec<Phase> {
    let ids = app.instances.order();
    let phase = |id: &InstanceId| app.instances.get(*id).unwrap().phase.clone();
    ids.iter().map(phase).collect()
}

#[test]
fn four_programs_of_one_file_run_together() {
    let mut live = Live::peers(false);
    live.app.launch_all_instances();
    assert_eq!(phases(&live.app), vec![Phase::Building; 4]);
    // Each one ends only when all four run at the same time.
    let ended = |app: &JadeApp| phases(app).iter().all(|p| matches!(p, Phase::Ended(_)));
    assert!(live.wait(60, ended), "{}", live.report());
    for i in 0..4 {
        assert_eq!(phases(&live.app)[i], Phase::Ended(Some(i as i32)));
        assert_eq!(screen(&live.app, i), format!("node{i} sees 4 peers"));
    }
    // One build for all of them.
    let built = std::fs::read_dir(live.dir.join("cache")).unwrap().count();
    assert_eq!(built, 1);
}

#[test]
fn a_stop_ends_a_program_and_a_command_runs_in_the_shell() {
    let mut live = Live::peers(false);
    let ids = live.app.instances.order();
    for (id, command) in
        ids.iter()
            .zip(["echo one-{i} | tr a-z A-Z; sleep 600", "exit 4", "'", "cat"])
    {
        let pane = live.app.instances.get_mut(*id).unwrap();
        pane.program = Program::Command;
        pane.command.set(command);
    }
    live.app.launch_all_instances();
    let ready = |app: &JadeApp| {
        let p = phases(app);
        screen(app, 0) == "ONE-0" && p[1] == Phase::Ended(Some(4)) && p[2] != Phase::Live
    };
    assert!(live.wait(20, ready), "{}", live.report());
    let term = live
        .app
        .instances
        .get(ids[0])
        .unwrap()
        .term
        .as_ref()
        .unwrap();
    let term = term.id;
    live.app.stop_instance(ids[0]);
    assert_eq!(phases(&live.app)[0], Phase::Ended(None));
    assert_eq!(screen(&live.app, 0), "ONE-0", "the text stays");
    assert!(!live.app.term.contains(term));
    // The exit of the old program comes later and changes nothing.
    live.wait(1, |_| false);
    assert_eq!(phases(&live.app)[0], Phase::Ended(None));
    assert_eq!(phases(&live.app)[3], Phase::Live);
}

#[test]
fn a_build_error_shows_in_each_pane() {
    let mut live = Live::peers(true);
    std::fs::write(live.dir.join("peer.cpp"), "int main() { return x; }\n").unwrap();
    live.app.launch_all_instances();
    let failed = |app: &JadeApp| phases(app).iter().all(|p| matches!(p, Phase::Failed(_)));
    assert!(live.wait(60, failed), "{}", live.report());
    let log = |i: &crate::instances::Instance| i.log.iter().any(|l| l.contains("undeclared"));
    assert!(live.app.instances.iter().all(log), "{}", live.report());
}

/// True when macOS lets a debugger start with no password dialog.
fn debugger_is_ready() -> bool {
    if std::env::var_os("JADE_LLDB_LIVE").is_some() {
        return true;
    }
    let out = std::process::Command::new("/usr/bin/security")
        .args(["authorize", "system.privilege.taskport.debug"])
        .output();
    out.is_ok_and(|o| {
        let text = [o.stdout, o.stderr].concat();
        String::from_utf8_lossy(&text)
            .trim_start()
            .starts_with("YES")
    })
}

/// Four real debuggers with one breakpoint. Without the permission of macOS
/// this test does nothing: set `JADE_LLDB_LIVE=1` and give the password.
#[test]
fn four_debuggers_stop_at_one_breakpoint() {
    if !debugger_is_ready() {
        eprintln!("skipped: macOS asks for a password before a debugger starts");
        return;
    }
    let mut live = Live::peers(true);
    let file = live.dir.join("peer.cpp");
    let line = PEER.lines().position(|l| l.contains("// BREAK")).unwrap() as u32 + 1;
    live.app
        .breakpoints
        .toggle(&file.display().to_string(), line);
    live.app.launch_all_instances();
    let paused = |app: &JadeApp| app.instances.iter().all(|i| i.is_paused());
    assert!(live.wait(600, paused), "{}", live.report());
    let ids = live.app.instances.order();
    let place = |app: &JadeApp, id| {
        let pane = app.instances.get(id).unwrap();
        pane.debug.selected_location().unwrap()
    };
    for id in &ids {
        let (at, on) = place(&live.app, *id);
        assert_eq!((Path::new(&at).file_name(), on), (file.file_name(), line));
    }
    // Each program has its own row in the matrix.
    for (rank, id) in ids.iter().enumerate() {
        let pane = live.app.instances.get(*id).unwrap();
        let locals = &pane.debug.locals;
        let expr = locals.iter().find_map(crate::matrix::target);
        assert_eq!(expr, Some("matrix.data"), "{locals:?}");
        let driver = pane.driver.clone().unwrap();
        let data = live._runtime.block_on(async move {
            let driver = driver.lock().await;
            driver.read_buffer("matrix.data", MAX_BYTES).await.unwrap()
        });
        let named = named_shape(locals, "matrix.data");
        let m = Matrix::new(data, Shape::default(), named);
        assert_eq!((m.rows, m.cols, m.dtype), (4, 4, Dtype::U32));
        assert_eq!(m.at(rank, 3), Some(10.0 * rank as f64 + 4.0));
        assert_eq!(m.stats.nonzero, 4);
    }
    live.app.step_instances(DebugStep::Over);
    let printed = |app: &JadeApp| paused(app) && (0..4).all(|i| screen(app, i).contains("sees 4"));
    assert!(live.wait(30, printed), "{}", live.report());
    live.app.step_instances(DebugStep::Continue);
    let ended = |app: &JadeApp| (0..4).all(|i| phases(app)[i] == Phase::Ended(Some(i as i32)));
    assert!(live.wait(30, ended), "{}", live.report());
}

/// A program that talks as lldb and starts the program with no debugger. So a
/// test covers the start of a debug pane with no password dialog.
const STAND_IN: &str = r#"#!/bin/sh
program=$2
echo "Current executable set to '$program' (arm64)."
while IFS= read -r line; do
    echo "JADE_LLDB> $line"
    case "$line" in
        "settings set -- target.run-args "*) args=${line#*run-args } ;;
        "settings set target.env-vars "*) vars=${line#*env-vars } ;;
        "process launch "*)
            device=${line##* }
            echo "Process 71 launched: '$program' (arm64)"
            (
                eval "env $vars \"$program\" $args <$device >$device 2>&1"
                echo "Process 71 exited with status = $? (0x0) "
            ) & ;;
        quit) exit 0 ;;
    esac
done
"#;

#[test]
fn debugged_programs_use_the_terminals_of_their_panes() {
    use std::os::unix::fs::PermissionsExt;
    let mut live = Live::peers(true);
    let lldb = live.dir.join("lldb");
    std::fs::write(&lldb, STAND_IN).unwrap();
    std::fs::set_permissions(&lldb, PermissionsExt::from_mode(0o755)).unwrap();
    live.app.instances.lldb = Some(lldb.display().to_string());
    live.app.launch_all_instances();
    // The text of a program can come after its exit.
    let done = |app: &JadeApp| {
        (0..4).all(|i| {
            phases(app)[i] == Phase::Ended(Some(i as i32))
                && screen(app, i) == format!("node{i} sees 4 peers")
        })
    };
    assert!(live.wait(60, done), "{}", live.report());
    // Each terminal goes away with the next start or the close of its pane.
    let ids = live.app.instances.order();
    let terms: Vec<_> = ids
        .iter()
        .map(|id| {
            live.app
                .instances
                .get(*id)
                .unwrap()
                .term
                .as_ref()
                .unwrap()
                .id
        })
        .collect();
    assert!(terms.iter().all(|t| live.app.term.contains(*t)));
    live.app.stop_instances();
    assert!(!terms.iter().any(|t| live.app.term.contains(*t)));
    assert_eq!(
        phases(&live.app)[2],
        Phase::Ended(Some(2)),
        "the result stays"
    );
}

#[test]
fn a_debugger_that_does_not_start_gives_its_reason() {
    let mut live = Live::peers(true);
    live.app.instances.lldb = Some("/no/lldb".into());
    let ids = live.app.instances.order();
    live.app.launch_instances(&ids[..1]);
    let failed =
        |app: &JadeApp| matches!(&phases(app)[0], Phase::Failed(e) if e.contains("/no/lldb"));
    assert!(live.wait(60, failed), "{}", live.report());
    let pane = live.app.instances.get(ids[0]).unwrap();
    assert!(pane.driver.is_none() && pane.term.as_ref().unwrap().exited);
    assert_eq!(
        phases(&live.app)[1],
        Phase::Idle,
        "only the first one started"
    );
}
