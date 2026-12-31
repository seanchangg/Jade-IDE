//! Headless interaction tests: real clicks + keystrokes through GPUI's full
//! window dispatch (layout, hitboxes, focus, key routing) via test-support —
//! the same harness Zed's editor tests use. These exist because the pure-logic
//! smokes (`--smoke edit`) can pass while the event plumbing in a live window
//! is broken; this is the layer that proves a click actually reaches
//! `editor_mouse_down` and an arrow key actually reaches `editor_key`.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{point, px, Modifiers, TestAppContext};

use crate::app::{AppDeps, JadeApp};
use jade_ai::InlineCompletionBackend;
use jade_build::{BuildEngine, EngineConfig};
use jade_sysmon::SystemMonitor;
use jade_telemetry::TelemetryServer;
use jade_term::TermManager;

/// A throwaway workspace with one known C++ file. Rows (0-based):
/// 0: `int main() {`
/// 1: `    int alpha = 1;`
/// 2: `    int beta = 2;`
/// 3: `    return alpha + beta;`
/// 4: `}`
pub(crate) fn test_workspace() -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "jade-itest-{}-{}",
        std::process::id(),
        std::thread::current()
            .name()
            .unwrap_or("t")
            .replace("::", "-")
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.cpp");
    std::fs::write(
        &file,
        "int main() {\n    int alpha = 1;\n    int beta = 2;\n    return alpha + beta;\n}\n",
    )
    .unwrap();
    (dir, file)
}

/// Assemble real AppDeps against the throwaway workspace. The tokio runtime is
/// leaked so engine handles stay valid for the life of the test process.
pub(crate) fn test_deps(
    workspace: PathBuf,
) -> (
    AppDeps,
    tokio::sync::mpsc::UnboundedReceiver<crate::app::AppEvent>,
) {
    // A current-thread runtime that is never driven: tasks (telemetry accept
    // loop, engine futures) queue but never poll, so no foreign thread runs
    // during the test — gpui's determinism checker requires that. The editor
    // interaction under test is all synchronous on the gpui thread.
    let runtime = Box::leak(Box::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    ));
    // Unix sockets cap at ~104 bytes of path; keep it short and unique.
    static SOCK_N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let socket = PathBuf::from(format!(
        "/tmp/jade-it-{}-{}.sock",
        std::process::id(),
        SOCK_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&socket);
    let _guard = runtime.enter(); // TelemetryServer::start needs a reactor
    let (server, _tel_rx) = TelemetryServer::start(socket).expect("bind telemetry socket");
    let server = Arc::new(server);
    let engine = Arc::new(BuildEngine::new(
        EngineConfig::from_repo_root(&workspace).with_telemetry(server.clone()),
    ));
    let (app_tx, app_rx) = tokio::sync::mpsc::unbounded_channel();
    let deps = AppDeps {
        server,
        engine,
        ai: Arc::new(InlineCompletionBackend::new()),
        // No credential is resolved until a request is made, so a headless app
        // can hold a chat backend without touching the keychain or the network.
        chat: Arc::new(jade_ai::ChatBackend::new()),
        sysmon: Arc::new(SystemMonitor::new()), // constructed, not started
        term: Arc::new(TermManager::new()),
        runtime: runtime.handle().clone(),
        app_tx,
        active_file: None,
        repo_root: workspace.clone(),
        // Prefs save into the throwaway workspace, NEVER the developer's real
        // ~/.config/jade/telemetry.json (checkbox/bundle tests call save()).
        prefs_path: Some(workspace.join(".jade").join("telemetry-test.json")),
        workspace_root: workspace,
        // The test workspace is "open" (it has a real tree); the fs-watch is a
        // no-op so no notify thread runs under the determinism checker.
        workspace_opened: true,
        fs_watch: Arc::new(|_root| None),
        demo: false,
        mode: crate::app::AppMode::Software,
        hw_tx: None,
        hw_watch: Arc::new(|_root| None),
    };
    (deps, app_rx)
}

/// Same as [`test_deps`], but hardware mode with a test command channel: the
/// app sends [`jade_hw::HwCommand`]s there instead of spawning an engine.
fn test_deps_hw(
    workspace: PathBuf,
) -> (
    AppDeps,
    tokio::sync::mpsc::UnboundedReceiver<crate::app::AppEvent>,
    tokio::sync::mpsc::UnboundedReceiver<jade_hw::HwCommand>,
) {
    let (mut deps, app_rx) = test_deps(workspace);
    let (hw_tx, hw_rx) = tokio::sync::mpsc::unbounded_channel();
    deps.mode = crate::app::AppMode::Hardware;
    deps.hw_tx = Some(hw_tx);
    (deps, app_rx, hw_rx)
}

/// A throwaway hardware workspace: one Verilog blink plus its `.qsf`.
fn test_hw_workspace() -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "jade-hwtest-{}-{}",
        std::process::id(),
        std::thread::current()
            .name()
            .unwrap_or("t")
            .replace("::", "-")
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("blink.v");
    std::fs::write(
        &file,
        "module blink (\n    input  wire clk,\n    output wire [4:0] led\n);\n    reg [25:0] count = 0;\n    always @(posedge clk) count <= count + 1;\n    assign led = ~count[25:21];\nendmodule\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("blink.qsf"),
        "set_global_assignment -name TOP_LEVEL_ENTITY blink\nset_global_assignment -name VERILOG_FILE blink.v\nset_location_assignment PIN_M9 -to clk\nset_location_assignment PIN_T20 -to led[0]\n",
    )
    .unwrap();
    (dir, file)
}

#[gpui::test]
async fn click_focuses_sets_caret_and_arrows_navigate(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // Opening a file must focus the editor and paint a caret with NO click —
    // this was the original "I can't find my cursor / arrows are dead" bug:
    // nothing granted the editor focus until the user happened to click code.
    app.update_in(cx, |app, window, _cx| {
        let focused = app
            .editor_focus
            .as_ref()
            .map(|f| f.is_focused(window))
            .unwrap_or(false);
        assert!(focused, "opening a file must focus the editor");
    });
    assert!(
        cx.debug_bounds("editor-caret").is_some(),
        "caret bar must be painted right after open"
    );

    // Row 1 is "    int alpha = 1;". Click near column 6 (inside "int").
    let cell = cx
        .debug_bounds("code-cell-1")
        .expect("code cell for row 1 was painted");
    let x = cell.origin.x + px(6.0 * crate::panels::code_view::CHAR_W + 1.0);
    let y = cell.origin.y + px(crate::panels::code_view::LINE_H / 2.0);
    cx.simulate_click(point(x, y), Modifiers::default());

    // The click must focus the editor and place the caret at row 1.
    app.update_in(cx, |app, window, _cx| {
        let focused = app
            .editor_focus
            .as_ref()
            .map(|f| f.is_focused(window))
            .unwrap_or(false);
        assert!(focused, "editor focus handle not focused after click");
        let caret = app.editor.active_tab().unwrap().caret_point();
        assert_eq!(caret.row, 1, "caret row after click");
        assert_eq!(caret.col, 6, "caret col after click");
    });

    // The caret bar must actually be painted now.
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("editor-caret").is_some(),
        "caret bar not painted after click+focus"
    );

    // Arrows: down then left must move the caret through the buffer.
    cx.simulate_keystrokes("down");
    app.update_in(cx, |app, _w, _cx| {
        let caret = app.editor.active_tab().unwrap().caret_point();
        assert_eq!((caret.row, caret.col), (2, 6), "caret after down");
    });
    cx.simulate_keystrokes("left left");
    app.update_in(cx, |app, _w, _cx| {
        let caret = app.editor.active_tab().unwrap().caret_point();
        assert_eq!((caret.row, caret.col), (2, 4), "caret after left left");
    });
}

/// The action-bar diagnostic pills (§ error/warning/note counts): clicking one
/// opens the list for that severity, and clicking a row jumps the editor to the
/// line the diagnostic flags. This is the whole point of the pills — before
/// this, a click did nothing at all.
#[gpui::test]
async fn diagnostic_pill_opens_a_list_and_a_row_jumps_to_the_line(cx: &mut TestAppContext) {
    use crate::app::DiagKind;
    use jade_lsp::{Diagnostic, DiagnosticSeverity, Position, Range};

    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // Stand in for clangd: publish one warning and two errors, out of order and
    // with the errors on rows 3 and 1 of the fixture.
    app.update_in(cx, |app, _window, cx| {
        let mk = |sev, line, ch| Diagnostic {
            severity: Some(sev),
            range: Range::new(Position::new(line, ch), Position::new(line, ch + 3)),
            message: format!("boom at {line}:{ch}"),
            ..Default::default()
        };
        let tab = app.editor.active_tab_mut().expect("a tab is open");
        tab.diagnostics = vec![
            mk(DiagnosticSeverity::ERROR, 3, 11),
            mk(DiagnosticSeverity::WARNING, 2, 4),
            mk(DiagnosticSeverity::ERROR, 1, 8),
        ];
        assert_eq!(app.active_diag_counts(), (2, 1, 0), "pill counts");
        cx.notify();
    });
    cx.run_until_parked();

    // Click the error pill.
    let pill = cx
        .debug_bounds("pill-err")
        .expect("the error pill was painted");
    cx.simulate_click(pill.center(), Modifiers::default());
    cx.run_until_parked();
    app.update_in(cx, |app, _window, _cx| {
        assert_eq!(app.diag_popup, Some(DiagKind::Error), "pill opens its list");
        // Errors only, read top-down: row 1 before row 3.
        let rows = app.diag_list(DiagKind::Error);
        assert_eq!(rows, vec![2, 0], "errors listed in source order");
    });

    // The first row is the row-1 error; clicking it must move the caret there.
    let row = cx
        .debug_bounds("diag-row-0")
        .expect("the first diagnostic row was painted");
    cx.simulate_click(row.center(), Modifiers::default());
    cx.run_until_parked();
    app.update_in(cx, |app, _window, _cx| {
        let caret = app.editor.active_tab().unwrap().caret_point();
        assert_eq!((caret.row, caret.col), (1, 8), "caret jumped to the error");
        assert!(app.diag_popup.is_none(), "jumping closes the list");
    });

    // A pill with nothing to show still opens — the popup is what says so.
    let info = cx
        .debug_bounds("pill-info")
        .expect("the note pill was painted");
    cx.simulate_click(info.center(), Modifiers::default());
    cx.run_until_parked();
    app.update_in(cx, |app, _window, _cx| {
        assert_eq!(app.diag_popup, Some(DiagKind::Info));
        assert!(app.diag_list(DiagKind::Info).is_empty());
    });
    // Clicking the same pill again closes it.
    cx.simulate_click(info.center(), Modifiers::default());
    cx.run_until_parked();
    app.update_in(cx, |app, _window, _cx| {
        assert!(app.diag_popup.is_none(), "the same pill toggles shut");
    });
}

/// Run-store lifecycle, headless: a telemetry-producing run persists to
/// `.jade/runs.db` at exit, overlays load/unload its series, empty runs are
/// skipped, and delete removes both the row and any live overlay. Drives the
/// same `pending_run` → `persist_finished_run` seam `action_run`/`on_run_done`
/// use, minus the subprocess.
#[test]
fn run_lifecycle_persists_and_overlays() {
    use crate::run_store::{PendingRun, KIND_RUN};

    let (dir, _file) = test_workspace();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    assert!(app.run_store.is_some(), "store opens in a fresh workspace");
    assert!(app.stored_runs.is_empty());

    // A run with telemetry → stored.
    app.pending_run = Some(PendingRun::begin("a.out".to_string(), KIND_RUN, &dir));
    app.training.push_scalar("loss", 0, 1.0);
    app.training.push_scalar("loss", 1, 0.4);
    app.persist_finished_run(Some(1500), Some(0));
    assert_eq!(app.stored_runs.len(), 1);
    let meta = &app.stored_runs[0];
    assert_eq!(
        (meta.label.as_str(), meta.duration_ms),
        ("a.out", Some(1500))
    );
    let id = meta.id;

    // Overlay round-trip loads the stored series.
    app.toggle_run_overlay(id);
    assert_eq!(app.run_overlays.len(), 1);
    assert_eq!(
        app.run_overlays[0].1.scalars.get("loss").map(|v| v.len()),
        Some(2)
    );
    app.toggle_run_overlay(id);
    assert!(app.run_overlays.is_empty());

    // A telemetry-less run is not stored (training was ghost-cleared at start).
    app.training.clear();
    app.pending_run = Some(PendingRun::begin("a.out".to_string(), KIND_RUN, &dir));
    app.persist_finished_run(Some(5), Some(0));
    assert_eq!(app.stored_runs.len(), 1, "empty run skipped");

    // Delete drops the row and the live overlay.
    app.toggle_run_overlay(id);
    app.delete_stored_run(id);
    assert!(app.stored_runs.is_empty());
    assert!(app.run_overlays.is_empty());

    // The DB actually lives in the workspace's .jade dir.
    assert!(dir.join(".jade").join("runs.db").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Timer bundles, headless: staged timers become one synthetic summed series
/// per loop cycle; members stop charting individually (but stay tracked);
/// dissolve restores raw behavior; defs persist to workspace.json.
#[test]
fn timer_bundle_aggregates_and_persists() {
    use crate::app::AppEvent;
    use jade_telemetry::{Event, Timing};

    let (dir, _file) = test_workspace();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);

    let timing = |name: &str, ms: f64, step: i64| {
        AppEvent::Telemetry(Event::Timing(Timing {
            name: name.to_string(),
            ms,
            step,
        }))
    };

    // Two forward kernels stream; bundle them as "Forward".
    app.apply_app_event(timing("embedForward", 1.0, 0));
    app.apply_app_event(timing("linearForward", 2.0, 1));
    app.create_timer_group(
        "Forward",
        vec!["embedForward".into(), "linearForward".into()],
    );
    assert!(app
        .registry
        .is_enabled(jade_telemetry::Kind::Timer, "Forward"));

    // A full cycle → one summed "Forward" point; members don't chart raw.
    let before = app.training.current.timings.len();
    app.apply_app_event(timing("embedForward", 1.5, 2));
    app.apply_app_event(timing("linearForward", 2.5, 3));
    let new: Vec<_> = app.training.current.timings[before..].iter().collect();
    assert_eq!(new.len(), 1, "members feed the bundle, not the raw chart");
    assert_eq!(new[0].name, "Forward");
    assert_eq!(new[0].ms, 4.0);

    // Cycle wrap (member repeats) flushes a partial window.
    app.apply_app_event(timing("embedForward", 1.0, 4)); // starts next window
    app.apply_app_event(timing("embedForward", 1.2, 5)); // wrap → flush 1.0
    let last = app.training.current.timings.last().unwrap();
    assert_eq!((last.name.as_str(), last.ms), ("Forward", 1.0));

    // Defs persisted per-workspace.
    let ui = crate::workspace_state::load(&dir);
    assert_eq!(ui.timer_groups.len(), 1);
    assert_eq!(ui.timer_groups[0].name, "Forward");

    // Dissolve: members chart raw again, def gone from disk.
    app.dissolve_timer_group("Forward");
    let before = app.training.current.timings.len();
    app.apply_app_event(timing("embedForward", 3.0, 6));
    let last = app.training.current.timings.last().unwrap();
    assert_eq!(app.training.current.timings.len(), before + 1);
    assert_eq!(last.name, "embedForward");
    assert!(crate::workspace_state::load(&dir).timer_groups.is_empty());

    // No staging → printable keys edit the buffer filter; Esc clears it
    // (and only an already-empty filter lets Esc fall through to close).
    assert!(app.pre_run_key("d", Some("d"), true));
    assert!(app.pre_run_key("_", Some("_"), true));
    assert_eq!(app.buffer_search, "d_");
    assert!(app.pre_run_key("backspace", None, false));
    assert_eq!(app.buffer_search, "d");
    assert!(
        app.pre_run_key("escape", None, false),
        "esc clears the filter"
    );
    assert!(app.buffer_search.is_empty());
    assert!(
        !app.pre_run_key("escape", None, false),
        "second esc falls through"
    );

    // Staging keystrokes: type a name, enter creates from staged members.
    app.toggle_group_staging("embedForward");
    app.toggle_group_staging("linearForward");
    assert!(app.pre_run_key("f", Some("F"), true));
    assert!(
        app.pre_run_key("enter", None, false),
        "needs name — consumed"
    );
    assert!(
        app.timer_groups.get("F").is_some(),
        "bundle created via keys"
    );
    assert!(app.group_staging.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

/// Persisted selections seed the registry at startup: the sidebar / pre-run
/// panel show them immediately (no run needed), a seeded list does NOT
/// auto-launch a discovery scan (that ran the user's program while they were
/// still selecting), and the probe's first real decl confirms the item so
/// tracking re-arms.
#[test]
fn prefs_seed_registry_at_startup() {
    use crate::app::AppEvent;
    use jade_telemetry::{Event, Kind};

    let (dir, _file) = test_workspace();
    let decl = |name: &str| {
        AppEvent::Telemetry(Event::Decl {
            kind: Kind::Timer,
            name: name.to_string(),
            meta: None,
            renamed_from: None,
        })
    };

    // Session A: probe declares a timer; the user checks it (pref saved).
    {
        let (deps, _rx) = test_deps(dir.clone());
        let mut app = JadeApp::assemble(deps);
        app.apply_app_event(decl("attnForward"));
        app.toggle_enabled(Kind::Timer, "attnForward");
        assert!(app.registry.is_enabled(Kind::Timer, "attnForward"));
    }

    // Session B: the selection is visible before any run or discovery…
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    let item = app
        .registry
        .get(Kind::Timer, "attnForward")
        .expect("seeded from pref");
    assert!(item.enabled, "seeded item shows checked");
    assert!(item.seeded);

    // …and Run shows that seeded list as-is instead of auto-launching the
    // program to rescan it — the user is mid-selection; renames are covered
    // by the panel's explicit Rescan button (same `start_discovery` path).
    app.last_build = Some(jade_build::BuildResult {
        success: true,
        executable: Some(std::path::PathBuf::from("/bin/sleep")),
        errors: Vec::new(),
        duration: std::time::Duration::from_millis(1),
        project_root: Some(dir.clone()),
    });
    app.open_pre_run(crate::app::PreRunLaunch::Run);
    assert!(
        !app.discovery_active,
        "seeded list must not auto-launch a scan"
    );
    app.start_discovery();
    assert!(app.discovery_active, "explicit Rescan still scans");

    // The probe's real decl confirms the seeded item (and re-arms `track`
    // through the seeded→confirmed `pref_enabled` transition).
    app.apply_app_event(decl("attnForward"));
    let item = app.registry.get(Kind::Timer, "attnForward").unwrap();
    assert!(!item.seeded, "real decl confirms the seeded item");
    assert!(item.enabled);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Stale seeded rows — names the probe no longer declares — are pruned (and
/// their prefs cleared) once a scan/run reports real inventory, so the
/// panels don't fill with dead duplicates after every rename or refactor.
/// Bundle synthetic timers are exempt: they confirm via aggregation.
#[test]
fn stale_seeded_rows_prune_after_run() {
    use crate::app::AppEvent;
    use jade_telemetry::{Event, Kind};
    use std::collections::HashMap;

    let (dir, _file) = test_workspace();
    let decl = |kind: Kind, name: &str| {
        AppEvent::Telemetry(Event::Decl {
            kind,
            name: name.to_string(),
            meta: None,
            renamed_from: None,
        })
    };
    let run_done = || {
        AppEvent::RunDone(jade_build::RunResult {
            exit_code: 0,
            duration: std::time::Duration::from_millis(5),
            executed_lines: HashMap::new(),
            sanitizer_output: None,
            interpose_active: false,
            signal: None,
            instrumentation_summary: None,
        })
    };

    // Session A: real decls, checked by the user; plus a bundle.
    {
        let (deps, _rx) = test_deps(dir.clone());
        let mut app = JadeApp::assemble(deps);
        app.apply_app_event(decl(Kind::Timer, "oldKernel"));
        app.apply_app_event(decl(Kind::Buffer, "oldBuffer"));
        app.toggle_enabled(Kind::Timer, "oldKernel");
        app.toggle_enabled(Kind::Buffer, "oldBuffer");
        app.create_timer_group("Fwd", vec!["a".into(), "b".into()]);
    }

    // Session B: everything seeds back, then the probe reports NEW names only.
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    assert!(app.registry.get(Kind::Timer, "oldKernel").is_some());
    assert!(app.registry.get(Kind::Buffer, "oldBuffer").is_some());
    app.apply_app_event(decl(Kind::Timer, "newKernel"));
    app.apply_app_event(run_done());

    assert!(
        app.registry.get(Kind::Timer, "oldKernel").is_none(),
        "stale seeded timer pruned after the run"
    );
    assert!(
        app.registry.get(Kind::Buffer, "oldBuffer").is_none(),
        "stale seeded buffer pruned after the run"
    );
    assert!(
        app.registry.get(Kind::Timer, "Fwd").is_some(),
        "bundle synthetic timer survives pruning"
    );
    assert!(app.registry.get(Kind::Timer, "newKernel").is_some());

    // Prefs cleared → session C doesn't re-seed the stale names.
    let (deps, _rx) = test_deps(dir.clone());
    let app = JadeApp::assemble(deps);
    assert!(app.registry.get(Kind::Timer, "oldKernel").is_none());
    assert!(app.registry.get(Kind::Buffer, "oldBuffer").is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

/// A stale '+'-joined timer selection (an old command-buffer timer name the
/// per-encoder probe never declares again) migrates to a real bundle over its
/// member kernels once every member has been declared — the summed series
/// returns under the familiar name with zero re-checking.
#[test]
fn stale_joined_timer_pref_migrates_to_bundle() {
    use crate::app::AppEvent;
    use jade_telemetry::{Event, Kind, Timing};

    let (dir, _file) = test_workspace();
    let decl = |name: &str| {
        AppEvent::Telemetry(Event::Decl {
            kind: Kind::Timer,
            name: name.to_string(),
            meta: None,
            renamed_from: None,
        })
    };

    // Session A (old probe): the joined command-buffer timer is checked.
    {
        let (deps, _rx) = test_deps(dir.clone());
        let mut app = JadeApp::assemble(deps);
        app.apply_app_event(decl("qkv+flashFwd"));
        app.toggle_enabled(Kind::Timer, "qkv+flashFwd");
    }

    // Session B (per-encoder probe): only the member kernels are declared.
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    assert!(
        app.registry
            .get(Kind::Timer, "qkv+flashFwd")
            .unwrap()
            .seeded
    );

    app.apply_app_event(decl("qkv"));
    assert!(
        app.timer_groups.get("qkv+flashFwd").is_none(),
        "no migration until every member is live"
    );
    app.apply_app_event(decl("flashFwd"));
    let def = app
        .timer_groups
        .get("qkv+flashFwd")
        .expect("migrated to a bundle");
    assert_eq!(def.members, vec!["qkv".to_string(), "flashFwd".to_string()]);
    assert!(app.registry.is_enabled(Kind::Timer, "qkv+flashFwd"));

    // The bundle aggregates member samples under the familiar name.
    let timing = |name: &str, ms: f64, step: i64| {
        AppEvent::Telemetry(Event::Timing(Timing {
            name: name.to_string(),
            ms,
            step,
        }))
    };
    app.apply_app_event(timing("qkv", 2.0, 0));
    app.apply_app_event(timing("flashFwd", 3.0, 1));
    let last = app.training.current.timings.last().expect("bundle point");
    assert_eq!((last.name.as_str(), last.ms), ("qkv+flashFwd", 5.0));

    let _ = std::fs::remove_dir_all(&dir);
}

/// A persisted bundle must survive a restart: the defs reload, the synthetic
/// timer re-enters the registry with its saved enabled-pref (so the decl
/// handshake re-arms member tracking), and member samples aggregate again —
/// WITHOUT re-creating the bundle. Regression: bundles only worked in the
/// session that created them; every later launch loaded the defs but never
/// declared the synthetic timer, so `timer_in_enabled_group` saw nothing.
#[test]
fn timer_bundle_survives_restart() {
    use crate::app::AppEvent;
    use jade_telemetry::{Event, Timing};

    let (dir, _file) = test_workspace();
    let timing = |name: &str, ms: f64, step: i64| {
        AppEvent::Telemetry(Event::Timing(Timing {
            name: name.to_string(),
            ms,
            step,
        }))
    };

    // Session A: bundle two kernels, then "quit" (drop the app).
    {
        let (deps, _rx) = test_deps(dir.clone());
        let mut app = JadeApp::assemble(deps);
        app.apply_app_event(timing("embedForward", 1.0, 0));
        app.apply_app_event(timing("linearForward", 2.0, 1));
        app.create_timer_group(
            "Forward",
            vec!["embedForward".into(), "linearForward".into()],
        );
    }

    // Session B: fresh assemble from the same workspace.
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    assert!(
        app.timer_groups.get("Forward").is_some(),
        "bundle def reloads from workspace.json"
    );
    assert!(
        app.registry
            .is_enabled(jade_telemetry::Kind::Timer, "Forward"),
        "synthetic timer re-declared with its enabled pref"
    );

    // Member samples flow again → the bundle's summed series resumes.
    app.apply_app_event(timing("embedForward", 1.5, 0));
    app.apply_app_event(timing("linearForward", 2.5, 1));
    let last = app.training.current.timings.last().expect("bundle point");
    assert_eq!((last.name.as_str(), last.ms), ("Forward", 4.0));

    // A probe decl for a timer NAMED like a bundle def dissolves the def (it
    // shadows a real timer — the probe joins command-buffer kernel names with
    // '+', so such collisions happen) while the enabled pref survives, keeping
    // the raw series charting without a re-check.
    app.apply_app_event(AppEvent::Telemetry(Event::Decl {
        kind: jade_telemetry::Kind::Timer,
        name: "Forward".to_string(),
        meta: None,
        renamed_from: None,
    }));
    assert!(
        app.timer_groups.get("Forward").is_none(),
        "shadowing bundle def dissolved by the real probe timer"
    );
    assert!(
        app.registry
            .is_enabled(jade_telemetry::Kind::Timer, "Forward"),
        "enabled pref survives the dissolve"
    );
    assert!(
        crate::workspace_state::load(&dir).timer_groups.is_empty(),
        "dissolve persisted"
    );

    // The re-declared synthetic bundle timers are a usable seeded list: a
    // fresh session opening the pre-run panel shows them and does NOT
    // auto-launch a discovery run (the user's program must not start while
    // they're still selecting; the header's Rescan refreshes names).
    let (deps, _rx2) = test_deps(dir.clone());
    let mut fresh = JadeApp::assemble(deps);
    fresh.last_build = Some(jade_build::BuildResult {
        success: true,
        executable: Some(std::path::PathBuf::from("/bin/sleep")),
        errors: Vec::new(),
        duration: std::time::Duration::from_millis(1),
        project_root: Some(dir.clone()),
    });
    fresh.open_pre_run(crate::app::PreRunLaunch::Run);
    assert!(
        !fresh.discovery_active,
        "seeded bundle list must not auto-launch a scan"
    );
    assert!(
        !fresh
            .registry
            .items_of_kind(jade_telemetry::Kind::Timer)
            .is_empty(),
        "panel has the bundle timers to select from"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Per-pipeline kernel charts: with the runtime sidebar open, each ENABLED
/// timer renders its own mini-chart (independent scales), no bundling needed.
#[gpui::test]
async fn kernel_charts_render_per_enabled_timer(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    use jade_telemetry::{Event, Kind, Timing};

    let (dir, _file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    let timing = |name: &str, ms: f64, step: i64| {
        AppEvent::Telemetry(Event::Timing(Timing {
            name: name.to_string(),
            ms,
            step,
        }))
    };

    app.update_in(cx, |app, _w, cx| {
        app.runtime_visible = true;
        // Two pipelines stream: a slow one and a 100× faster one.
        for i in 0..4 {
            app.apply_app_event(timing("attnForward", 5.0, i * 2));
            app.apply_app_event(timing("embedForward", 0.05, i * 2 + 1));
        }
        // The user checks both timers (pre-run panel / sidebar checkbox path).
        app.registry.set_enabled(Kind::Timer, "attnForward", true);
        app.registry.set_enabled(Kind::Timer, "embedForward", true);
        cx.notify();
    });
    cx.run_until_parked();

    let attn = cx.debug_bounds("kernel-chart-attnForward");
    let embed = cx.debug_bounds("kernel-chart-embedForward");
    assert!(attn.is_some(), "attnForward gets its own chart");
    assert!(embed.is_some(), "embedForward gets its own chart");
    assert_ne!(attn, embed, "charts are separate elements");

    // Unchecking a timer removes ONLY its chart.
    app.update_in(cx, |app, _w, cx| {
        app.registry.set_enabled(Kind::Timer, "embedForward", false);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("kernel-chart-attnForward").is_some());
    assert!(
        cx.debug_bounds("kernel-chart-embedForward").is_none(),
        "unchecked timer's chart is gone"
    );
}

/// Like [`test_deps`] but with a real multi-thread runtime, for headless tests
/// that need engine tasks (spawn/kill child processes) to actually execute.
/// Only usable in tests WITHOUT a gpui context — foreign threads would trip
/// gpui's determinism checker.
fn test_deps_driven(
    workspace: PathBuf,
) -> (
    AppDeps,
    tokio::sync::mpsc::UnboundedReceiver<crate::app::AppEvent>,
) {
    let runtime = Box::leak(Box::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap(),
    ));
    static SOCK_N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let socket = PathBuf::from(format!(
        "/tmp/jade-itd-{}-{}.sock",
        std::process::id(),
        SOCK_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&socket);
    let _guard = runtime.enter();
    let (server, _tel_rx) = TelemetryServer::start(socket).expect("bind telemetry socket");
    let server = Arc::new(server);
    let engine = Arc::new(BuildEngine::new(
        EngineConfig::from_repo_root(&workspace).with_telemetry(server.clone()),
    ));
    let (app_tx, app_rx) = tokio::sync::mpsc::unbounded_channel();
    let deps = AppDeps {
        server,
        engine,
        ai: Arc::new(InlineCompletionBackend::new()),
        // No credential is resolved until a request is made, so a headless app
        // can hold a chat backend without touching the keychain or the network.
        chat: Arc::new(jade_ai::ChatBackend::new()),
        sysmon: Arc::new(SystemMonitor::new()),
        term: Arc::new(TermManager::new()),
        runtime: runtime.handle().clone(),
        app_tx,
        active_file: None,
        repo_root: workspace.clone(),
        prefs_path: Some(workspace.join(".jade").join("telemetry-test.json")),
        workspace_root: workspace,
        workspace_opened: true,
        fs_watch: Arc::new(|_root| None),
        demo: false,
        mode: crate::app::AppMode::Software,
        hw_tx: None,
        hw_watch: Arc::new(|_root| None),
    };
    (deps, app_rx)
}

/// Pre-run tracking panel, headless: "Run with tracking…" opens the panel
/// (not the program), an empty registry triggers a discovery run that
/// auto-finishes, and confirming launches the real run. The plain Run button
/// launches at once with no panel. Uses `/bin/sleep` (exits instantly with a
/// usage error) as the "program" so no build is needed.
#[test]
fn pre_run_panel_discovers_then_launches() {
    use crate::app::{AppEvent, PreRunLaunch};
    use std::time::{Duration, Instant};

    let (dir, _file) = test_workspace();
    let (deps, mut rx) = test_deps_driven(dir.clone());
    let mut app = JadeApp::assemble(deps);

    // Drive the app until `done` holds, applying events like the real pump.
    let mut drain = |app: &mut JadeApp,
                     rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
                     done: &dyn Fn(&JadeApp) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(app) && Instant::now() < deadline {
            match rx.try_recv() {
                Ok(ev) => app.apply_app_event(ev),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        assert!(done(app), "drain timed out");
    };

    // Without a build, neither Run entry does anything.
    app.action_run();
    assert!(!app.running, "no build → no run");
    app.action_run_tracked();
    assert!(app.pre_run.is_none(), "no build → no panel");

    // Fake a successful build of a real (instant-exit) binary.
    app.last_build = Some(jade_build::BuildResult {
        success: true,
        executable: Some(std::path::PathBuf::from("/bin/sleep")),
        errors: Vec::new(),
        duration: Duration::from_millis(1),
        project_root: Some(dir.clone()),
    });

    // The plain Run button launches now, with no panel and no scan.
    app.action_run();
    assert!(app.pre_run.is_none(), "direct Run opens no panel");
    assert!(!app.discovery_active, "direct Run starts no scan");
    assert!(app.running, "direct Run launched");
    drain(&mut app, &mut rx, &|a| !a.running);

    // "Run with tracking…" opens the panel; the empty registry starts a
    // discovery run.
    app.action_run_tracked();
    assert!(app.pre_run.is_some(), "panel open");
    assert!(app.discovery_active, "discovery started (registry empty)");
    assert!(!app.running, "discovery is not a real run");

    // The child exits on its own; discovery cleanup runs on its RunDone.
    drain(&mut app, &mut rx, &|a| !a.discovery_active);
    assert_eq!(app.pre_run.map(|p| p.discovering), Some(false));
    assert!(
        app.stored_runs.is_empty(),
        "discovery never hits the run store"
    );

    // Confirm → the real run launches and finishes.
    assert_eq!(app.pre_run.map(|p| p.launch), Some(PreRunLaunch::Run));
    app.confirm_pre_run();
    assert!(app.pre_run.is_none(), "panel closed on confirm");
    assert!(app.running, "real run launched");
    drain(&mut app, &mut rx, &|a| !a.running);
    assert!(
        app.stored_runs.is_empty(),
        "no telemetry → still nothing stored"
    );

    // Cancel path: reopen and Esc out without launching.
    app.action_run_tracked();
    assert!(app.pre_run.is_some());
    app.cancel_pre_run();
    assert!(app.pre_run.is_none());
    assert!(!app.running);

    let _ = std::fs::remove_dir_all(&dir);
}

/// `open_project` state transition (§2), headless via `assemble` — no GPUI
/// context needed since `open_project` is `cx`-free. Opening folder B repoints
/// the tree, restores B's persisted active tab, and follows `active_file`.
#[test]
fn open_project_transitions_state() {
    let (dir_a, _file_a) = test_workspace();
    let (deps, _rx) = test_deps(dir_a.clone());
    let mut app = JadeApp::assemble(deps);

    // Folder B: two source files + a persisted ui blob restoring util.cpp as the
    // active tab plus a breakpoint, exactly like a real workspace.json.
    let dir_b = std::env::temp_dir().join(format!("jade-openproj-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_b);
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::write(dir_b.join("alpha.cpp"), "int main(){return 0;}\n").unwrap();
    std::fs::write(dir_b.join("util.cpp"), "int u(){return 1;}\n").unwrap();
    let util = dir_b.join("util.cpp").display().to_string();
    let ui = crate::workspace_state::WorkspaceUi {
        open_tabs: vec![crate::workspace_state::TabState {
            path: util.clone(),
            is_dirty: false,
        }],
        active_tab_index: Some(0),
        breakpoints: std::collections::HashMap::from([(util.clone(), vec![2u32])]),
        ..Default::default()
    };
    crate::workspace_state::save(&dir_b, &ui);

    app.open_project(dir_b.clone());

    assert!(app.workspace_opened);
    assert_eq!(
        app.tree.as_ref().unwrap().root,
        dir_b,
        "tree repointed to B"
    );
    assert_eq!(
        app.active_file.as_deref(),
        Some(dir_b.join("util.cpp").as_path()),
        "restored active tab drives active_file"
    );
    assert!(
        app.breakpoints.to_map().contains_key(&util),
        "B's persisted breakpoints restored"
    );

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

/// `open_project` on a folder with no persisted tabs falls back to the first
/// source file alphabetically (mirrors `--project`).
#[test]
fn open_project_falls_back_to_first_source_file() {
    let (dir_a, _file_a) = test_workspace();
    let (deps, _rx) = test_deps(dir_a.clone());
    let mut app = JadeApp::assemble(deps);

    let dir_b = std::env::temp_dir().join(format!("jade-openproj2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_b);
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::write(dir_b.join("zeta.cpp"), "int z(){return 0;}\n").unwrap();
    std::fs::write(dir_b.join("beta.cpp"), "int b(){return 0;}\n").unwrap();

    app.open_project(dir_b.clone());
    assert_eq!(
        app.active_file.as_deref(),
        Some(dir_b.join("beta.cpp").as_path()),
        "first source file alphabetically opens"
    );
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

/// Switching to another project and back keeps unsaved edits: the outgoing
/// project's live editor (dirty buffers included) is stashed in memory, so the
/// return trip restores it instead of reloading pristine files from disk.
#[test]
fn unsaved_edits_survive_project_switch() {
    let (dir_a, file_a) = test_workspace();
    let (deps, _rx) = test_deps(dir_a.clone());
    let mut app = JadeApp::assemble(deps);

    // Open main.cpp in A and make an unsaved edit.
    app.open_file(file_a.clone());
    app.editor.active_tab_mut().unwrap().buffer.type_char('Z');
    let edited = app.editor.active_tab().unwrap().buffer.to_string();
    assert_ne!(
        edited,
        std::fs::read_to_string(&file_a).unwrap(),
        "buffer diverged from disk"
    );
    assert!(app.editor.active_tab().unwrap().buffer.is_dirty());

    // A second project with its own file.
    let dir_b = std::env::temp_dir().join(format!("jade-switchedit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_b);
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::write(dir_b.join("b.cpp"), "int b(){return 0;}\n").unwrap();

    // Switch away, then back — without ever saving.
    app.open_project(dir_b.clone());
    assert!(
        app.editor.active_tab().map(|t| t.path.as_path()) != Some(file_a.as_path()),
        "switched away from A's file"
    );
    app.open_project(dir_a.clone());

    let tab = app.editor.active_tab().expect("A's tab restored");
    assert_eq!(tab.path, file_a, "same file active back in A");
    assert_eq!(
        tab.buffer.to_string(),
        edited,
        "unsaved edit preserved, not reloaded from disk"
    );
    assert!(tab.buffer.is_dirty(), "still dirty after the round-trip");

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

/// Page position is preserved across a project switch: scroll deep into A's
/// file, switch to B and back, and the viewport returns to the same top row
/// (the scroll position rides along with the stashed editor).
#[gpui::test]
async fn page_position_survives_project_switch(cx: &mut TestAppContext) {
    // Project A with a long file so there's somewhere to scroll.
    let dir_a = std::env::temp_dir().join(format!("jade-scrollswitch-a-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_a);
    std::fs::create_dir_all(&dir_a).unwrap();
    let file_a = dir_a.join("main.cpp");
    let body: String = (0..300)
        .map(|i| format!("static int line_{i} = {i};\n"))
        .collect();
    std::fs::write(&file_a, body).unwrap();

    let (deps, app_rx) = test_deps(dir_a.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file_a.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // Scroll deep into the file, then read where the viewport landed.
    app.update_in(cx, |app, _w, cx| {
        app.code_scroll
            .scroll_to_item(150, gpui::ScrollStrategy::Top);
        cx.notify();
    });
    cx.run_until_parked();
    let saved_top = app.update_in(cx, |app, _w, _cx| app.editor_scroll_top());
    assert!(saved_top > 100, "scrolled deep (top={saved_top})");

    // Project B (short file — its own scroll resets to the top).
    let dir_b = std::env::temp_dir().join(format!("jade-scrollswitch-b-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_b);
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::write(dir_b.join("b.cpp"), "int b(){return 0;}\n").unwrap();

    // Switch away, then back.
    app.update_in(cx, |app, _w, cx| {
        app.open_project(dir_b.clone());
        cx.notify();
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, cx| {
        app.open_project(dir_a.clone());
        cx.notify();
    });
    cx.run_until_parked();

    let restored_top = app.update_in(cx, |app, _w, _cx| app.editor_scroll_top());
    assert!(
        (restored_top as i64 - saved_top as i64).abs() <= 1,
        "page position restored: saved={saved_top} restored={restored_top}"
    );

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

/// Each tab keeps its own page position: scroll deep in tab A, switch to tab B
/// (which shows at the top), switch back to A and it's where you left it.
#[gpui::test]
async fn page_position_is_per_tab(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("jade-tabscroll-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let long: String = (0..300).map(|i| format!("int a_{i} = {i};\n")).collect();
    let file_a = dir.join("a.cpp");
    let file_b = dir.join("b.cpp");
    std::fs::write(&file_a, &long).unwrap();
    std::fs::write(&file_b, &long).unwrap();
    let (deps, app_rx) = test_deps(dir.clone());

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    // Open both files as tabs (B ends up active).
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file_a.clone());
        // Promote A so the open of B does not replace the preview tab.
        app.editor.active_tab_mut().unwrap().preview = false;
        app.open_file(file_b.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // Switch to tab A and scroll it deep.
    let (a_idx, b_idx) = app.update_in(cx, |app, _w, _cx| {
        (
            app.editor.index_of(&file_a).unwrap(),
            app.editor.index_of(&file_b).unwrap(),
        )
    });
    app.update_in(cx, |app, _w, cx| {
        app.switch_tab(a_idx);
        cx.notify();
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, cx| {
        app.code_scroll
            .scroll_to_item(150, gpui::ScrollStrategy::Top);
        cx.notify();
    });
    cx.run_until_parked();
    let a_top = app.update_in(cx, |app, _w, _cx| app.editor_scroll_top());
    assert!(a_top > 100, "tab A scrolled deep (top={a_top})");

    // Switch to B — it must show at the top (its own untouched position).
    app.update_in(cx, |app, _w, cx| {
        app.switch_tab(b_idx);
        cx.notify();
    });
    cx.run_until_parked();
    let b_top = app.update_in(cx, |app, _w, _cx| app.editor_scroll_top());
    assert!(b_top <= 1, "tab B keeps its own top position (top={b_top})");

    // Back to A — restored to where we left it.
    app.update_in(cx, |app, _w, cx| {
        app.switch_tab(a_idx);
        cx.notify();
    });
    cx.run_until_parked();
    let a_again = app.update_in(cx, |app, _w, _cx| app.editor_scroll_top());
    assert!(
        (a_again as i64 - a_top as i64).abs() <= 1,
        "tab A page position restored: was={a_top} now={a_again}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `close_project` (§2): closing a background project just drops it; closing the
/// active one switches to a neighbor; the last project can't be closed. `cx`-free.
#[test]
fn close_project_switches_and_removes() {
    let (dir_a, _file_a) = test_workspace();
    let (deps, _rx) = test_deps(dir_a.clone());
    let mut app = JadeApp::assemble(deps);

    let mk = |tag: &str| {
        let d = std::env::temp_dir().join(format!("jade-closeproj-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("main.cpp"), "int main(){return 0;}\n").unwrap();
        d
    };
    let dir_b = mk("b");
    let dir_c = mk("c");

    // assemble seeds [A]; open B then C → [A, B, C] with C active.
    app.open_project(dir_b.clone());
    app.open_project(dir_c.clone());
    assert_eq!(
        app.open_projects,
        vec![dir_a.clone(), dir_b.clone(), dir_c.clone()]
    );
    assert_eq!(
        app.tree.as_ref().unwrap().root,
        dir_c,
        "last-opened project is active"
    );

    // Close a background project (B): removed; C stays active.
    app.close_project(&dir_b);
    assert_eq!(app.open_projects, vec![dir_a.clone(), dir_c.clone()]);
    assert_eq!(
        app.tree.as_ref().unwrap().root,
        dir_c,
        "closing a background project keeps the active root"
    );

    // Close the active project (C): switches to the remaining neighbor (A).
    app.close_project(&dir_c);
    assert_eq!(app.open_projects, vec![dir_a.clone()]);
    assert_eq!(
        app.tree.as_ref().unwrap().root,
        dir_a,
        "closing the active project switches to a neighbor"
    );

    // The only remaining project can't be closed — nowhere to switch to.
    app.close_project(&dir_a);
    assert_eq!(
        app.open_projects,
        vec![dir_a.clone()],
        "the last project is never closed"
    );
    assert_eq!(app.tree.as_ref().unwrap().root, dir_a);

    for d in [dir_a, dir_b, dir_c] {
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// AI settings menu state (sparkle popover): toggling opens/closes it, and the
/// model selector updates the shown tier (backend `set_model` is fire-and-forget
/// on the runtime; here we assert the UI-visible selection).
#[test]
fn ai_menu_toggle_and_model_selection() {
    use jade_ai::AiModelId;
    let (dir, _file) = test_workspace();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);

    // Redirect prefs to a temp file so the test never writes the user's real
    // ~/.config/jade/ai.json.
    let prefs_path = dir.join("ai.json");
    app.ai_prefs = crate::ai_prefs::AiPrefs::load_from(&prefs_path);

    assert!(!app.ai_menu_open, "menu starts closed");
    app.toggle_ai_menu();
    assert!(app.ai_menu_open, "sparkle opens the menu");

    app.set_ai_model(AiModelId::Sprite);
    assert_eq!(
        app.ai_model,
        AiModelId::Sprite,
        "selecting a tier updates it"
    );
    // …and the choice was persisted to the redirected prefs file.
    assert_eq!(
        crate::ai_prefs::AiPrefs::load_from(&prefs_path).model,
        AiModelId::Sprite,
        "tier persists across a reload"
    );

    // A ghost on screen came from the old tier's model; a new tier drops it.
    app.ghost = Some(crate::app::GhostState {
        text: "old model".into(),
        anchor: (0, 0),
    });
    app.set_ai_model(AiModelId::Auto);
    assert_eq!(app.ai_model, AiModelId::Auto);
    assert!(app.ghost.is_none(), "a tier change clears the ghost");
    assert_eq!(
        crate::ai_prefs::AiPrefs::load_from(&prefs_path).model,
        AiModelId::Auto,
        "Auto persists like any tier"
    );

    app.close_ai_menu();
    assert!(!app.ai_menu_open, "outside click / choice closes the menu");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The Run split button's chevron opens the run menu; Esc, an outside click,
/// or a choice closes it.
#[test]
fn run_menu_toggles_and_closes() {
    let (dir, _file) = test_workspace();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);

    assert!(!app.run_menu_open, "menu starts closed");
    app.toggle_run_menu();
    assert!(app.run_menu_open, "chevron opens the menu");
    app.toggle_run_menu();
    assert!(!app.run_menu_open, "chevron again closes it");

    app.toggle_run_menu();
    app.close_run_menu();
    assert!(
        !app.run_menu_open,
        "Esc / backdrop / a choice closes the menu"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Clicking the sparkle starts the managed AI backend when completion is enabled
/// but the server is idle — so the user never has to toggle the switch off and on
/// to wake it up. `cx`-free (the spawned `start()` queues on the never-driven
/// test runtime; we assert the decision, not the process).
#[test]
fn sparkle_starts_idle_ai_backend() {
    use jade_ai::AiState;
    let (dir, _file) = test_workspace();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);

    // Fresh launch: completion defaults on, but the backend is Disabled — this
    // was the bug (ghost text stayed dead until you toggled off/on).
    assert!(app.ai_completion_enabled, "completion on by default");
    assert_eq!(
        app.ai_status.state,
        AiState::Disabled,
        "backend idle at launch"
    );

    // Opening the sparkle menu kicks off the backend.
    app.toggle_ai_menu();
    assert!(app.ai_menu_open);
    // A second ensure while still idle would re-issue (idempotent at the backend),
    // but once the backend reports Ready it must NOT restart.
    app.ai_status.state = AiState::Ready;
    assert!(
        !app.ensure_ai_started(),
        "no restart once the backend is running"
    );

    // Error is treated as idle → the sparkle retries it.
    app.ai_status.state = AiState::Error;
    assert!(app.ensure_ai_started(), "sparkle retries a failed backend");

    // With completion disabled, the sparkle never force-starts the server.
    app.ai_status.state = AiState::Disabled;
    app.ai_completion_enabled = false;
    assert!(!app.ensure_ai_started(), "disabled completion stays off");

    let _ = std::fs::remove_dir_all(&dir);
}

/// The AI menu renders through GPUI's real layout without panicking (its checkbox
/// / radio glyphs, model rows, and status footer all lay out).
#[gpui::test]
async fn ai_menu_renders(cx: &mut TestAppContext) {
    let (dir, _file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.toggle_ai_menu();
        cx.notify();
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _window, _cx| {
        assert!(
            app.ai_menu_open,
            "menu open after toggle → it painted a frame"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// The signature hint is cleared by `dismiss_popups` (the path Escape and an
/// editor click both funnel through). The response-parsing + generation-supersede
/// logic is covered by `jade_lsp::active_signature_hint` and mirrors hover.
#[test]
fn signature_hint_dismisses() {
    let (dir, _file) = test_workspace();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);

    app.signature = Some(crate::app::SignatureState {
        label: "Point(int x, int y)".into(),
        active_param: Some(13..18), // "int y"
        anchor: (0, 6),
    });
    // Sanity: the active-param slice is a valid byte range into the label.
    let s = app.signature.as_ref().unwrap();
    assert_eq!(&s.label[s.active_param.clone().unwrap()], "int y");

    app.dismiss_popups();
    assert!(app.signature.is_none(), "dismiss_popups clears the hint");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The signature hint renders through GPUI's real layout (the before/active/after
/// label split) without panicking on the active-parameter byte slice.
#[gpui::test]
async fn signature_hint_renders(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        app.signature = Some(crate::app::SignatureState {
            label: "Point(int x, int y)".into(),
            active_param: Some(13..18),
            anchor: (2, 6), // row 2 has room above it in the viewport
        });
        cx.notify();
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _window, _cx| {
        assert!(app.signature.is_some(), "signature hint painted a frame");
    });
    let hint = cx
        .debug_bounds("signature-hint")
        .expect("the signature hint popup must actually paint when `signature` is set");
    // The hint must NOT overlap the caret's own line (row 2) — that was the bug.
    let caret_row = cx.debug_bounds("code-cell-2").expect("row 2 painted");
    let hint_bottom = hint.origin.y + hint.size.height;
    let row_top = caret_row.origin.y;
    let row_bottom = caret_row.origin.y + caret_row.size.height;
    assert!(
        hint_bottom <= row_top || hint.origin.y >= row_bottom,
        "signature hint overlaps the caret line: hint=[{:?},{:?}] row=[{:?},{:?}]",
        hint.origin.y,
        hint_bottom,
        row_top,
        row_bottom
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression for the abort on "delete the `#include` lines under a hover".
/// The hover popup keeps a buffer row. A delete that shortens the buffer must
/// hide the popup, and a stale row that still reaches the render must not
/// read a line past the end of the buffer.
#[gpui::test]
async fn hover_survives_line_deletion(cx: &mut TestAppContext) {
    let (dir, _cpp) = test_workspace();
    let file = dir.join("hdr.h");
    std::fs::write(&file, "#include <a>\n#include <b>\n#include <c>\n").unwrap();
    let (deps, app_rx) = test_deps(dir.clone());

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // Focus the editor with a real click on the last include line.
    let cell = cx
        .debug_bounds("code-cell-2")
        .expect("code cell for row 2 was painted");
    cx.simulate_click(
        point(
            cell.origin.x + px(1.0),
            cell.origin.y + px(crate::panels::code_view::LINE_H / 2.0),
        ),
        Modifiers::default(),
    );

    // A squiggle tooltip sits on row 2, then the user selects all three
    // include lines and presses Backspace.
    app.update_in(cx, |app, _w, cx| {
        app.hover = Some(crate::app::HoverState {
            text: String::new(),
            row: 2,
            col: 3,
            diagnostics: vec![(None, "included header is not used".into())],
            interactive: false,
        });
        select_bytes(app, 0..39);
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("backspace");
    cx.run_until_parked();

    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.buffer.to_string(), "", "the three lines are gone");
        assert!(app.hover.is_none(), "an edit hides the hover popup");
    });

    // A late LSP reply can still land a row past the end. The render must
    // clamp instead of abort.
    app.update_in(cx, |app, _w, cx| {
        app.hover = Some(crate::app::HoverState {
            text: "int a".into(),
            row: 2,
            col: 3,
            diagnostics: Vec::new(),
            interactive: true,
        });
        app.signature = Some(crate::app::SignatureState {
            label: "f(int x)".into(),
            active_param: Some(2..7),
            anchor: (2, 3),
        });
        cx.notify();
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(
            app.hover.is_some(),
            "the frame painted with a stale hover row"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// One wheel event at `position`.
fn wheel(position: gpui::Point<gpui::Pixels>, dx: f32, dy: f32) -> gpui::ScrollWheelEvent {
    gpui::ScrollWheelEvent {
        position,
        delta: gpui::ScrollDelta::Pixels(point(px(dx), px(dy))),
        modifiers: Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
    }
}

/// A hover answer that is larger than the popup scrolls in the popup, down
/// and sideways. The wheel on the popup does not get to the code. A wheel on
/// the code hides the popup.
#[gpui::test]
async fn a_long_hover_scrolls_in_the_popup(cx: &mut TestAppContext) {
    use crate::app::{AppEvent, HoverState};
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));

    // Forty paragraphs, then one code line that is wider than the popup.
    let long = format!(
        "{}```\n{}\n```",
        "A line of the answer.\n\n".repeat(40),
        "x".repeat(400)
    );
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        app.hover = Some(HoverState {
            text: long.clone(),
            row: 0,
            col: 4,
            diagnostics: Vec::new(),
            interactive: true,
        });
        cx.notify();
    });
    cx.run_until_parked();

    let popup = cx
        .debug_bounds("hover-popup")
        .expect("the popup is painted");
    assert!(popup.size.width <= px(640.) && popup.size.height <= px(240.));
    app.update_in(cx, |app, _w, _cx| {
        let max = app.hover_scroll.max_offset();
        assert!(max.y > px(0.), "the answer goes on below the popup");
        assert!(max.x > px(0.), "the code line is wider than the popup");
        assert_eq!(app.hover_scroll.offset(), point(px(0.), px(0.)));
    });

    cx.simulate_event(wheel(popup.center(), 0., -60.));
    cx.run_until_parked();
    cx.simulate_event(wheel(popup.center(), -80., 0.));
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.hover_scroll.offset(), point(px(-80.), px(-60.)));
        assert!(
            app.hover.is_some(),
            "the wheel on the popup is not a code scroll"
        );
    });

    // The reply for a new cell starts at its top. Its one long paragraph
    // wraps, so there is nothing to show sideways.
    app.update_in(cx, |app, _w, cx| {
        app.apply_app_event(AppEvent::Hover {
            generation: 0,
            text: Some("word ".repeat(2000)),
            row: 0,
            col: 4,
        });
        cx.notify();
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.hover_scroll.offset(), point(px(0.), px(0.)));
        assert_eq!(app.hover_scroll.max_offset().x, px(0.), "prose wraps");
        assert!(app.hover_scroll.max_offset().y > px(0.));
    });

    // The popup starts below row 0, so a point on row 0 is on the code.
    let cell = cx.debug_bounds("code-cell-0").expect("row 0 painted");
    let on_code = point(
        cell.origin.x + px(1.),
        cell.origin.y + px(crate::panels::code_view::LINE_H / 2.0),
    );
    cx.simulate_event(wheel(on_code, 0., -20.));
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.hover.is_none(), "a code scroll hides the popup");
    });
    assert!(cx.debug_bounds("hover-popup").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Open a file of 200 equal lines, and wait until the layout is steady. A
/// panel slides in on the wall clock at the start (`SIDEBAR_SLIDE_MS`), and
/// the code moves with it.
fn hover_window(
    cx: &mut TestAppContext,
) -> (PathBuf, gpui::Entity<JadeApp>, &mut gpui::VisualTestContext) {
    let (dir, _cpp) = test_workspace();
    let file = dir.join("long.cpp");
    std::fs::write(&file, "    int alpha_value = 1;\n".repeat(200)).unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();
    std::thread::sleep(std::time::Duration::from_millis(260));
    for _ in 0..2 {
        app.update_in(cx, |_app, _w, cx| cx.notify());
        cx.run_until_parked();
    }
    (dir, app, cx)
}

/// Move the pointer from `from` to `to` one half pixel at a time, and paint
/// after each step. A hand gives the app each point of the path. A test that
/// jumps to the target does not see the points between.
fn glide(
    cx: &mut gpui::VisualTestContext,
    from: gpui::Point<gpui::Pixels>,
    to: gpui::Point<gpui::Pixels>,
) {
    let (dx, dy) = (f32::from(to.x - from.x), f32::from(to.y - from.y));
    let steps = (dx.hypot(dy) * 2.0).ceil().max(1.0) as usize;
    for i in 1..=steps {
        let t = i as f32 / steps as f32;
        cx.simulate_mouse_move(
            point(from.x + px(dx * t), from.y + px(dy * t)),
            None,
            Modifiers::default(),
        );
        cx.run_until_parked();
    }
}

/// Send the reply that the LSP task sends for the last hover request.
fn hover_reply(app: &gpui::Entity<JadeApp>, cx: &mut gpui::VisualTestContext, text: &str) {
    app.update_in(cx, |app, _w, cx| {
        let (row, col, generation) = app.hover_request().expect("a hover request is open");
        app.apply_app_event(crate::app::AppEvent::Hover {
            generation,
            text: (!text.is_empty()).then(|| text.to_string()),
            row,
            col,
        });
        cx.notify();
    });
    cx.run_until_parked();
}

/// Put the pointer on the code at `at`, and send the reply for that cell.
/// Gives the bounds of the popup.
fn hover_at(
    app: &gpui::Entity<JadeApp>,
    cx: &mut gpui::VisualTestContext,
    at: gpui::Point<gpui::Pixels>,
) -> gpui::Bounds<gpui::Pixels> {
    app.update_in(cx, |app, _w, cx| {
        app.hover = None;
        cx.notify();
    });
    cx.simulate_mouse_move(at, None, Modifiers::default());
    cx.run_until_parked();
    hover_reply(app, cx, "int alpha_value\n\nThe first number of the sum.");
    cx.debug_bounds("hover-popup")
        .expect("the popup is painted")
}

/// The pointer goes straight down from a word into its hover popup, and the
/// popup stays. Regression for three faults that hid the popup on the way:
/// the border of the popup was not in its hitbox, the popup started to the
/// right of a pointer on the right half of a character, and a code view
/// between two rows left a gap below the row.
#[gpui::test]
async fn the_pointer_goes_down_into_the_hover_popup(cx: &mut TestAppContext) {
    let (dir, app, cx) = hover_window(cx);
    let cw = app.update_in(cx, |app, _w, _cx| app.char_w());
    let half_line = px(crate::panels::code_view::LINE_H / 2.0);

    // The wheel moves the code to positions between two rows, the last one
    // also between two pixels.
    let mut scrolled = 0.;
    for scroll in [0., -30., -17.3] {
        if scroll != 0. {
            // The popup of the last pass is on the code, and takes the wheel.
            app.update_in(cx, |app, _w, cx| {
                app.hover = None;
                cx.notify();
            });
            cx.run_until_parked();
            let on_code = cx.debug_bounds("code-cell-8").expect("row 8 painted");
            cx.simulate_event(wheel(on_code.center(), 0., scroll));
            cx.run_until_parked();
            scrolled += scroll;
        }
        app.update_in(cx, |app, _w, _cx| {
            assert!(
                (app.editor_v_scroll() - scrolled).abs() < 0.01,
                "the code moved"
            );
        });
        // Two points that are half a character apart: one is on the left
        // half of a character, the other on the right half.
        for chars in [7.3, 7.8] {
            let row = cx.debug_bounds("code-cell-5").expect("row 5 painted");
            let start = point(row.origin.x + px(chars * cw), row.origin.y + half_line);
            let popup = hover_at(&app, cx, start);
            // The layout puts the popup on a device pixel. The row is not
            // always on one.
            assert!(
                (f32::from(popup.top()) - f32::from(row.bottom())).abs() <= 0.5,
                "the popup touches its row: popup={popup:?} row={row:?}"
            );
            assert!(
                popup.left() < start.x && start.x < popup.right(),
                "the pointer is above the popup: popup={popup:?} pointer={start:?}"
            );

            let end = point(start.x, popup.top() + px(12.));
            glide(cx, start, end);
            app.update_in(cx, |app, _w, _cx| {
                assert!(
                    app.hover.is_some(),
                    "the popup stays: scroll={scroll} chars={chars}"
                );
                assert!(
                    app.hover_request().is_none(),
                    "the popup got the pointer, not the row below it"
                );
            });
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The popup stays while the pointer goes to it on a path that is not
/// straight down, and it hides when the pointer goes away from it.
#[gpui::test]
async fn the_hover_popup_stays_while_the_pointer_goes_to_it(cx: &mut TestAppContext) {
    let (dir, app, cx) = hover_window(cx);
    let cw = app.update_in(cx, |app, _w, _cx| app.char_w());
    let half_line = px(crate::panels::code_view::LINE_H / 2.0);
    let row = cx.debug_bounds("code-cell-5").expect("row 5 painted");
    let start = point(row.origin.x + px(7.3 * cw), row.origin.y + half_line);
    let shown = |app: &gpui::Entity<JadeApp>, cx: &mut gpui::VisualTestContext| {
        app.update_in(cx, |app, _w, _cx| app.hover.is_some())
    };

    // Along the row, above the popup. The cells there have no answer, and
    // the popup stays. A cell with an answer replaces the popup.
    let popup = hover_at(&app, cx, start);
    let along = point(start.x + px(5. * cw), start.y);
    glide(cx, start, along);
    assert!(shown(&app, cx), "a move above the popup keeps it");
    hover_reply(&app, cx, "");
    assert!(shown(&app, cx), "an empty reply on the way keeps the popup");
    hover_reply(&app, cx, "int alpha_value");
    let moved = cx
        .debug_bounds("hover-popup")
        .expect("the popup is painted");
    assert!(
        moved.left() > popup.left(),
        "the new answer has its own popup"
    );
    glide(cx, along, point(along.x, moved.top() + px(12.)));
    assert!(shown(&app, cx), "then down into the popup");

    // Down and to the left, to a point next to the popup. Then into it.
    let popup = hover_at(&app, cx, start);
    let beside = point(popup.left() - px(2.), popup.top() + px(10.));
    glide(cx, start, beside);
    assert!(shown(&app, cx), "a pointer next to the popup keeps it");
    let inside = point(popup.left() + px(8.), popup.top() + px(10.));
    glide(cx, beside, inside);
    assert!(shown(&app, cx), "the pointer is in the popup");

    // Out of the popup: a small distance keeps it, a large distance hides it.
    glide(cx, inside, beside);
    assert!(shown(&app, cx), "the pointer is out by 2 px only");
    glide(cx, beside, point(popup.left() - px(40.), beside.y));
    assert!(!shown(&app, cx), "the pointer went away from the popup");
    assert!(
        cx.debug_bounds("hover-popup").is_none(),
        "the frame shows it"
    );

    // Up, to the row above.
    hover_at(&app, cx, start);
    glide(cx, start, point(start.x, start.y - px(20.)));
    assert!(!shown(&app, cx), "a move up hides the popup");

    // To the left along the row, past the left edge of the popup.
    hover_at(&app, cx, start);
    glide(cx, start, point(start.x - px(6. * cw), start.y));
    assert!(
        !shown(&app, cx),
        "a move away along the row hides the popup"
    );

    // Down and up on the cell of the popup. The pointer goes away from the
    // popup by more than the slack, but it stays on the cell.
    hover_at(&app, cx, start);
    let low = point(start.x, start.y + px(8.));
    glide(cx, start, low);
    glide(cx, low, point(start.x, start.y - px(8.)));
    assert!(shown(&app, cx), "the pointer is on the cell of the popup");

    // Out of the popup to the right of the text, where there is no code.
    let popup = hover_at(&app, cx, start);
    assert!(
        popup.right() > row.right(),
        "the popup is wider than the text"
    );
    let inside = point(popup.right() - px(4.), popup.top() + px(10.));
    glide(cx, start, inside);
    assert!(shown(&app, cx), "the pointer is in the popup");
    let beside = point(popup.right() + px(2.), inside.y);
    glide(cx, inside, beside);
    assert!(shown(&app, cx), "the pointer is out by 2 px only");
    glide(cx, beside, point(popup.right() + px(40.), inside.y));
    assert!(!shown(&app, cx), "the pointer went away, off the code");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The squiggle tooltip shows at once, before the LSP reply. It is not in the
/// way: the pointer goes through it to the code.
#[gpui::test]
async fn the_squiggle_tooltip_does_not_take_the_pointer(cx: &mut TestAppContext) {
    use crate::app::HoverState;
    let (dir, app, cx) = hover_window(cx);
    let half_line = px(crate::panels::code_view::LINE_H / 2.0);
    let row = cx.debug_bounds("code-cell-5").expect("row 5 painted");
    let start = point(row.origin.x + px(60.), row.origin.y + half_line);
    cx.simulate_mouse_move(start, None, Modifiers::default());
    app.update_in(cx, |app, _w, cx| {
        app.hover = Some(HoverState {
            text: String::new(),
            row: 5,
            col: 8,
            diagnostics: vec![(None, "unused variable 'alpha_value'".into())],
            interactive: false,
        });
        cx.notify();
    });
    cx.run_until_parked();
    let tip = cx
        .debug_bounds("hover-popup")
        .expect("the tooltip is painted");

    let below = point(start.x, tip.top() + px(10.));
    assert!(tip.contains(&below));
    glide(cx, start, below);
    app.update_in(cx, |app, _w, _cx| {
        assert!(
            app.hover.is_none(),
            "row 6 got the pointer and has no squiggle"
        );
        assert_eq!(app.hover_request().map(|(row, ..)| row), Some(6));
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// A signature that is longer than the hint scrolls to its active parameter.
/// A horizontal swipe moves the label. A vertical wheel goes on to the code.
#[gpui::test]
async fn a_long_signature_scrolls_to_its_active_parameter(cx: &mut TestAppContext) {
    use crate::app::{AppEvent, HoverState};
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));

    let params: Vec<String> = (0..40).map(|i| format!("int parameter_{i}")).collect();
    let label = format!("make({})", params.join(", "));
    let start = label.find("int parameter_30").unwrap();
    let active = start..start + "int parameter_30".len();
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        app.apply_app_event(AppEvent::SignatureHelp {
            generation: 0,
            hint: Some(jade_lsp::SignatureHint {
                label: label.clone(),
                active_param: Some(active.clone()),
            }),
            anchor: (2, 6),
        });
        cx.notify();
    });
    cx.run_until_parked();
    // The first frame paints the label. The second frame scrolls it.
    app.update_in(cx, |_app, _w, cx| cx.notify());
    cx.run_until_parked();

    let hint = cx
        .debug_bounds("signature-hint")
        .expect("the hint is painted");
    assert!(hint.size.width <= px(560.));
    let scrolled = app.update_in(cx, |app, _w, _cx| {
        let scroll = &app.signature_scroll;
        assert!(
            scroll.max_offset().x > px(0.),
            "the label is longer than the hint"
        );
        let view = scroll.bounds();
        let param = scroll.bounds_for_item(1).expect("child 1 is the parameter");
        let x = scroll.offset().x;
        assert!(
            view.left() <= param.left() + x && param.right() + x <= view.right(),
            "the active parameter is in view: view={view:?} param={param:?} x={x:?}"
        );
        x
    });
    assert!(scrolled < px(-50.), "parameter 30 is far to the right");

    // A hover popup away from the hint shows which wheel events get to the
    // code: a code scroll hides it.
    let show_hover = |app: &mut JadeApp| {
        app.hover = Some(HoverState {
            text: "int beta".into(),
            row: 3,
            col: 4,
            diagnostics: Vec::new(),
            interactive: true,
        });
    };
    app.update_in(cx, |app, _w, cx| {
        show_hover(app);
        cx.notify();
    });
    cx.run_until_parked();

    cx.simulate_event(wheel(hint.center(), 50., 0.));
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.signature_scroll.offset().x, scrolled + px(50.));
        assert!(app.hover.is_some(), "the swipe stops at the hint");
    });

    cx.simulate_event(wheel(hint.center(), 0., -40.));
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(
            app.signature_scroll.offset().x,
            scrolled + px(50.),
            "a vertical wheel does not move the label"
        );
        assert!(app.hover.is_none(), "the vertical wheel got to the code");
    });

    // A short label starts at its left end, and the hint is as wide as the
    // label.
    app.update_in(cx, |app, _w, cx| {
        app.apply_app_event(AppEvent::SignatureHelp {
            generation: 0,
            hint: Some(jade_lsp::SignatureHint {
                label: "Point(int x, int y)".into(),
                active_param: Some(13..18),
            }),
            anchor: (2, 6),
        });
        cx.notify();
    });
    cx.run_until_parked();
    app.update_in(cx, |_app, _w, cx| cx.notify());
    cx.run_until_parked();
    let hint = cx
        .debug_bounds("signature-hint")
        .expect("the hint is painted");
    assert!(hint.size.width < px(200.), "width {:?}", hint.size.width);
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.signature_scroll.max_offset().x, px(0.));
        assert_eq!(app.signature_scroll.offset().x, px(0.));
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// After the code list scrolls horizontally, a click at the same physical pixel
/// must map to a column shifted by the scroll amount (the click→column mapping
/// folds in `editor_h_scroll`). Regression for "everything misaligns when I
/// scroll sideways".
#[gpui::test]
async fn horizontal_scroll_click_maps_to_shifted_column(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("jade-hscroll-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.cpp");
    // One very long line so there's room to scroll sideways and click deep.
    std::fs::write(&file, format!("int x = {};\n", "a".repeat(300))).unwrap();
    let (deps, app_rx) = test_deps(dir.clone());

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    let cell = cx.debug_bounds("code-cell-0").expect("row 0 painted");
    let cw = app.update_in(cx, |app, _w, _cx| app.char_w());
    // A fixed physical click position ~20 columns into the (unscrolled) row.
    let click = gpui::point(
        cell.origin.x + px(20.0 * cw + 1.0),
        cell.origin.y + px(crate::panels::code_view::LINE_H / 2.0),
    );
    cx.simulate_click(click, Modifiers::default());
    let col0 = app.update_in(cx, |app, _w, _cx| {
        app.editor.active_tab().unwrap().caret_point().col
    });

    // Scroll right by ~30 columns, then click the SAME physical pixel.
    let shift_cols = 30.0;
    app.update_in(cx, |app, _w, cx| {
        app.code_scroll
            .0
            .borrow()
            .base_handle
            .set_offset(gpui::point(px(-shift_cols * cw), px(0.)));
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_click(click, Modifiers::default());
    let col1 = app.update_in(cx, |app, _w, _cx| {
        app.editor.active_tab().unwrap().caret_point().col
    });

    assert!(
        (col1 as i64 - col0 as i64 - shift_cols as i64).abs() <= 1,
        "same click after scrolling {shift_cols} cols right should land ~{shift_cols} cols further: col0={col0} col1={col1}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Typing `(` (and `,`) through the real IME pipeline triggers a signature-help
/// request; typing an ordinary identifier char does not. This proves the
/// keystroke → `on_text_inserted` → `schedule_signature_help` routing that the
/// end-to-end `--smoke sighelp` exercises against real clangd.
#[gpui::test]
async fn typing_open_paren_triggers_signature_help(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone()); // focuses the editor
        cx.notify();
    });
    cx.run_until_parked();

    let before = app.read_with(cx, |app, _| app.sig_help_requests);
    cx.simulate_input("(");
    let after_paren = app.read_with(cx, |app, _| app.sig_help_requests);
    assert_eq!(
        after_paren,
        before + 1,
        "typing `(` requests signature help"
    );

    cx.simulate_input("x"); // an identifier char must NOT trigger it
    let after_ident = app.read_with(cx, |app, _| app.sig_help_requests);
    assert_eq!(
        after_ident, after_paren,
        "identifier chars don't trigger it"
    );

    cx.simulate_input(","); // a new argument re-triggers
    let after_comma = app.read_with(cx, |app, _| app.sig_help_requests);
    assert_eq!(after_comma, after_paren + 1, "typing `,` re-requests");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Welcome mode (§2): assembled with `workspace_opened=false`, the tree is NOT
/// scanned (no fallback repo-root scan) and there is no active file.
#[test]
fn no_workspace_leaves_tree_unscanned() {
    let (dir, _file) = test_workspace();
    let (mut deps, _rx) = test_deps(dir.clone());
    deps.workspace_opened = false;
    deps.active_file = None;
    let app = JadeApp::assemble(deps);
    assert!(!app.workspace_opened);
    assert!(app.tree.is_none(), "welcome mode must not scan a tree");
    assert!(app.active_file.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui::test]
async fn typing_inserts_through_input_pipeline(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // Click at the very start of row 2 ("    int beta = 2;").
    let cell = cx
        .debug_bounds("code-cell-2")
        .expect("code cell for row 2 was painted");
    cx.simulate_click(
        point(
            cell.origin.x + px(1.0),
            cell.origin.y + px(crate::panels::code_view::LINE_H / 2.0),
        ),
        Modifiers::default(),
    );

    // Type through the platform input pipeline (IME replace_text_in_range).
    cx.simulate_input("zz");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(
            tab.line(2),
            "zz    int beta = 2;",
            "typed text did not reach the buffer"
        );
        assert!(tab.buffer.is_dirty());
    });

    // Backspace through the key pipeline.
    cx.simulate_keystrokes("backspace");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(
            app.editor.active_tab().unwrap().line(2),
            "z    int beta = 2;"
        );
    });
}

/// Auto-indent end to end in a Verilog file: Enter after `begin` adds one
/// step, and a typed `end` re-aligns to the matching `begin`.
#[gpui::test]
async fn verilog_auto_indent_through_input_pipeline(cx: &mut TestAppContext) {
    let (dir, _cpp) = test_workspace();
    let file = dir.join("top.v");
    std::fs::write(&file, "always @(posedge clk) begin\n\tq <= d;\n").unwrap();
    let (deps, app_rx) = test_deps(dir);

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        let tab = app.editor.active_tab_mut().unwrap();
        let end = tab.buffer.len_bytes();
        tab.buffer.set_caret(end);
        cx.notify();
    });
    cx.run_until_parked();

    // The caret sits after "\tq <= d;\n" (column 0 of row 2). Enter first: the
    // balanced line above keeps its indent.
    cx.simulate_input("\tif (rst) begin");
    cx.simulate_keystrokes("enter");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(2), "\tif (rst) begin");
        // Enter after `begin` adds one indent step.
        assert_eq!(tab.line(3), "\t\t");
    });

    // Type `end`: the line re-aligns from two tabs to the `if`'s one tab.
    cx.simulate_input("end");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(3), "\tend", "`end` aligns to its `begin`");
    });
}

/// The Python typing rules end to end, one key at a time: a bracket closes
/// itself, Enter between the pair opens an indented line, Tab inserts spaces,
/// `return` ends the block, and `else:` moves one step out.
#[gpui::test]
async fn python_typing_through_input_pipeline(cx: &mut TestAppContext) {
    let (dir, _cpp) = test_workspace();
    let file = dir.join("train.py");
    std::fs::write(&file, "").unwrap();
    let (deps, app_rx) = test_deps(dir);

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    let text = |app: &mut JadeApp| app.editor.active_tab().unwrap().buffer.to_string();

    // `(` closes itself, and `)` steps over the closer.
    for ch in ["d", "e", "f", " ", "f", "(", "a", ")", ":"] {
        cx.simulate_input(ch);
    }
    app.update_in(cx, |app, _w, _cx| assert_eq!(text(app), "def f(a):"));

    // Enter after `:` indents with spaces. Enter between `(` and `)` opens an
    // indented line and puts the closer on its own line.
    cx.simulate_keystrokes("enter");
    for ch in ["x", " ", "=", " ", "g", "("] {
        cx.simulate_input(ch);
    }
    cx.simulate_keystrokes("enter");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(text(app), "def f(a):\n    x = g(\n        \n    )");
    });

    // Tab in a file that indents with spaces inserts spaces.
    cx.simulate_input("1");
    cx.simulate_keystrokes("tab");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.editor.active_tab().unwrap().line(2), "        1   ");
    });

    // `else:` typed at the indent of the body moves one step out, and a
    // `return` line ends its block.
    app.update_in(cx, |app, _w, cx| {
        let tab = app.editor.active_tab_mut().unwrap();
        tab.buffer
            .edit(0..tab.buffer.len_bytes(), "if a:\n    b = 1");
        cx.notify();
    });
    cx.simulate_keystrokes("enter");
    for ch in ["e", "l", "s", "e", ":"] {
        cx.simulate_input(ch);
    }
    cx.simulate_keystrokes("enter");
    cx.simulate_input("return 2");
    cx.simulate_keystrokes("enter");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(text(app), "if a:\n    b = 1\nelse:\n    return 2\n");
    });
}

/// Regression: a plain click (down + the tiny pressed-button move macOS sends
/// before up) on a VISIBLE row must never scroll the list. This was the
/// "editor constantly jumps around when I click" bug.
#[gpui::test]
async fn click_on_visible_row_does_not_scroll(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("jade-noscroll-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.cpp");
    let body: String = (0..300)
        .map(|i| format!("static int line_{i} = {i};\n"))
        .collect();
    std::fs::write(&file, body).unwrap();
    let (deps, app_rx) = test_deps(dir);

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    let (top0, rows) = app.update_in(cx, |app, _w, _cx| {
        (
            app.editor_scroll_top(),
            app.editor_rows.load(std::sync::atomic::Ordering::Relaxed),
        )
    });
    println!("top0={top0} rows={rows}");

    // Click a row in the middle of the viewport, with the drag-move a real
    // click generates.
    let probe = top0 + (rows as usize) / 2;
    let cell = cx
        .debug_bounds(match probe {
            _ => Box::leak(format!("code-cell-{probe}").into_boxed_str()) as &'static str,
        })
        .expect("probe row visible");
    let pos = gpui::point(
        cell.origin.x + px(30.),
        cell.origin.y + px(crate::panels::code_view::LINE_H / 2.0),
    );
    cx.simulate_mouse_down(pos, gpui::MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(pos, gpui::MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(pos, gpui::MouseButton::Left, Modifiers::default());
    cx.run_until_parked();

    let top1 = app.update_in(cx, |app, _w, _cx| app.editor_scroll_top());
    assert_eq!(
        top1, top0,
        "clicking a visible row must not scroll (top {top0} -> {top1})"
    );
}

/// Same as above but with the list scrolled deep into the file — exercises
/// `editor_scroll_top()` (top_item) accuracy, including the PAD_TOP offset.
#[gpui::test]
async fn click_on_visible_row_when_scrolled_does_not_scroll(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("jade-noscroll2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.cpp");
    let body: String = (0..300)
        .map(|i| format!("static int line_{i} = {i};\n"))
        .collect();
    std::fs::write(&file, body).unwrap();
    let (deps, app_rx) = test_deps(dir);

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // Scroll deep, then re-read where the viewport actually is.
    app.update_in(cx, |app, _w, cx| {
        app.code_scroll
            .scroll_to_item(150, gpui::ScrollStrategy::Top);
        cx.notify();
    });
    cx.run_until_parked();
    let (top0, rows) = app.update_in(cx, |app, _w, _cx| {
        (
            app.editor_scroll_top(),
            app.editor_rows.load(std::sync::atomic::Ordering::Relaxed),
        )
    });
    println!("scrolled: top0={top0} rows={rows}");

    for offset in [1usize, (rows as usize) / 2, rows as usize - 2] {
        let probe = top0 + offset;
        let sel: &'static str = Box::leak(format!("code-cell-{probe}").into_boxed_str());
        let Some(cell) = cx.debug_bounds(sel) else {
            println!("row {probe} not painted; skipping");
            continue;
        };
        let pos = gpui::point(
            cell.origin.x + px(30.),
            cell.origin.y + px(crate::panels::code_view::LINE_H / 2.0),
        );
        cx.simulate_mouse_down(pos, gpui::MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(pos, gpui::MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(pos, gpui::MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        let top1 = app.update_in(cx, |app, _w, _cx| app.editor_scroll_top());
        assert_eq!(
            top1, top0,
            "clicking visible row {probe} (offset {offset}) scrolled {top0} -> {top1}"
        );
    }
}

/// Clicking to the RIGHT of a line's text (inside the row, past the last char)
/// must put the caret at that line's end; typing with the caret scrolled out of
/// view must follow-scroll so the caret is visible again.
#[gpui::test]
async fn click_past_eol_and_type_follow_scroll(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("jade-eol-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.cpp");
    let body: String = (0..300)
        .map(|i| format!("static int line_{i} = {i};\n"))
        .collect();
    std::fs::write(&file, body).unwrap();
    let (deps, app_rx) = test_deps(dir);

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // Click far to the right of row 3's short text — caret must land at its EOL.
    let cell = cx.debug_bounds("code-cell-3").expect("row 3 painted");
    let pos = gpui::point(
        cell.origin.x + cell.size.width - px(20.),
        cell.origin.y + px(crate::panels::code_view::LINE_H / 2.0),
    );
    cx.simulate_click(pos, Modifiers::default());
    let eol = "static int line_3 = 3;".chars().count();
    app.update_in(cx, |app, _w, _cx| {
        let caret = app.editor.active_tab().unwrap().caret_point();
        assert_eq!(
            (caret.row, caret.col),
            (3, eol),
            "click right of code must set caret at that line's end"
        );
    });

    // Scroll the caret out of view (deep), then type: viewport must follow.
    app.update_in(cx, |app, _w, cx| {
        app.code_scroll
            .scroll_to_item(200, gpui::ScrollStrategy::Top);
        cx.notify();
    });
    cx.run_until_parked();
    let top_before = app.update_in(cx, |app, _w, _cx| app.editor_scroll_top());
    assert!(
        top_before > 100,
        "precondition: scrolled deep ({top_before})"
    );

    cx.simulate_input("z");
    cx.run_until_parked();
    let (top_after, rows, caret_row) = app.update_in(cx, |app, _w, _cx| {
        (
            app.editor_scroll_top(),
            app.editor_rows.load(std::sync::atomic::Ordering::Relaxed) as usize,
            app.editor.active_tab().unwrap().caret_point().row,
        )
    });
    assert_eq!(caret_row, 3);
    assert!(
        top_after <= caret_row && caret_row < top_after + rows,
        "typing out of view must scroll the caret back into view (top {top_after}, rows {rows})"
    );
}

/// ⌘⌫ deletes the whole current line; ⌘← is line-aware Home: first press goes
/// to the text edge (first non-whitespace), second to column 0.
#[gpui::test]
async fn cmd_backspace_and_smart_home(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // Caret into row 1 ("    int alpha = 1;") at col 8.
    let cell = cx.debug_bounds("code-cell-1").expect("row 1 painted");
    cx.simulate_click(
        gpui::point(
            cell.origin.x + px(8.0 * crate::panels::code_view::CHAR_W + 1.0),
            cell.origin.y + px(crate::panels::code_view::LINE_H / 2.0),
        ),
        Modifiers::default(),
    );

    // Smart home: ⌘← → col 4 (text edge), again → col 0, again → back to 4.
    cx.simulate_keystrokes("cmd-left");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.editor.active_tab().unwrap().caret_point().col, 4);
    });
    cx.simulate_keystrokes("cmd-left");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.editor.active_tab().unwrap().caret_point().col, 0);
    });
    cx.simulate_keystrokes("cmd-left");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.editor.active_tab().unwrap().caret_point().col, 4);
    });

    // ⌘⌫ deletes the whole line: row 1 becomes the old row 2.
    cx.simulate_keystrokes("cmd-backspace");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(1), "    int beta = 2;", "line 1 deleted wholesale");
        assert!(tab.buffer.is_dirty());
    });
}

/// ⌘F opens the find bar, typing routes into its captured buffer, the match
/// count + selection track the query, Enter walks matches, and replace-all
/// rewrites every hit through the real edit pipeline.
#[gpui::test]
async fn find_bar_opens_types_navigates_and_replaces(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // ⌘F opens the bar and hands its captured buffer keyboard focus.
    cx.simulate_keystrokes("cmd-f");
    cx.run_until_parked();
    app.update_in(cx, |app, window, _cx| {
        assert!(app.find.is_some(), "cmd-f must open the find bar");
        let focused = app
            .find_focus
            .as_ref()
            .map(|f| f.is_focused(window))
            .unwrap_or(false);
        assert!(focused, "find bar must own keyboard focus while open");
    });

    // "alpha" occurs on row 1 ("int alpha = 1;") and row 3 ("return alpha + beta;").
    cx.simulate_keystrokes("a l p h a");
    app.update_in(cx, |app, _w, _cx| {
        let st = app.find.as_ref().unwrap();
        assert_eq!(st.query, "alpha");
        assert_eq!(st.count(), 2, "two matches for alpha");
        // The current match is selected in the buffer (row 1's alpha).
        let sel = app.editor.active_tab().unwrap().buffer.selection();
        let start = app
            .editor
            .active_tab()
            .unwrap()
            .buffer
            .offset_to_point(sel.start());
        assert_eq!(start.row, 1, "first match selected on row 1");
    });

    // Enter walks to the next match (row 3), Enter again wraps back to row 1.
    cx.simulate_keystrokes("enter");
    app.update_in(cx, |app, _w, _cx| {
        let sel = app.editor.active_tab().unwrap().buffer.selection();
        let start = app
            .editor
            .active_tab()
            .unwrap()
            .buffer
            .offset_to_point(sel.start());
        assert_eq!(start.row, 3, "enter advances to the row-3 match");
    });
    cx.simulate_keystrokes("enter");
    app.update_in(cx, |app, _w, _cx| {
        let sel = app.editor.active_tab().unwrap().buffer.selection();
        let start = app
            .editor
            .active_tab()
            .unwrap()
            .buffer
            .offset_to_point(sel.start());
        assert_eq!(start.row, 1, "enter wraps back to the row-1 match");
    });

    // The replace row is shown by default (the dropdown). Click into the replace
    // field to focus it, then type — proving the fields are clickable.
    let rf = cx
        .debug_bounds("find-replace-field")
        .expect("replace field painted");
    cx.simulate_click(
        point(rf.origin.x + px(10.0), rf.origin.y + px(11.0)),
        Modifiers::default(),
    );
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(
            app.find.as_ref().unwrap().field,
            crate::find::FindField::Replace,
            "clicking the replace field makes it active"
        );
    });
    cx.simulate_keystrokes("g a m m a");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.find.as_ref().unwrap().replace, "gamma");
    });

    // Enter while the replace field is focused replaces the current match (row 1)
    // and advances — the other occurrence is untouched.
    cx.simulate_keystrokes("enter");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(
            tab.line(1),
            "    int gamma = 1;",
            "row 1 replaced via Enter"
        );
        assert_eq!(
            tab.line(3),
            "    return alpha + beta;",
            "row 3 not yet replaced"
        );
        assert_eq!(
            app.find.as_ref().unwrap().count(),
            1,
            "one alpha match left"
        );
    });
    // Enter again replaces the remaining match (row 3).
    cx.simulate_keystrokes("enter");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(
            tab.line(3),
            "    return gamma + beta;",
            "row 3 replaced via Enter"
        );
        assert_eq!(
            app.find.as_ref().unwrap().count(),
            0,
            "no alpha matches remain"
        );
    });

    // Esc closes the bar and returns focus to the editor.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    app.update_in(cx, |app, window, _cx| {
        assert!(app.find.is_none(), "escape closes the find bar");
        let focused = app
            .editor_focus
            .as_ref()
            .map(|f| f.is_focused(window))
            .unwrap_or(false);
        assert!(focused, "editor regains focus after the bar closes");
    });
}

/// The two reported find-bar breakages, through real GPUI dispatch: (1) editing
/// the buffer while the bar is open must rescan the matches so the wash ranges
/// don't go stale (the "typed a space/tab and the highlights slid off" bug),
/// and (2) clicking mid-text in the query field must put the caret between the
/// clicked chars so typing inserts there (previously append-only).
#[gpui::test]
async fn find_bar_tracks_edits_and_clicks_place_the_caret(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("cmd-f");
    cx.run_until_parked();
    cx.simulate_keystrokes("a l p h a");
    cx.run_until_parked();

    let before = app.update_in(cx, |app, _w, _cx| {
        let st = app.find.as_ref().unwrap();
        assert_eq!(st.count(), 2, "two alpha matches");
        st.matches.clone()
    });

    // Click into the editor at row 0 col 0 and type: the insertion lands before
    // both matches, so their byte ranges shift and the bar must follow.
    let row = cx.debug_bounds("code-cell-0").expect("row 0 painted");
    cx.simulate_click(
        point(row.origin.x + px(2.0), row.origin.y + px(2.0)),
        Modifiers::default(),
    );
    cx.run_until_parked();
    cx.simulate_keystrokes("x");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        let st = app.find.as_ref().unwrap();
        assert_eq!(st.count(), 2, "matches rescanned after the buffer edit");
        let shifted: Vec<_> = before.iter().map(|r| r.start + 1..r.end + 1).collect();
        assert_eq!(st.matches, shifted, "ranges follow the inserted byte");
    });

    // Click between the 2nd and 3rd chars of the query ("al|pha") using the
    // geometry the field's canvas captured (same data the real handler reads).
    let qf = cx
        .debug_bounds("find-query-field")
        .expect("query field painted");
    let (left, cw) = app.update_in(cx, |app, _w, _cx| {
        use std::sync::atomic::Ordering;
        (
            f32::from_bits(app.find_field_left[0].load(Ordering::Relaxed)),
            f32::from_bits(app.find_char_w.load(Ordering::Relaxed)),
        )
    });
    assert!(cw > 0.0, "field canvas measured the char advance");
    cx.simulate_click(
        point(px(left + 2.2 * cw), qf.origin.y + px(11.0)),
        Modifiers::default(),
    );
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(
            app.find.as_ref().unwrap().cursor,
            2,
            "click lands the caret between 'al' and 'pha'"
        );
    });

    // Typing now inserts at the caret (and rescans: "alzpha" matches nothing).
    cx.simulate_keystrokes("z");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        let st = app.find.as_ref().unwrap();
        assert_eq!(st.query, "alzpha", "char inserted mid-text at the caret");
        assert_eq!(st.count(), 0);
    });

    // Arrow keys move the caret and backspace deletes before it: from "alz|pha"
    // a → then ← round-trip leaves the caret after the 'z', and backspace
    // removes exactly it — mid-text, not the trailing 'a'.
    cx.simulate_keystrokes("right left backspace");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        let st = app.find.as_ref().unwrap();
        assert_eq!(st.query, "alpha", "backspace deleted the mid-text char");
        assert_eq!(st.count(), 2, "query restored, matches rescanned");
    });
}

/// End-to-end ghost text on an auto-indented line (§4.11): press Enter at the
/// end of an indented row (auto-indent copies the 4-space lead), feed the
/// `/infill` response the backend would send, and require a painted ghost run —
/// then Tab must insert the suggestion at the caret. This replays the reported
/// "no ghost text after Enter/indent" scenario through real GPUI dispatch.
#[gpui::test]
async fn ghost_text_paints_on_indented_line_and_tab_accepts(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    use jade_ai::AiState;

    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        // The backend is Ready before the edit — otherwise schedule_ghost bails.
        app.ai_status.state = AiState::Ready;
        cx.notify();
    });
    cx.run_until_parked();

    // Caret to the end of row 1 ("    int alpha = 1;"), then Enter: auto-indent
    // makes row 2 == "    " with the caret at col 4 — the reported scenario.
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("cmd-right");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();

    let (prefix, suffix) = app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(2), "    ", "Enter auto-indented the new row");
        assert_eq!(tab.caret_point().col, 4, "caret sits after the indent");
        assert!(
            app.ghost.is_none(),
            "no ghost yet — request still in flight"
        );
        let full = tab.buffer.to_string();
        let caret = tab.buffer.selection().caret();
        (full[..caret].to_string(), full[caret..].to_string())
    });

    // Deliver the `/infill` response the debounced task would have sent
    // (generation 1: the Enter was the only edit since launch).
    app.update_in(cx, |app, _w, cx| {
        app.apply_app_event(AppEvent::Ghost {
            generation: 1,
            content: Some("int gamma = alpha + beta;".into()),
            prefix,
            suffix,
            line_suffix: String::new(),
            anchor: (2, 4),
            max_lines: 6,
        });
        cx.notify();
    });
    cx.run_until_parked();

    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(
            app.ghost.as_ref().map(|g| g.text.as_str()),
            Some("int gamma = alpha + beta;"),
            "ghost state set from the infill response"
        );
    });
    assert!(
        cx.debug_bounds("ghost-run").is_some(),
        "ghost run must actually paint on the indented caret row"
    );

    // Tab accepts: the suggestion lands after the indent.
    cx.simulate_keystrokes("tab");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(
            tab.line(2),
            "    int gamma = alpha + beta;",
            "Tab inserted the ghost at the caret"
        );
        assert!(app.ghost.is_none(), "accepting consumes the ghost");
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// Word-by-word partial accept (⌥→, ported from JetBrains FLCC): each press
/// inserts just the next word of the ghost and the remainder stays ghosted —
/// served straight from the typed-through cache, no new model round-trip.
#[gpui::test]
async fn ghost_word_accept_keeps_remainder(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    use jade_ai::AiState;

    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        app.ai_status.state = AiState::Ready;
        cx.notify();
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("cmd-right");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();

    let (prefix, suffix) = app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        let full = tab.buffer.to_string();
        let caret = tab.buffer.selection().caret();
        (full[..caret].to_string(), full[caret..].to_string())
    });
    app.update_in(cx, |app, _w, cx| {
        app.apply_app_event(AppEvent::Ghost {
            generation: 1,
            content: Some("int gamma = 3;".into()),
            prefix,
            suffix,
            line_suffix: String::new(),
            anchor: (2, 4),
            max_lines: 6,
        });
        cx.notify();
    });
    cx.run_until_parked();

    // ⌥→ takes "int"; the rest stays ghosted without a new request.
    cx.simulate_keystrokes("alt-right");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(2), "    int", "first word inserted");
        assert_eq!(
            app.ghost.as_ref().map(|g| g.text.as_str()),
            Some(" gamma = 3;"),
            "remainder re-served from the typed-through cache"
        );
    });

    // Again: the leading space rides with the next word.
    cx.simulate_keystrokes("alt-right");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(2), "    int gamma", "second word inserted");
        assert_eq!(
            app.ghost.as_ref().map(|g| g.text.as_str()),
            Some(" = 3;"),
            "remainder still ghosted"
        );
    });

    // Tab lands the rest.
    cx.simulate_keystrokes("tab");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(2), "    int gamma = 3;", "Tab accepts the tail");
        assert!(app.ghost.is_none());
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// ⌘⇧C hands the active file off to CLion (status feedback; the launcher spawn
/// queues on the never-driven test runtime), while plain ⌘C stays copy — the
/// two share the "c" chord arm and must not shadow each other.
#[gpui::test]
async fn cmd_shift_c_opens_in_clion_plain_cmd_c_copies(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // Select the word under the caret so ⌘C has something to copy.
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("cmd-shift-c");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        let last = app.output.last().map(|s| s.as_str()).unwrap_or("");
        assert!(
            last.contains("Opening in CLion") && last.contains("main.cpp:2"),
            "⌘⇧C reports the hand-off target, got {last:?}"
        );
    });

    // ⌘A then ⌘C: still the plain copy path (no CLion status spam).
    cx.simulate_keystrokes("cmd-a");
    cx.simulate_keystrokes("cmd-c");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        let clion_lines = app
            .output
            .iter()
            .filter(|l| l.contains("Opening in CLion"))
            .count();
        assert_eq!(clion_lines, 1, "plain ⌘C must not trigger the hand-off");
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression (2026-07-18): a metalLLM run whose loss went non-finite fed NaN
/// samples into the training chart; `chart_canvas` passed them straight to
/// lyon's `line_to`, whose NaN assert aborts the whole process. Rendering the
/// runtime sidebar with NaN/inf samples in an otherwise-finite series must
/// paint the finite points and survive.
#[gpui::test]
async fn non_finite_scalars_render_without_crashing(cx: &mut TestAppContext) {
    use jade_telemetry::Kind;

    let (dir, _file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.runtime_visible = true;
        // NaN mixed into finite samples leaves scalar_stats finite (NaN loses
        // every comparison), so no range check upstream can catch this — the
        // exact shape that crashed. (An inf sample would poison the stored max
        // and get the whole series skipped upstream, never reaching the chart.)
        for (step, v) in [(0, 1.0), (1, f64::NAN), (2, 0.5), (3, 0.25)] {
            app.registry
                .note_scalar("loss", step, v, &app.prefs.clone());
            app.training.push_scalar("loss", step, v);
        }
        app.registry.set_enabled(Kind::Scalar, "loss", true);
        cx.notify();
    });
    // The paint pass runs here; before the fix this aborted with SIGABRT.
    cx.run_until_parked();

    let _ = std::fs::remove_dir_all(&dir);
}

/// Cross-file sync (§4.13), end to end: (1) a kernel rename in a .metal file
/// updates the host's string literal on disk; (2) a hyperparameter value
/// change propagates to the shader's declaration; (3) a one-token line edit
/// applies to the other occurrences in the same file.
#[gpui::test]
async fn sync_suggestions_detect_and_apply(cx: &mut TestAppContext) {
    let (dir, _file) = test_workspace();
    let host = dir.join("host.cpp");
    std::fs::write(
        &host,
        "#define N_EMBED_CFG 384\n\
         void build() {\n\
             p1 = makePipeline(library, \"embedForward\");\n\
             p2 = makePipeline(library, \"embedBackward\");\n\
         }\n",
    )
    .unwrap();
    let shader = dir.join("embed.metal");
    std::fs::write(
        &shader,
        "#define N_EMBED_CFG 384\n\
         kernel void embedForward(device float* x) {}\n\
         kernel void embedBackward(device float* x) {}\n",
    )
    .unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));

    // 1. Kernel rename: embedForward → embedFwd in the shader.
    app.update_in(cx, |app, _window, cx| {
        app.open_file(shader.clone());
        let idx = app.editor.active.unwrap();
        let tab = app.editor.active_tab_mut().unwrap();
        let text = tab.buffer.to_string();
        let at = text.find("embedForward").unwrap();
        tab.buffer.edit(at..at + "embedForward".len(), "embedFwd");
        // A direct buffer edit skips after_edit; promote the preview tab as it would.
        tab.preview = false;
        assert!(
            app.sync_detect(idx),
            "kernel rename must produce a suggestion"
        );
        match app.sync_suggestion.as_ref() {
            Some(crate::sync::SyncSuggestion::RenameKernel {
                old,
                new,
                refs,
                files,
            }) => {
                assert_eq!((old.as_str(), new.as_str()), ("embedForward", "embedFwd"));
                assert_eq!((*refs, *files), (1, 1));
            }
            other => panic!("expected RenameKernel, got {other:?}"),
        }
        app.sync_apply(cx);
    });
    let host_text = std::fs::read_to_string(&host).unwrap();
    assert!(
        host_text.contains("\"embedFwd\""),
        "host literal updated on disk"
    );
    assert!(!host_text.contains("\"embedForward\""), "old literal gone");
    assert!(
        host_text.contains("\"embedBackward\""),
        "other kernel untouched"
    );

    // 2. Hyperparameter: 384 → 512 in the host propagates to the shader.
    app.update_in(cx, |app, _window, cx| {
        app.open_file(host.clone());
        let idx = app.editor.active.unwrap();
        let tab = app.editor.active_tab_mut().unwrap();
        let text = tab.buffer.to_string();
        let at = text.find("384").unwrap();
        tab.buffer.edit(at..at + 3, "512");
        // A direct buffer edit skips after_edit; promote the preview tab as it would.
        tab.preview = false;
        assert!(
            app.sync_detect(idx),
            "value change must produce a suggestion"
        );
        match app.sync_suggestion.as_ref() {
            Some(crate::sync::SyncSuggestion::Hyperparam {
                name,
                to,
                sites,
                files,
            }) => {
                assert_eq!(name, "N_EMBED_CFG");
                assert_eq!(to, "512");
                assert_eq!((*sites, *files), (1, 1));
            }
            other => panic!("expected Hyperparam, got {other:?}"),
        }
        app.sync_apply(cx);
    });
    // The shader is open in a tab, so the propagation lands in its buffer.
    app.update_in(cx, |app, _window, _cx| {
        let tab = app.editor.tabs.iter().find(|t| t.path == shader).unwrap();
        assert!(
            tab.buffer.to_string().contains("N_EMBED_CFG 512"),
            "shader declaration updated in its open buffer"
        );
        assert!(tab.buffer.is_dirty(), "shader tab left dirty for review");
    });

    // 3. Similar lines: p.M → p.T on one line offers the other occurrences.
    let tensors = dir.join("tensors.cpp");
    std::fs::write(
        &tensors,
        "void alloc() {\n\
             Tensor q({p.M, p.K});\n\
             Tensor k({p.M, p.K});\n\
             Tensor v({p.M, p.N});\n\
         }\n",
    )
    .unwrap();
    app.update_in(cx, |app, _window, cx| {
        app.open_file(tensors.clone());
        let idx = app.editor.active.unwrap();
        let tab = app.editor.active_tab_mut().unwrap();
        let text = tab.buffer.to_string();
        let at = text.find("p.M").unwrap();
        tab.buffer.edit(at..at + 3, "p.T");
        assert!(app.sync_detect(idx), "token edit must produce a suggestion");
        match app.sync_suggestion.as_ref() {
            Some(crate::sync::SyncSuggestion::SimilarLines { from, to, count }) => {
                assert_eq!((from.as_str(), to.as_str()), ("p.M", "p.T"));
                assert_eq!(*count, 2, "two other occurrences remain");
            }
            other => panic!("expected SimilarLines, got {other:?}"),
        }
        app.sync_apply(cx);
        let after = app.editor.active_tab().unwrap().buffer.to_string();
        assert!(!after.contains("p.M"), "all occurrences replaced");
        assert_eq!(after.matches("p.T").count(), 3);
        // One undo restores the batch, leaving only the user's own edit.
        app.editor.active_tab_mut().unwrap().buffer.undo();
        let undone = app.editor.active_tab().unwrap().buffer.to_string();
        assert_eq!(undone.matches("p.T").count(), 1, "batch is one undo group");
        cx.notify();
    });

    let _ = std::fs::remove_dir_all(&dir);
}

/// Cross-file sync (§4.13), incremental rename: the detector must chain across
/// debounce windows (the host references the ORIGINAL name, not the last
/// snapshot's intermediate), and the apply must also rename derived host
/// identifiers such as `residualAddPipeline`.
#[gpui::test]
async fn sync_rename_chains_and_renames_derived_idents(cx: &mut TestAppContext) {
    let (dir, _file) = test_workspace();
    let host = dir.join("model.h");
    std::fs::write(
        &host,
        "struct Model {\n\
             MTL::ComputePipelineState* residualAddPipeline;\n\
             void build() {\n\
                 residualAddPipeline = makePipeline(library, \"residualAdd\");\n\
             }\n\
         };\n",
    )
    .unwrap();
    let shader = dir.join("elementwise.metal");
    std::fs::write(&shader, "kernel void residualAdd(device float* x) {}\n").unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));

    app.update_in(cx, |app, _window, cx| {
        app.open_file(shader.clone());
        let idx = app.editor.active.unwrap();

        // First debounce window: residualAdd → residualAddV.
        let tab = app.editor.active_tab_mut().unwrap();
        let text = tab.buffer.to_string();
        let at = text.find("residualAdd(").unwrap();
        tab.buffer
            .edit(at + "residualAdd".len()..at + "residualAdd".len(), "V");
        assert!(app.sync_detect(idx), "first step must suggest");

        // Second window: residualAddV → residualAddV2. The host has no
        // "residualAddV" reference — the suggestion must chain to the
        // original name instead of going stale.
        let tab = app.editor.active_tab_mut().unwrap();
        let text = tab.buffer.to_string();
        let at = text.find("residualAddV(").unwrap();
        tab.buffer
            .edit(at + "residualAddV".len()..at + "residualAddV".len(), "2");
        assert!(app.sync_detect(idx), "second step must re-suggest");
        match app.sync_suggestion.as_ref() {
            Some(crate::sync::SyncSuggestion::RenameKernel {
                old,
                new,
                refs,
                files,
            }) => {
                assert_eq!(old, "residualAdd", "anchored on the original name");
                assert_eq!(new, "residualAddV2");
                // The string literal + two residualAddPipeline identifiers.
                assert_eq!((*refs, *files), (3, 1));
            }
            other => panic!("expected chained RenameKernel, got {other:?}"),
        }
        app.sync_apply(cx);
    });
    let host_text = std::fs::read_to_string(&host).unwrap();
    assert!(host_text.contains("\"residualAddV2\""), "literal renamed");
    assert_eq!(
        host_text.matches("residualAddV2Pipeline").count(),
        2,
        "derived identifiers renamed at both sites"
    );
    assert!(!host_text.contains("\"residualAdd\""), "old literal gone");

    // A revert within the next window clears the pending suggestion.
    app.update_in(cx, |app, _window, cx| {
        let idx = app.editor.active.unwrap();
        let tab = app.editor.active_tab_mut().unwrap();
        let text = tab.buffer.to_string();
        let at = text.find("residualAddV2").unwrap();
        tab.buffer
            .edit(at..at + "residualAddV2".len(), "residualAddV3");
        assert!(app.sync_detect(idx), "rename after apply suggests again");
        let tab = app.editor.active_tab_mut().unwrap();
        let text = tab.buffer.to_string();
        let at = text.find("residualAddV3").unwrap();
        tab.buffer
            .edit(at..at + "residualAddV3".len(), "residualAddV2");
        assert!(app.sync_detect(idx), "revert must clear the banner");
        assert!(app.sync_suggestion.is_none(), "no suggestion after revert");
        cx.notify();
    });

    let _ = std::fs::remove_dir_all(&dir);
}

/// Cross-file sync scope (§4.13): with a directory selected in the file tree,
/// the rename scan covers ONLY that directory. References outside it are
/// neither counted nor rewritten. With no directory selected, the scan covers
/// the whole workspace.
#[gpui::test]
async fn sync_scope_follows_tree_selection(cx: &mut TestAppContext) {
    let (dir, _file) = test_workspace();
    let level = dir.join("level_1");
    std::fs::create_dir_all(&level).unwrap();
    let host_in = level.join("host.cpp");
    std::fs::write(
        &host_in,
        "p = makePipeline(library, \"residualAdd\"); residualAddPipeline = p;\n",
    )
    .unwrap();
    let host_out = dir.join("other.cpp");
    std::fs::write(&host_out, "q = makePipeline(library, \"residualAdd\");\n").unwrap();
    let shader = level.join("elementwise.metal");
    std::fs::write(&shader, "kernel void residualAdd(device float* x) {}\n").unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));

    app.update_in(cx, |app, _window, cx| {
        // Select the level directory in the tree, like before opening a
        // terminal there.
        app.select_tree_path(level.clone());
        app.open_file(shader.clone());
        let idx = app.editor.active.unwrap();
        let tab = app.editor.active_tab_mut().unwrap();
        let text = tab.buffer.to_string();
        let at = text.find("residualAdd").unwrap();
        tab.buffer
            .edit(at..at + "residualAdd".len(), "residualAddTiled");
        assert!(app.sync_detect(idx));
        match app.sync_suggestion.as_ref() {
            Some(crate::sync::SyncSuggestion::RenameKernel { refs, files, .. }) => {
                // Literal + derived identifier in level_1/host.cpp only —
                // other.cpp is outside the selected directory.
                assert_eq!((*refs, *files), (2, 1), "scan scoped to the selection");
            }
            other => panic!("expected RenameKernel, got {other:?}"),
        }
        assert!(app.sync_scope_is_narrow(), "banner shows the scope");
        app.sync_apply(cx);
    });
    let in_text = std::fs::read_to_string(&host_in).unwrap();
    assert!(in_text.contains("\"residualAddTiled\""));
    assert!(in_text.contains("residualAddTiledPipeline"));
    let out_text = std::fs::read_to_string(&host_out).unwrap();
    assert!(
        out_text.contains("\"residualAdd\""),
        "file outside the selected directory untouched"
    );

    // Clearing the selection widens the scope back to the workspace root.
    app.update_in(cx, |app, _window, cx| {
        app.tree_selection = None;
        let idx = app.editor.active.unwrap();
        let tab = app.editor.active_tab_mut().unwrap();
        let text = tab.buffer.to_string();
        let at = text.find("residualAddTiled").unwrap();
        tab.buffer
            .edit(at..at + "residualAddTiled".len(), "residualAddWide");
        assert!(app.sync_detect(idx));
        match app.sync_suggestion.as_ref() {
            Some(crate::sync::SyncSuggestion::RenameKernel {
                old, refs, files, ..
            }) => {
                // level_1/host.cpp now holds residualAddTiled (2 refs); the
                // untouched other.cpp still holds residualAdd, which no longer
                // matches — so the workspace-wide scan finds the 2 in-level refs.
                assert_eq!(old, "residualAddTiled");
                assert_eq!((*refs, *files), (2, 1));
            }
            other => panic!("expected RenameKernel, got {other:?}"),
        }
        assert!(!app.sync_scope_is_narrow(), "workspace-wide scope");
        cx.notify();
    });

    let _ = std::fs::remove_dir_all(&dir);
}

/// A tab-indented file: the caret bar must land on the glyph the caret column
/// points at, and a click on that glyph must come back as the same column.
///
/// The regression: the renderer handed CoreText a raw `\t`, which lays it out on
/// its own 28px stops, while the caret drew at `char column × 7.83px`. Every
/// tab-indented line drew the caret away from its text. Tabs now expand to
/// spaces at 4-column stops, and x ↔ column mapping goes through the display
/// column.
#[gpui::test]
async fn tab_indented_line_places_the_caret_on_the_glyph(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("jade-tabs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("tabs.cpp");
    // Row 1 is "\tint alpha = 1;" — it draws as "    int alpha = 1;", so char
    // column 4 ('t' of "int") sits at display column 7.
    std::fs::write(&file, "int main() {\n\tint alpha = 1;\n}\n").unwrap();
    let (deps, app_rx) = test_deps(dir.clone());

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    let cw = app.update_in(cx, |app, _w, _cx| app.char_w());
    let cell = cx
        .debug_bounds("code-cell-1")
        .expect("code cell for row 1 was painted");
    // Click at display column 7 → char column 4.
    let x = cell.origin.x + px(7.0 * cw);
    let y = cell.origin.y + px(crate::panels::code_view::LINE_H / 2.0);
    cx.simulate_click(point(x, y), Modifiers::default());
    app.update_in(cx, |app, _window, _cx| {
        let caret = app.editor.active_tab().unwrap().caret_point();
        assert_eq!(
            (caret.row, caret.col),
            (1, 4),
            "click on a tab-indented row"
        );
    });
    cx.run_until_parked();

    // The painted caret bar sits at the display column, not the char column
    // (which would draw it 3 columns to the left, inside the indent). Both
    // bounds come from the same post-click frame.
    let cell = cx.debug_bounds("code-cell-1").expect("code cell repainted");
    let caret = cx
        .debug_bounds("editor-caret")
        .expect("caret bar was painted");
    let offset = f32::from(caret.origin.x - cell.origin.x);
    assert!(
        (offset - 7.0 * cw).abs() < 1.0,
        "caret bar at display column 7 ({} px), got {offset} px (the char column \
         would be {} px)",
        7.0 * cw,
        4.0 * cw
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Explain card (§4.14) ─────────────────────────────────────────────────────

/// Give the app's chat backend a credential so `explain_trigger` takes the
/// real request path instead of parking the card on "no model available".
///
/// The request itself never reaches the network: `test_deps` builds a
/// current-thread runtime that is never driven, so the spawned task queues and
/// is never polled. The test then injects the deltas it wants to assert on.
fn stub_chat_credential(app: &JadeApp) {
    app.chat
        .set_credential_for_test(Some(jade_ai::ApiKey::new("sk-ant-test-not-a-real-key")));
}

/// Select a range in the open buffer by byte offsets.
fn select_bytes(app: &mut JadeApp, range: std::ops::Range<usize>) {
    let tab = app.editor.active_tab_mut().expect("a tab is open");
    tab.buffer
        .set_selection(jade_buffer::Selection::new(range.start, range.end));
}

/// ⌘⇧E over a selection opens a card, and it is really painted.
#[gpui::test]
async fn explain_opens_a_card_over_the_selection(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        cx.notify();
    });
    cx.run_until_parked();

    // "    int alpha = 1;" is row 1: bytes 13..31 of the fixture.
    app.update_in(cx, |app, _w, cx| {
        select_bytes(app, 17..31);
        cx.notify();
    });
    cx.simulate_keystrokes("cmd-shift-e");
    cx.run_until_parked();

    app.update_in(cx, |app, _w, _cx| {
        let c = app.explain.as_ref().expect("a card was opened");
        assert_eq!(c.start_row, 1, "anchored on the selected row");
        assert_eq!(c.language, "cpp");
        assert_eq!(c.generation, 1);
    });
    assert!(
        cx.debug_bounds("explain-card").is_some(),
        "the card must actually paint, not just exist in state"
    );
}

/// With nothing selected there is nothing to explain, and no request is spent.
#[gpui::test]
async fn explain_with_no_selection_opens_nothing(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        cx.notify();
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("cmd-shift-e");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.explain.is_none(), "no selection → no card");
        assert!(!app.toasts.is_empty(), "the user is told why");
    });
    assert!(cx.debug_bounds("explain-card").is_none());
}

/// Streamed deltas accumulate into the card's prose.
#[gpui::test]
async fn explain_streams_prose_into_the_card(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        app.explain_trigger(cx);
    });
    cx.run_until_parked();

    app.update_in(cx, |app, _w, cx| {
        app.apply_app_event(AppEvent::Explain {
            generation: 1,
            delta: jade_ai::ChatDelta::Started(jade_ai::ChatProviderId::Anthropic),
        });
        app.apply_app_event(AppEvent::Explain {
            generation: 1,
            delta: jade_ai::ChatDelta::Text("It declares ".into()),
        });
        app.apply_app_event(AppEvent::Explain {
            generation: 1,
            delta: jade_ai::ChatDelta::Text("alpha.".into()),
        });
        cx.notify();
        let c = app.explain.as_ref().unwrap();
        assert_eq!(c.prose, "It declares alpha.");
        assert_eq!(c.status().0, "Explaining…");
    });
}

/// An answer longer than the editor scrolls in the card: the card stays in the
/// editor, and the wheel moves its body.
#[gpui::test]
async fn a_long_answer_scrolls_in_the_card(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        app.explain_trigger(cx);
    });
    cx.run_until_parked();

    let prose = "It declares alpha.\n\n".repeat(200);
    app.update_in(cx, |app, _w, cx| {
        app.apply_app_event(AppEvent::Explain {
            generation: 1,
            delta: jade_ai::ChatDelta::Text(prose),
        });
        cx.notify();
    });
    cx.run_until_parked();

    let card = cx
        .debug_bounds("explain-card")
        .expect("the card is painted");
    app.update_in(cx, |app, _w, _cx| {
        assert!(
            app.explain_scroll.max_offset().y > px(0.),
            "the body has more to show"
        );
        assert_eq!(app.explain_scroll.offset().y, px(0.));
    });

    cx.simulate_event(gpui::ScrollWheelEvent {
        position: card.center(),
        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-120.))),
        modifiers: Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.explain_scroll.offset().y, px(-120.));
    });
}

/// A superseded request's deltas must never land in the new card. Aborting the
/// task is not enough — deltas can already be queued on the pump.
#[gpui::test]
async fn explain_drops_deltas_from_a_superseded_request(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        app.explain_trigger(cx);
        // A different selection supersedes.
        select_bytes(app, 36..49);
        app.explain_trigger(cx);
    });
    cx.run_until_parked();

    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.explain.as_ref().unwrap().generation, 2);
        app.apply_app_event(AppEvent::Explain {
            generation: 1,
            delta: jade_ai::ChatDelta::Text("STALE".into()),
        });
        app.apply_app_event(AppEvent::Explain {
            generation: 2,
            delta: jade_ai::ChatDelta::Text("fresh".into()),
        });
        assert_eq!(app.explain.as_ref().unwrap().prose, "fresh");
    });
}

/// Re-triggering on the SAME selection must not spend a second request.
#[gpui::test]
async fn explain_on_the_same_selection_is_idempotent(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        select_bytes(app, 17..31);
        app.explain_trigger(cx);
        let gen = app.explain.as_ref().unwrap().generation;
        app.explain_trigger(cx);
        assert_eq!(
            app.explain.as_ref().unwrap().generation,
            gen,
            "holding the chord must not re-request"
        );
    });
}

/// Esc closes the card — but only after any completion popup has had its turn.
#[gpui::test]
async fn escape_closes_the_card(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        select_bytes(app, 17..31);
        app.explain_trigger(cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("explain-card").is_some());

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.explain.is_none(), "escape closes the card");
    });
    assert!(cx.debug_bounds("explain-card").is_none());
}

/// The existing ⌘⇧A and ⌘C bindings must survive the new arms.
#[gpui::test]
async fn explain_binding_does_not_shadow_the_existing_chords(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        cx.notify();
    });
    cx.run_until_parked();

    let before = app.update_in(cx, |app, _w, _cx| app.asm_visible);
    cx.simulate_keystrokes("cmd-shift-a");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert_ne!(app.asm_visible, before, "cmd-shift-a still toggles ASM");
        assert!(app.explain.is_none(), "cmd-shift-a must not explain");
    });

    // ⌘E alone is the flow toggle, not Explain.
    cx.simulate_keystrokes("cmd-e");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.explain.is_none(), "cmd-e must not explain");
    });
}

// ── Ask (⌘K) ─────────────────────────────────────────────────────────────────

/// ⌘K over a selection opens the prompt. The text goes into the prompt and
/// not into the editor, and Enter starts a card that holds the question.
#[gpui::test]
async fn ask_sends_the_question_with_the_selection(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_chat_credential(app);
        cx.notify();
    });
    cx.run_until_parked();
    let source = app.read_with(cx, |app, _| {
        app.editor.active_tab().unwrap().buffer.to_string()
    });

    app.update_in(cx, |app, _w, cx| {
        select_bytes(app, 17..31);
        cx.notify();
    });
    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("ask-popup").is_some(),
        "the prompt must paint"
    );

    cx.simulate_input("can alpha be const");
    cx.simulate_keystrokes("tab");
    cx.simulate_input("?");
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        let ask = app.ask.as_ref().expect("the prompt is open");
        assert_eq!(ask.field.text, "can alpha be const?");
        assert_eq!((ask.start_row, ask.end_row), (1, 1));
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.buffer.to_string(), source, "the editor got none of it");
        assert!(app.explain.is_none(), "no request before Enter");
    });

    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(cx.debug_bounds("ask-popup").is_none());
    assert!(
        cx.debug_bounds("explain-card").is_some(),
        "the answer uses the card"
    );
    app.update_in(cx, |app, _w, cx| {
        assert!(app.ask.is_none());
        let c = app.explain.as_ref().expect("a card was opened");
        assert_eq!(c.question.as_deref(), Some("can alpha be const?"));
        assert_eq!(c.start_row, 1);
        assert_eq!(c.sel_range, 17..31);

        // A retry asks the same question again.
        app.apply_app_event(crate::app::AppEvent::Explain {
            generation: c.generation,
            delta: jade_ai::ChatDelta::Failed(jade_ai::ChatError::Overloaded),
        });
        app.explain_retry(cx);
        let c = app.explain.as_ref().unwrap();
        assert_eq!(c.question.as_deref(), Some("can alpha be const?"));
        assert!(c.in_flight());

        // A tool call of the agent shows on the card, and the text before
        // it goes. A step of an old request does nothing.
        let generation = app.explain.as_ref().unwrap().generation;
        app.apply_app_event(crate::app::AppEvent::Explain {
            generation,
            delta: jade_ai::ChatDelta::Text("I will search.".into()),
        });
        app.apply_app_event(crate::app::AppEvent::ExplainStep {
            generation: generation - 1,
            label: "Read old.cpp".into(),
        });
        app.apply_app_event(crate::app::AppEvent::ExplainStep {
            generation,
            label: "Search for \"alpha\"".into(),
        });
        let c = app.explain.as_ref().unwrap();
        assert_eq!(c.steps, vec!["Search for \"alpha\"".to_string()]);
        assert_eq!(c.prose, "");

        // ⌘⇧E on the same selection replaces the answer with an explanation.
        app.explain_trigger(cx);
        assert!(app.explain.as_ref().unwrap().question.is_none());
    });
}

/// ⌘K on a card with an answer opens the follow-up field in that card. The
/// follow-up request holds the conversation, and the card shows it.
#[gpui::test]
async fn ask_follow_up_continues_the_conversation(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        cx.notify();
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    cx.simulate_input("can alpha be const?");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();

    // While the answer is on its way, ⌘K is a new question, not a follow-up.
    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, cx| {
        assert!(app.ask.as_ref().is_some_and(|a| !a.follow_up));
        app.close_ask();
        let generation = app.explain.as_ref().unwrap().generation;
        app.apply_app_event(AppEvent::Explain {
            generation,
            delta: jade_ai::ChatDelta::Text("Yes.".into()),
        });
        app.apply_app_event(AppEvent::Explain {
            generation,
            delta: jade_ai::ChatDelta::Done {
                stop_reason: jade_ai::StopReason::EndTurn,
            },
        });
        cx.notify();
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("ask-follow-up").is_some(),
        "the field is in the card"
    );
    assert!(cx.debug_bounds("ask-popup").is_none(), "no second card");
    cx.simulate_input("and beta?");
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        let ask = app.ask.as_ref().expect("the field is open");
        assert!(ask.follow_up);
        assert_eq!(ask.field.text, "and beta?");
        assert_eq!(ask.sel_range, 17..31);
    });

    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(cx.debug_bounds("ask-follow-up").is_none());
    app.update_in(cx, |app, _w, cx| {
        assert!(app.ask.is_none());
        let c = app.explain.as_ref().unwrap();
        assert_eq!(c.question.as_deref(), Some("and beta?"));
        assert_eq!(c.history.len(), 1);
        assert_eq!(c.history[0].question, "can alpha be const?");
        assert_eq!(c.history[0].answer, "Yes.");
        assert!(c.in_flight());

        // A different selection starts a new conversation.
        let generation = c.generation;
        app.apply_app_event(AppEvent::Explain {
            generation,
            delta: jade_ai::ChatDelta::Text("Also yes.".into()),
        });
        app.apply_app_event(AppEvent::Explain {
            generation,
            delta: jade_ai::ChatDelta::Done {
                stop_reason: jade_ai::StopReason::EndTurn,
            },
        });
        select_bytes(app, 36..49);
        app.ask_trigger(cx);
        assert!(app.ask.as_ref().is_some_and(|a| !a.follow_up));
    });
}

/// Esc closes the prompt with no request, Enter with no question does
/// nothing, and the keyboard goes back to the editor.
#[gpui::test]
async fn ask_prompt_cancels_without_a_request(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_chat_credential(app);
        cx.notify();
    });
    cx.run_until_parked();

    // With nothing selected there is nothing to ask about.
    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, cx| {
        assert!(app.ask.is_none(), "no selection → no prompt");
        assert!(!app.toasts.is_empty(), "the user is told why");
        select_bytes(app, 17..31);
        cx.notify();
    });

    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    // A chord of the editor must not run under the prompt.
    cx.simulate_keystrokes("cmd-shift-e");
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert!(app.ask.is_some(), "Enter with no question does nothing");
        assert!(app.explain.is_none());
    });

    cx.simulate_input("never mind");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("ask-popup").is_none());
    app.read_with(cx, |app, _| {
        assert!(app.ask.is_none());
        assert!(app.explain.is_none(), "Esc sends nothing");
    });

    // The editor has the keyboard again: the text replaces the selection.
    cx.simulate_input("z");
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        let text = app.editor.active_tab().unwrap().buffer.to_string();
        assert!(text.contains("    z\n"), "{text}");
    });
}

/// Ask a question about row 1 of the fixture (`int alpha = 1;`, bytes
/// 17..31). With an `answer`, the card gets it as a complete answer. Returns
/// the generation of the card.
fn ask_about_alpha(
    app: &gpui::Entity<JadeApp>,
    cx: &mut gpui::VisualTestContext,
    answer: Option<&str>,
) -> u64 {
    use crate::app::AppEvent;
    app.update_in(cx, |app, _w, cx| {
        select_bytes(app, 17..31);
        cx.notify();
    });
    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    cx.simulate_input("what is alpha?");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let generation = app.read_with(cx, |app, _| app.explain.as_ref().unwrap().generation);
    if let Some(answer) = answer {
        app.update_in(cx, |app, _w, cx| {
            app.apply_app_event(AppEvent::Explain {
                generation,
                delta: jade_ai::ChatDelta::Text(answer.to_string()),
            });
            app.apply_app_event(AppEvent::Explain {
                generation,
                delta: jade_ai::ChatDelta::Done {
                    stop_reason: jade_ai::StopReason::EndTurn,
                },
            });
            cx.notify();
        });
        cx.run_until_parked();
    }
    generation
}

/// The terminal button of the card opens the conversation in a new terminal
/// tab. A stand-in for Claude Code prints its arguments there.
#[gpui::test]
async fn the_answer_card_opens_its_session_in_a_new_terminal_tab(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        stub_chat_credential(app);
        cx.notify();
    });
    cx.run_until_parked();

    // The strip shows one shell at the start.
    let before = app.read_with(cx, |app, _| app.terms.len());

    // No answer yet: there is no button, and nothing to open.
    ask_about_alpha(&app, cx, None);
    assert!(cx.debug_bounds("explain-session").is_none());
    app.update_in(cx, |app, _w, _cx| {
        app.open_explain_session_with(std::path::Path::new("/bin/echo"), "opus");
        assert_eq!(app.terms.len(), before);
    });

    ask_about_alpha(&app, cx, Some("It is one.\u{1b}[2J"));
    assert!(cx.debug_bounds("explain-session").is_some());
    app.update_in(cx, |app, _w, _cx| {
        app.open_explain_session_with(std::path::Path::new("/bin/echo"), "opus");
        assert_eq!(app.terms.len(), before + 1);
        assert_eq!(app.bottom_view, crate::app::BottomView::Terminal);
        assert!(app.output_visible);
        assert!(app.explain.is_some(), "the card stays open");

        let plan = app.term_last_run.as_ref().unwrap();
        let command = String::from_utf8(plan.stages[0].clone()).unwrap();
        let path = command
            .strip_prefix("cat ")
            .and_then(|c| c.split_once("; "))
            .unwrap()
            .0
            .to_string();
        assert_eq!(
            command,
            format!("cat {path}; /bin/echo --model opus --append-system-prompt-file {path}")
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("--- selection ---\nint alpha = 1;\n"),
            "{text}"
        );
        assert!(
            text.contains("--- question ---\nwhat is alpha?\n"),
            "{text}"
        );
        assert!(text.contains("--- answer ---\nIt is one."), "{text}");
        assert!(!text.contains('\u{1b}'), "no terminal command goes in");
        let _ = std::fs::remove_file(path);
    });
}

/// A write of the Ask agent goes into the open tab immediately, as one undo
/// step. The tab has no changes to save, the caret stays on its code, and
/// the card stays on the code that the agent changed.
#[gpui::test]
async fn ask_agent_write_goes_into_the_open_tab(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        stub_chat_credential(app);
        cx.notify();
    });
    cx.run_until_parked();
    let before = std::fs::read_to_string(&file).unwrap();
    let generation = ask_about_alpha(&app, cx, None);

    // The agent renames `alpha` at its two places in the file on disk.
    let after = before.replace("alpha", "gamma_long");
    std::fs::write(&file, &after).unwrap();
    app.update_in(cx, |app, _w, cx| {
        app.apply_app_event(AppEvent::ExplainStep {
            generation,
            label: "Change main.cpp".into(),
        });
        app.apply_app_event(AppEvent::ExplainWrote {
            generation,
            path: file.clone(),
        });
        cx.notify();
    });
    cx.run_until_parked();

    app.update_in(cx, |app, _w, cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.buffer.to_string(), after, "the tab shows the new text");
        assert!(!tab.buffer.is_dirty(), "the buffer is equal to the file");
        // The selection was `int alpha = 1;`. It holds the new name now,
        // and not the lines down to the second place.
        assert_eq!(
            tab.buffer.text_range(tab.buffer.selection().range()),
            "int gamma_long = 1;"
        );

        let c = app.explain.as_ref().unwrap();
        assert_eq!(c.sel_range, 17..36);
        assert_eq!((c.start_row, c.end_row), (1, 1));
        assert!(
            !c.stale,
            "the change is the answer, so the card is not out of date"
        );
        assert_eq!(c.changed, vec!["main.cpp".to_string()]);
        assert!(c.in_flight(), "a write does not complete the answer");

        // A second event for the same text changes nothing.
        let version = tab.buffer.version();
        // The rename is not a rename of the user: no offer to apply it to
        // the other places.
        assert!(
            !app.sync_detect(0),
            "the sync detector saw the edit of the agent"
        );
        app.apply_app_event(AppEvent::ExplainWrote {
            generation,
            path: file.clone(),
        });
        assert_eq!(app.editor.active_tab().unwrap().buffer.version(), version);

        app.apply_app_event(AppEvent::Explain {
            generation,
            delta: jade_ai::ChatDelta::Text("I renamed `alpha`.".into()),
        });
        app.apply_app_event(AppEvent::Explain {
            generation,
            delta: jade_ai::ChatDelta::Done {
                stop_reason: jade_ai::StopReason::EndTurn,
            },
        });
        let c = app.explain.as_ref().unwrap();
        assert_eq!(c.footnote().as_deref(), Some("Changed main.cpp"));
        cx.notify();
    });
    cx.run_until_parked();

    // ⌘Z takes the two edits of the agent back in one step. The buffer is
    // then different from the file, so the tab has changes to save.
    cx.simulate_keystrokes("cmd-z");
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.buffer.to_string(), before);
        assert!(tab.buffer.is_dirty());
        assert_eq!(
            tab.buffer.selection().range(),
            17..31,
            "the selection is back"
        );
    });
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        after,
        "undo does not write the file"
    );
}

/// A write of the Ask agent to a file whose tab has changes that are not on
/// disk does not replace the text of the user.
#[gpui::test]
async fn ask_agent_write_keeps_a_tab_with_changes(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        stub_chat_credential(app);
        cx.notify();
    });
    cx.run_until_parked();
    let generation = ask_about_alpha(&app, cx, None);

    // The user types while the agent is at work.
    app.update_in(cx, |app, _w, cx| {
        select_bytes(app, 0..0);
        cx.notify();
    });
    cx.simulate_input("// mine\n");
    cx.run_until_parked();
    let typed = app.read_with(cx, |app, _| {
        app.editor.active_tab().unwrap().buffer.to_string()
    });
    assert!(typed.starts_with("// mine\n"), "{typed}");

    std::fs::write(&file, "int main() { return 0; }\n").unwrap();
    app.update_in(cx, |app, _w, _cx| {
        let toasts = app.toasts.len();
        app.apply_app_event(AppEvent::ExplainWrote {
            generation,
            path: file.clone(),
        });
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.buffer.to_string(), typed, "the text of the user stays");
        assert!(tab.buffer.is_dirty());
        assert_eq!(app.toasts.len(), toasts + 1, "the user is told");

        // Before the agent starts, the tabs with changes go to disk: the
        // agent reads the files, not the buffers.
        app.save_tabs_for_agent(&dir);
        assert!(!app.editor.active_tab().unwrap().buffer.is_dirty());
    });
    assert_eq!(std::fs::read_to_string(&file).unwrap(), typed);
}

/// A write that arrives after the card went still updates the tab: the file
/// did change. A card of a different request is then out of date.
#[gpui::test]
async fn a_late_agent_write_marks_a_new_card_stale(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        stub_chat_credential(app);
        cx.notify();
    });
    cx.run_until_parked();
    let old_generation = ask_about_alpha(&app, cx, None);

    // A new request on the same selection: the old agent is now stopped,
    // but one of its writes is still in the queue.
    let after = std::fs::read_to_string(&file)
        .unwrap()
        .replace("alpha = 1", "alpha = 7");
    std::fs::write(&file, &after).unwrap();
    app.update_in(cx, |app, _w, cx| {
        app.explain_trigger(cx);
        let generation = app.explain.as_ref().unwrap().generation;
        assert_ne!(generation, old_generation);
        app.apply_app_event(AppEvent::ExplainWrote {
            generation: old_generation,
            path: file.clone(),
        });
        assert_eq!(app.editor.active_tab().unwrap().buffer.to_string(), after);
        let c = app.explain.as_ref().unwrap();
        assert!(c.stale, "the code under the new card changed");
        assert!(c.changed.is_empty(), "the new card did not make the change");
    });
}

/// The reader can select the text of an answer with the mouse, and ⌘C
/// copies it. A press in the editor removes that selection, and ⌘C then
/// copies from the editor again.
#[gpui::test]
async fn text_in_the_answer_card_can_be_selected_and_copied(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_chat_credential(app);
        cx.notify();
    });
    cx.run_until_parked();
    ask_about_alpha(
        &app,
        cx,
        Some("It declares `alpha`.\n\n```\nint alpha = 1;\n```"),
    );

    let prose = cx
        .debug_bounds("explain-prose")
        .expect("the answer is painted");
    let left = gpui::MouseButton::Left;
    let none = Modifiers::default();
    let first_line = prose.origin.y + px(8.);

    // A drag over the first line, from its start to past its end.
    cx.simulate_mouse_down(point(prose.origin.x, first_line), left, none);
    cx.simulate_mouse_move(point(prose.origin.x + px(60.), first_line), left, none);
    cx.simulate_mouse_move(point(prose.right() - px(2.), first_line), left, none);
    cx.simulate_mouse_up(point(prose.right() - px(2.), first_line), left, none);
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        // The copy has the text and not the Markdown marks.
        assert_eq!(
            app.explain_select.selected().as_deref(),
            Some("It declares alpha.")
        );
    });
    cx.simulate_keystrokes("cmd-c");
    assert_eq!(
        cx.read_from_clipboard().and_then(|i| i.text()).as_deref(),
        Some("It declares alpha.")
    );

    // A drag down into the code block takes the break between the blocks.
    cx.simulate_mouse_down(point(prose.origin.x, first_line), left, none);
    cx.simulate_mouse_move(
        point(prose.right() - px(12.), prose.bottom() - px(14.)),
        left,
        none,
    );
    cx.simulate_mouse_up(
        point(prose.right() - px(12.), prose.bottom() - px(14.)),
        left,
        none,
    );
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert_eq!(
            app.explain_select.selected().as_deref(),
            Some("It declares alpha.\n\nint alpha = 1;")
        );
    });

    // Two clicks select one word.
    let word = point(prose.origin.x + px(4.), first_line);
    cx.simulate_event(gpui::MouseDownEvent {
        position: word,
        modifiers: none,
        button: left,
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_mouse_up(word, left, none);
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert_eq!(app.explain_select.selected().as_deref(), Some("It"));
    });

    // A key in the editor moves the selection there: ⌘C copies the code.
    cx.simulate_keystrokes("shift-left");
    cx.run_until_parked();
    app.read_with(cx, |app, _| assert_eq!(app.explain_select.selected(), None));
    cx.simulate_keystrokes("cmd-c");
    let copied = cx
        .read_from_clipboard()
        .and_then(|i| i.text())
        .unwrap_or_default();
    assert!(copied.starts_with("int alpha = 1"), "{copied}");
}

/// An edit under the card marks it stale rather than silently letting it
/// describe code that is no longer there.
#[gpui::test]
async fn editing_under_the_card_marks_it_stale(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        select_bytes(app, 17..31);
        app.explain_trigger(cx);
        assert!(!app.explain.as_ref().unwrap().stale);
    });
    cx.run_until_parked();

    // Type inside the explained fragment.
    app.update_in(cx, |app, _w, cx| {
        select_bytes(app, 20..20);
        cx.notify();
    });
    cx.simulate_keystrokes("x");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(
            app.explain.as_ref().unwrap().stale,
            "an edit inside the fragment must mark the card stale"
        );
    });
}

/// With no API key, Explain must not dead-end: it brings the local model server
/// up and parks the card on a transient, retryable "starting" state.
#[gpui::test]
async fn explain_without_a_key_falls_back_to_the_local_model(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        // No key, and no local server yet — the state a fresh machine is in.
        app.chat.set_credential_for_test(None);
        app.chat.set_local_status(jade_ai::LocalStatus::Off);
        select_bytes(app, 17..31);
        app.explain_trigger(cx);
    });
    cx.run_until_parked();

    app.update_in(cx, |app, _w, _cx| {
        let c = app.explain.as_ref().expect("a card still opens");
        assert_eq!(
            c.failure(),
            Some(&jade_ai::ChatError::LocalStarting),
            "no key must start the local model, not give up"
        );
        assert!(c.can_retry(), "a starting server is a wait, not a dead end");
    });
    assert!(cx.debug_bounds("explain-card").is_some());
}

/// Only a machine with neither a key nor any local model says so.
#[gpui::test]
async fn explain_reports_setup_only_when_nothing_can_serve(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, _cx| {
        app.open_file(file);
        app.chat.set_credential_for_test(None);
        app.chat.set_local_status(jade_ai::LocalStatus::Off);
        // `effective_provider` is what the card's empty state reads.
        assert_eq!(
            app.chat.effective_provider(),
            Err(jade_ai::ChatError::NoCredential)
        );
        app.chat.set_local_status(jade_ai::LocalStatus::Ready {
            endpoint: "http://127.0.0.1:8630".into(),
        });
        assert_eq!(
            app.chat.effective_provider(),
            Ok(jade_ai::ChatProviderId::LlamaServer),
            "a running local server is enough on its own"
        );
    });
}

/// A card parked on "starting" resumes by itself once the server is up.
#[gpui::test]
async fn a_parked_card_resumes_when_the_local_model_is_ready(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        app.chat.set_credential_for_test(None);
        app.chat.set_local_status(jade_ai::LocalStatus::Off);
        select_bytes(app, 17..31);
        app.explain_trigger(cx);
        assert_eq!(
            app.explain.as_ref().unwrap().failure(),
            Some(&jade_ai::ChatError::LocalStarting)
        );
    });
    cx.run_until_parked();

    // The server comes up.
    app.update_in(cx, |app, _w, cx| {
        app.apply_app_event(AppEvent::Ai(jade_ai::AiStatus {
            state: jade_ai::AiState::Ready,
            detail: "ready".into(),
            endpoint: Some("http://127.0.0.1:8630".into()),
        }));
        app.after_events(cx);
        let c = app.explain.as_ref().expect("the card is still open");
        assert!(
            c.failure().is_none(),
            "the parked card must re-issue itself, not wait for a manual retry"
        );
        assert!(c.generation > 1, "it was actually re-requested");
    });
}

// ── Visualize card (§4.15) ───────────────────────────────────────────────────

/// Point the app's AI prefs at a throwaway file, with Visualize consent in a
/// known state. The default `AiPrefs::load()` reads the developer's real
/// `~/.config/jade/ai.json`, and a consent test must neither read nor write it.
fn stub_ai_prefs(app: &mut JadeApp, dir: &std::path::Path, visualize_enabled: bool) {
    let path = dir.join(".jade").join("ai-test.json");
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    let mut prefs = crate::ai_prefs::AiPrefs::load_from(&path);
    prefs.visualize_enabled = visualize_enabled;
    app.ai_prefs = prefs;
}

/// The first ⌘⇧M shows the consent card: no request goes out and no generated
/// Python can run until the user opts in.
#[gpui::test]
async fn visualize_asks_for_consent_first(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_ai_prefs(app, &dir, false);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        cx.notify();
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("cmd-shift-m");
    cx.run_until_parked();

    app.update_in(cx, |app, _w, _cx| {
        let c = app.visualize.as_ref().expect("a consent card was opened");
        assert!(c.awaiting_consent(), "phase: {:?}", c.phase);
        assert!(!c.in_flight(), "consent must not spend a request");
    });
    assert!(
        cx.debug_bounds("visualize-card").is_some(),
        "the consent card must actually paint"
    );
}

/// Accepting consent persists the choice (to the test path) and starts the
/// request the card was opened for.
#[gpui::test]
async fn visualize_consent_accept_starts_the_request(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_ai_prefs(app, &dir, false);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        app.visualize_trigger(cx);
    });
    cx.run_until_parked();

    app.update_in(cx, |app, _w, cx| {
        assert!(app.visualize.as_ref().unwrap().awaiting_consent());
        app.visualize_consent_accept(cx);
        assert!(app.ai_prefs.visualize_enabled);
        let c = app.visualize.as_ref().expect("the card survives consent");
        assert!(!c.awaiting_consent(), "the request started: {:?}", c.phase);
        assert!(c.generation > 1, "a fresh generation for the real request");
    });
    // The choice landed in the throwaway prefs file, not the real one.
    let saved = std::fs::read_to_string(dir.join(".jade").join("ai-test.json")).unwrap();
    assert!(saved.contains("\"visualize_enabled\": true"), "{saved}");
}

/// With consent already given, ⌘⇧M goes straight to the request and paints
/// the working card.
#[gpui::test]
async fn visualize_opens_a_card_when_enabled(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_ai_prefs(app, &dir, true);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        cx.notify();
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("cmd-shift-m");
    cx.run_until_parked();

    app.update_in(cx, |app, _w, _cx| {
        let c = app.visualize.as_ref().expect("a card was opened");
        assert_eq!(c.start_row, 1, "anchored on the selected row");
        assert_eq!(c.language, "cpp");
        assert!(!c.awaiting_consent());
        // Explain is untouched — the lanes are independent.
        assert!(app.explain.is_none());
    });
    assert!(cx.debug_bounds("visualize-card").is_some());
}

/// The local gate: a selection with no executable code costs nothing — no
/// card, no request, a toast that says why.
#[gpui::test]
async fn visualize_gate_rejects_inappropriate_selections(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_ai_prefs(app, &dir, true);
        stub_chat_credential(app);
        // Row 4 is the bare `}` — nothing to animate.
        select_bytes(app, 75..76);
        cx.notify();
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("cmd-shift-m");
    cx.run_until_parked();

    app.update_in(cx, |app, _w, _cx| {
        assert!(app.visualize.is_none(), "gated selection → no card");
        assert!(!app.toasts.is_empty(), "the user is told why");
    });
    assert!(cx.debug_bounds("visualize-card").is_none());
}

/// The local model tier cannot write scenes; ⌘⇧M says so instead of failing
/// later with something confusing.
#[gpui::test]
async fn visualize_refuses_the_local_tier(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_ai_prefs(app, &dir, true);
        app.chat.set_model(jade_ai::ChatModel::Local);
        select_bytes(app, 17..31);
        app.visualize_trigger(cx);
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.visualize.is_none());
        assert!(!app.toasts.is_empty());
    });
}

/// The full pipeline, request → verdict → render events → Ready, driven by
/// injected events exactly as the pump delivers them.
#[gpui::test]
async fn visualize_pipeline_reaches_ready(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_ai_prefs(app, &dir, true);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        app.visualize_trigger(cx);
    });
    cx.run_until_parked();

    let plan = serde_json::json!({
        "suitable": true,
        "reason": "Shows the addition.",
        "title": "Adding alpha and beta",
        "script": "from manim import *\n\nclass JadeScene(Scene):\n    def construct(self):\n        self.play(Write(Text(\"a+b\")))\n        self.wait(1)\n",
        "duration_s": 7.0
    })
    .to_string();

    // A real mp4 for the Ready hand-off, so the player has a file to open.
    let video = dir.join("clip.mp4");
    std::fs::write(&video, b"not really an mp4; open() only needs a path").unwrap();

    app.update_in(cx, |app, _w, cx| {
        app.apply_app_event(AppEvent::Visualize {
            generation: 1,
            delta: jade_ai::ChatDelta::Text(plan),
        });
        app.apply_app_event(AppEvent::Visualize {
            generation: 1,
            delta: jade_ai::ChatDelta::Done {
                stop_reason: jade_ai::StopReason::EndTurn,
            },
        });
        let c = app.visualize.as_ref().unwrap();
        assert_eq!(c.status().0, "Rendering…", "{:?}", c.phase);

        app.apply_app_event(AppEvent::VisualizeRender {
            generation: 1,
            ev: jade_build::manim::RenderEvent::Log("INFO Animation 0: Write(Text)".into()),
        });
        app.apply_app_event(AppEvent::VisualizeRender {
            generation: 1,
            ev: jade_build::manim::RenderEvent::Done {
                video: video.clone(),
            },
        });
        cx.notify();
        let c = app.visualize.as_ref().unwrap();
        assert_eq!(c.status().0, "Ready", "{:?}", c.phase);
        assert!(app.visualize_player.is_some(), "a player was opened");
    });
    assert!(cx.debug_bounds("visualize-card").is_some());
}

/// The model-side gate: an unsuitable verdict ends benignly as "Skipped".
#[gpui::test]
async fn visualize_unsuitable_verdict_shows_skipped(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_ai_prefs(app, &dir, true);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        app.visualize_trigger(cx);
    });
    cx.run_until_parked();

    let verdict = serde_json::json!({
        "suitable": false,
        "reason": "The line only declares a constant.",
        "title": "", "script": "", "duration_s": 0
    })
    .to_string();
    app.update_in(cx, |app, _w, cx| {
        app.apply_app_event(AppEvent::Visualize {
            generation: 1,
            delta: jade_ai::ChatDelta::Text(verdict),
        });
        app.apply_app_event(AppEvent::Visualize {
            generation: 1,
            delta: jade_ai::ChatDelta::Done {
                stop_reason: jade_ai::StopReason::EndTurn,
            },
        });
        cx.notify();
        let c = app.visualize.as_ref().unwrap();
        assert_eq!(c.status(), ("Skipped", false));
        // No render task was started for a declined verdict — the phase
        // stayed terminal without touching manim.
    });
    assert!(
        cx.debug_bounds("visualize-card").is_some(),
        "the reason is shown"
    );
}

/// Esc closes the card from the keyboard, and a queued stale delta cannot
/// revive it.
#[gpui::test]
async fn escape_closes_the_visualize_card(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_ai_prefs(app, &dir, true);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("cmd-shift-m");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.visualize.is_some());
    });

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.visualize.is_none(), "Esc closes the card");
        // A straggler from the canceled generation is dropped, not revived.
        app.apply_app_event(AppEvent::Visualize {
            generation: 1,
            delta: jade_ai::ChatDelta::Text("late".into()),
        });
        assert!(app.visualize.is_none());
    });
    assert!(cx.debug_bounds("visualize-card").is_none());
}

/// Explain and Visualize are independent: both cards can be open at once and
/// closing one leaves the other.
#[gpui::test]
async fn explain_and_visualize_are_independent(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_ai_prefs(app, &dir, true);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        cx.notify();
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("cmd-shift-e");
    cx.run_until_parked();
    cx.simulate_keystrokes("cmd-shift-m");
    cx.run_until_parked();

    app.update_in(cx, |app, _w, _cx| {
        assert!(app.explain.is_some(), "⌘⇧M must not cancel ⌘⇧E");
        assert!(app.visualize.is_some());
    });
    assert!(cx.debug_bounds("explain-card").is_some());
    assert!(cx.debug_bounds("visualize-card").is_some());

    // Esc closes Visualize first, Explain second.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.visualize.is_none());
        assert!(app.explain.is_some());
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.explain.is_none());
    });
}

/// Enter accepts consent from the keyboard — ⌘⇧M, Enter, done.
#[gpui::test]
async fn visualize_consent_enter_accepts(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_ai_prefs(app, &dir, false);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("cmd-shift-m");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.ai_prefs.visualize_enabled, "Enter recorded consent");
        let c = app.visualize.as_ref().expect("the card went on to request");
        assert!(!c.awaiting_consent(), "{:?}", c.phase);
        // Enter must NOT also type a newline into the buffer.
        let text = app.editor.active_tab().unwrap().buffer.to_string();
        assert_eq!(text.lines().count(), 5, "the buffer is unchanged");
    });
}

/// No key and no explicit chat endpoint: the card fails as a setup step
/// instead of burning a request on a model that cannot write scenes.
#[gpui::test]
async fn visualize_without_credential_is_a_setup_step(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_ai_prefs(app, &dir, true);
        // Force "resolved, absent" so the keychain is never touched.
        app.chat.set_credential_for_test(None);
        select_bytes(app, 17..31);
        app.visualize_trigger(cx);
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        let c = app
            .visualize
            .as_ref()
            .expect("a card reports the setup step");
        match c.failure() {
            Some(crate::visualize::VisualizeError::Chat(e)) => {
                assert_eq!(e.headline(), "No model available");
            }
            other => panic!("{other:?}"),
        }
        assert!(!c.can_retry(), "a missing key is a setup step, not a retry");
    });
    assert!(cx.debug_bounds("visualize-card").is_some());
}

/// A consent card parked behind another tab must not swallow Enter or record
/// consent from a buffer the user cannot see (review finding).
#[gpui::test]
async fn hidden_consent_card_leaves_enter_to_the_editor(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let other = dir.join("other.cpp");
    std::fs::write(&other, "int x = 1;\n").unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        stub_ai_prefs(app, &dir, false);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        app.visualize_trigger(cx);
        assert!(app.visualize.as_ref().unwrap().awaiting_consent());
        // Another file comes to the front; the card is hidden, not closed.
        app.open_file(other.clone());
        cx.notify();
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("enter");
    cx.run_until_parked();

    app.update_in(cx, |app, _w, _cx| {
        assert!(
            !app.ai_prefs.visualize_enabled,
            "consent must not be recorded blind"
        );
        assert!(app.visualize.as_ref().unwrap().awaiting_consent());
        // Enter went to the editor as a newline in the VISIBLE buffer.
        let text = app.editor.active_tab().unwrap().buffer.to_string();
        assert!(
            text.starts_with('\n'),
            "the newline landed in the editor: {text:?}"
        );
    });
}

/// A retry while another tab is in front reads the tab that OWNS the card —
/// and is a no-op once that tab is closed (review finding).
#[gpui::test]
async fn retry_reads_the_owning_tab_not_the_active_one(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    let (dir, file) = test_workspace();
    let other = dir.join("other.cpp");
    std::fs::write(&other, "int x = 1;\n").unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        // Promote the tab so the later open of `other` does not replace it.
        app.editor.active_tab_mut().unwrap().preview = false;
        stub_ai_prefs(app, &dir, true);
        stub_chat_credential(app);
        select_bytes(app, 17..31);
        app.visualize_trigger(cx);
        app.apply_app_event(AppEvent::Visualize {
            generation: 1,
            delta: jade_ai::ChatDelta::Failed(jade_ai::ChatError::Overloaded),
        });
        // Another file in front; the retry must still describe `main.cpp`.
        app.open_file(other.clone());
        app.visualize_retry(cx);
        let c = app.visualize.as_ref().unwrap();
        assert_eq!(c.generation, 2, "the retry was issued");
        assert_eq!(c.path, file, "the card still describes its own file");

        // Close the owning tab: a further retry has nothing to read and
        // leaves the card alone rather than reading the wrong buffer.
        app.apply_app_event(AppEvent::Visualize {
            generation: 2,
            delta: jade_ai::ChatDelta::Failed(jade_ai::ChatError::Overloaded),
        });
        let i = app.editor.tabs.iter().position(|t| t.path == file).unwrap();
        app.close_tab(i);
        app.visualize_retry(cx);
        assert_eq!(
            app.visualize.as_ref().unwrap().generation,
            2,
            "no blind retry"
        );
    });
}

/// A card that failed before any text has nothing to animate; the ticker must
/// stop instead of repainting a static banner at 30fps (review finding).
#[gpui::test]
async fn a_failed_explain_card_does_not_spin_the_ticker(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        // Resolved-absent credential and no local server: the card parks on
        // a failure immediately, with no text ever arriving.
        app.chat.set_credential_for_test(None);
        select_bytes(app, 17..31);
        app.explain_trigger(cx);
        let c = app.explain.as_ref().unwrap();
        assert!(c.failure().is_some(), "{:?}", c.phase);
        assert!(
            !app.explain_working(),
            "a text-less terminal card must not keep the ticker alive"
        );
    });
}

/// Tab inserts one hard tab, Tab over a multi-row selection indents the block,
/// and ⇧Tab takes one indent step back off every line the selection covers.
#[gpui::test]
async fn tab_inserts_a_hard_tab_and_shift_tab_outdents(cx: &mut TestAppContext) {
    use jade_buffer::{Point, Selection};

    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // A plain Tab at the start of row 0 inserts one char, not four spaces.
    cx.simulate_keystrokes("tab");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(0), "\tint main() {", "Tab inserted a hard tab");
        assert_eq!(
            tab.caret_point().col,
            1,
            "the tab is one column of caret travel"
        );
    });

    // One Backspace takes the whole indent step back.
    cx.simulate_keystrokes("backspace");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.editor.active_tab().unwrap().line(0), "int main() {");
    });

    // Select rows 1..2 ("    int alpha = 1;" and "    int beta = 2;"), then Tab.
    app.update_in(cx, |app, _w, cx| {
        let tab = app.editor.active_tab_mut().unwrap();
        let start = tab.buffer.point_to_offset(Point::new(1, 0));
        let end = tab.buffer.point_to_offset(Point::new(2, 4));
        tab.buffer.set_selection(Selection::new(start, end));
        cx.notify();
    });
    cx.simulate_keystrokes("tab");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(
            tab.line(1),
            "\t    int alpha = 1;",
            "row 1 gained an indent"
        );
        assert_eq!(tab.line(2), "\t    int beta = 2;", "row 2 gained an indent");
        assert_eq!(tab.line(3), "    return alpha + beta;", "row 3 is outside");
    });

    // ⇧Tab undoes it: the leading tab goes first.
    cx.simulate_keystrokes("shift-tab");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(1), "    int alpha = 1;");
        assert_eq!(tab.line(2), "    int beta = 2;");
    });

    // A second ⇧Tab eats the four spaces the file shipped with.
    cx.simulate_keystrokes("shift-tab");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(1), "int alpha = 1;", "spaces outdent too");
        assert_eq!(tab.line(2), "int beta = 2;");
    });
}

/// Undo works in chunks, not per character: a typing burst is one group, Enter
/// closes it, and a caret jump starts a new one.
#[gpui::test]
async fn undo_takes_back_a_typing_burst_not_one_letter(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // Type through the platform input pipeline, the path the keyboard uses.
    cx.simulate_input("hello");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(
            app.editor.active_tab().unwrap().line(0),
            "helloint main() {"
        );
    });

    // One ⌘Z takes back all five letters.
    cx.simulate_keystrokes("cmd-z");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.editor.active_tab().unwrap().line(0), "int main() {");
    });

    // One ⌘⇧Z puts them all back.
    cx.simulate_keystrokes("cmd-shift-z");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(
            app.editor.active_tab().unwrap().line(0),
            "helloint main() {"
        );
    });

    // Enter closes the group: the burst after it undoes on its own.
    cx.simulate_keystrokes("enter");
    cx.simulate_input("world");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(0), "hello");
        assert_eq!(tab.line(1), "worldint main() {");
    });
    cx.simulate_keystrokes("cmd-z");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(
            tab.line(1),
            "int main() {",
            "only the second burst came off"
        );
        assert_eq!(tab.line(0), "hello", "the first burst stayed");
    });
}

// ── Hardware mode (§B11) ─────────────────────────────────────────────────────

/// Welcome keys pick a mode: `2` marks Hardware as pending and opens the
/// folder prompt. No tree scan happens — no workspace is open yet.
#[gpui::test]
async fn welcome_keys_choose_mode_without_scanning_a_tree(cx: &mut TestAppContext) {
    use crate::app::AppMode;

    let (dir, _file) = test_workspace();
    let (mut deps, app_rx) = test_deps(dir);
    deps.workspace_opened = false;
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    cx.run_until_parked();

    cx.simulate_keystrokes("2");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.pending_mode, Some(AppMode::Hardware));
        assert!(app.tree.is_none(), "choosing a mode must not scan a tree");
        assert!(!app.workspace_opened);
    });

    // `1` overrides the pending pick with Software.
    cx.simulate_keystrokes("1");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.pending_mode, Some(AppMode::Software));
        assert!(app.tree.is_none());
        assert!(!app.pending_embedded);
    });

    // `3` picks Embedded: software mode plus the embedded mark.
    cx.simulate_keystrokes("3");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.pending_mode, Some(AppMode::Software));
        assert!(app.pending_embedded);
        assert!(app.tree.is_none());
    });

    // A plain mode pick clears the mark again.
    cx.simulate_keystrokes("h");
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.pending_mode, Some(AppMode::Hardware));
        assert!(!app.pending_embedded);
    });
}

/// The Embedded pick opens the runtime sidebar once a sketch folder opens, so
/// the BOARD section shows without a trip to the gauge button.
#[gpui::test]
async fn embedded_pick_opens_the_runtime_sidebar_for_a_sketch(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!(
        "jade-emb-pick-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let root = dir.join("blink");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("blink.ino"), "void setup() {}\nvoid loop() {}\n").unwrap();
    let (mut deps, app_rx) = test_deps(dir.clone());
    deps.workspace_opened = false;
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    cx.run_until_parked();

    cx.simulate_keystrokes("e");
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.pending_embedded);
        assert!(!app.runtime_visible);
        app.open_project(root.clone());
        assert!(
            app.embedded_project.is_some(),
            "the sketch folder is an embedded project"
        );
        assert!(app.runtime_visible, "the BOARD section must show at once");
        assert!(
            !app.pending_embedded,
            "the mark is consumed by open_project"
        );
    });
}

/// An embedded project trims the chrome to the board flow: one Upload button
/// in place of Build, Run, and Debug; no ASM, CLion, or Markdown controls; and
/// a right sidebar with the BOARD section alone (docs/embedded-mode.md §3.13).
#[gpui::test]
async fn embedded_project_trims_the_action_bar_and_the_sidebar(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!(
        "jade-emb-bar-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let root = dir.join("blink");
    std::fs::create_dir_all(&root).unwrap();
    let ino = root.join("blink.ino");
    std::fs::write(&ino, "void setup() {}\nvoid loop() {}\n").unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(ino.clone());
        assert!(
            app.embedded_project.is_some(),
            "the sketch is an embedded project"
        );
        app.runtime_visible = true;
        // ⌘⇧A is a no-op for a target: the host ASM view never opens.
        app.toggle_asm(cx);
        assert!(!app.asm_visible, "no ASM view for an embedded project");
        cx.notify();
    });
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("btn-upload").is_some(),
        "the Upload button must render"
    );
    assert!(cx.debug_bounds("btn-stop").is_some(), "Stop must render");
    for id in [
        "btn-build",
        "btn-run",
        "btn-run-menu",
        "btn-debug",
        "chip-asm",
        "chip-clion",
        "tgl-md",
        "tgl-flow",
    ] {
        assert!(
            cx.debug_bounds(id).is_none(),
            "no {id} for an embedded project"
        );
    }
    assert!(
        cx.debug_bounds("runtime-sidebar").is_some(),
        "the sidebar must render"
    );
    assert!(
        cx.debug_bounds("board-build").is_some(),
        "BOARD has a Build button"
    );
    assert!(
        cx.debug_bounds("board-upload").is_some(),
        "BOARD has an Upload only button"
    );
    assert!(
        cx.debug_bounds("board-run").is_none(),
        "BOARD has no Run button"
    );
    assert!(
        cx.debug_bounds("wg3d-open").is_none(),
        "no TRAINING section"
    );
    assert!(
        cx.debug_bounds("counters-write").is_none(),
        "no COUNTERS section"
    );

    // A host file in a plain folder brings the full chrome back.
    let host = dir.join("host");
    std::fs::create_dir_all(&host).unwrap();
    let cpp = host.join("main.cpp");
    std::fs::write(&cpp, "int main() { return 0; }\n").unwrap();
    app.update_in(cx, |app, _w, cx| {
        app.open_file(cpp.clone());
        assert!(
            app.embedded_project.is_none(),
            "a plain folder is a host project"
        );
        cx.notify();
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("btn-upload").is_none(),
        "no Upload button for a host project"
    );
    assert!(cx.debug_bounds("btn-build").is_some(), "Build is back");
    assert!(cx.debug_bounds("btn-run").is_some(), "Run is back");
    assert!(cx.debug_bounds("board-build").is_none(), "no BOARD section");
    assert!(cx.debug_bounds("wg3d-open").is_some(), "TRAINING is back");
    assert!(
        cx.debug_bounds("counters-write").is_some(),
        "COUNTERS is back"
    );
}

/// Hardware mode swaps the runtime sidebar for the wave panel and drops the
/// C++ build/run/debug cluster from the action bar.
#[gpui::test]
async fn hardware_mode_swaps_wave_panel_for_runtime_sidebar(cx: &mut TestAppContext) {
    let (dir, file) = test_hw_workspace();
    let (deps, app_rx, _hw_rx) = test_deps_hw(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("wave-panel").is_some(),
        "wave panel must render"
    );
    assert!(
        cx.debug_bounds("wave-run-tb").is_some(),
        "Run testbench must render"
    );
    assert!(
        cx.debug_bounds("hw-run").is_some(),
        "the sim Run/Pause must render"
    );
    assert!(
        cx.debug_bounds("runtime-sidebar").is_none(),
        "no runtime sidebar"
    );
    assert!(cx.debug_bounds("btn-build").is_none(), "no Build button");
    assert!(cx.debug_bounds("btn-run").is_none(), "no Run button");
    assert!(cx.debug_bounds("btn-debug").is_none(), "no Debug button");
}

/// LED frames update the render model's mask and per-LED duty.
#[gpui::test]
async fn led_frame_updates_duty(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    use jade_hw::HwEvent;

    let (dir, file) = test_hw_workspace();
    let (deps, app_rx, _hw_rx) = test_deps_hw(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        app.apply_app_event(AppEvent::Hw(HwEvent::LedFrame {
            bitmask: 0b00101,
            duty: [1.0, 0.0, 0.55, 0.0, 0.0],
        }));
        cx.notify();
    });
    app.update_in(cx, |app, _w, _cx| {
        let hw = app.hw.as_ref().unwrap();
        assert_eq!(hw.led_mask, 0b00101);
        assert_eq!(hw.led_duty[0], 1.0);
        assert_eq!(hw.led_duty[2], 0.55);
        assert_eq!(hw.led_duty[1], 0.0);
    });
}

/// A loaded dump lists the testbench's signals as rows; a click on the
/// canvas places the cursor, and the value column reads at it.
#[gpui::test]
async fn wave_panel_lists_rows_and_a_click_sets_the_cursor(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    use crate::wave::WaveEvent;
    use std::sync::Arc;

    let (dir, file) = test_hw_workspace();
    let vcd = dir.join("t.vcd");
    std::fs::write(
        &vcd,
        "$timescale 1ns $end\n$scope module tb $end\n$var wire 1 ! clk $end\n$var wire 4 \" cnt [3:0] $end\n$upscope $end\n$enddefinitions $end\n#0\n0!\nb0000 \"\n#10\n1!\nb0101 \"\n#20\n0!\n",
    )
    .unwrap();
    let (deps, app_rx, _hw_rx) = test_deps_hw(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        let loaded = jade_hw::wave::WaveFile::load(&vcd).expect("vcd loads");
        let generation = app.hw.as_ref().unwrap().wave.generation;
        app.apply_app_event(AppEvent::Wave(WaveEvent::Loaded {
            generation,
            result: Ok(Arc::new(loaded)),
        }));
        cx.notify();
    });
    cx.run_until_parked();

    app.update_in(cx, |app, _w, _cx| {
        let wave = &app.hw.as_ref().unwrap().wave;
        assert_eq!(
            wave.rows,
            vec![0, 1],
            "the testbench scope's signals are the rows"
        );
        assert!(wave.cursor.is_none());
        assert_eq!(
            wave.read_time(),
            20,
            "with no cursor the values read at the end"
        );
    });
    assert!(cx.debug_bounds("wave-row-0").is_some(), "clk row renders");
    assert!(cx.debug_bounds("wave-row-1").is_some(), "cnt row renders");

    let canvas = cx
        .debug_bounds("wave-canvas")
        .expect("trace canvas painted");
    cx.simulate_mouse_down(
        canvas.center(),
        gpui::MouseButton::Left,
        Modifiers::default(),
    );
    cx.simulate_mouse_up(
        canvas.center(),
        gpui::MouseButton::Left,
        Modifiers::default(),
    );
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        let wave = &app.hw.as_ref().unwrap().wave;
        let c = wave.cursor.expect("a click places the cursor");
        assert!(c <= 20, "the cursor stays inside the dump: {c}");
        assert!(wave.drag.is_none(), "mouse up ends the pan");
        // The row that reads `cnt` at the cursor shows the value in force.
        let file = wave.file.as_ref().unwrap();
        let cnt = file.signals[1].value_at(c).map(|v| v.label(4));
        assert!(
            matches!(cnt.as_deref(), Some("0") | Some("5")),
            "cnt reads at the cursor: {cnt:?}"
        );
    });
}

/// A re-run with a different signal set starts the rows from the new
/// testbench scope, instead of keeping only the names both dumps share.
#[gpui::test]
async fn wave_rows_reset_when_the_signal_set_changes(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    use crate::wave::WaveEvent;
    use std::sync::Arc;

    let (dir, file) = test_hw_workspace();
    let old = dir.join("old.vcd");
    std::fs::write(
        &old,
        "$timescale 1ns $end\n$scope module tb $end\n$var wire 1 ! clk $end\n$var wire 4 \" top $end\n$upscope $end\n$enddefinitions $end\n#0\n0!\nb0 \"\n#10\n1!\n",
    )
    .unwrap();
    let new = dir.join("new.vcd");
    std::fs::write(
        &new,
        "$timescale 1ns $end\n$scope module tb $end\n$var wire 1 ! clk $end\n$var wire 4 \" a $end\n$var wire 4 # out $end\n$upscope $end\n$enddefinitions $end\n#0\n0!\nb0 \"\nb0 #\n#10\n1!\n",
    )
    .unwrap();
    let (deps, app_rx, _hw_rx) = test_deps_hw(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        for path in [&old, &new] {
            let loaded = jade_hw::wave::WaveFile::load(path).expect("vcd loads");
            let generation = app.hw.as_ref().unwrap().wave.generation;
            app.apply_app_event(AppEvent::Wave(WaveEvent::Loaded {
                generation,
                result: Ok(Arc::new(loaded)),
            }));
        }
        cx.notify();
    });
    app.update_in(cx, |app, _w, _cx| {
        let wave = &app.hw.as_ref().unwrap().wave;
        let names: Vec<String> = wave
            .rows
            .iter()
            .map(|&i| wave.file.as_ref().unwrap().signals[i].name.clone())
            .collect();
        assert_eq!(
            names,
            vec!["clk", "a", "out"],
            "rows restart from the new testbench scope"
        );
    });
}

/// A Verilog tab opens with tree-sitter highlighting and none of the C++
/// analysis products (flow, structure, sizes) — and no clangd.
#[gpui::test]
async fn verilog_tab_opens_highlighted_without_lsp(cx: &mut TestAppContext) {
    let (dir, file) = test_hw_workspace();
    let (deps, app_rx, _hw_rx) = test_deps_hw(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().expect("blink.v is open");
        assert!(tab.span_count() > 0, "Verilog highlight spans exist");
        assert!(tab.flow.segments.is_empty(), "no C++ flow analysis");
        assert!(tab.symbols.is_empty(), "no C++ structure symbols");
        assert!(tab.sizes.is_empty(), "no C++ size annotations");
    });
}

/// Saving an HDL file in hardware mode sends a Recompile to the engine and
/// marks the panel as compiling.
#[gpui::test]
async fn save_in_hardware_mode_triggers_recompile_command(cx: &mut TestAppContext) {
    use jade_hw::HwCommand;

    let (dir, file) = test_hw_workspace();
    let (deps, app_rx, mut hw_rx) = test_deps_hw(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();
    while hw_rx.try_recv().is_ok() {}

    app.update_in(cx, |app, _w, cx| {
        app.editor_save(cx);
        assert!(
            app.hw.as_ref().unwrap().compiling,
            "save marks the panel compiling"
        );
    });
    let mut cmds = Vec::new();
    while let Ok(c) = hw_rx.try_recv() {
        cmds.push(c);
    }
    assert!(
        cmds.contains(&HwCommand::Recompile),
        "the save reached the engine as a Recompile: {cmds:?}"
    );
}

/// The schematic follows the selected editor tab: opening a second Verilog
/// file sends its path to the engine, and the same tab sends nothing twice.
#[gpui::test]
async fn schematic_follows_the_selected_tab(cx: &mut TestAppContext) {
    use jade_hw::HwCommand;

    let (dir, file) = test_hw_workspace();
    let other = dir.join("uart.v");
    std::fs::write(&other, "module uart (input wire clk);\nendmodule\n").unwrap();

    let (deps, app_rx, mut hw_rx) = test_deps_hw(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();
    let mut cmds = Vec::new();
    while let Ok(c) = hw_rx.try_recv() {
        cmds.push(c);
    }
    assert!(
        cmds.contains(&HwCommand::SchematicFor(Some(file.clone()))),
        "the first tab reached the engine: {cmds:?}"
    );

    // The same tab stays selected: the render loop must stay quiet.
    app.update_in(cx, |_app, _w, cx| cx.notify());
    cx.run_until_parked();
    assert!(
        hw_rx.try_recv().is_err(),
        "an unchanged selection sends no command"
    );

    app.update_in(cx, |app, _w, cx| {
        app.open_file(other.clone());
        cx.notify();
    });
    cx.run_until_parked();
    let mut cmds = Vec::new();
    while let Ok(c) = hw_rx.try_recv() {
        cmds.push(c);
    }
    assert!(
        cmds.contains(&HwCommand::SchematicFor(Some(other.clone()))),
        "the new tab reached the engine: {cmds:?}"
    );
}

/// The chosen mode persists in the workspace `ui` blob and comes back on the
/// next open of the same folder.
#[gpui::test]
async fn mode_persists_across_reopen(cx: &mut TestAppContext) {
    use crate::app::AppMode;

    let (dir, file) = test_hw_workspace();
    let (deps, app_rx, _hw_rx) = test_deps_hw(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        app.save_ui_state();
        cx.notify();
    });

    let ui = crate::workspace_state::load(&dir);
    assert_eq!(ui.mode.as_deref(), Some("hardware"), "mode persisted");

    // A fresh app over the same folder resolves back into hardware mode
    // WITHOUT the --hardware flag or a pending welcome pick.
    let (dir2, _f2) = test_workspace();
    let (mut deps2, app_rx2) = test_deps(dir2);
    let (hw_tx2, _hw_rx2) = tokio::sync::mpsc::unbounded_channel();
    deps2.hw_tx = Some(hw_tx2);
    let (app2, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps2, app_rx2));
    app2.update_in(cx, |app, _w, cx| {
        assert_eq!(app.mode, AppMode::Software, "the C++ folder stays software");
        app.open_project(dir.clone());
        assert_eq!(app.mode, AppMode::Hardware, "the persisted mode comes back");
        assert!(app.hw.is_some());
        cx.notify();
    });
}

/// The Schematic tab (hardware mode): a Netlist event renders the RTL graph
/// in the bottom panel; software mode never shows the tab.
#[gpui::test]
async fn schematic_tab_renders_the_netlist(cx: &mut TestAppContext) {
    use crate::app::{AppEvent, BottomView};
    use jade_hw::netlist::{NetEdge, NetNode, Netlist, NodeKind};
    use jade_hw::HwEvent;

    let (dir, file) = test_hw_workspace();
    let (deps, app_rx, _hw_rx) = test_deps_hw(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        // A tiny graph: clk → reg count → NOT → led.
        let nl = Netlist {
            top: "blink".into(),
            nodes: vec![
                NetNode {
                    id: 0,
                    kind: NodeKind::Input,
                    label: "clk".into(),
                    width: 1,
                    clock: None,
                    layer: 0,
                },
                NetNode {
                    id: 1,
                    kind: NodeKind::Reg,
                    label: "count".into(),
                    width: 26,
                    clock: Some("clk".into()),
                    layer: 1,
                },
                NetNode {
                    id: 2,
                    kind: NodeKind::Op,
                    label: "~".into(),
                    width: 5,
                    clock: None,
                    layer: 1,
                },
                NetNode {
                    id: 3,
                    kind: NodeKind::Output,
                    label: "led".into(),
                    width: 5,
                    clock: None,
                    layer: 2,
                },
            ],
            edges: vec![
                NetEdge {
                    from: 1,
                    to: 2,
                    to_pin: 0,
                    label: Some("[25:21]".into()),
                    width: 5,
                },
                NetEdge {
                    from: 2,
                    to: 3,
                    to_pin: 0,
                    label: None,
                    width: 5,
                },
            ],
        };
        app.apply_app_event(AppEvent::Hw(HwEvent::Netlist(nl)));
        app.bottom_view = BottomView::Schematic;
        cx.notify();
    });
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("schematic-body").is_some(),
        "the schematic body renders in hardware mode"
    );
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.hw.as_ref().unwrap().netlist.is_some());
    });
}

/// The schematic's gate view: the eyebrow toggle sends `SchematicGates` to
/// the engine, a `GateNetlist` event renders in gate mode, and a missing
/// yosys stores the install hint.
#[gpui::test]
async fn schematic_gate_view_toggles_and_renders(cx: &mut TestAppContext) {
    use crate::app::{AppEvent, BottomView};
    use jade_hw::netlist::{NetEdge, NetNode, Netlist, NodeKind};
    use jade_hw::{HwCommand, HwEvent};

    let (dir, file) = test_hw_workspace();
    let (deps, app_rx, mut hw_rx) = test_deps_hw(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        app.hw_toggle_schematic_gates();
        let hw = app.hw.as_ref().unwrap();
        assert!(hw.schematic_gates);
        assert!(hw.synthesizing, "no gate graph yet: the wait state shows");

        // The synthesized graph arrives: a AND-into-register circuit.
        let nl = Netlist {
            top: "blink".into(),
            nodes: vec![
                NetNode {
                    id: 0,
                    kind: NodeKind::Input,
                    label: "a".into(),
                    width: 2,
                    clock: None,
                    layer: 0,
                },
                NetNode {
                    id: 1,
                    kind: NodeKind::Op,
                    label: "&".into(),
                    width: 1,
                    clock: None,
                    layer: 1,
                },
                NetNode {
                    id: 2,
                    kind: NodeKind::Reg,
                    label: "q".into(),
                    width: 1,
                    clock: Some("clk".into()),
                    layer: 0,
                },
                NetNode {
                    id: 3,
                    kind: NodeKind::Output,
                    label: "y".into(),
                    width: 1,
                    clock: None,
                    layer: 2,
                },
            ],
            edges: vec![
                NetEdge {
                    from: 0,
                    to: 1,
                    to_pin: 0,
                    label: Some("[0]".into()),
                    width: 1,
                },
                NetEdge {
                    from: 0,
                    to: 1,
                    to_pin: 1,
                    label: Some("[1]".into()),
                    width: 1,
                },
                NetEdge {
                    from: 1,
                    to: 2,
                    to_pin: 0,
                    label: None,
                    width: 1,
                },
                NetEdge {
                    from: 2,
                    to: 3,
                    to_pin: 0,
                    label: None,
                    width: 1,
                },
            ],
        };
        app.apply_app_event(AppEvent::Hw(HwEvent::GateNetlist(nl)));
        let hw = app.hw.as_ref().unwrap();
        assert!(hw.gate_netlist.is_some());
        assert!(!hw.synthesizing);
        app.bottom_view = BottomView::Schematic;
        cx.notify();
    });
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("schematic-body").is_some(),
        "the gate graph renders in the schematic body"
    );
    let mut cmds = Vec::new();
    while let Ok(c) = hw_rx.try_recv() {
        cmds.push(c);
    }
    assert!(
        cmds.contains(&HwCommand::SchematicGates(true)),
        "the toggle reached the engine: {cmds:?}"
    );

    // A missing yosys reports the install hint and ends the wait state.
    app.update_in(cx, |app, _w, cx| {
        app.apply_app_event(AppEvent::Hw(HwEvent::SchematicSynthMissing {
            install_hint: "brew install yosys".into(),
        }));
        let hw = app.hw.as_ref().unwrap();
        assert_eq!(hw.synth_missing.as_deref(), Some("brew install yosys"));
        assert!(!hw.synthesizing);
        // The toggle back returns to the RTL view.
        app.hw_toggle_schematic_gates();
        assert!(!app.hw.as_ref().unwrap().schematic_gates);
        cx.notify();
    });
}

/// Markdown preview panel: it opens by itself on a `.md` tab, a block click
/// enters preview-edit mode (raw source + buffer caret), typed text lands in
/// the buffer through the normal editor path, Escape returns to the rendered
/// view, and ⌘⇧D hides the panel.
#[gpui::test]
async fn markdown_preview_edits_in_both_views(cx: &mut TestAppContext) {
    let (dir, _file) = test_workspace();
    let md = dir.join("README.md");
    std::fs::write(&md, "# Title\n\nHello world paragraph.\n\n- item one\n").unwrap();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(md.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // The preview opens by itself on a Markdown tab.
    assert!(
        cx.debug_bounds("markdown-panel").is_some(),
        "panel opens on the .md tab"
    );
    assert!(
        cx.debug_bounds("md-block-0").is_some(),
        "heading block rendered"
    );

    // A click on the heading block enters preview-edit mode: the caret moves
    // to the block's first row and the block shows raw source.
    let b = cx.debug_bounds("md-block-0").unwrap();
    cx.simulate_click(b.center(), Modifiers::default());
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.md_edit, "preview click enters edit mode");
        assert_eq!(app.editor.active_tab().unwrap().caret_point().row, 0);
    });
    assert!(
        cx.debug_bounds("md-raw-0").is_some(),
        "clicked block shows raw source"
    );

    // Typing goes through the editor pipeline into the shared buffer.
    cx.simulate_keystrokes("cmd-right");
    cx.simulate_input("!!");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(0), "# Title!!", "typed text reached the buffer");
        assert!(tab.buffer.is_dirty());
    });
    cx.run_until_parked();

    // Escape leaves preview-edit mode; the raw block renders again as prose.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(!app.md_edit, "escape leaves edit mode");
    });
    assert!(cx.debug_bounds("md-raw-0").is_none());
    assert!(cx.debug_bounds("md-block-0").is_some());

    // An edit made in the CODE view reshapes the preview: a new heading at the
    // end of the file becomes a new block.
    app.update_in(cx, |app, _w, cx| {
        let tab = app.editor.active_tab_mut().unwrap();
        let end = tab.buffer.len_bytes();
        tab.buffer.set_caret(end);
        cx.notify();
    });
    cx.simulate_input("\n## Second\n");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        let row = tab.line_count() - 2;
        assert_eq!(tab.line(row), "## Second");
    });

    // ⌘⇧D hides the panel again.
    cx.simulate_keystrokes("cmd-shift-d");
    cx.run_until_parked();
    assert!(cx.debug_bounds("markdown-panel").is_none());
}

/// The panel opens only for Markdown tabs, and it takes the right slot from
/// the runtime sidebar while a `.md` tab is in front.
#[gpui::test]
async fn markdown_preview_gates_on_the_active_tab(cx: &mut TestAppContext) {
    let (dir, cpp) = test_workspace();
    let md = dir.join("notes.md");
    std::fs::write(&md, "plain paragraph\n").unwrap();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(cpp.clone());
        // Show the runtime sidebar (off by default), so the test proves the
        // preview takes its slot.
        app.runtime_visible = true;
        cx.notify();
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("markdown-panel").is_none(),
        "no panel for a C++ tab"
    );
    assert!(
        cx.debug_bounds("runtime-sidebar").is_some(),
        "runtime sidebar in place on a C++ tab"
    );

    app.update_in(cx, |app, _w, cx| {
        app.open_file(md.clone());
        cx.notify();
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("markdown-panel").is_some(),
        "panel appears on the .md tab"
    );
    assert!(
        cx.debug_bounds("runtime-sidebar").is_none(),
        "the preview takes the runtime sidebar's slot"
    );
}

/// The preview is universal: in hardware mode a Markdown tab replaces the
/// wave panel, and a Verilog tab brings the wave panel back.
#[gpui::test]
async fn markdown_preview_replaces_the_wave_panel_in_hardware_mode(cx: &mut TestAppContext) {
    let (dir, file) = test_hw_workspace();
    let md = dir.join("README.md");
    std::fs::write(&md, "# Board notes\n").unwrap();
    let (deps, app_rx, _hw_rx) = test_deps_hw(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(md.clone());
        cx.notify();
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("markdown-panel").is_some(),
        "preview renders in hardware mode"
    );
    assert!(
        cx.debug_bounds("wave-panel").is_none(),
        "the preview takes the wave panel's slot"
    );

    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("markdown-panel").is_none());
    assert!(
        cx.debug_bounds("wave-panel").is_some(),
        "the wave panel returns on a Verilog tab"
    );
}

// ── Split panes (window management) ──────────────────────────────────────────

/// Split, open a file in the new pane, move it back by drag, and close the
/// pane: the layout and the live editor follow every step, and a file lives
/// in one pane at most.
#[test]
fn split_panes_move_and_close() {
    let (dir, main) = test_workspace();
    let readme = dir.join("README.md");
    std::fs::write(&readme, "# Title\n\ntext\n").unwrap();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    app.open_file(main.clone());
    assert_eq!(app.pane_count(), 1);
    assert!(!app.split_mode());

    // ⌘\: a new empty pane to the right takes the keyboard.
    app.split_pane();
    assert_eq!(app.pane_count(), 2);
    assert_eq!(app.focused_pane(), 1);
    assert!(app.editor.tabs.is_empty());
    assert_eq!(app.active_file, None);
    assert_eq!(app.pane_active_tab(0).unwrap().path, main);

    // The next open lands in the focused (right) pane; a Markdown tab there
    // shows formatted by default, and the docked preview stays away.
    app.open_file(readme.clone());
    assert_eq!(app.editor.active_path(), Some(readme.clone()));
    assert!(app.pane_shows_md(1));
    assert!(!app.md_panel_active());
    app.set_pane_md(1, false);
    assert!(!app.pane_shows_md(1));

    // An open of a file another pane holds focuses that pane, no second buffer.
    app.open_file(main.clone());
    assert_eq!(app.focused_pane(), 0);
    assert_eq!(app.editor.active_path(), Some(main.clone()));
    assert_eq!(app.pane_active_tab(1).unwrap().path, readme);

    // Drag README from pane 1 onto pane 0's strip: pane 1 empties and closes.
    app.move_tab(1, 0, 0, None);
    assert_eq!(app.pane_count(), 1);
    assert_eq!(app.editor.tabs.len(), 2);
    assert_eq!(app.editor.active_path(), Some(readme.clone()));

    // Drag main.cpp to the right edge: a new pane with it takes the keyboard.
    app.split_with_tab(0, 0, 0);
    assert_eq!(app.pane_count(), 2);
    assert_eq!(app.focused_pane(), 1);
    assert_eq!(app.editor.active_path(), Some(main.clone()));
    assert_eq!(app.pane_active_tab(0).unwrap().path, readme);

    // Persist + restore the two-pane layout in a fresh app.
    app.save_ui_state();
    let (deps2, _rx2) = test_deps(dir.clone());
    let app2 = JadeApp::assemble(deps2);
    assert_eq!(app2.pane_count(), 2);
    assert_eq!(app2.focused_pane(), 1);
    assert_eq!(app2.editor.active_path(), Some(main.clone()));
    assert_eq!(app2.pane_active_tab(0).unwrap().path, readme);

    // Close the focused pane: the neighbor takes the keyboard.
    app.close_pane(1);
    assert_eq!(app.pane_count(), 1);
    assert_eq!(app.editor.active_path(), Some(readme));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A formatted Markdown pane keeps its scroll offset across a focus swap:
/// the offset moves into the slot's own handle when the pane goes to the
/// background, and back into the live handle when the pane gets the
/// keyboard again. The caret sync does not fire on the swap.
#[test]
fn md_pane_keeps_scroll_across_focus() {
    let (dir, main) = test_workspace();
    let readme = dir.join("README.md");
    std::fs::write(&readme, "# Title\n\ntext\n\nmore\n").unwrap();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    app.open_file(main.clone());
    app.split_pane();
    app.open_file(readme.clone());
    assert_eq!(app.focused_pane(), 1);
    assert!(app.pane_shows_md(1));

    // A wheel scroll in the focused formatted view.
    app.md_scroll.set_offset(gpui::point(px(0.), px(-240.)));

    // Click off into pane 0: the offset lands in pane 1's own handle.
    app.focus_pane(0);
    assert_eq!(app.focused_pane(), 0);
    assert_eq!(f32::from(app.panes[1].md_scroll.offset().y), -240.);

    // A wheel scroll while pane 1 is in the background.
    app.panes[1]
        .md_scroll
        .set_offset(gpui::point(px(0.), px(-120.)));

    // Click back: the live handle takes the background offset, and the
    // caret sync is marked done for the tab so the render does not jump.
    app.focus_pane(1);
    assert_eq!(app.focused_pane(), 1);
    assert_eq!(f32::from(app.md_scroll.offset().y), -120.);
    assert_eq!(app.md_synced, Some((readme, 0)));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A code pane keeps its exact scroll offset across a focus swap, in both
/// directions, and each active tab remembers its page row.
#[test]
fn code_pane_keeps_scroll_across_focus() {
    use crate::panels::code_view::{LINE_H, PAD_TOP};
    let (dir, main) = test_workspace();
    let other = dir.join("other.cpp");
    std::fs::write(&other, "int a;\n".repeat(200)).unwrap();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    app.open_file(main.clone());
    app.split_pane();
    app.open_file(other.clone());
    assert_eq!(app.focused_pane(), 1);

    // A wheel scroll in the focused code list: 12 rows and a bit, plus some
    // horizontal travel.
    let y = -(12.0 * LINE_H + PAD_TOP + 5.0);
    app.code_scroll
        .0
        .borrow()
        .base_handle
        .set_offset(point(px(-30.), px(y)));

    // Click into pane 0: pane 1's own list takes the exact offset, and pane
    // 0 (never scrolled) shows from the top.
    app.focus_pane(0);
    assert_eq!(app.focused_pane(), 0);
    let parked = app.panes[1].scroll.0.borrow().base_handle.offset();
    assert_eq!((f32::from(parked.x), f32::from(parked.y)), (-30., y));
    assert_eq!(app.panes[1].active_tab().unwrap().scroll_top, 13);
    let live = app.code_scroll.0.borrow().base_handle.offset();
    assert_eq!((f32::from(live.x), f32::from(live.y)), (0., 0.));

    // A wheel scroll while pane 1 is in the background, then click back.
    app.panes[1]
        .scroll
        .0
        .borrow()
        .base_handle
        .set_offset(point(px(0.), px(-100.)));
    app.focus_pane(1);
    assert_eq!(app.focused_pane(), 1);
    let live = app.code_scroll.0.borrow().base_handle.offset();
    assert_eq!(f32::from(live.y), -100.);
    assert_eq!(app.editor.active_tab().unwrap().scroll_top, 5);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A tab moved into another pane shows at its remembered page row, and the
/// pane it left keeps the page of the tab that stays active there.
#[test]
fn moved_tab_keeps_its_page() {
    use crate::panels::code_view::LINE_H;
    let (dir, main) = test_workspace();
    let a = dir.join("a.cpp");
    let b = dir.join("b.cpp");
    std::fs::write(&a, "int a;\n".repeat(200)).unwrap();
    std::fs::write(&b, "int b;\n".repeat(200)).unwrap();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    app.open_file(main.clone());
    app.editor.active_tab_mut().unwrap().preview = false; // keep it open
    app.open_file(a.clone());
    assert_eq!(app.editor.tabs.len(), 2);
    let set_live = |app: &JadeApp, rows: f32| {
        app.code_scroll
            .0
            .borrow()
            .base_handle
            .set_offset(point(px(0.), px(-(rows * LINE_H))));
    };
    let live_y = |app: &JadeApp| f32::from(app.code_scroll.0.borrow().base_handle.offset().y);

    // `a` at row 30, then back to main.cpp at row 7.
    set_live(&app, 30.);
    app.switch_tab(0);
    assert_eq!(app.editor.tabs[1].scroll_top, 30);
    assert_eq!(live_y(&app), 0.);
    set_live(&app, 7.);

    // A second pane with `b`, then drag `a` onto its strip.
    app.split_pane();
    app.open_file(b.clone());
    app.move_tab(0, 1, 1, None);
    assert_eq!(app.focused_pane(), 1);
    assert_eq!(app.editor.active_path(), Some(a));
    assert_eq!(live_y(&app), -(30. * LINE_H));
    let parked = app.panes[0].scroll.0.borrow().base_handle.offset();
    assert_eq!(f32::from(parked.y), -(7. * LINE_H));
    assert_eq!(app.pane_active_tab(0).unwrap().path, main);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A drag from the right pane into the left pane's split zone: the new
/// pane lands between the two, and the emptied right pane closes.
#[test]
fn split_with_tab_from_the_right_closes_the_empty_pane() {
    let (dir, main) = test_workspace();
    let a = dir.join("a.cpp");
    std::fs::write(&a, "int a;\n").unwrap();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    app.open_file(main.clone());
    app.split_pane();
    app.open_file(a.clone());
    assert_eq!(app.focused_pane(), 1);

    app.split_with_tab(1, 0, 0);
    assert_eq!(app.pane_count(), 2);
    assert_eq!(app.focused_pane(), 1);
    assert_eq!(app.editor.active_path(), Some(a));
    assert_eq!(app.pane_active_tab(0).unwrap().path, main);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Reorder inside one pane keeps the active tab the same tab.
#[test]
fn reorder_tabs_keeps_active() {
    let (dir, main) = test_workspace();
    let other = dir.join("util.cpp");
    std::fs::write(&other, "int u();\n").unwrap();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    let _ = app.editor.open(&main);
    let _ = app.editor.open(&other);
    app.editor.switch(0);
    app.move_tab(0, 0, 0, Some(2)); // main.cpp to the end
    assert_eq!(app.editor.tabs[1].path, main);
    assert_eq!(app.editor.active, Some(1));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A divider drag moves width share between two neighbors, stops at the
/// minimum pane width, and a double-click equalizes.
#[test]
fn pane_divider_moves_share() {
    let (dir, main) = test_workspace();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    app.open_file(main);
    app.split_pane();
    assert_eq!(app.pane_count(), 2);
    // Row 1000px, shares 1:1 → 500px each. +100px on the divider → 600/400.
    app.resize_panes(0, 100.0, 1.0, 1.0, 1000.0);
    assert!((app.panes[0].weight - 1.2).abs() < 1e-4);
    assert!((app.panes[1].weight - 0.8).abs() < 1e-4);
    // The right pane cannot go under 160px: share 0.32 of 2.0.
    app.resize_panes(0, 900.0, 1.0, 1.0, 1000.0);
    assert!((app.panes[1].weight - 0.32).abs() < 1e-4);
    assert!((app.panes[0].weight - 1.68).abs() < 1e-4);
    app.equalize_panes();
    assert_eq!(app.panes[0].weight, 1.0);
    assert_eq!(app.panes[1].weight, 1.0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Implement-from-header stubs: with `math.h` included, typing `ad` at file
/// scope offers `int add(int a, int b)`; Enter fills the definition stub and
/// puts the caret on the body line.
#[gpui::test]
async fn header_stub_completion_fills_a_definition(cx: &mut TestAppContext) {
    let (dir, _main) = test_workspace();
    std::fs::write(
        dir.join("math.h"),
        "int add(int a, int b);\nint sub(int a, int b);\n",
    )
    .unwrap();
    let file = dir.join("impl.cpp");
    std::fs::write(
        &file,
        "#include \"math.h\"\n\nint sub(int a, int b) { return a - b; }\n\n",
    )
    .unwrap();
    let (deps, app_rx) = test_deps(dir);

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();

    // Click the empty row 3 (file scope) and type a return type + name.
    let cell = cx
        .debug_bounds("code-cell-3")
        .expect("code cell for row 3 was painted");
    cx.simulate_click(
        point(
            cell.origin.x + px(1.0),
            cell.origin.y + px(crate::panels::code_view::LINE_H / 2.0),
        ),
        Modifiers::default(),
    );
    cx.simulate_input("int ad");
    app.update_in(cx, |app, _w, _cx| {
        let c = app
            .completion
            .as_ref()
            .expect("popup opened for the header stub");
        let item = c.current().expect("a stub is selected");
        assert_eq!(item.label, "int add(int a, int b)");
        assert_eq!(item.detail.as_deref(), Some("implement · math.h"));
        // `sub` is already defined in this file, so it is not offered.
        assert!(
            !c.items.iter().any(|it| it.label.contains("sub(")),
            "defined function was offered again"
        );
    });

    cx.simulate_keystrokes("enter");
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.completion.is_none(), "popup closed on accept");
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(3), "int add(int a, int b) {");
        assert_eq!(tab.line(4), "    ");
        assert_eq!(tab.line(5), "}");
        let caret = tab.caret_point();
        assert_eq!(
            (caret.row, caret.col),
            (4, 4),
            "caret sits on the body line"
        );
    });
}

/// Shared setup for the stub-and-ghost seam tests: a workspace with `math.h`
/// and an `impl.cpp` that includes it, the AI backend marked Ready, and the
/// caret on the empty row 3 with `int ad` typed so the stub popup is open.
async fn stub_popup_with_ghost_ready(
    cx: &mut TestAppContext,
) -> (PathBuf, gpui::Entity<JadeApp>, &mut gpui::VisualTestContext) {
    use jade_ai::AiState;

    let (dir, _main) = test_workspace();
    std::fs::write(dir.join("math.h"), "int add(int a, int b);\n").unwrap();
    let file = dir.join("impl.cpp");
    std::fs::write(&file, "#include \"math.h\"\n\n\n").unwrap();
    let (deps, app_rx) = test_deps(dir.clone());

    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        app.ai_status.state = AiState::Ready;
        cx.notify();
    });
    cx.run_until_parked();

    let cell = cx
        .debug_bounds("code-cell-2")
        .expect("code cell for row 2 was painted");
    cx.simulate_click(
        point(
            cell.origin.x + px(1.0),
            cell.origin.y + px(crate::panels::code_view::LINE_H / 2.0),
        ),
        Modifiers::default(),
    );
    cx.simulate_input("int ad");
    app.update_in(cx, |app, _w, _cx| {
        let c = app.completion.as_ref().expect("stub popup is open");
        assert_eq!(c.current().unwrap().label, "int add(int a, int b)");
        assert!(app.ghost.is_none(), "ghost request is still in flight");
    });
    (dir, app, cx)
}

/// Deliver the `/infill` response for the current ghost generation, as the
/// debounced task would, with `content` anchored at the caret.
fn deliver_ghost(app: &gpui::Entity<JadeApp>, cx: &mut gpui::VisualTestContext, content: &str) {
    use crate::app::AppEvent;
    let (generation, prefix, suffix, anchor) = app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        let full = tab.buffer.to_string();
        let caret = tab.buffer.selection().caret();
        let p = tab.caret_point();
        (
            app.ghost_generation(),
            full[..caret].to_string(),
            full[caret..].to_string(),
            (p.row, p.col),
        )
    });
    let content = content.to_string();
    app.update_in(cx, |app, _w, cx| {
        app.apply_app_event(AppEvent::Ghost {
            generation,
            content: Some(content),
            prefix,
            suffix,
            line_suffix: String::new(),
            anchor,
            max_lines: 6,
        });
        cx.notify();
    });
    cx.run_until_parked();
}

/// Seam 1: Enter takes the header stub, then the ghost picks up on the empty
/// body line and Tab fills the body. The two hand off without a stale popup.
#[gpui::test]
async fn header_stub_hands_off_to_ghost_body(cx: &mut TestAppContext) {
    let (dir, app, cx) = stub_popup_with_ghost_ready(cx).await;

    cx.simulate_keystrokes("enter");
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.completion.is_none(), "popup closed on stub accept");
        assert!(
            app.ghost.is_none(),
            "old ghost cleared; body request in flight"
        );
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(2), "int add(int a, int b) {");
        assert_eq!((tab.caret_point().row, tab.caret_point().col), (3, 4));
    });

    deliver_ghost(&app, cx, "return a + b;");
    app.update_in(cx, |app, _w, _cx| {
        let g = app.ghost.as_ref().expect("ghost proposes the body");
        assert_eq!(g.text, "return a + b;");
        assert_eq!(g.anchor, (3, 4), "ghost sits on the stub's body line");
        assert!(app.completion.is_none(), "no popup reopened by the ghost");
    });
    assert!(
        cx.debug_bounds("ghost-run").is_some(),
        "ghost paints on the body line"
    );

    cx.simulate_keystrokes("tab");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(2), "int add(int a, int b) {");
        assert_eq!(tab.line(3), "    return a + b;");
        assert_eq!(tab.line(4), "}");
        assert!(app.ghost.is_none());
        assert!(app.completion.is_none());
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// Seam 2: with the stub popup open and a ghost up at the same caret, Tab
/// takes the ghost and closes the popup, so a later Enter cannot apply a stale
/// stub on top of the accepted text.
#[gpui::test]
async fn ghost_tab_closes_the_stub_popup(cx: &mut TestAppContext) {
    let (dir, app, cx) = stub_popup_with_ghost_ready(cx).await;

    deliver_ghost(&app, cx, "d(int a, int b) {");
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.ghost.is_some(), "ghost shows next to the open popup");
        assert!(
            app.completion.is_some(),
            "popup stays open beside the ghost"
        );
    });

    cx.simulate_keystrokes("tab");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(2), "int add(int a, int b) {", "Tab took the ghost");
        assert!(
            app.completion.is_none(),
            "popup closed with the ghost accept"
        );
    });

    // A second Enter now only inserts a newline: nothing stale is applied.
    cx.simulate_keystrokes("enter");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(2), "int add(int a, int b) {");
        assert!(
            !tab.buffer
                .to_string()
                .contains("int add(int a, int b) {int add"),
            "no stub landed on top of the ghost text"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// Seam 3: Esc clears the ghost first and the popup second, and Enter with a
/// ghost up still takes the popup's stub (Enter is the popup's key, Tab the
/// ghost's).
#[gpui::test]
async fn enter_prefers_stub_while_ghost_is_up(cx: &mut TestAppContext) {
    let (dir, app, cx) = stub_popup_with_ghost_ready(cx).await;
    deliver_ghost(&app, cx, "d(int a, int b) { return a + b; }");

    cx.simulate_keystrokes("enter");
    app.update_in(cx, |app, _w, _cx| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(2), "int add(int a, int b) {");
        assert_eq!(tab.line(3), "    ");
        assert_eq!(tab.line(4), "}");
        assert!(app.completion.is_none());
        assert!(
            app.ghost.is_none(),
            "the pre-accept ghost never survives the stub"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// Clicking a `.trace` bundle opens the RUNTIME sidebar with a TRACE section
/// that waits for the export; the export result lands only for the newest
/// generation; the × clears it.
#[gpui::test]
async fn trace_bundle_opens_runtime_trace_section(cx: &mut TestAppContext) {
    use crate::app::AppEvent;
    use crate::trace::{TraceAnalysis, TraceKind};
    use std::sync::Arc;

    let (dir, _file) = test_workspace();
    let bundle = dir.join("ob.trace");
    std::fs::create_dir_all(&bundle).unwrap();
    let (deps, app_rx) = test_deps(dir);
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));

    app.update_in(cx, |app, _w, cx| {
        assert!(!app.runtime_visible);
        app.open_file(bundle.clone()); // the tree and Quick Open both land here
        cx.notify();
    });
    cx.run_until_parked();

    app.update_in(cx, |app, _w, cx| {
        assert!(
            app.runtime_visible,
            "the sidebar opens so the section is visible"
        );
        let state = app.trace.as_ref().expect("a TRACE section is pending");
        assert_eq!(state.path, bundle);
        assert!(state.result.is_none(), "still exporting");
        assert!(
            app.editor.active_tab().is_none(),
            "a bundle never becomes a buffer"
        );

        let stale = app.trace_gen - 1;
        app.apply_app_event(AppEvent::Trace {
            generation: stale,
            result: Err("old".into()),
        });
        assert!(
            app.trace.as_ref().unwrap().result.is_none(),
            "stale generations drop"
        );

        let analysis = TraceAnalysis {
            path: bundle.clone(),
            template: Some("CPU Counters".into()),
            instruments: vec![],
            kind: TraceKind::Other,
        };
        app.apply_app_event(AppEvent::Trace {
            generation: app.trace_gen,
            result: Ok(Arc::new(analysis)),
        });
        let got = app
            .trace
            .as_ref()
            .unwrap()
            .result
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap();
        assert_eq!(got.describe(), "CPU Counters");

        app.clear_trace();
        assert!(app.trace.is_none());
        cx.notify();
    });
    cx.run_until_parked();
}

/// The COUNTERS picker: typing a mnemonic and Enter adds it, × removes it,
/// the set persists in the workspace `ui` blob, and the copy command names
/// the workspace trace path.
#[gpui::test]
async fn counters_picker_adds_removes_and_persists(cx: &mut TestAppContext) {
    use gpui::Keystroke;

    let (dir, _file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));

    app.update_in(cx, |app, _w, cx| {
        assert_eq!(app.counters.events.len(), 8, "the defaults fill the set");
        app.counters_remove("INST_BRANCH");
        app.counters_remove("BRANCH_MISPRED_NONSPEC");
        assert_eq!(app.counters.events.len(), 6);

        app.counters.editing = true;
        for ch in "inst_branch".chars() {
            let mut ks = Keystroke::parse(&ch.to_string()).unwrap();
            ks.key_char = Some(ch.to_string());
            assert!(app.counters_key(&ks));
        }
        assert_eq!(app.counters.query, "inst_branch");
        assert!(app.counters_key(&Keystroke::parse("enter").unwrap()));
        assert!(
            app.counters.events.iter().any(|e| e == "INST_BRANCH"),
            "{:?}",
            app.counters.events
        );
        assert!(app.counters.query.is_empty());

        let cmd = app.counters_command();
        assert!(cmd.starts_with("xcrun xctrace record --template "));
        assert!(cmd.contains("run.trace"), "no build yet: {cmd}");
        assert!(cmd.ends_with("-- <program>"));
        cx.notify();
    });
    cx.run_until_parked();

    let ui = crate::workspace_state::load(&dir);
    assert_eq!(ui.counter_events.len(), 7);
    assert!(ui.counter_events.contains(&"INST_BRANCH".to_string()));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A CSV tab: ⌘⇧D swaps the text for the chart, the render-time prepare
/// parses once per buffer version and rebuilds the chart only when the
/// configuration changes, and the chips cycle the columns.
#[gpui::test]
async fn csv_tab_toggles_chart_and_cycles_columns(cx: &mut TestAppContext) {
    use crate::panels::csv_view::ChartKind;

    let (dir, _file) = test_workspace();
    let csv = dir.join("latency.csv");
    std::fs::write(
        &csv,
        "name,lower_ns,upper_ns,count\napply warm,40,43,685\napply warm,80,87,2651\napply cold,960,1023,400\n",
    )
    .unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));

    app.update_in(cx, |app, _w, cx| {
        app.open_file(csv.clone());
        assert!(app.csv_chart_active(), "a CSV tab opens as its chart");
        app.toggle_md_preview(cx);
        assert!(!app.csv_chart_active(), "⌘⇧D shows the text");
        app.toggle_md_preview(cx);
        assert!(app.csv_chart_active(), "and back to the chart");
        cx.notify();
    });
    cx.run_until_parked();

    app.update_in(cx, |app, _w, cx| {
        let (_, v1, table) = app.csv.table.clone().expect("parsed at render");
        assert_eq!(table.headers.len(), 4);
        let (_, _, cfg, chart) = app.csv.chart.clone().expect("chart built at render");
        assert_eq!((cfg.x, cfg.y, cfg.group), (1, 3, Some(0)));
        assert_eq!(chart.series.len(), 2);

        // Same version, same config: prepare keeps both caches.
        let before = std::sync::Arc::as_ptr(&chart);
        app.csv_prepare();
        assert_eq!(
            std::sync::Arc::as_ptr(&app.csv.chart.as_ref().unwrap().3),
            before
        );
        assert_eq!(app.csv.table.as_ref().unwrap().1, v1);

        // A menu pick rebuilds the chart from the cached table and closes
        // the menu.
        app.csv_toggle_menu(crate::panels::csv_view::CsvMenu::Group);
        assert_eq!(app.csv.menu, Some(crate::panels::csv_view::CsvMenu::Group));
        app.csv_pick_group(Some(1));
        assert_eq!(app.csv.menu, None);
        app.csv_prepare();
        let (_, _, cfg2, chart2) = app.csv.chart.clone().unwrap();
        assert_eq!(cfg2.group, Some(1));
        assert_ne!(std::sync::Arc::as_ptr(&chart2), before);
        app.csv_pick_kind(ChartKind::Line);
        app.csv_pick_log(true);
        app.csv_prepare();
        let cfg3 = app.csv.chart.as_ref().unwrap().2.clone();
        assert_eq!(cfg3.kind, ChartKind::Line);
        assert!(cfg3.log_x);
        app.csv_pick_group(None);
        app.csv_prepare();
        assert_eq!(app.csv.chart.as_ref().unwrap().2.group, None);

        // Zoom and pan need the painted bounds: fake a 400 px wide canvas.
        *app.csv.bounds.lock().unwrap() = Some([100.0, 0.0, 400.0, 300.0]);
        let full = app.csv_view_range().unwrap();
        app.csv_zoom(300.0, 0.5); // cursor at the middle
        let v = app.csv_view_range().unwrap();
        assert!(
            v.0 > full.0 && v.1 < full.1,
            "zoomed in: {v:?} inside {full:?}"
        );
        assert!(app.csv.view.is_some());
        app.csv_pan_by(-100.0); // wheel moved left: view moves right
        let p = app.csv_view_range().unwrap();
        assert!(
            p.0 > v.0 && p.1 - p.0 - (v.1 - v.0) < 1e-9,
            "panned: {p:?} from {v:?}"
        );
        // A drag over the right half of the plot zooms to that half.
        app.csv_select_start(300.0);
        app.csv_select_to(500.0);
        assert_eq!(app.csv.select, Some((300.0, 500.0)));
        app.csv_select_end();
        let z = app.csv_view_range().unwrap();
        assert!(app.csv.select.is_none());
        assert!(
            (z.0 - (p.0 + p.1) / 2.0).abs() < 1e-9 && (z.1 - p.1).abs() < 1e-9,
            "selected: {z:?} of {p:?}"
        );
        // A click without travel keeps the view.
        app.csv_select_start(400.0);
        app.csv_select_to(402.0);
        app.csv_select_end();
        assert_eq!(app.csv_view_range().unwrap(), z, "a short drag is a click");
        app.csv.hover_x = Some(300.0);
        let (_, pts) = app.csv_hover_points().expect("a readout at the hover");
        assert_eq!(pts.len(), 1, "one series after group none");
        app.csv_reset_view();
        assert!(app.csv.view.is_none());

        app.toggle_md_preview(cx);
        assert!(!app.csv_chart_active(), "toggle back to text");
        cx.notify();
    });
    cx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A clean CSV tab follows the file on disk: when a benchmark rewrites it,
/// the tree-changed event reloads the buffer and the chart reparses. A
/// dirty tab keeps its edits.
#[gpui::test]
async fn clean_tabs_reload_when_the_file_changes_on_disk(cx: &mut TestAppContext) {
    use crate::app::AppEvent;

    let (dir, src) = test_workspace();
    let csv = dir.join("latency.csv");
    std::fs::write(&csv, "name,lower_ns,count\nwarm,40,2000\n").unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));

    app.update_in(cx, |app, _w, cx| {
        app.open_file(csv.clone());
        cx.notify();
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.csv.chart.as_ref().unwrap().3.series[0].sum_y, 2000.0);
    });

    // The benchmark ran again and appended a bigger series.
    std::fs::write(&csv, "name,lower_ns,count\nwarm,40,10000\n").unwrap();
    app.update_in(cx, |app, _w, cx| {
        app.apply_app_event(AppEvent::TreeChanged);
        cx.notify();
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, cx| {
        assert_eq!(
            app.csv.chart.as_ref().unwrap().3.series[0].sum_y,
            10000.0,
            "the chart follows the disk"
        );

        // A dirty tab is left alone.
        app.open_file(src.clone());
        app.editor
            .active_tab_mut()
            .unwrap()
            .buffer
            .edit(0..0, "// edit\n");
        assert!(app.editor.active_tab().unwrap().buffer.is_dirty());
        std::fs::write(&src, "int changed;\n").unwrap();
        app.apply_app_event(AppEvent::TreeChanged);
        assert!(
            app.editor
                .active_tab()
                .unwrap()
                .buffer
                .to_string()
                .starts_with("// edit"),
            "edits survive"
        );
        cx.notify();
    });
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Terminal click-to-run ────────────────────────────────────────────────────

/// The lines a Claude Code reply leaves in the grid: a bullet, three
/// commands (one in a two-line block), prose, and the prompt at the bottom.
/// Row indices are into this list; `TERM_SCRIPT_FILLER` prose rows follow the
/// reply so the commands can end up in scrollback at a small panel height.
const TERM_SCRIPT_HEAD: &[&str] = &[
    "⏺ Build it first.",
    "",
    "  cargo build --release",
    "",
    "  Then check the tree.",
    "",
    "  git status",
    "  ls -la probe",
    "",
    "✻ Worked for 2s",
];
const TERM_SCRIPT_FILLER: usize = 30;

fn term_script() -> Vec<String> {
    let mut lines: Vec<String> = TERM_SCRIPT_HEAD.iter().map(|s| s.to_string()).collect();
    for i in 0..TERM_SCRIPT_FILLER {
        lines.push(format!("  output line {i} of the tool"));
    }
    lines.push("❯ ".to_string());
    lines
}

/// Lay the script out the way the engine would for a `cols`×`rows` grid: the
/// last `rows` lines are the viewport, everything above is scrollback.
fn term_snapshot(cols: usize, rows: usize) -> jade_term::GridSnapshot {
    use jade_term::{Cell, CellFlags, Color, Cursor, GridSnapshot};
    let row = |s: &str| -> Vec<Cell> {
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
        r
    };
    let lines = term_script();
    let split = lines.len().saturating_sub(rows);
    let mut cells: Vec<Vec<Cell>> = lines[split..].iter().map(|s| row(s)).collect();
    while cells.len() < rows {
        cells.push(row(""));
    }
    GridSnapshot {
        cols,
        rows,
        cursor: Cursor {
            col: 2,
            line: (lines.len() - split).saturating_sub(1),
            visible: true,
        },
        cells,
        scrollback: lines[..split].iter().map(|s| row(s)).collect(),
        app_cursor: false,
        bracketed_paste: true,
    }
}

/// The grid geometry the panel's resize canvas last derived (what the engine
/// would be told), unpacked to `(cols, rows)`.
fn term_fit(app: &JadeApp) -> (usize, usize) {
    app.terms[0].fitted()
}

/// Replace the synthetic terminal's snapshot with one that fits the grid the
/// panel last measured, like the engine does after a resize.
fn term_refit(app: &gpui::Entity<JadeApp>, cx: &mut gpui::VisualTestContext) -> (usize, usize) {
    let (cols, rows) = app.update_in(cx, |app, _w, cx| {
        let (cols, rows) = term_fit(app);
        assert!(
            cols > 10 && rows > 2,
            "panel measured a grid: {cols}x{rows}"
        );
        app.terms[0].snapshot = Some(term_snapshot(cols, rows));
        cx.notify();
        (cols, rows)
    });
    cx.run_until_parked();
    (cols, rows)
}

/// Logical row of a script line, and its display row for a `rows`-high
/// viewport scrolled up by `back` rows (`None` when off screen).
fn term_display_row(line: usize, rows: usize, back: usize) -> Option<usize> {
    let total = term_script().len();
    let top = total.saturating_sub(rows).saturating_sub(back);
    (line >= top && line < top + rows).then(|| line - top)
}

/// A window point in the middle of display row `disp`, a couple of cells in.
fn term_point(body: gpui::Bounds<gpui::Pixels>, disp: usize) -> gpui::Point<gpui::Pixels> {
    use crate::panels::terminal_panel::CELL_H;
    point(
        body.origin.x + px(20.),
        body.origin.y + px(disp as f32 * CELL_H + CELL_H / 2.0),
    )
}

/// Open the TERMINAL strip on a synthetic session (no PTY, no threads) with a
/// deterministic command set, and paint once so the grid is measured.
fn term_open(app: &gpui::Entity<JadeApp>, cx: &mut gpui::VisualTestContext, file: &PathBuf) {
    use crate::panels::term_commands::KnownCommands;
    use crate::panels::terminal_panel::TermSession;
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        app.known_commands = Arc::new(KnownCommands::from_names(&["cargo", "git", "ls"]));
        // The app opened a real shell at startup; close it so the only
        // session is the synthetic one and no PTY thread feeds the grid.
        for id in app.terms.iter().map(|s| s.id).collect::<Vec<_>>() {
            app.term.destroy(id);
        }
        app.terms.clear();
        app.term_tabs.clear();
        app.add_term_tab(TermSession::new(99, "jade-ide".into()));
        app.bottom_view = crate::app::BottomView::Terminal;
        app.output_visible = true;
        cx.notify();
    });
    cx.run_until_parked();
    // The strip slides open on the wall clock (`SIDEBAR_SLIDE_MS`); wait it
    // out and paint twice so the body, the resize canvas, and the hit math all
    // see the strip at its full height.
    std::thread::sleep(std::time::Duration::from_millis(260));
    for _ in 0..2 {
        app.update_in(cx, |_app, _w, cx| cx.notify());
        cx.run_until_parked();
    }
}

/// Hover over a command line in the terminal grid shows the run mark on that
/// display row; prose rows show nothing. The mark follows the row through a
/// panel resize (rows change, commands move or leave the viewport), a window
/// resize (the body moves), and scrollback (rows shift by one cell height per
/// wheel line, and the row leaves at the top).
#[gpui::test]
async fn terminal_run_mark_tracks_resize_and_scroll(cx: &mut TestAppContext) {
    use crate::panels::terminal_panel::CELL_H;
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    term_open(&app, cx, &file);

    // A tall panel: every script line fits, the commands sit in the viewport.
    app.update_in(cx, |app, _w, cx| {
        app.bottom_height = 900.;
        cx.notify();
    });
    cx.run_until_parked();
    let (_, rows) = term_refit(&app, cx);
    assert!(
        rows >= term_script().len(),
        "tall panel shows the whole script ({rows} rows)"
    );
    let body = cx
        .debug_bounds("terminal-body")
        .expect("terminal body painted");

    // Hover the `cargo build --release` row: the mark sits on that row.
    let disp = term_display_row(2, rows, 0).unwrap();
    cx.simulate_mouse_move(term_point(body, disp), None, Modifiers::default());
    let mark = cx
        .debug_bounds("term-run-mark")
        .expect("mark on hover over a command");
    assert_eq!(
        mark.origin.y,
        body.origin.y + px(disp as f32 * CELL_H),
        "mark on the hovered row"
    );
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(
            app.terms[0].hover.as_ref().map(|h| h.text.as_str()),
            Some("cargo build --release")
        );
    });

    // Prose rows and the prompt show nothing.
    for line in [0usize, 4, 9, 12, term_script().len() - 1] {
        let d = term_display_row(line, rows, 0).unwrap();
        cx.simulate_mouse_move(term_point(body, d), None, Modifiers::default());
        assert!(
            cx.debug_bounds("term-run-mark").is_none(),
            "no mark over script line {line}"
        );
    }

    // The second command block: both rows are their own targets.
    for (line, text) in [(6usize, "git status"), (7usize, "ls -la probe")] {
        let d = term_display_row(line, rows, 0).unwrap();
        cx.simulate_mouse_move(term_point(body, d), None, Modifiers::default());
        let m = cx
            .debug_bounds("term-run-mark")
            .expect("mark over the block");
        assert_eq!(m.origin.y, body.origin.y + px(d as f32 * CELL_H));
        app.update_in(cx, |app, _w, _cx| {
            assert_eq!(
                app.terms[0].hover.as_ref().map(|h| h.text.as_str()),
                Some(text)
            );
        });
    }

    // Off the grid (above the body) the hover clears.
    cx.simulate_mouse_move(
        point(body.origin.x + px(20.), body.origin.y - px(40.)),
        None,
        Modifiers::default(),
    );
    assert!(
        cx.debug_bounds("term-run-mark").is_none(),
        "no mark when the mouse leaves the grid"
    );

    // Window resize: the panel keeps its height but the body moves with the
    // window's bottom edge; the mark re-anchors to the new body origin.
    cx.simulate_resize(gpui::size(px(1100.), px(1000.)));
    cx.run_until_parked();
    let (_, rows2) = term_refit(&app, cx);
    let body2 = cx
        .debug_bounds("terminal-body")
        .expect("terminal body after window resize");
    assert_ne!(
        body2.origin.y, body.origin.y,
        "the body moved with the window"
    );
    let disp2 = term_display_row(2, rows2, 0).unwrap();
    cx.simulate_mouse_move(term_point(body2, disp2), None, Modifiers::default());
    let mark2 = cx
        .debug_bounds("term-run-mark")
        .expect("mark after window resize");
    assert_eq!(mark2.origin.y, body2.origin.y + px(disp2 as f32 * CELL_H));

    // Panel resize to a short strip: fewer rows, the commands fall into
    // scrollback, and no display row carries a mark any more.
    app.update_in(cx, |app, _w, cx| {
        app.bottom_height = 160.;
        cx.notify();
    });
    cx.run_until_parked();
    let (_, rows3) = term_refit(&app, cx);
    assert!(rows3 < rows2, "the strip shrank ({rows2} -> {rows3} rows)");
    assert!(
        term_display_row(2, rows3, 0).is_none(),
        "the build command is now in scrollback"
    );
    let body3 = cx
        .debug_bounds("terminal-body")
        .expect("terminal body after panel resize");
    for d in 0..rows3 {
        cx.simulate_mouse_move(term_point(body3, d), None, Modifiers::default());
        assert!(
            cx.debug_bounds("term-run-mark").is_none(),
            "no mark on display row {d} of the short strip"
        );
    }

    // Scroll up until the build command is the top row: the mark returns on
    // row 0. One more wheel line moves it down by one cell height.
    let total = term_script().len();
    let back = total - rows3 - 2; // logical row 2 becomes the top row
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: term_point(body3, 1),
        delta: gpui::ScrollDelta::Lines(point(0., back as f32)),
        modifiers: Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.terms[0].scroll_back, back)
    });
    assert_eq!(term_display_row(2, rows3, back), Some(0));
    cx.simulate_mouse_move(term_point(body3, 0), None, Modifiers::default());
    let m = cx
        .debug_bounds("term-run-mark")
        .expect("mark once scrolled into view");
    assert_eq!(m.origin.y, body3.origin.y);
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(
            app.terms[0].hover.as_ref().map(|h| h.text.as_str()),
            Some("cargo build --release")
        );
    });

    cx.simulate_event(gpui::ScrollWheelEvent {
        position: term_point(body3, 1),
        delta: gpui::ScrollDelta::Lines(point(0., 1.)),
        modifiers: Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
    });
    cx.run_until_parked();
    assert_eq!(term_display_row(2, rows3, back + 1), Some(1));
    // The mouse did not move, so row 0 is now the blank line above: no mark.
    cx.simulate_mouse_move(term_point(body3, 0), None, Modifiers::default());
    assert!(
        cx.debug_bounds("term-run-mark").is_none(),
        "the blank line above took row 0"
    );
    cx.simulate_mouse_move(term_point(body3, 1), None, Modifiers::default());
    let m = cx.debug_bounds("term-run-mark").expect("mark one row down");
    assert_eq!(m.origin.y, body3.origin.y + px(CELL_H));

    // Scroll back to the live bottom: the command leaves through the top.
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: term_point(body3, 1),
        delta: gpui::ScrollDelta::Lines(point(0., -((back + 1) as f32))),
        modifiers: Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| assert_eq!(app.terms[0].scroll_back, 0));
    cx.simulate_mouse_move(term_point(body3, 1), None, Modifiers::default());
    assert!(
        cx.debug_bounds("term-run-mark").is_none(),
        "back at the bottom the command is gone"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A single click on a command runs it at once, with the `!` prefix because
/// the grid is a Claude Code session; a click on prose does nothing; a drag
/// selects and never runs. A sensitive command ignores a single click and
/// runs on the second click of a double click. ⌘-click asks for a new tab.
#[gpui::test]
async fn terminal_click_runs_and_sensitive_needs_a_double_click(cx: &mut TestAppContext) {
    use crate::panels::term_run::RunTarget;
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    term_open(&app, cx, &file);
    app.update_in(cx, |app, _w, cx| {
        app.known_commands = Arc::new(crate::panels::term_commands::KnownCommands::from_names(&[
            "cargo", "git", "ls", "rm",
        ]));
        app.bottom_height = 900.;
        cx.notify();
    });
    cx.run_until_parked();
    let (cols, rows) = term_refit(&app, cx);
    // Put a sensitive command on the blank line after `ls -la probe`.
    app.update_in(cx, |app, _w, cx| {
        let snap = app.terms[0].snapshot.as_mut().unwrap();
        let n = snap.scrollback.len();
        let line = 8usize; // blank line in the script head
        let row = if line < n {
            &mut snap.scrollback[line]
        } else {
            &mut snap.cells[line - n]
        };
        for (i, ch) in "  rm -rf target".chars().enumerate() {
            row[i].ch = ch;
        }
        assert!(cols > 20);
        cx.notify();
    });
    cx.run_until_parked();
    let body = cx
        .debug_bounds("terminal-body")
        .expect("terminal body painted");

    // Click prose: nothing runs.
    cx.simulate_click(
        term_point(body, term_display_row(4, rows, 0).unwrap()),
        Modifiers::default(),
    );
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.term_last_run.is_none(), "prose click runs nothing")
    });

    // Click the build command: it runs at once through the `!` prefix.
    let target = term_point(body, term_display_row(2, rows, 0).unwrap());
    cx.simulate_click(target, Modifiers::default());
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        let plan = app
            .term_last_run
            .take()
            .expect("a single click runs a plain command");
        assert_eq!(plan.target, RunTarget::Same);
        assert_eq!(
            plan.stages,
            vec![
                b"!".to_vec(),
                b" cargo build --release".to_vec(),
                b"\r".to_vec()
            ]
        );
        assert!(
            app.terms[0].sel.is_none(),
            "a plain click leaves no selection"
        );
    });

    // A drag across the command selects text and runs nothing.
    let from = target;
    let to = point(from.x + px(60.), from.y);
    cx.simulate_mouse_down(from, gpui::MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(to, gpui::MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(to, gpui::MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.term_last_run.is_none(), "a drag never runs");
        assert!(app.terms[0].sel.is_some(), "a drag selects");
    });

    // The sensitive command: hover says so, a single click does nothing, the
    // second click of a double click runs it.
    let danger = term_point(body, term_display_row(8, rows, 0).unwrap());
    cx.simulate_mouse_move(danger, None, Modifiers::default());
    app.update_in(cx, |app, _w, _cx| {
        let h = app.terms[0].hover.as_ref().expect("hover over rm");
        assert_eq!(h.text, "rm -rf target");
        assert!(h.sensitive);
    });
    assert!(
        cx.debug_bounds("term-run-mark").is_some(),
        "mark over the sensitive command"
    );
    cx.simulate_click(danger, Modifiers::default());
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.term_last_run.is_none(), "one click must not run rm")
    });
    cx.simulate_event(gpui::MouseDownEvent {
        position: danger,
        modifiers: Modifiers::default(),
        button: gpui::MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_event(gpui::MouseUpEvent {
        position: danger,
        modifiers: Modifiers::default(),
        button: gpui::MouseButton::Left,
        click_count: 2,
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        let plan = app
            .term_last_run
            .take()
            .expect("the double click runs the sensitive command");
        assert_eq!(plan.stages[1], b" rm -rf target".to_vec());
    });

    // A double click on a plain command runs it once, on the first click only.
    cx.simulate_click(target, Modifiers::default());
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.term_last_run.take().is_some())
    });
    cx.simulate_event(gpui::MouseDownEvent {
        position: target,
        modifiers: Modifiers::default(),
        button: gpui::MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_event(gpui::MouseUpEvent {
        position: target,
        modifiers: Modifiers::default(),
        button: gpui::MouseButton::Left,
        click_count: 2,
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert!(
            app.term_last_run.is_none(),
            "the second click of a double click does not run a plain command again"
        );
        assert_eq!(app.terms.len(), 1, "no new tab without ⌘");
    });

    // The plan for a new tab drops the prefix (checked without a real shell).
    let plan = crate::panels::term_run::run_plan("git status", true, RunTarget::NewTab);
    assert_eq!(plan.stages, vec![b"git status".to_vec(), b"\r".to_vec()]);

    let _ = std::fs::remove_dir_all(&dir);
}

/// The bounds of the pane of terminal `id`, or `None` when it is not on
/// screen.
fn term_pane(
    cx: &mut gpui::VisualTestContext,
    id: jade_term::TermId,
) -> Option<gpui::Bounds<gpui::Pixels>> {
    cx.debug_bounds(Box::leak(format!("term-pane-{id}").into_boxed_str()))
}

/// Give each terminal on screen a snapshot that fits its pane, as the engine
/// does after a resize.
fn term_refit_panes(app: &gpui::Entity<JadeApp>, cx: &mut gpui::VisualTestContext) {
    app.update_in(cx, |app, _w, cx| {
        for i in 0..app.terms.len() {
            if app.term_on_screen(app.terms[i].id) {
                let (cols, rows) = app.terms[i].fitted();
                app.terms[i].snapshot = Some(term_snapshot(cols, rows));
            }
        }
        cx.notify();
    });
    cx.run_until_parked();
}

/// A press at `at` with the click count `count`, and its release at `to`.
fn term_press(
    cx: &mut gpui::VisualTestContext,
    at: gpui::Point<gpui::Pixels>,
    to: gpui::Point<gpui::Pixels>,
    count: usize,
) {
    cx.simulate_event(gpui::MouseDownEvent {
        position: at,
        modifiers: Modifiers::default(),
        button: gpui::MouseButton::Left,
        click_count: count,
        first_mouse: false,
    });
    if to != at {
        cx.simulate_mouse_move(to, gpui::MouseButton::Left, Modifiers::default());
    }
    cx.simulate_event(gpui::MouseUpEvent {
        position: to,
        modifiers: Modifiers::default(),
        button: gpui::MouseButton::Left,
        click_count: count,
    });
    cx.run_until_parked();
}

/// Two panes in one tab: each has its own size, scrollback, and selection. A
/// press gives a pane the keyboard and does nothing more, the wheel moves the
/// pane under the pointer, and the divider moves space between the two.
#[gpui::test]
async fn terminal_panes_take_the_pointer_one_by_one(cx: &mut TestAppContext) {
    use crate::panels::terminal_panel::{TermSession, CELL_H};
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    term_open(&app, cx, &file);
    app.update_in(cx, |app, _w, cx| {
        app.bottom_height = 900.;
        app.add_term_pane(
            99,
            gpui::Axis::Horizontal,
            TermSession::new(100, "right".into()),
        );
        cx.notify();
    });
    cx.run_until_parked();
    term_refit_panes(&app, cx);

    // One tab, two panes side by side that fill the body with the divider.
    let body = cx.debug_bounds("terminal-body").expect("the body");
    let left = term_pane(cx, 99).expect("the left pane");
    let right = term_pane(cx, 100).expect("the right pane");
    assert_eq!(left.origin, body.origin);
    assert_eq!(left.size, right.size);
    assert_eq!(left.size.height, body.size.height);
    assert_eq!(right.origin.x, left.right() + px(6.));
    assert_eq!(right.right(), body.right());
    let active = |app: &JadeApp| app.active_term().map(|s| s.id);
    let rows = app.read_with(cx, |app, _| {
        assert_eq!((app.term_tabs.len(), app.terms.len()), (1, 2));
        assert_eq!(active(app), Some(100), "a new pane has the keyboard");
        assert_eq!(app.terms[0].fitted(), app.terms[1].fitted());
        app.terms[0].fitted().1
    });

    // The first press on a command of the other pane only goes to that pane.
    // No hand and no run mark before that: the click there runs nothing.
    let command = term_point(left, term_display_row(2, rows, 0).unwrap());
    cx.simulate_mouse_move(command, None, Modifiers::default());
    assert!(cx.debug_bounds("term-run-mark").is_none());
    term_press(cx, command, command, 1);
    app.read_with(cx, |app, _| {
        assert_eq!(active(app), Some(99));
        assert!(
            app.term_last_run.is_none(),
            "the click only moved the focus"
        );
        assert!(app.terms[0].sel.is_none());
    });
    term_press(cx, command, command, 1);
    app.update_in(cx, |app, _w, _cx| {
        assert!(app.term_last_run.take().is_some(), "now the click runs it");
    });

    // A drag that leaves its pane selects to the edge of that pane.
    let from = term_point(right, 3);
    term_press(cx, from, term_point(left, 5), 1);
    app.read_with(cx, |app, _| {
        assert_eq!(active(app), Some(100));
        let sel = app.terms[1].sel.expect("a selection in the right pane");
        assert_eq!(sel.head.1, 0, "clamped to the first column");
        assert_eq!(sel.head.0, sel.anchor.0 + 2);
        assert!(app.terms[0].sel.is_none(), "nothing in the left pane");
        assert!(app.term_last_run.is_none());
    });

    // The wheel moves the pane under the pointer, and not the keyboard.
    app.update_in(cx, |app, _w, cx| {
        app.bottom_height = 300.;
        cx.notify();
    });
    cx.run_until_parked();
    term_refit_panes(&app, cx);
    let left = term_pane(cx, 99).unwrap();
    cx.simulate_event(wheel(left.center(), 0., 3. * CELL_H));
    app.read_with(cx, |app, _| {
        assert_eq!((app.terms[0].scroll_back, app.terms[1].scroll_back), (3, 0));
        assert_eq!(active(app), Some(100));
    });

    // The divider: a drag moves it with the pointer, and a double click puts
    // it back in the middle.
    let divider = cx.debug_bounds("term-divider-0").expect("the divider");
    let at = divider.center();
    term_press(cx, at, point(at.x + px(100.), at.y), 1);
    let wide = term_pane(cx, 99).unwrap().size.width;
    assert!(
        (f32::from(wide - left.size.width) - 100.).abs() < 0.5,
        "{wide:?}"
    );
    app.read_with(cx, |app, _| {
        assert!(app.term_divider.is_none(), "the release ends the drag");
        assert!(app.terms[0].fitted().0 > app.terms[1].fitted().0);
        assert_eq!(active(app), Some(100), "a drag does not move the keyboard");
    });
    let at = cx.debug_bounds("term-divider-0").unwrap().center();
    term_press(cx, at, at, 2);
    assert_eq!(term_pane(cx, 99).unwrap().size, left.size);

    // Zoom shows one pane. The hidden one only marks that it wrote.
    app.update_in(cx, |app, _w, cx| {
        app.toggle_term_zoom();
        app.apply_app_event(crate::app::AppEvent::Term(jade_term::TermEvent::Damaged {
            id: 99,
        }));
        assert!(app.terms[0].activity && app.terms[0].snapshot.is_some());
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(term_pane(cx, 99), None);
    let zoomed = term_pane(cx, 100).unwrap();
    assert_eq!(zoomed.size.width, body.size.width);
    app.update_in(cx, |app, _w, _cx| {
        app.toggle_term_zoom();
        assert!(!app.terms[0].activity, "back on screen");
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// The shortcuts of the terminal, with real shells: a split, the way from pane
/// to pane and from tab to tab, the zoom, the move of a divider, and the close
/// of a pane and of a tab. No shortcut gets to the window root.
#[gpui::test]
async fn terminal_shortcuts_split_move_zoom_and_close(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    term_open(&app, cx, &file);
    app.update_in(cx, |app, _w, cx| {
        app.bottom_height = 500.;
        // The window root has ⌘1 for the first editor pane.
        app.split_pane();
        cx.notify();
    });
    cx.run_until_parked();
    let first = term_pane(cx, 99).unwrap();
    term_press(cx, first.center(), first.center(), 1);
    let state = |app: &gpui::Entity<JadeApp>, cx: &mut gpui::VisualTestContext| {
        app.read_with(cx, |app, _| {
            let panes: Vec<Vec<_>> = app.term_tabs.iter().map(|t| t.panes()).collect();
            (panes, app.active_term().unwrap().id)
        })
    };
    let press = |cx: &mut gpui::VisualTestContext, keys: &str| {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
    };

    // 99 | b, then b / c.
    press(cx, "cmd-d");
    let (_, b) = state(&app, cx);
    press(cx, "cmd-shift-d");
    let (panes, c) = state(&app, cx);
    assert_eq!(panes, [vec![99, b, c]], "one tab with three panes");
    assert!(b != 99 && c != 99 && b != c);
    let (pa, pb, pc) = (
        term_pane(cx, 99).unwrap(),
        term_pane(cx, b).unwrap(),
        term_pane(cx, c).unwrap(),
    );
    assert!(pb.left() > pa.right() && pc.left() == pb.left());
    assert!(pc.top() > pb.bottom() && pc.bottom() == pa.bottom());
    app.read_with(cx, |app, _| {
        assert!(
            app.panes.iter().all(|p| p.md_rendered),
            "⌘⇧D did not get to the root"
        );
        assert_eq!(app.term_tabs[0].front, c);
    });

    // From side to side, and around in reading order.
    for (keys, to) in [
        ("cmd-alt-up", b),
        ("cmd-alt-up", b),
        ("cmd-alt-left", 99),
        ("cmd-alt-right", b),
        ("cmd-]", c),
        ("cmd-]", 99),
        ("cmd-[", c),
    ] {
        press(cx, keys);
        assert_eq!(state(&app, cx).1, to, "{keys}");
    }

    // A second tab. ⌘⌥← at the edge, ⌘⇧], and ⌘1 come back to the pane that
    // had the keyboard, and the editor keeps its own front pane.
    press(cx, "cmd-t");
    let (panes, d) = state(&app, cx);
    assert_eq!(panes, [vec![99, b, c], vec![d]]);
    assert_eq!(
        term_pane(cx, 99),
        None,
        "the first tab is in the background"
    );
    for (keys, to) in [
        ("cmd-alt-left", c),
        ("cmd-alt-right", d),
        ("cmd-}", c),
        ("cmd-{", d),
        ("cmd-1", c),
        ("cmd-9", d),
        ("cmd-1", c),
    ] {
        press(cx, keys);
        assert_eq!(state(&app, cx).1, to, "{keys}");
    }
    app.read_with(cx, |app, _| assert_eq!(app.focused_pane(), 1));

    // The zoom follows the keyboard, and a split shows all panes again.
    press(cx, "cmd-shift-enter");
    assert!(term_pane(cx, b).is_none() && term_pane(cx, c).is_some());
    press(cx, "cmd-[");
    assert!(term_pane(cx, b).is_some() && term_pane(cx, c).is_none());
    press(cx, "cmd-shift-enter");
    assert_eq!(term_pane(cx, b), Some(pb));

    // The divider of the pane moves one step: here, the left one.
    press(cx, "cmd-ctrl-left");
    let moved = term_pane(cx, b).unwrap();
    assert!((f32::from(pb.left() - moved.left()) - 20.).abs() < 0.5);
    press(cx, "cmd-ctrl-down");
    let moved = term_pane(cx, b).unwrap();
    assert!((f32::from(moved.bottom() - pb.bottom()) - 20.).abs() < 0.5);

    // ⌘W closes one pane, and its neighbor gets the space and the keyboard.
    press(cx, "cmd-w");
    assert_eq!(state(&app, cx), (vec![vec![99, c], vec![d]], c));
    assert_eq!(term_pane(cx, c).unwrap().size.height, pa.size.height);
    // ⌘⌥W closes the tab, and the last tab hides the strip.
    press(cx, "cmd-alt-w");
    assert_eq!(state(&app, cx), (vec![vec![d]], d));
    app.read_with(cx, |app, _| {
        assert_eq!(app.terms.len(), 1);
        assert!([99, b, c].iter().all(|id| !app.term.contains(*id)));
    });
    press(cx, "cmd-w");
    app.read_with(cx, |app, _| {
        assert!(app.terms.is_empty() && app.term_tabs.is_empty());
        assert!(app.bottom_closing);
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// The buttons of the header act on the pane that has the keyboard. The zoom
/// and the close button come with the second pane. A middle click on a segment
/// of the bar closes that tab with all its panes, and the tab on screen stays.
#[gpui::test]
async fn terminal_header_buttons_manage_the_panes(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    term_open(&app, cx, &file);
    let click = |cx: &mut gpui::VisualTestContext, id: &'static str| {
        let at = cx
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("{id}"))
            .center();
        cx.simulate_click(at, Modifiers::default());
        cx.run_until_parked();
    };
    assert!(cx.debug_bounds("term-zoom").is_none());
    assert!(cx.debug_bounds("term-close-pane").is_none());
    click(cx, "term-split-right");
    click(cx, "term-split-down");
    let last = app.update_in(cx, |app, window, _cx| {
        assert_eq!((app.term_tabs.len(), app.terms.len()), (1, 3));
        assert!(app.term_focus.as_ref().unwrap().is_focused(window));
        app.active_term().unwrap().id
    });

    // At this height no pane below fits a second time.
    click(cx, "term-split-down");
    app.read_with(cx, |app, _| {
        assert_eq!(app.terms.len(), 3, "the pane is too small to split");
        assert!(app.toasts.iter().any(|t| t.message.contains("too small")));
    });

    click(cx, "term-zoom");
    assert_eq!(
        term_pane(cx, last).unwrap().size,
        cx.debug_bounds("terminal-body").unwrap().size
    );
    click(cx, "term-close-pane");
    app.read_with(cx, |app, _| {
        assert_eq!(app.terms.len(), 2);
        assert!(!app.term.contains(last));
        assert!(!app.term_tabs[0].zoomed, "the other panes are back");
    });

    click(cx, "term-new");
    let segment = cx.debug_bounds("term-seg-0").expect("the bar").center();
    cx.simulate_mouse_down(segment, gpui::MouseButton::Middle, Modifiers::default());
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert_eq!((app.term_tabs.len(), app.terms.len()), (1, 1));
        assert!(app.output_visible && !app.bottom_closing);
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// ⌘S on a C++ file under a `.clang-format` runs clang-format: the disk file,
/// the buffer, and clangd all get the formatted text, the caret stays on the
/// same token, and one undo brings the typed text back. Skips (passes) on a
/// machine without clang-format.
#[gpui::test]
async fn save_formats_with_clang_format_when_a_config_exists(cx: &mut TestAppContext) {
    if crate::clang_format::binary().is_none() {
        eprintln!("clang-format not found; skipping");
        return;
    }
    let (dir, file) = test_workspace();
    std::fs::write(dir.join(".clang-format"), "BasedOnStyle: LLVM\n").unwrap();
    let messy = "int main(){int alpha=1;\nreturn alpha;}\n";
    std::fs::write(&file, messy).unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    app.update_in(cx, |app, _w, cx| {
        // Caret on the `a` of `alpha=1`.
        let caret = messy.find("alpha=1").unwrap();
        app.editor.active_tab_mut().unwrap().buffer.set_caret(caret);
        app.editor_save(cx);
        let tidy = "int main() {\n  int alpha = 1;\n  return alpha;\n}\n";
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(
            tab.buffer.to_string(),
            tidy,
            "buffer holds the formatted text"
        );
        assert!(!tab.buffer.is_dirty(), "the save marks the buffer clean");
        let new_caret = tab.buffer.selection().caret();
        assert_eq!(
            &tidy[new_caret..new_caret + 5],
            "alpha",
            "caret stays on alpha"
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            tidy,
            "disk holds the formatted text"
        );
        assert!(
            app.output.iter().any(|l| l.contains("Saved")),
            "the status line reports the save: {:?}",
            app.output
        );
    });
    app.update_in(cx, |app, _w, cx| {
        assert!(
            app.editor.active_tab_mut().unwrap().buffer.undo(),
            "undo has a step"
        );
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(
            tab.buffer.to_string(),
            messy,
            "one undo restores the typed text"
        );
    });
}

/// With the switch off, ⌘S writes the buffer as typed even under a `.clang-format`.
#[gpui::test]
async fn save_skips_clang_format_when_the_switch_is_off(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    std::fs::write(dir.join(".clang-format"), "BasedOnStyle: LLVM\n").unwrap();
    let messy = "int main(){int alpha=1;\nreturn alpha;}\n";
    std::fs::write(&file, messy).unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.format_style = crate::clang_format::FormatStyle::Off;
        app.open_file(file.clone());
        app.editor_save(cx);
        assert_eq!(app.editor.active_tab().unwrap().buffer.to_string(), messy);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), messy);
    });
}

/// A built-in style chosen from the Format menu formats on ⌘S with no
/// `.clang-format` in the project, and the choice persists in the `ui` blob.
/// Skips (passes) on a machine without clang-format.
#[gpui::test]
async fn builtin_style_formats_on_save_and_persists(cx: &mut TestAppContext) {
    use crate::clang_format::FormatStyle;

    let (dir, file) = test_workspace();
    let messy = "int main(){int alpha=1;\nreturn alpha;}\n";
    std::fs::write(&file, messy).unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file.clone());
        assert!(
            app.active_tab_formattable(),
            "a .cpp tab shows the Format item"
        );
        assert_eq!(
            app.format_style,
            FormatStyle::Project,
            "default is the project file"
        );
        app.toggle_format_menu();
        assert!(app.format_menu_open);
        app.set_format_style(FormatStyle::Google, cx);
        assert!(!app.format_menu_open, "a choice closes the menu");
        app.save_ui_state();
    });
    let ui = crate::workspace_state::load(&dir);
    assert_eq!(
        ui.format_style.as_deref(),
        Some("google"),
        "the style persists per workspace"
    );

    if crate::clang_format::binary().is_none() {
        eprintln!("clang-format not found; skipping the save half");
        return;
    }
    app.update_in(cx, |app, _w, cx| {
        app.editor_save(cx);
        let tidy = "int main() {\n  int alpha = 1;\n  return alpha;\n}\n";
        assert_eq!(app.editor.active_tab().unwrap().buffer.to_string(), tidy);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), tidy);
    });
}

// ── Embedded mode (docs/embedded-mode.md §3) ────────────────────────────────
// These tests use no tool chain: the drivers are made but never run. The test
// runtime is never driven, so a spawned driver job only queues.

/// Put an Arduino sketch `blink/blink.ino` in `dir` and return the folder and
/// the file.
fn test_sketch(dir: &std::path::Path) -> (PathBuf, PathBuf) {
    let sketch = dir.join("blink");
    std::fs::create_dir_all(&sketch).unwrap();
    let ino = sketch.join("blink.ino");
    std::fs::write(&ino, "void setup() {}\nvoid loop() {}\n").unwrap();
    (sketch, ino)
}

fn same_dir(a: &std::path::Path, b: &std::path::Path) -> bool {
    a.canonicalize().unwrap() == b.canonicalize().unwrap()
}

/// §3.1: a sketch folder is an Arduino project, a plain `.cpp` file is not,
/// and hardware mode never detects.
#[test]
fn embedded_detection_follows_the_active_file() {
    use jade_build::embedded::DriverId;

    let (dir, file) = test_workspace();
    let (sketch, ino) = test_sketch(&dir);
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);

    app.open_file(file.clone());
    assert_eq!(
        app.embedded_project, None,
        "a plain .cpp file is a host project"
    );
    assert!(app.embedded_driver.is_none());
    assert!(app.embedded_clangd_args().is_empty());

    app.open_file(ino.clone());
    let (id, root) = app
        .embedded_project
        .clone()
        .expect("the sketch is a project");
    assert_eq!(id, DriverId::Arduino);
    assert!(
        same_dir(&root, &sketch),
        "the root is the sketch folder: {root:?}"
    );
    assert_eq!(
        app.embedded_driver.as_ref().map(|d| d.id()),
        Some(DriverId::Arduino)
    );
    assert_eq!(
        app.embedded.as_ref().and_then(|s| s.driver.as_deref()),
        Some("arduino"),
        "detection writes the driver setting when the user set none"
    );
    // §3.10: clangd gets the build directory and the cross compiler glob.
    let args = app.embedded_clangd_args();
    assert_eq!(args.len(), 2);
    assert!(args[0].starts_with("--compile-commands-dir=") && args[0].ends_with(".jade-build"));
    assert!(args[1].starts_with("--query-driver="));

    // Back to the host file: the project goes away.
    app.open_file(file.clone());
    assert_eq!(app.embedded_project, None);

    // Hardware mode never detects.
    app.mode = crate::app::AppMode::Hardware;
    app.open_file(ino);
    assert_eq!(app.embedded_project, None);
}

/// §3.10: `.ino` goes to clangd as C++, and the editor highlights it as C++.
#[test]
fn ino_is_cpp_for_clangd_and_the_highlighter() {
    let ino = std::path::Path::new("/w/blink/blink.ino");
    assert!(crate::app::lsp_eligible(ino));
    assert_eq!(jade_lsp::language_id(ino), "cpp");
    assert_eq!(
        crate::highlight::grammar_for(ino),
        Some(crate::highlight::Grammar::Cpp)
    );
}

/// §3.10: a sketch with a board and no compile database starts the index
/// job at detection. Build waits for it. Its end restarts clangd when clangd
/// started without the database, and a board change during the job starts
/// the job again.
#[test]
fn embedded_index_job_runs_before_the_first_build() {
    use crate::app::embedded_mode::EmbeddedTask;
    use crate::app::AppEvent;
    use jade_build::EmbeddedSettings;

    let (dir, _file) = test_workspace();
    let (sketch, ino) = test_sketch(&dir);
    let settings = EmbeddedSettings {
        driver: Some("arduino".into()),
        board: "esp32:esp32:esp32da".into(),
        ..EmbeddedSettings::default()
    };
    let mut ui = crate::workspace_state::load(&dir);
    ui.embedded = Some(settings);
    crate::workspace_state::save(&dir, &ui);
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    assert!(app.embedded_indexing.is_none());

    app.open_file(ino);
    let root = app
        .embedded_project
        .clone()
        .expect("the sketch is a project")
        .1;
    let (r, b) = app
        .embedded_indexing
        .clone()
        .expect("a board and no database: the job starts");
    assert!(same_dir(&r, &sketch));
    assert_eq!(b, "esp32:esp32:esp32da");
    assert!(app
        .output
        .iter()
        .any(|l| l.contains("indexing the headers of esp32:esp32:esp32da")));

    // Build waits for the job.
    assert!(!app.start_embedded(EmbeddedTask::Build));
    assert!(app
        .output
        .iter()
        .any(|l| l.contains("Wait: the header index")));
    assert!(!app.building);

    // The job ends with the database on disk, and clangd had started
    // without it: clangd restarts.
    let db = root.join(".jade-build/compile_commands.json");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    std::fs::write(&db, "[]").unwrap();
    app.lsp_init_started = true;
    app.apply_app_event(AppEvent::EmbeddedIndexed {
        root: root.clone(),
        board: "esp32:esp32:esp32da".into(),
        ok: true,
    });
    assert!(app.embedded_indexing.is_none());
    assert!(app
        .output
        .iter()
        .any(|l| l.contains("clangd: restart with the target compile database")));
    assert!(
        app.start_embedded(EmbeddedTask::Build),
        "Build runs after the job"
    );
    app.embedded_busy = None;
    app.building = false;

    // A database on disk: no job at a repeat detection, but a new board
    // makes the database again.
    app.ensure_compile_database(false);
    assert!(app.embedded_indexing.is_none());
    app.ensure_compile_database(true);
    assert!(app.embedded_indexing.is_some());
    // The board changes while the job runs: the end of the job starts it again.
    app.embedded.as_mut().unwrap().board = "arduino:avr:uno".into();
    app.apply_app_event(AppEvent::EmbeddedIndexed {
        root: root.clone(),
        board: "esp32:esp32:esp32da".into(),
        ok: false,
    });
    assert_eq!(
        app.embedded_indexing.as_ref().map(|(_, b)| b.as_str()),
        Some("arduino:avr:uno")
    );
    // A result for another project changes nothing.
    app.apply_app_event(AppEvent::EmbeddedIndexed {
        root: PathBuf::from("/elsewhere"),
        board: "x".into(),
        ok: true,
    });
    assert!(app.embedded_indexing.is_some());
}

/// §3.7 step 4: the monitor opens in a terminal tab named `monitor <port>`,
/// the tab becomes active, and a new monitor replaces the old one. The
/// upload job's stop request removes it. The command is a plain shell line,
/// not a tool chain.
#[test]
fn monitor_opens_in_a_terminal_tab_named_for_the_port() {
    use crate::app::{AppEvent, BottomView};
    use jade_build::embedded::MonitorCommand;

    let (dir, _file) = test_workspace();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    let command = |word: &str| MonitorCommand {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), format!("echo {word}")],
        env: Vec::new(),
        cwd: dir.clone(),
    };
    let monitors = |app: &JadeApp| -> Vec<String> {
        app.terms
            .iter()
            .filter(|s| s.title.starts_with("monitor "))
            .map(|s| s.title.clone())
            .collect()
    };

    app.apply_app_event(AppEvent::EmbeddedMonitor {
        port: "/dev/cu.usbserial-110".into(),
        command: command("one"),
    });
    let id = app.monitor_term.expect("the monitor tab opened");
    let tab = app.active_term().expect("the monitor is the active tab");
    assert_eq!(tab.id, id);
    assert_eq!(tab.title, "monitor /dev/cu.usbserial-110");
    assert_eq!(app.bottom_view, BottomView::Terminal);
    assert!(app.output_visible);

    app.apply_app_event(AppEvent::EmbeddedMonitor {
        port: "/dev/cu.usbmodem1".into(),
        command: command("two"),
    });
    assert_eq!(
        monitors(&app),
        ["monitor /dev/cu.usbmodem1"],
        "one monitor at a time"
    );
    assert!(!app.term.contains(id), "the old monitor PTY is gone");

    let (ack, mut answer) = tokio::sync::oneshot::channel();
    app.apply_app_event(AppEvent::EmbeddedStopMonitor(ack));
    assert!(answer.try_recv().is_ok(), "the UI answers the stop request");
    assert!(app.monitor_term.is_none());
    assert!(monitors(&app).is_empty());
}

/// §3.5 to §3.7: Build and Run of an embedded project go to the driver job,
/// not to CMake. The index notice shows once. A failed build ends the Run
/// with no upload, and host Run never sees the target image.
#[test]
fn embedded_build_and_run_route_through_the_driver_job() {
    use crate::app::embedded_mode::{EmbeddedTask, INDEX_NOTICE};
    use crate::app::AppEvent;

    let (dir, _file) = test_workspace();
    let (sketch, ino) = test_sketch(&dir);
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    app.open_file(ino);
    let done = |success: bool| {
        AppEvent::BuildDone(jade_build::BuildResult {
            success,
            executable: success.then(|| sketch.join(".jade-build/blink.ino.elf")),
            errors: Vec::new(),
            duration: std::time::Duration::from_millis(5),
            project_root: Some(sketch.clone()),
        })
    };
    let notices = |app: &JadeApp| {
        app.output
            .iter()
            .filter(|l| l.contains(INDEX_NOTICE))
            .count()
    };
    assert_eq!(
        notices(&app),
        1,
        "no database and no board: the notice shows at detection"
    );
    assert!(
        app.embedded_indexing.is_none(),
        "no board: the index job does not start"
    );

    app.action_build();
    assert!(app.building);
    assert_eq!(app.embedded_busy, Some(EmbeddedTask::Build));
    assert_eq!(notices(&app), 1);
    app.apply_app_event(done(true));
    assert!(!app.building);
    assert_eq!(app.embedded_busy, None);
    assert!(app.embedded_last_build.as_ref().is_some_and(|b| b.success));
    assert!(
        app.last_build.is_none(),
        "host Run never launches a target image"
    );
    assert!(!app.can_run());

    app.action_build();
    assert_eq!(notices(&app), 1, "the notice shows once per session");
    app.apply_app_event(done(true));

    // Run builds first. A failed build stops it before the upload.
    app.action_run();
    assert!(app.running && app.building);
    assert_eq!(app.embedded_busy, Some(EmbeddedTask::Run));
    app.action_build();
    assert!(
        app.output.iter().any(|l| l.contains("[jade] Wait:")),
        "a second job does not start while one runs"
    );
    app.apply_app_event(done(false));
    assert!(!app.running && !app.building);
    assert_eq!(app.embedded_busy, None);
    assert!(app.output.iter().any(|l| l.contains("Jade did not upload")));

    // An upload result ends a Run or an Upload.
    assert!(app.start_embedded(EmbeddedTask::Upload));
    assert!(app.running && !app.building);
    app.apply_app_event(AppEvent::EmbeddedUpload(
        Err("No serial port found.".into()),
    ));
    assert!(!app.running);
    assert_eq!(app.embedded_busy, None);
    assert!(app
        .output
        .iter()
        .any(|l| l.contains("Upload stopped: No serial port found.")));

    // §3.12: no debug link in the first pass.
    app.action_debug();
    assert!(!app.debugging);
}

/// §3.8: an OUTPUT row that points into the tool chain does not open the
/// file. A row that points into the project does.
#[test]
fn output_rows_do_not_open_tool_chain_files() {
    let (dir, file) = test_workspace();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set"));
    let header =
        home.join("Library/Arduino15/packages/esp32/hardware/esp32/3.3.0/cores/esp32/Arduino.h");
    let tabs = app.editor.tabs.len();
    app.open_output_target(header, 12);
    assert_eq!(
        app.editor.tabs.len(),
        tabs,
        "the tool chain file does not open"
    );
    assert!(app
        .output
        .iter()
        .any(|l| l.contains("read-only tool chain file:") && l.contains("Arduino.h")));

    app.open_output_target(file.clone(), 2);
    let active = app.active_file.clone().expect("the project file opens");
    assert_eq!(active.file_name(), file.file_name());
}

/// §2.3 and §3.11: the BOARD setters save to the `ui` blob, and a new app on
/// the same folder loads them back. The section also renders with every
/// picker open, and its lazy load starts once.
#[gpui::test]
async fn board_settings_round_trip_through_the_ui_blob(cx: &mut TestAppContext) {
    use jade_build::embedded::{BoardEntry, BoardOption, PortEntry, ToolStatus};

    let (dir, _file) = test_workspace();
    let (_sketch, ino) = test_sketch(&dir);
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    let key = |k: &str| gpui::Keystroke {
        modifiers: Default::default(),
        key: k.into(),
        key_char: (k.chars().count() == 1).then(|| k.to_string()),
    };
    app.update_in(cx, |app, _w, cx| {
        app.open_file(ino.clone());
        assert!(app.embedded_project.is_some());
        // Stand-in results of the lazy load (the runtime never runs).
        app.embedded_tool = Some(ToolStatus::Found {
            version: "1.3.1".into(),
        });
        app.board_catalog = vec![
            BoardEntry {
                name: "ESP32 Wroom DA Module".into(),
                id: "esp32:esp32:esp32da".into(),
                core: Some("esp32:esp32".into()),
                installed: true,
            },
            BoardEntry {
                name: "Arduino Uno".into(),
                id: String::new(),
                core: Some("arduino:avr".into()),
                installed: false,
            },
        ];
        // Type "wroom" in the search box, then Enter takes the top match.
        app.begin_board_search();
        for k in ["w", "r", "o", "o", "m"] {
            assert!(app.board_key(&key(k), cx));
        }
        assert_eq!(app.board_search, "wroom");
        assert!(app.board_key(&key("enter"), cx));
        assert!(!app.board_search_editing);
        app.set_board_option("UploadSpeed", "115200", cx);
        app.set_port("/dev/cu.usbserial-110", cx);
        // Type a monitor rate in the baud field.
        app.begin_baud_edit();
        for _ in 0..6 {
            app.board_key(&key("backspace"), cx);
        }
        for k in ["9", "2", "1", "6", "0", "0", "x"] {
            app.board_key(&key(k), cx);
        }
        assert!(app.board_key(&key("enter"), cx));
        app.save_ui_state();
    });
    let emb = crate::workspace_state::load(&dir)
        .embedded
        .expect("the embedded settings persist");
    assert_eq!(emb.driver.as_deref(), Some("arduino"));
    assert_eq!(emb.board, "esp32:esp32:esp32da");
    assert_eq!(
        emb.board_options.get("UploadSpeed").map(String::as_str),
        Some("115200")
    );
    assert_eq!(emb.port, "/dev/cu.usbserial-110");
    assert_eq!(
        emb.monitor_baud, 921600,
        "letters do not enter the baud field"
    );

    // A new app on the folder loads the same settings.
    let (deps2, _rx2) = test_deps(dir.clone());
    let fresh = JadeApp::assemble(deps2);
    assert_eq!(fresh.embedded.as_ref(), Some(&emb));

    // Render the section with each picker open. The lazy load starts once.
    app.update_in(cx, |app, _w, cx| {
        app.runtime_visible = true;
        app.board_options = vec![BoardOption {
            key: "UploadSpeed".into(),
            label: "Upload Speed".into(),
            values: vec![
                ("921600".into(), "921600".into()),
                ("115200".into(), "115200".into()),
            ],
            selected: Some("921600".into()),
        }];
        app.board_ui.option_open = Some("UploadSpeed".into());
        app.ports = vec![PortEntry {
            path: "/dev/cu.usbserial-110".into(),
            description: "USB Serial".into(),
            vid: Some("0x1A86".into()),
            pid: Some("0x7523".into()),
            matched_board: None,
        }];
        app.board_ui.port_picker_open = true;
        app.begin_board_search();
        app.board_search = "esp".into();
        cx.notify();
    });
    cx.run_until_parked();
    app.update_in(cx, |app, _w, cx| {
        assert!(
            app.board_ui.loaded.is_some(),
            "the first render starts the load"
        );
        assert!(
            app.board_ui.ports_scanning,
            "the first render scans the ports"
        );
        // A new board drops the old option values.
        app.select_board("esp32:esp32:esp32s3", cx);
        assert!(app.embedded.as_ref().unwrap().board_options.is_empty());
        assert!(app.board_options.is_empty());
    });
}

/// The edit journal (`edit_journal.rs`) sees what the user does through the
/// real key path: typing, ⌘C, ⌘V, and ⌘S each leave their line in the
/// session file, and replaying the lines reproduces the saved text.
#[gpui::test]
async fn edit_journal_records_typing_copy_paste_and_save(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        assert!(app.journal.is_enabled(), "tests journal into the workspace");
        app.open_file(file.clone());
        let tab = app.editor.active_tab_mut().unwrap();
        let end = tab.buffer.len_bytes();
        tab.buffer.set_caret(end);
        cx.notify();
    });
    cx.run_until_parked();

    // Type a comment, then copy row 1 and paste it at the end.
    cx.simulate_input("// x");
    cx.simulate_keystrokes("enter");
    app.update_in(cx, |app, _w, cx| {
        select_bytes(app, 13..32); // "    int alpha = 1;\n"
        cx.notify();
    });
    cx.simulate_keystrokes("cmd-c");
    app.update_in(cx, |app, _w, cx| {
        let tab = app.editor.active_tab_mut().unwrap();
        let end = tab.buffer.len_bytes();
        tab.buffer.set_caret(end);
        cx.notify();
    });
    cx.simulate_keystrokes("cmd-v");
    cx.simulate_keystrokes("cmd-s");
    cx.run_until_parked();

    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(
        saved.ends_with("// x\n    int alpha = 1;\n"),
        "saved: {saved:?}"
    );
    app.update_in(cx, |app, _w, _cx| app.journal.flush());

    // One session file under the workspace's `.jade/journal/`.
    let journal_dir = dir.join(".jade").join("journal");
    let mut files: Vec<_> = std::fs::read_dir(&journal_dir).unwrap().flatten().collect();
    assert_eq!(files.len(), 1, "one session file in {journal_dir:?}");
    let text = std::fs::read_to_string(files.remove(0).path()).unwrap();
    let lines: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let kinds: Vec<&str> = lines.iter().map(|l| l["k"].as_str().unwrap()).collect();
    assert_eq!(kinds[..3], ["session", "file", "snap"], "{kinds:?}");
    assert_eq!(lines[1]["p"], file.to_string_lossy().as_ref());
    let actions: Vec<&str> = lines
        .iter()
        .filter(|l| l["k"] == "e" || l["k"] == "copy")
        .map(|l| {
            if l["k"] == "copy" {
                "copy"
            } else {
                l["a"].as_str().unwrap()
            }
        })
        .collect();
    assert_eq!(actions, ["type", "copy", "paste"], "{actions:?}");
    let copy = lines.iter().find(|l| l["k"] == "copy").unwrap();
    assert_eq!(copy["r"], serde_json::json!([13, 32]));

    // Replay: snapshot + ops reproduce the saved text, and the save line's
    // hash matches it.
    let mut replayed = lines[2]["text"].as_str().unwrap().to_string();
    for l in lines.iter().filter(|l| l["k"] == "e") {
        for op in l["ops"].as_array().unwrap() {
            let start = op[0].as_u64().unwrap() as usize;
            let old = op[1].as_str().unwrap();
            assert_eq!(&replayed[start..start + old.len()], old);
            replayed.replace_range(start..start + old.len(), op[2].as_str().unwrap());
        }
    }
    assert_eq!(replayed, saved);
    let save = lines.iter().find(|l| l["k"] == "save").unwrap();
    let hash = format!("{:016x}", crate::edit_journal::fnv1a64(saved.as_bytes()));
    assert_eq!(save["h"], hash);
}

// ── Project log (docs/project-log.md) ───────────────────────────────────────

fn log_draft(app: &JadeApp, reply: Option<&str>) -> crate::app::AppEvent {
    crate::app::AppEvent::Log(crate::app::project_log::LogEvent::Draft {
        job: app.log.field_job(),
        reply: reply.map(str::to_string),
    })
}

fn log_composed(app: &JadeApp, reply: Option<&str>) -> crate::app::AppEvent {
    crate::app::AppEvent::Log(crate::app::project_log::LogEvent::Composed {
        job: app.log.save_job().expect("an entry waits for the model"),
        reply: reply.map(str::to_string),
    })
}

fn log_type(app: &mut JadeApp, words: &str) {
    app.log
        .note
        .as_mut()
        .expect("the field is open")
        .replace(None, words);
}

const DRAFT: &str = r#"{"useful":true,"kind":"Solution","title":"KV cache reused stale offsets","body":"The offsets were not reset. Now each prompt resets them.","output":true}"#;

/// Nothing is recorded without a request: a failed build and a crash put no
/// page in the outbox. ⌘L asks the model for a draft, and Enter sends it.
#[test]
fn log_records_only_on_request_and_enter_sends_the_draft() {
    use crate::app::project_log::DraftState;
    use jade_log::{Kind, Section, Status};

    let (dir, _file) = test_workspace();
    let (deps, _rx) = test_deps(dir);
    let mut app = JadeApp::assemble(deps);
    assert!(app.log.enabled(), "the outbox opens in a fresh workspace");

    app.apply_app_event(crate::app::AppEvent::BuildDone(jade_build::BuildResult {
        success: false,
        executable: None,
        errors: vec![jade_build::BuildError {
            file: PathBuf::from("/w/main.cpp"),
            line: 3,
            column: 5,
            message: "expected ';'".to_string(),
            severity: jade_build::Severity::Error,
        }],
        duration: std::time::Duration::from_millis(5),
        project_root: None,
    }));
    app.apply_app_event(crate::app::AppEvent::RunDone(jade_build::RunResult {
        exit_code: -1,
        duration: std::time::Duration::from_millis(5),
        executed_lines: std::collections::HashMap::new(),
        sanitizer_output: None,
        interpose_active: false,
        signal: Some(11),
        instrumentation_summary: None,
    }));
    assert!(app.log.pending_pages().is_empty());

    // The output of that build and run is context: the model is asked.
    app.toggle_note();
    assert_eq!(app.log.draft, DraftState::Writing);
    assert!(app.log.context().unwrap().output.contains("expected ';'"));
    app.apply_app_event(log_draft(&app, Some(DRAFT)));
    assert!(matches!(app.log.draft, DraftState::Ready(_)));
    assert_eq!(
        app.log.note.as_ref().unwrap().kind(),
        Kind::Solution,
        "the draft sets the kind"
    );

    app.note_save();
    assert!(app.log.note.is_none());
    let pages = app.log.pending_pages();
    assert_eq!(pages.len(), 1);
    assert_eq!(pages[0].title, "KV cache reused stale offsets");
    assert_eq!(
        (pages[0].kind, pages[0].status),
        (Kind::Solution, Some(Status::Solved))
    );
    assert!(
        pages[0]
            .sections
            .contains(&Section::Heading("Output".into())),
        "the draft asked for the output"
    );
}

/// Words change the draft: the model writes the final entry from both. The
/// field closes at once. With no answer, the draft and the words go as they
/// are. A kind that the user selected stays.
#[test]
fn log_words_change_the_draft() {
    use jade_log::{Kind, Section};

    let (dir, _file) = test_workspace();
    let (deps, _rx) = test_deps(dir);
    let mut app = JadeApp::assemble(deps);
    app.status_line("loss: nan");

    app.toggle_note();
    app.apply_app_event(log_draft(&app, Some(DRAFT)));
    log_type(&mut app, "it was the warmup, not the cache");
    app.note_save();
    assert!(app.log.note.is_none(), "the field closes at once");
    assert!(
        app.log.pending_pages().is_empty(),
        "the entry waits for the model"
    );
    app.apply_app_event(log_composed(
        &app,
        Some(r#"{"useful":true,"kind":"Solution","title":"Warmup made the loss NaN","body":"b","output":false}"#),
    ));
    let pages = app.log.pending_pages();
    assert_eq!(pages.len(), 1);
    assert_eq!(pages[0].title, "Warmup made the loss NaN");

    // No answer: the draft and the words. Tab selected the kind.
    app.toggle_note();
    app.apply_app_event(log_draft(&app, Some(DRAFT)));
    log_type(&mut app, "still open on the GPU path");
    app.log.note.as_mut().unwrap().on_key("tab", false, false);
    assert_eq!(app.log.note.as_ref().unwrap().kind(), Kind::Milestone);
    app.note_save();
    app.apply_app_event(log_composed(&app, None));
    let pages = app.log.pending_pages();
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[1].title, "KV cache reused stale offsets");
    assert_eq!(pages[1].kind, Kind::Milestone);
    assert!(
        matches!(&pages[1].sections[0], Section::Text(t) if t.ends_with("still open on the GPU path"))
    );

    // A late draft for a closed field goes nowhere.
    app.apply_app_event(log_draft(&app, Some(DRAFT)));
    assert_eq!(app.log.pending_pages().len(), 2);
}

/// With nothing useful in the context, the words are the note. With the
/// model off, they go to the log as they are, at once.
#[test]
fn log_words_alone_are_the_note() {
    use crate::app::project_log::DraftState;
    use jade_log::Kind;

    let (dir, file) = test_workspace();
    let (deps, _rx) = test_deps(dir);
    let mut app = JadeApp::assemble(deps);
    app.open_file(file);
    app.output.clear();

    // No diff, no output, no session: the model is not asked.
    app.toggle_note();
    assert_eq!(app.log.draft, DraftState::Nothing);
    app.note_save();
    assert!(
        app.log.note.is_some(),
        "Enter with nothing to send does nothing"
    );
    log_type(&mut app, "um first token out\nwith the KV cache");
    app.note_save();
    app.apply_app_event(log_composed(
        &app,
        Some(r#"{"useful":true,"kind":"Milestone","title":"First token out","body":"With the KV cache.","output":false}"#),
    ));
    let pages = app.log.pending_pages();
    assert_eq!(pages.len(), 1);
    assert_eq!(
        (pages[0].kind, pages[0].title.as_str()),
        (Kind::Milestone, "First token out")
    );
    assert_eq!(pages[0].files, vec!["main.cpp".to_string()]);

    // The model answers that it sees nothing: the same state.
    app.status_line("ok");
    app.toggle_note();
    assert_eq!(app.log.draft, DraftState::Writing);
    app.apply_app_event(log_draft(
        &app,
        Some(r#"{"useful":false,"title":"","body":""}"#),
    ));
    assert_eq!(app.log.draft, DraftState::Nothing);
    app.close_note();

    app.log.prefs.use_model = false;
    app.toggle_note();
    assert_eq!(app.log.draft, DraftState::Off);
    log_type(&mut app, "check the sampler\nit repeats tokens");
    app.note_save();
    let pages = app.log.pending_pages();
    assert_eq!(pages.len(), 2);
    assert_eq!(
        (pages[1].kind, pages[1].title.as_str()),
        (Kind::Note, "check the sampler")
    );
}

/// Enter before the draft is there sends the draft when it comes. If no
/// draft comes, the field stays open for the words.
#[test]
fn log_enter_before_the_draft_sends_it_when_ready() {
    use crate::app::project_log::DraftState;

    let (dir, _file) = test_workspace();
    let (deps, _rx) = test_deps(dir);
    let mut app = JadeApp::assemble(deps);
    app.status_line("loss: 0.31");

    app.toggle_note();
    app.note_save();
    assert!(app.log.send_when_ready && app.log.note.is_some());
    assert!(app.log.pending_pages().is_empty());
    app.apply_app_event(log_draft(&app, Some(DRAFT)));
    assert!(app.log.note.is_none());
    assert_eq!(app.log.pending_pages().len(), 1);

    app.toggle_note();
    app.note_save();
    app.apply_app_event(log_draft(&app, None));
    assert_eq!(app.log.draft, DraftState::Failed);
    assert!(app.log.note.is_some() && !app.log.send_when_ready);
    assert_eq!(app.log.pending_pages().len(), 1);
}

/// The draft reads the code change since the last entry and the Claude
/// Code turns since the last entry. An entry uses both up.
#[test]
fn log_context_is_the_diff_and_the_session_since_the_last_entry() {
    let (dir, file) = test_workspace();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "main.cpp"]);
    git(&["commit", "-q", "-m", "start"]);
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    let sessions = dir.join("claude-sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    app.log.set_transcript_dir(sessions.clone());

    std::fs::write(&file, "int main() {\n    return 7;\n}\n").unwrap();
    std::fs::write(
        sessions.join("s1.jsonl"),
        concat!(
            r#"{"type":"user","timestamp":"1970-01-01T00:16:45Z","message":{"role":"user","content":"why is the loss NaN?"}}"#,
            "\n",
            r#"{"type":"assistant","timestamp":"1970-01-01T00:16:50Z","message":{"content":[{"type":"text","text":"The learning rate is not scaled."}]}}"#,
            "\n",
        ),
    )
    .unwrap();

    // The first entry: the work that is not committed, and the one turn.
    app.toggle_note();
    let ctx = app
        .log
        .context()
        .expect("git runs in place under test")
        .clone();
    assert_eq!(
        ctx.diff.as_ref().map(|d| d.files.clone()),
        Some(vec!["main.cpp".to_string()])
    );
    assert_eq!(ctx.turns.len(), 1);
    assert_eq!(ctx.turns[0].reply, "The learning rate is not scaled.");
    app.apply_app_event(log_draft(&app, Some(DRAFT)));
    app.note_save();
    let pages = app.log.pending_pages();
    assert_eq!(pages[0].files, vec!["main.cpp".to_string()]);
    assert_eq!(pages[0].commit, ctx.checkpoint);
    assert!(pages[0]
        .sections
        .iter()
        .any(|s| matches!(s, jade_log::Section::Code { lang, .. } if lang == "diff")));

    // The next field starts from that checkpoint: nothing changed since.
    app.output.clear();
    app.toggle_note();
    let ctx = app.log.context().unwrap();
    assert!(ctx.diff.is_none() && ctx.turns.is_empty());
}

/// ⌘L from the editor opens the entry field. Text arrives through the system
/// input path (what Dictation uses), not through key events. The draft shows
/// in the field. Esc sends nothing; neither path leaves text in the editor.
#[gpui::test]
async fn log_entry_field_takes_dictated_text(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone()); // focuses the editor
        app.status_line("loss: nan");
        cx.notify();
    });
    cx.run_until_parked();
    let source = std::fs::read_to_string(&file).unwrap();

    cx.simulate_keystrokes("cmd-l");
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("note-popup").is_some(),
        "the field is on screen"
    );
    assert!(cx.debug_bounds("note-draft").is_none(), "no draft yet");
    app.update_in(cx, |app, _window, cx| {
        let draft = log_draft(app, Some(DRAFT));
        app.apply_app_event(draft);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("note-draft").is_some(),
        "the draft is on screen"
    );

    cx.simulate_input("it was the warmup");
    cx.simulate_keystrokes("shift-enter");
    cx.simulate_input("not the cache");
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        let note = app.log.note.as_ref().expect("the field is open");
        assert_eq!(note.text, "it was the warmup\nnot the cache");
        assert_eq!(
            note.kind(),
            jade_log::Kind::Milestone,
            "Tab moves from the kind of the draft"
        );
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.buffer.to_string(), source, "the editor got none of it");
    });

    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    app.update_in(cx, |app, _window, _cx| {
        assert!(app.log.note.is_none());
        let composed = log_composed(app, None);
        app.apply_app_event(composed);
        let pages = app.log.pending_pages();
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].kind, jade_log::Kind::Milestone);
    });

    // Esc drops the entry, and the keyboard is back in the editor.
    cx.simulate_keystrokes("cmd-l");
    cx.run_until_parked();
    cx.simulate_input("never mind");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert!(app.log.note.is_none());
        assert_eq!(app.log.pending_pages().len(), 1);
    });
    cx.simulate_input("z");
    app.read_with(cx, |app, _| {
        let tab = app.editor.active_tab().unwrap();
        assert!(
            tab.buffer.to_string().contains('z'),
            "typing reaches the editor again"
        );
    });
}

/// Each way to close the entry field asks for the stop of Dictation. macOS
/// does not stop it: without the stop, the session continues in the editor
/// and the next start is refused.
#[test]
fn log_field_close_asks_for_the_stop_of_dictation() {
    let (dir, _file) = test_workspace();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    app.status_line("loss: 0.31");

    app.toggle_note();
    assert!(!app.log.dictation_stop, "an open field keeps Dictation");

    // ⌘L again. Esc and a click out of the field use the same path.
    app.toggle_note();
    assert!(app.log.note.is_none());
    assert!(std::mem::take(&mut app.log.dictation_stop));

    // Enter sends the draft.
    app.toggle_note();
    app.apply_app_event(log_draft(&app, Some(DRAFT)));
    app.note_save();
    assert!(app.log.note.is_none());
    assert!(std::mem::take(&mut app.log.dictation_stop));

    // Enter sends the words.
    app.toggle_note();
    log_type(&mut app, "check the sampler");
    app.note_save();
    assert!(app.log.note.is_none());
    assert!(std::mem::take(&mut app.log.dictation_stop));

    // Another workspace: the field goes away without `close_note`.
    app.toggle_note();
    app.log.open(&dir, true);
    assert!(app.log.note.is_none());
    assert!(app.log.dictation_stop);
    // A test has no system text input: `render` gets no stop to make.
    assert!(!app.log.take_dictation_stop());
    assert!(!app.log.dictation_stop, "the request is used one time");

    // No field was open: there is nothing to stop.
    app.log.open(&dir, true);
    assert!(!app.log.dictation_stop);
}

/// `<workspace>/.jade/log.json` overrides the global prefs for that
/// workspace only: its own Notion page, or no log at all.
#[test]
fn log_prefs_follow_the_workspace() {
    let (dir, _file) = test_workspace();
    std::fs::create_dir_all(dir.join(".jade")).unwrap();
    let file = crate::log_prefs::LogPrefs::workspace_path(&dir);
    std::fs::write(&file, r#"{"notionUrl": "page-of-this-project"}"#).unwrap();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);
    assert!(app.log.enabled());
    assert_eq!(app.log.prefs.notion_url, "page-of-this-project");

    // Another workspace without a file is back on the global prefs.
    let other = dir.join("other");
    std::fs::create_dir_all(&other).unwrap();
    app.log.open(&other, true);
    assert_eq!(app.log.prefs.notion_url, "");

    // A workspace can turn the log off for itself.
    std::fs::write(&file, r#"{"enabled": false}"#).unwrap();
    app.log.open(&dir, true);
    assert!(!app.log.enabled());
    app.toggle_note();
    assert!(app.log.note.is_none(), "no entry field without a log");
}

/// A Python file runs with no build, and Debug does not apply. A traceback
/// marks the error line in the active file.
#[test]
fn python_file_runs_without_a_build_and_its_traceback_marks_the_line() {
    let (dir, cpp) = test_workspace();
    let py = dir.join("train.py");
    std::fs::write(&py, "x = 1\nraise ValueError('bad')\n").unwrap();
    if jade_build::python::interpreter(&dir).is_none() {
        return; // no Python on this machine
    }
    let (deps, _rx) = test_deps(dir);
    let mut app = JadeApp::assemble(deps);

    app.open_file(cpp);
    assert!(app.python_file().is_none());
    app.open_file(py.clone());
    assert_eq!(app.python_file(), Some(py.clone()));

    app.action_debug_direct();
    assert!(!app.debugging && !app.building);

    assert!(app.last_build.is_none());
    app.action_run();
    assert!(app.running && app.python_run, "Run starts with no build");

    let traceback = format!(
        "Traceback (most recent call last):\n  File \"{}\", line 2, in <module>\n    raise ValueError('bad')\nValueError: bad\n",
        py.display()
    );
    app.apply_app_event(crate::app::AppEvent::RunDone(jade_build::RunResult {
        exit_code: 1,
        duration: std::time::Duration::from_millis(5),
        executed_lines: std::collections::HashMap::new(),
        sanitizer_output: Some(traceback),
        interpose_active: false,
        signal: None,
        instrumentation_summary: None,
    }));
    assert!(!app.running);
    assert_eq!(app.error_line, Some(2));
    assert!(
        app.log.pending_pages().is_empty(),
        "a failed run is not logged"
    );
}

/// Run for a Go file is build, then run, and Debug does not apply. A panic
/// trace marks the error line in the active file.
#[test]
fn go_file_builds_then_runs_and_its_panic_marks_the_line() {
    let (dir, cpp) = test_workspace();
    let go = dir.join("main.go");
    std::fs::write(&go, "package main\n\nfunc main() {\n\tpanic(\"bad\")\n}\n").unwrap();
    let (deps, _rx) = test_deps(dir.clone());
    let mut app = JadeApp::assemble(deps);

    app.open_file(cpp);
    assert!(app.go_file().is_none());
    app.open_file(go.clone());
    assert_eq!(app.go_file(), Some(go.clone()));
    assert!(app.python_file().is_none());

    app.action_debug_direct();
    assert!(!app.debugging && !app.building);

    // Run starts the build. The program starts when the build is done.
    app.action_run();
    assert!(app.building && !app.running, "Run builds first");
    let done =
        |id: u64, executable: Option<std::path::PathBuf>| crate::app::AppEvent::GoBuildDone {
            id,
            res: jade_build::BuildResult {
                success: true,
                executable,
                errors: Vec::new(),
                duration: std::time::Duration::from_millis(5),
                project_root: Some(dir.clone()),
            },
        };
    app.apply_app_event(done(app.go_build_id, Some(dir.join("main"))));
    assert!(!app.building);
    assert!(
        app.running && app.go_run,
        "the program starts after the build"
    );
    // The Go program is not the build that Run on a C++ file starts.
    assert!(app.last_build.is_none() && app.go_last_build.is_some());

    let run_done = |exit_code: i32, stderr: Option<String>| {
        crate::app::AppEvent::RunDone(jade_build::RunResult {
            exit_code,
            duration: std::time::Duration::from_millis(5),
            executed_lines: std::collections::HashMap::new(),
            sanitizer_output: stderr,
            interpose_active: false,
            signal: None,
            instrumentation_summary: None,
        })
    };
    let trace = format!(
        "panic: bad\n\ngoroutine 1 [running]:\npanic({{0x1, 0x2}})\n\t/opt/go/src/runtime/panic.go:770 +0x124\nmain.main()\n\t{}:4 +0x2c\nexit status 2\n",
        go.display()
    );
    app.apply_app_event(run_done(2, Some(trace)));
    assert!(!app.running);
    assert_eq!(app.error_line, Some(4));

    // Build by itself does not start the program. Neither does a Run whose
    // build has no executable (a package that is not `main`).
    app.action_build();
    app.apply_app_event(done(app.go_build_id, Some(dir.join("main"))));
    assert!(!app.running);
    app.action_run();
    app.apply_app_event(done(app.go_build_id, None));
    assert!(!app.running && !app.building);

    // Stop cancels the Run that waits for a build: the result of that build
    // has no effect, also after the next Run starts.
    app.action_run();
    let stopped = app.go_build_id;
    app.action_stop();
    app.action_run();
    app.apply_app_event(done(stopped, Some(dir.join("main"))));
    assert!(
        app.building && !app.running,
        "the build that Stop cancelled is ignored"
    );
    app.apply_app_event(done(app.go_build_id, Some(dir.join("main"))));
    assert!(app.running);
    app.apply_app_event(run_done(0, None));

    // A failed test has no panic. Its first failure line marks the test file.
    let test = dir.join("main_test.go");
    std::fs::write(&test, "package main\n").unwrap();
    app.open_file(test);
    app.action_run();
    app.apply_app_event(done(app.go_build_id, Some(dir.join("main.test"))));
    assert!(app.running);
    for line in [
        "--- FAIL: TestMain (0.00s)\n",
        "    main_test.go:7: bad\n",
        "    main_test.go:9: worse\n",
    ] {
        app.apply_app_event(crate::app::AppEvent::Run(jade_build::RunEvent::Output(
            line.to_string(),
        )));
    }
    app.apply_app_event(run_done(1, None));
    assert_eq!(app.error_line, Some(7));
}
/// The settings menu belongs to the open directory: a pasted URL and a
/// switch land in `<workspace>/.jade/log.json`. The token never does.
#[gpui::test]
async fn log_settings_are_saved_to_the_project_directory(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        app.toggle_log_settings();
        cx.notify();
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("log-settings").is_some(),
        "the menu is on screen"
    );
    let source = std::fs::read_to_string(&file).unwrap();

    // The URL field has the keys at once, because it is empty. Paste, Enter.
    let url = "https://app.notion.com/p/41a9b331a6a680f68d3effc37eec134c?v=41a9b331a6a680538bab000cefe7b764";
    cx.write_to_clipboard(gpui::ClipboardItem::new_string(format!("{url}\n")));
    cx.simulate_keystrokes("cmd-v enter");
    cx.run_until_parked();
    let saved = || {
        let text =
            std::fs::read_to_string(crate::log_prefs::LogPrefs::workspace_path(&dir)).unwrap();
        serde_json::from_str::<serde_json::Value>(&text).unwrap()
    };
    assert_eq!(saved()["notionUrl"], url);
    app.read_with(cx, |app, _| assert_eq!(app.log.prefs.notion_url, url));

    // A token: typed into its field, kept in memory, not written to disk.
    let field = cx.debug_bounds("log-set-token").expect("the token field");
    cx.simulate_click(field.center(), Modifiers::default());
    cx.simulate_keystrokes("n t n _ 1 enter");
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert!(app.log.has_token());
        assert_eq!(
            app.log.settings.as_ref().unwrap().token,
            "",
            "the field is cleared"
        );
    });
    assert!(!saved().to_string().contains("ntn_1"));

    // A switch turns the log off for this directory, and on again.
    let row = cx.debug_bounds("log-set-enabled").expect("the switch");
    cx.simulate_click(row.center(), Modifiers::default());
    cx.run_until_parked();
    assert_eq!(saved()["enabled"], false);
    app.read_with(cx, |app, _| assert!(!app.log.enabled()));
    cx.simulate_click(row.center(), Modifiers::default());
    cx.run_until_parked();
    app.read_with(cx, |app, _| assert!(app.log.enabled()));

    // Esc closes the menu, and none of this reached the editor.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("log-settings").is_none());
    app.read_with(cx, |app, _| {
        assert_eq!(app.editor.active_tab().unwrap().buffer.to_string(), source);
    });
}

/// ⌘V with a picture on the clipboard saves the file in the project, puts
/// the embed comment above the caret line, and the editor shows the picture
/// in rows below the comment. The chevron on the comment row closes it.
#[gpui::test]
async fn a_pasted_picture_becomes_an_inline_embed(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    app.update_in(cx, |app, _window, cx| {
        app.open_file(file.clone());
        cx.notify();
    });
    cx.run_until_parked();
    let lines = app.read_with(cx, |app, _| app.editor.active_tab().unwrap().line_count());

    let mut png = Vec::new();
    image::RgbaImage::new(120, 60)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let picture = gpui::Image::from_bytes(gpui::ImageFormat::Png, png.clone());
    let cell = cx.debug_bounds("code-cell-0").expect("the first code row");
    cx.simulate_click(cell.center(), Modifiers::default());
    cx.write_to_clipboard(gpui::ClipboardItem::new_image(&picture));
    cx.simulate_keystrokes("cmd-v");
    cx.run_until_parked();

    let name = file
        .file_name()
        .unwrap()
        .to_string_lossy()
        .replace('.', "-");
    let saved = dir.join(format!("docs/img/{name}-1.png"));
    assert_eq!(std::fs::read(&saved).unwrap(), png);
    app.read_with(cx, |app, _| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.line(0), format!("// ![](docs/img/{name}-1.png)"));
        // 60 px + padding → 4 rows of 20 px.
        assert_eq!(tab.embeds[&0].rows, 4);
        assert_eq!(tab.display_rows().len(), lines + 1 + 4);
    });

    let toggle = cx
        .debug_bounds("embed-toggle-0")
        .expect("the embed chevron");
    cx.simulate_click(toggle.center(), Modifiers::default());
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.display_rows().len(), lines + 1);
        // The closed state is a part of the saved project state.
        app.save_ui_state();
    });
    let ui = crate::workspace_state::load(&dir);
    assert_eq!(
        ui.closed_embeds.get(&file.display().to_string()),
        Some(&vec![format!("docs/img/{name}-1.png")])
    );
}

// ── Version history (⌘⇧H, `panels/history_view.rs`) ─────────────────────────

const HISTORY_V2: &str =
    "int main() {\n    int alpha = 1;\n    int gamma = 2;\n    return alpha + gamma;\n}\n";
const HISTORY_V3: &str = "int main() {\n    int alpha = 1;\n    int gamma = 2;\n    int delta = 3;\n    return alpha + gamma;\n}\n";

/// Run `git` in `dir` with the commit time `time` (unix seconds).
fn history_git(dir: &std::path::Path, time: i64, args: &[&str]) {
    let date = format!("{time} +0000");
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(ok, "git {args:?}");
}

/// The throwaway workspace in a git repo. `main.cpp` has three versions:
/// "start" three days ago (the text of `test_workspace`), then "rename
/// beta" (`beta` becomes `gamma` on two rows), then "add delta" (one new
/// row). Newest first, they are versions 0, 1, and 2.
fn history_workspace() -> (PathBuf, PathBuf) {
    let (dir, file) = test_workspace();
    let now = jade_log::time::now_epoch();
    history_git(&dir, now, &["init", "-q"]);
    history_git(&dir, now, &["add", "main.cpp"]);
    history_git(&dir, now - 3 * 86_400, &["commit", "-q", "-m", "start"]);
    std::fs::write(&file, HISTORY_V2).unwrap();
    history_git(
        &dir,
        now - 120,
        &["commit", "-q", "-a", "-m", "rename beta"],
    );
    std::fs::write(&file, HISTORY_V3).unwrap();
    history_git(&dir, now - 60, &["commit", "-q", "-a", "-m", "add delta"]);
    (dir, file)
}

/// Open `file` in a window and open its history with ⌘⇧H.
fn history_window<'a>(
    cx: &'a mut TestAppContext,
    dir: &std::path::Path,
    file: &std::path::Path,
) -> (gpui::Entity<JadeApp>, &'a mut gpui::VisualTestContext) {
    let (deps, app_rx) = test_deps(dir.to_path_buf());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    let file = file.to_path_buf();
    app.update_in(cx, |app, _w, cx| {
        app.open_file(file);
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("cmd-shift-h");
    cx.run_until_parked();
    (app, cx)
}

fn buffer_text(app: &gpui::Entity<JadeApp>, cx: &mut gpui::VisualTestContext) -> String {
    app.read_with(cx, |app, _| {
        app.editor.active_tab().unwrap().buffer.to_string()
    })
}

/// ⌘⇧H puts the history in place of the editor. With no work that is not
/// committed, it opens on what the last version changed. The arrow keys
/// step through the versions, a click on the rail picks one, and the lens
/// compares a version with the editor text. A typed key does not get to the
/// buffer. Escape gives the editor back.
#[gpui::test]
async fn history_opens_and_steps_through_the_versions(cx: &mut TestAppContext) {
    use crate::git_history::LineKind;
    use crate::panels::history_view::{Compare, Entry, Pick};
    let (dir, file) = history_workspace();
    let (app, cx) = history_window(cx, &dir, &file);

    app.update_in(cx, |app, window, _cx| {
        assert!(app.history_active());
        let h = &app.history;
        let subjects: Vec<&str> = h.versions().iter().map(|v| v.subject.as_str()).collect();
        assert_eq!(subjects, vec!["add delta", "rename beta", "start"]);
        assert_eq!(
            h.pick,
            Pick::Version(0),
            "a clean file opens on the last version"
        );
        let view = h.view.as_ref().expect("the diff is ready");
        assert_eq!((view.added, view.removed, view.live), (1, 0, false));
        assert_eq!(h.working, (0, 0));
        // The line counts of the timeline come from git.
        let counts: Vec<_> = h.versions().iter().map(|v| h.stats[&v.sha]).collect();
        assert_eq!(counts, vec![(1, 0), (2, 2), (5, 0)]);
        // The rail: the editor text, then the versions under at least two days.
        assert_eq!(h.entries[0], Entry::Working);
        assert!(
            h.entries
                .iter()
                .filter(|e| matches!(e, Entry::Day(_)))
                .count()
                >= 2
        );
        assert_eq!(
            h.entries
                .iter()
                .filter(|e| matches!(e, Entry::Version(_)))
                .count(),
            3
        );
        let focused = app
            .editor_focus
            .as_ref()
            .is_some_and(|f| f.is_focused(window));
        assert!(focused, "the view has the keyboard");
    });
    for id in [
        "history-strip",
        "history-entry-now",
        "history-entry-0",
        "history-entry-2",
        "history-map",
    ] {
        assert!(cx.debug_bounds(id).is_some(), "{id} is painted");
    }
    assert!(
        cx.debug_bounds("code-cell-0").is_none(),
        "the editor is not on screen"
    );

    // Left is one version older: "rename beta" changed two rows, and the
    // changed word of each row has a mark.
    cx.simulate_keystrokes("left");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.history.pick, Pick::Version(1));
        let view = app.history.view.as_ref().unwrap();
        assert_eq!((view.added, view.removed), (2, 2));
        let marked: Vec<(LineKind, &str)> = view
            .lines
            .iter()
            .filter(|l| !l.spans.is_empty())
            .map(|l| (l.kind, &l.text[l.spans[0].clone()]))
            .collect();
        assert_eq!(
            marked,
            vec![
                (LineKind::Removed, "beta"),
                (LineKind::Removed, "beta"),
                (LineKind::Added, "gamma"),
                (LineKind::Added, "gamma"),
            ]
        );
    });

    // The first version has nothing before it: no marks, and a note.
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    app.update_in(cx, |app, _w, _cx| {
        assert_eq!(app.history.pick, Pick::Version(2));
        let view = app.history.view.as_ref().unwrap();
        assert!(view.hunks.is_empty() && view.note.is_some());
        assert_eq!(view.lines.len(), 5);
    });
    // The timeline ends there.
    cx.simulate_keystrokes("left");
    cx.run_until_parked();
    app.read_with(cx, |app, _| assert_eq!(app.history.pick, Pick::Version(2)));

    // Right and up go to newer versions, and end at the editor text.
    cx.simulate_keystrokes("right up right right");
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert_eq!(app.history.pick, Pick::Working);
        let view = app.history.view.as_ref().unwrap();
        assert!(view.live && view.hunks.is_empty());
    });

    // A typed key does not change the text.
    cx.simulate_keystrokes("x enter backspace");
    cx.run_until_parked();
    assert_eq!(buffer_text(&app, cx), HISTORY_V3);
    assert!(app.read_with(cx, |app, _| app.history_active()));

    // A click on the rail picks a version.
    let row = cx
        .debug_bounds("history-entry-1")
        .expect("the row of version 1");
    cx.simulate_click(row.center(), Modifiers::default());
    cx.run_until_parked();
    app.read_with(cx, |app, _| assert_eq!(app.history.pick, Pick::Version(1)));

    // "Since this version" compares it with the editor text: one row came
    // after it. That diff is live.
    let lens = cx.debug_bounds("history-lens-since").expect("the lens");
    cx.simulate_click(lens.center(), Modifiers::default());
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert_eq!(app.history.compare, Compare::Current);
        let view = app.history.view.as_ref().unwrap();
        assert_eq!((view.added, view.removed, view.live), (1, 0, true));
    });

    // Escape closes the view, and the editor has the keyboard again.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    app.update_in(cx, |app, window, _cx| {
        assert!(!app.history_active());
        assert!(app
            .editor_focus
            .as_ref()
            .is_some_and(|f| f.is_focused(window)));
    });
    assert!(cx.debug_bounds("history-strip").is_none());
    assert!(
        cx.debug_bounds("code-cell-0").is_some(),
        "the editor is back"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// "Restore this version" puts the old text in the buffer as one edit. The
/// file on disk stays, and undo takes the restore back.
#[gpui::test]
async fn history_restore_puts_the_old_text_in_the_buffer(cx: &mut TestAppContext) {
    use crate::panels::history_view::Pick;
    let (dir, file) = history_workspace();
    let first = std::fs::read_to_string(&file)
        .unwrap()
        .replace("gamma", "beta")
        .replace("    int delta = 3;\n", "");
    let (app, cx) = history_window(cx, &dir, &file);

    cx.simulate_keystrokes("left left");
    cx.run_until_parked();
    app.read_with(cx, |app, _| assert_eq!(app.history.pick, Pick::Version(2)));
    let restore = cx
        .debug_bounds("history-restore")
        .expect("the Restore button");
    cx.simulate_click(restore.center(), Modifiers::default());
    cx.run_until_parked();

    assert_eq!(buffer_text(&app, cx), first);
    app.read_with(cx, |app, _| {
        assert!(!app.history_active(), "the restore closes the view");
        assert!(app.editor.active_tab().unwrap().buffer.is_dirty());
    });
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        HISTORY_V3,
        "the disk waits for a save"
    );

    cx.simulate_keystrokes("cmd-z");
    cx.run_until_parked();
    assert_eq!(buffer_text(&app, cx), HISTORY_V3);
    let _ = std::fs::remove_dir_all(&dir);
}

/// With work that is not committed, the view opens on it. Each change has a
/// button that puts its old lines back, and undo works while the view is
/// open. A press on the timeline picks a version, and a drag scrubs.
#[gpui::test]
async fn history_puts_one_change_back_and_scrubs(cx: &mut TestAppContext) {
    use crate::panels::history_view::{strip_layout, Pick};
    let (dir, file) = history_workspace();
    // Two changes that are not committed: row 1, and the return row.
    let work = HISTORY_V3
        .replace("alpha = 1", "alpha = 10")
        .replace("alpha + gamma;", "alpha + gamma + delta;");
    std::fs::write(&file, &work).unwrap();
    let (app, cx) = history_window(cx, &dir, &file);

    app.read_with(cx, |app, _| {
        let h = &app.history;
        assert_eq!(
            h.pick,
            Pick::Working,
            "work that is not committed comes first"
        );
        let view = h.view.as_ref().unwrap();
        assert!(view.live);
        assert_eq!((view.hunks.len(), view.added, view.removed), (2, 2, 2));
        assert_eq!(h.working, (2, 2));
    });

    // Put the second change back: the return row is the old row again.
    let button = cx
        .debug_bounds("history-put-back-1")
        .expect("the button of change 1");
    cx.simulate_click(button.center(), Modifiers::default());
    cx.run_until_parked();
    let one_left = HISTORY_V3.replace("alpha = 1", "alpha = 10");
    assert_eq!(buffer_text(&app, cx), one_left);
    app.read_with(cx, |app, _| {
        let view = app.history.view.as_ref().unwrap();
        assert_eq!((view.hunks.len(), view.added, view.removed), (1, 1, 1));
        assert_eq!(app.history.working, (1, 1));
    });
    assert!(cx.debug_bounds("history-put-back-1").is_none());

    // Undo in the view: the change comes back, and the diff follows.
    cx.simulate_keystrokes("cmd-z");
    cx.run_until_parked();
    assert_eq!(buffer_text(&app, cx), work);
    app.read_with(cx, |app, _| {
        assert!(app.history_active());
        assert_eq!(app.history.view.as_ref().unwrap().hunks.len(), 2);
    });

    // Put the two changes back: the text is the last version again.
    for _ in 0..2 {
        let button = cx
            .debug_bounds("history-put-back-0")
            .expect("the button of change 0");
        cx.simulate_click(button.center(), Modifiers::default());
        cx.run_until_parked();
    }
    assert_eq!(buffer_text(&app, cx), HISTORY_V3);
    app.read_with(cx, |app, _| {
        assert!(app.history.view.as_ref().unwrap().hunks.is_empty());
        assert_eq!(app.history.working, (0, 0));
    });

    // The timeline has four slots: three versions, then the editor text.
    let strip = cx.debug_bounds("history-strip").expect("the timeline");
    let slot_x = |slot: usize| {
        let w = f32::from(strip.size.width) - 24.0;
        let (x0, slot_w) = strip_layout(w, 4);
        strip.origin.x + px(12.0 + x0 + (slot as f32 + 0.5) * slot_w)
    };
    let y = strip.origin.y + px(20.);
    cx.simulate_click(point(slot_x(0), y), Modifiers::default());
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert_eq!(
            app.history.pick,
            Pick::Version(2),
            "slot 0 is the oldest version"
        );
        assert!(!app.history.scrub, "the release ends the drag");
    });

    // A drag goes through the versions, also below the timeline.
    cx.simulate_mouse_down(
        point(slot_x(0), y),
        gpui::MouseButton::Left,
        Modifiers::default(),
    );
    cx.simulate_mouse_move(
        point(slot_x(1), y),
        gpui::MouseButton::Left,
        Modifiers::default(),
    );
    cx.run_until_parked();
    app.read_with(cx, |app, _| assert_eq!(app.history.pick, Pick::Version(1)));
    cx.simulate_mouse_move(
        point(slot_x(2), y + px(200.)),
        gpui::MouseButton::Left,
        Modifiers::default(),
    );
    cx.run_until_parked();
    app.read_with(cx, |app, _| assert_eq!(app.history.pick, Pick::Version(0)));
    cx.simulate_mouse_up(
        point(slot_x(2), y + px(200.)),
        gpui::MouseButton::Left,
        Modifiers::default(),
    );
    cx.run_until_parked();
    app.read_with(cx, |app, _| assert!(!app.history.scrub));
    let _ = std::fs::remove_dir_all(&dir);
}

/// "Changes only" folds the lines that are far from a change, and a press
/// on a fold opens it. J and K go to the changes. The replay steps to the
/// newest version and stops.
#[gpui::test]
async fn history_folds_jumps_and_replays(cx: &mut TestAppContext) {
    use crate::panels::history_view::{Pick, Row};
    let (dir, _cpp) = history_workspace();
    // Sixty rows in one commit, then two changes that are not committed.
    let file = dir.join("long.cpp");
    let rows: Vec<String> = (0..60).map(|i| format!("    int row_{i} = {i};")).collect();
    std::fs::write(&file, rows.join("\n") + "\n").unwrap();
    let now = jade_log::time::now_epoch();
    history_git(&dir, now, &["add", "long.cpp"]);
    history_git(&dir, now - 30, &["commit", "-q", "-m", "long"]);
    let mut changed = rows.clone();
    changed[10] = "    int row_10 = 100;".to_string();
    changed[40] = "    int row_40 = 400;".to_string();
    std::fs::write(&file, changed.join("\n") + "\n").unwrap();
    let (app, cx) = history_window(cx, &dir, &file);

    app.read_with(cx, |app, _| {
        let view = app.history.view.as_ref().unwrap();
        assert_eq!(view.hunks.len(), 2);
        assert_eq!(
            view.rows.len(),
            62,
            "the whole file, and one more row for each change"
        );
        assert_eq!(app.history.hunk_at, Some(0));
    });

    let fold = cx.debug_bounds("history-fold").expect("the fold switch");
    cx.simulate_click(fold.center(), Modifiers::default());
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        let view = app.history.view.as_ref().unwrap();
        // Three folds, and three rows of context on each side of a change.
        assert_eq!(
            view.rows
                .iter()
                .filter(|r| matches!(r, Row::Gap { .. }))
                .count(),
            3
        );
        assert_eq!(view.rows.len(), 3 + 2 * 8);
        assert_eq!(view.rows[0], Row::Gap { from: 0, count: 7 });
    });
    let gap = cx.debug_bounds("history-gap-0").expect("the first fold");
    cx.simulate_click(gap.center(), Modifiers::default());
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        let view = app.history.view.as_ref().unwrap();
        assert_eq!(view.rows[0], Row::Line(0));
        assert_eq!(view.rows.len(), 2 + 7 + 2 * 8);
    });

    cx.simulate_keystrokes("j");
    app.read_with(cx, |app, _| assert_eq!(app.history.hunk_at, Some(1)));
    cx.simulate_keystrokes("j k k");
    app.read_with(cx, |app, _| assert_eq!(app.history.hunk_at, Some(0)));

    // Space starts the replay. From the editor text, it starts at the
    // oldest version, and each step is one version newer.
    cx.simulate_keystrokes("space");
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert!(app.history.playing);
        assert_eq!(
            app.history.pick,
            Pick::Version(0),
            "this file has one version"
        );
    });
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(950));
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert_eq!(app.history.pick, Pick::Working);
        assert!(app.history.playing);
    });
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(950));
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert!(!app.history.playing, "the replay stops at the end")
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// A drag in the diff selects text, and ⌘C copies it with no line numbers
/// and no signs. Two clicks take the word, three take the line, Shift moves
/// the end, and ⌘A takes all of it. Another version removes the selection.
#[gpui::test]
async fn history_text_selects_and_copies(cx: &mut TestAppContext) {
    let left = gpui::MouseButton::Left;
    let (dir, file) = history_workspace();
    let (app, cx) = history_window(cx, &dir, &file);
    let char_w = app.read_with(cx, |app, _| app.char_w());
    // The point at char column `col` of the diff line `line`.
    let at = |cx: &mut gpui::VisualTestContext, line: &'static str, col: f32| {
        let b = cx.debug_bounds(line).expect("the line is painted");
        point(b.left() + px(col * char_w), b.center().y)
    };
    let copied = |cx: &mut gpui::VisualTestContext| {
        cx.simulate_keystrokes("cmd-c");
        cx.read_from_clipboard().and_then(|i| i.text()).unwrap_or_default()
    };
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("before".into()));
    assert_eq!(copied(cx), "before", "no selection: the clipboard stays");

    // From "gamma" on row 2, over the added row 3, to "return" on row 4.
    let (from, to) = (at(cx, "history-code-2", 8.0), at(cx, "history-code-4", 10.0));
    cx.simulate_mouse_down(from, left, Modifiers::default());
    cx.simulate_mouse_move(to, Some(left), Modifiers::default());
    cx.simulate_mouse_up(to, left, Modifiers::default());
    let text = "gamma = 2;\n    int delta = 3;\n    return";
    assert_eq!(copied(cx), text);
    // The drag is done: the pointer does not move the end now.
    cx.simulate_mouse_move(from, None, Modifiers::default());
    assert_eq!(copied(cx), text);
    // Shift moves the end, here to a place before the start.
    let start = at(cx, "history-code-1", 4.0);
    cx.simulate_click(start, Modifiers::shift());
    assert_eq!(copied(cx), "int alpha = 1;\n    int ");

    // A drag from the bottom to the top gives the same text.
    cx.simulate_mouse_down(to, left, Modifiers::default());
    cx.simulate_mouse_move(from, Some(left), Modifiers::default());
    cx.simulate_mouse_up(from, left, Modifiers::default());
    assert_eq!(copied(cx), text);

    // Two clicks, and three.
    let word = at(cx, "history-code-3", 10.2);
    let clicks = |cx: &mut gpui::VisualTestContext, click_count| {
        cx.simulate_event(gpui::MouseDownEvent {
            button: left,
            position: word,
            modifiers: Modifiers::default(),
            click_count,
            first_mouse: false,
        });
        cx.simulate_mouse_up(word, left, Modifiers::default());
    };
    clicks(cx, 2);
    assert_eq!(copied(cx), "delta");
    clicks(cx, 3);
    assert_eq!(copied(cx), "    int delta = 3;");

    // All of the diff, then a press under the last row: no selection.
    cx.simulate_keystrokes("cmd-a");
    assert_eq!(copied(cx), HISTORY_V3.trim_end());
    let map = cx.debug_bounds("history-map").expect("the change map");
    let under = point(word.x, map.bottom() - px(4.0));
    cx.simulate_click(under, Modifiers::default());
    app.read_with(cx, |app, _| {
        assert_eq!(app.history_selected(), None);
        assert_eq!(app.history.sel.unwrap().head.line, 5);
        assert!(app.history.sel_drag.is_none());
    });

    // The selection belongs to the text on screen: another version has none.
    cx.simulate_keystrokes("cmd-a left");
    cx.run_until_parked();
    app.read_with(cx, |app, _| assert_eq!(app.history.sel, None));
    // The copy did not change the editor text.
    assert_eq!(buffer_text(&app, cx), HISTORY_V3);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A drag past the bottom of the diff scrolls it, and the selection goes
/// along to the last line. It stops when the button comes up. A fold in the
/// selection gives its lines to the copy.
#[gpui::test]
async fn history_selection_scrolls_and_holds_the_folds(cx: &mut TestAppContext) {
    let left = gpui::MouseButton::Left;
    let (dir, _cpp) = history_workspace();
    let file = dir.join("long.cpp");
    let rows: Vec<String> = (0..200).map(|i| format!("int row_{i} = {i};")).collect();
    std::fs::write(&file, rows.join("\n") + "\n").unwrap();
    let now = jade_log::time::now_epoch();
    history_git(&dir, now, &["add", "long.cpp"]);
    history_git(&dir, now - 30, &["commit", "-q", "-m", "long"]);
    let mut changed = rows.clone();
    changed[2] = "int row_2 = 200;".to_string();
    std::fs::write(&file, changed.join("\n") + "\n").unwrap();
    let (app, cx) = history_window(cx, &dir, &file);

    let first = cx.debug_bounds("history-code-0").expect("the first line");
    let map = cx.debug_bounds("history-map").expect("the change map");
    let from = point(first.left(), first.center().y);
    let past = point(first.left() + px(400.0), map.bottom() + px(60.0));
    let head = |cx: &mut gpui::VisualTestContext| {
        app.read_with(cx, |app, _| app.history.sel.unwrap().head.line)
    };
    cx.simulate_mouse_down(from, left, Modifiers::default());
    cx.simulate_mouse_move(past, Some(left), Modifiers::default());
    let start = head(cx);
    assert!(start > 2 && start < 200, "the last row on screen: {start}");
    let step = |cx: &mut gpui::VisualTestContext, n: usize| {
        for _ in 0..n {
            cx.executor().advance_clock(std::time::Duration::from_millis(31));
            cx.run_until_parked();
        }
    };
    step(cx, 10);
    let later = head(cx);
    assert!(later > start, "the diff scrolls: {start} to {later}");
    step(cx, 400);
    assert_eq!(head(cx), 200, "the last line, with one more for the change");
    cx.simulate_mouse_up(past, left, Modifiers::default());
    app.read_with(cx, |app, _| assert!(app.history.sel_drag.is_none()));

    // The old line and the new line of the change are both in the copy.
    let mut all = rows.clone();
    all.insert(3, changed[2].clone());
    let all = all.join("\n");
    cx.simulate_keystrokes("cmd-c");
    let copied = cx.read_from_clipboard().and_then(|i| i.text());
    assert_eq!(copied.as_deref(), Some(all.as_str()));

    // "Changes only" keeps the selection, and the folded lines stay in it.
    let fold = cx.debug_bounds("history-fold").expect("the fold switch");
    cx.simulate_click(fold.center(), Modifiers::default());
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert!(app.history.view.as_ref().unwrap().rows.len() < 20);
        assert_eq!(app.history_selected().as_deref(), Some(all.as_str()));
    });
    // A press on a fold opens it, and the selection stays.
    let gap = cx.debug_bounds("history-gap-7").expect("the fold");
    cx.simulate_click(gap.center(), Modifiers::default());
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert_eq!(app.history.view.as_ref().unwrap().rows.len(), 201);
        assert_eq!(app.history_selected().as_deref(), Some(all.as_str()));
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file with no repo has no versions. The view says so, and shows the
/// text with no marks.
#[gpui::test]
async fn history_of_a_file_with_no_repo(cx: &mut TestAppContext) {
    use crate::panels::history_view::{Entry, Pick};
    let (dir, file) = test_workspace();
    let (app, cx) = history_window(cx, &dir, &file);

    app.read_with(cx, |app, _| {
        let h = &app.history;
        assert!(app.history_active() && h.history.is_none() && !h.loading);
        assert_eq!(h.entries, vec![Entry::Working]);
        assert_eq!(h.pick, Pick::Working);
        let view = h.view.as_ref().unwrap();
        assert!(view.hunks.is_empty() && !view.live);
        assert!(view
            .note
            .is_some_and(|n| n.contains("not in a git repository")));
    });
    assert!(
        cx.debug_bounds("history-restore").is_none(),
        "there is no version to restore"
    );
    assert!(cx.debug_bounds("history-lens-in").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file with a rename that is not committed keeps the versions of its old
/// name. The diff compares the editor text with the last version of the old
/// name, and the rail names the old file.
#[gpui::test]
async fn history_keeps_the_versions_after_a_rename(cx: &mut TestAppContext) {
    use crate::panels::history_view::Pick;
    let (dir, file) = history_workspace();
    let renamed = dir.join("messaging.cpp");
    std::fs::rename(&file, &renamed).unwrap();
    std::fs::write(&renamed, format!("{HISTORY_V3}// end\n")).unwrap();
    let (app, cx) = history_window(cx, &dir, &renamed);

    app.read_with(cx, |app, _| {
        let h = &app.history;
        let subjects: Vec<&str> = h.versions().iter().map(|v| v.subject.as_str()).collect();
        assert_eq!(subjects, vec!["add delta", "rename beta", "start"]);
        assert_eq!(h.history.as_ref().unwrap().old_name().as_deref(), Some("main.cpp"));
        assert_eq!(h.pick, Pick::Working);
        let view = h.view.as_ref().expect("the diff is ready");
        assert_eq!((view.added, view.removed, view.live), (1, 0, true));
    });

    // An old version opens, though the new name is not in that commit.
    cx.simulate_keystrokes("left left");
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert_eq!(app.history.pick, Pick::Version(1));
        let view = app.history.view.as_ref().expect("the diff is ready");
        assert_eq!((view.added, view.removed), (2, 2));
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// The view stays open when another file becomes active, and it shows the
/// history of that file. A PDF tab shows its pages, and the view comes back
/// with the next text file. A jump to a line of another file, and the close
/// of the last tab, close the view.
#[gpui::test]
async fn history_follows_the_active_file(cx: &mut TestAppContext) {
    let (dir, file) = history_workspace();
    // One commit has the two files, so their newest versions have one sha.
    let other = dir.join("other.cpp");
    std::fs::write(&other, "int other;\n").unwrap();
    std::fs::write(&file, format!("{HISTORY_V3}// end\n")).unwrap();
    let now = jade_log::time::now_epoch();
    history_git(&dir, now, &["add", "-A"]);
    history_git(&dir, now, &["commit", "-q", "-m", "two files"]);
    let pdf = dir.join("board.pdf");
    std::fs::write(&pdf, crate::pdf::sample_pdf(&[(200, 100, 0)])).unwrap();
    let (app, cx) = history_window(cx, &dir, &file);

    let open = |path: &PathBuf, cx: &mut gpui::VisualTestContext| {
        let path = path.clone();
        app.update_in(cx, |app, _w, cx| {
            app.open_file(path);
            cx.notify();
        });
        cx.run_until_parked();
    };
    // The view is on screen, and its versions and its text are of `path`.
    let shows = |path: &PathBuf, versions: usize, first: &str, cx: &mut gpui::VisualTestContext| {
        app.read_with(cx, |app, _| {
            assert!(app.history_active());
            assert_eq!(app.history.file.as_ref(), Some(path));
            assert_eq!(app.history.versions().len(), versions);
            let view = app.history.view.as_ref().expect("the diff is ready");
            assert_eq!(view.lines[0].text, first);
        });
        assert!(cx.debug_bounds("history-strip").is_some());
    };
    shows(&file, 4, "int main() {", cx);
    app.update_in(cx, |app, _w, _cx| app.history_toggle_fold());

    // A file that opens, then a switch to a tab that is open.
    open(&other, cx);
    shows(&other, 1, "int other;", cx);
    assert!(
        app.read_with(cx, |app, _| app.history.fold),
        "\"Changes only\" stays on"
    );
    open(&file, cx);
    shows(&file, 4, "int main() {", cx);

    // The pages of a PDF have no history. The next text file has one.
    open(&pdf, cx);
    assert!(!app.read_with(cx, |app, _| app.history_active()));
    assert!(cx.debug_bounds("history-strip").is_none());
    assert!(cx.debug_bounds("pdf-view").is_some());
    open(&other, cx);
    shows(&other, 1, "int other;", cx);

    // Escape closes the view, and it stays closed for the next file.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    open(&file, cx);
    assert!(!app.read_with(cx, |app, _| app.history_active()));
    assert!(cx.debug_bounds("history-strip").is_none());

    // A jump to a line of another file shows the line.
    cx.simulate_keystrokes("cmd-shift-h");
    cx.run_until_parked();
    shows(&file, 4, "int main() {", cx);
    app.update_in(cx, |app, _w, cx| {
        app.open_output_target(other.clone(), 1);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(!app.read_with(cx, |app, _| app.history.open));
    assert!(cx.debug_bounds("code-cell-0").is_some());

    // The view closes with the last tab.
    cx.simulate_keystrokes("cmd-shift-h");
    cx.run_until_parked();
    shows(&other, 1, "int other;", cx);
    app.update_in(cx, |app, _w, cx| {
        while !app.editor.tabs.is_empty() {
            app.close_tab(0);
        }
        cx.notify();
    });
    cx.run_until_parked();
    assert!(!app.read_with(cx, |app, _| app.history.open));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The key of a stored text is the commit, and one commit can have many
/// files. A diff of the old file that ends late must not give its text to
/// the new file.
#[gpui::test]
async fn history_drops_a_late_text_of_another_file(cx: &mut TestAppContext) {
    use crate::panels::history_view::{Blob, HistoryEvent, Pick};
    let (dir, file) = history_workspace();
    let (app, cx) = history_window(cx, &dir, &file);
    app.update_in(cx, |app, _w, _cx| {
        let sha = app.history.versions()[1].sha.clone();
        let late = Blob {
            text: "text of another file\n".to_string(),
            syntax: Vec::new(),
        };
        app.on_history_event(HistoryEvent::Diff {
            gen: 0,
            file: dir.join("other.cpp"),
            theme: app.theme.name,
            fetched: vec![(sha, Arc::new(late))],
            view: None,
        });
        app.history_pick(Pick::Version(1));
        let view = app.history.view.as_ref().expect("the diff is ready");
        assert_eq!(view.lines[0].text, "int main() {");
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// The syntax colors of a version belong to one theme. After a change of
/// theme, the diff has the colors of the new theme.
#[gpui::test]
async fn history_follows_a_change_of_theme(cx: &mut TestAppContext) {
    use crate::panels::history_view::Pick;
    let (dir, file) = history_workspace();
    let (app, cx) = history_window(cx, &dir, &file);

    // "int" on row 0 is a keyword: its color is the first span of the row.
    let keyword = |app: &JadeApp| {
        let view = app.history.view.as_ref().expect("the diff is ready");
        (view.pick, view.syntax[0][0].color)
    };
    let (pick, dark) = app.read_with(cx, |app, _| keyword(app));
    assert_eq!(pick, Pick::Version(0));

    app.update_in(cx, |app, _w, cx| {
        app.action_theme();
        cx.notify();
    });
    cx.run_until_parked();
    let (pick, light) = app.read_with(cx, |app, _| keyword(app));
    assert_eq!(pick, Pick::Version(0), "the same version stays on screen");
    assert_ne!(light, dark, "the keyword has the color of the light theme");
    let expected = crate::highlight::highlight_file(
        &file,
        HISTORY_V3,
        crate::highlight::TokenPalette::jade_light(),
    );
    assert_eq!(light, expected[0][0].color);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The wheel on the timeline scrubs: each 30 px of travel is one version.
/// Down or left is older, and up or right is newer.
#[gpui::test]
async fn history_wheel_scrubs_the_timeline(cx: &mut TestAppContext) {
    use crate::panels::history_view::Pick;
    let (dir, file) = history_workspace();
    let (app, cx) = history_window(cx, &dir, &file);
    let strip = cx.debug_bounds("history-strip").expect("the timeline");
    let pick = |app: &gpui::Entity<JadeApp>, cx: &mut gpui::VisualTestContext| {
        app.read_with(cx, |app, _| app.history.pick)
    };
    assert_eq!(pick(&app, cx), Pick::Version(0));

    cx.simulate_event(wheel(strip.center(), 0., -30.));
    cx.run_until_parked();
    assert_eq!(
        pick(&app, cx),
        Pick::Version(1),
        "down is one version older"
    );

    // Travel that is less than one step waits for more travel.
    cx.simulate_event(wheel(strip.center(), 0., -20.));
    cx.run_until_parked();
    assert_eq!(pick(&app, cx), Pick::Version(1));
    cx.simulate_event(wheel(strip.center(), 0., -15.));
    cx.run_until_parked();
    assert_eq!(pick(&app, cx), Pick::Version(2));

    // To the right is newer: three steps go to the editor text.
    cx.simulate_event(wheel(strip.center(), 95., 0.));
    cx.run_until_parked();
    assert_eq!(pick(&app, cx), Pick::Working);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Paint a PDF tab until it is at rest: the page view learns its size at a
/// paint, and each page that is ready asks for one more paint.
fn pdf_settle(app: &gpui::Entity<JadeApp>, cx: &mut gpui::VisualTestContext) {
    for _ in 0..4 {
        app.update_in(cx, |_app, _w, cx| cx.notify());
        cx.run_until_parked();
    }
}

/// A PDF tab shows its pages in place of text. The keys, the buttons, the
/// track, and the wheel flip the pages, the document follows the file, and
/// nothing writes the file.
#[gpui::test]
async fn pdf_tab_shows_pages_and_flips(cx: &mut TestAppContext) {
    use crate::panels::pdf_view::{pixel_size, PdfZoom};

    let (dir, _file) = test_workspace();
    let pdf = dir.join("board.pdf");
    let bytes = crate::pdf::sample_pdf(&[(200, 100, 0), (300, 400, 0), (200, 100, 0)]);
    std::fs::write(&pdf, &bytes).unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));
    let page_of = |app: &gpui::Entity<JadeApp>, cx: &mut gpui::VisualTestContext| {
        app.read_with(cx, |app, _| app.pdf.docs[&pdf].page)
    };

    app.update_in(cx, |app, _w, cx| {
        app.open_file(pdf.clone());
        assert!(app.pdf_active(), "a .pdf tab is a page view");
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(
            tab.buffer.to_string(),
            "",
            "the bytes of a PDF are not text"
        );
        cx.notify();
    });
    pdf_settle(&app, cx);

    // The document is open, page 1 is drawn at the size of its box, and
    // page 2 is drawn ahead.
    app.update_in(cx, |app, window, _cx| {
        let st = &app.pdf.docs[&pdf];
        assert_eq!((st.page_count(), st.page), (3, 0));
        let lay = st.layout().expect("the page view has a size");
        let (w, h) = pixel_size(lay.w, lay.h, window.scale_factor());
        let keys = st.image_keys();
        assert!(keys.contains(&(0, w, h)), "page 1 at {w} x {h}: {keys:?}");
        assert!(keys.iter().any(|k| k.0 == 1), "page 2 is ready: {keys:?}");
        assert_eq!(keys.len(), 2, "{keys:?}");
        let focused = app
            .editor_focus
            .as_ref()
            .is_some_and(|f| f.is_focused(window));
        assert!(focused, "the page view has the keyboard");
    });
    let view = cx.debug_bounds("pdf-view").expect("the page view");
    let page = cx.debug_bounds("pdf-page").expect("the page");
    // The page is 200 x 100 points. Its box has a 1px line around it.
    let (w, h) = (
        f32::from(page.size.width) - 2.0,
        f32::from(page.size.height) - 2.0,
    );
    assert!(
        (w / h - 2.0).abs() < 0.02,
        "the page keeps its shape: {w} x {h}"
    );
    assert!(
        view.contains(&page.origin) && view.contains(&page.bottom_right()),
        "fit page: the whole page is in the view"
    );
    assert!(cx.debug_bounds("code-cell-0").is_none(), "no rows of text");

    // The keys.
    cx.simulate_keystrokes("right");
    assert_eq!(page_of(&app, cx), 1);
    cx.simulate_keystrokes("end right");
    assert_eq!(page_of(&app, cx), 2, "the last page is the end");
    cx.simulate_keystrokes("home");
    assert_eq!(page_of(&app, cx), 0);
    // A page that fits has nowhere to move, so ↓ and Space flip.
    cx.simulate_keystrokes("pagedown down");
    assert_eq!(page_of(&app, cx), 2);
    cx.simulate_keystrokes("left up");
    assert_eq!(page_of(&app, cx), 0);
    cx.simulate_keystrokes("space");
    assert_eq!(page_of(&app, cx), 1);
    cx.simulate_keystrokes("shift-space");
    assert_eq!(page_of(&app, cx), 0);

    // The buttons and the track.
    pdf_settle(&app, cx);
    let next = cx.debug_bounds("pdf-next").expect("the next button");
    cx.simulate_click(next.center(), Modifiers::default());
    assert_eq!(page_of(&app, cx), 1);
    let prev = cx.debug_bounds("pdf-prev").expect("the previous button");
    cx.simulate_click(prev.center(), Modifiers::default());
    assert_eq!(page_of(&app, cx), 0);
    let track = cx.debug_bounds("pdf-track").expect("the track");
    cx.simulate_click(
        point(track.right() - px(1.), track.center().y),
        Modifiers::default(),
    );
    assert_eq!(
        page_of(&app, cx),
        2,
        "the end of the track is the last page"
    );
    cx.simulate_click(track.center(), Modifiers::default());
    assert_eq!(page_of(&app, cx), 1);
    cx.simulate_click(
        point(track.left() + px(1.), track.center().y),
        Modifiers::default(),
    );
    assert_eq!(page_of(&app, cx), 0);

    // The wheel: a push down on a page that fits goes to the next page.
    pdf_settle(&app, cx);
    cx.simulate_event(wheel(view.center(), 0., -60.));
    assert_eq!(page_of(&app, cx), 1);
    cx.simulate_event(gpui::ScrollWheelEvent {
        touch_phase: gpui::TouchPhase::Started,
        ..wheel(view.center(), 0., 60.)
    });
    assert_eq!(page_of(&app, cx), 0, "a new gesture up goes back");

    // The zoom keys.
    pdf_settle(&app, cx);
    cx.simulate_keystrokes("cmd-=");
    let fit = app.read_with(cx, |app, _| app.pdf.docs[&pdf].zoom);
    assert!(matches!(fit, PdfZoom::Scale(_)), "{fit:?}");
    cx.simulate_keystrokes("cmd-0");
    let fit = app.read_with(cx, |app, _| app.pdf.docs[&pdf].zoom);
    assert_eq!(fit, PdfZoom::FitPage);

    // Fit width: page 2 (300 x 400 points) is then taller than the view.
    // The wheel and ↓ move in the page, and the page stays.
    cx.simulate_keystrokes("right");
    pdf_settle(&app, cx);
    let fit_width = cx.debug_bounds("Fit width").expect("the fit width control");
    cx.simulate_click(fit_width.center(), Modifiers::default());
    pdf_settle(&app, cx);
    let state = |app: &gpui::Entity<JadeApp>, cx: &mut gpui::VisualTestContext| {
        app.read_with(cx, |app, _| {
            let st = &app.pdf.docs[&pdf];
            (st.zoom, st.page, st.layout().expect("a layout"))
        })
    };
    let (zoom, page, lay) = state(&app, cx);
    assert_eq!((zoom, page), (PdfZoom::FitWidth, 1));
    let side = crate::panels::pdf_view::MARGIN;
    let room = f32::from(view.size.width) - 2.0 * side;
    assert!(
        (lay.w - room).abs() <= 1.0,
        "the page is as wide as the view: {lay:?}"
    );
    assert!(
        lay.max_scroll.1 > 200.0,
        "the page is taller than the view: {lay:?}"
    );
    assert_eq!(lay.scroll, (0.0, 0.0));
    let started = |dy: f32| gpui::ScrollWheelEvent {
        touch_phase: gpui::TouchPhase::Started,
        ..wheel(view.center(), 0., dy)
    };
    cx.simulate_event(started(-60.));
    let (_, page, lay) = state(&app, cx);
    assert_eq!(
        (page, lay.scroll.1),
        (1, 60.0),
        "the wheel moves in the page"
    );
    cx.simulate_keystrokes("down");
    let (_, page, lay) = state(&app, cx);
    assert_eq!((page, lay.scroll.1), (1, 108.0), "↓ moves in the page");
    // At the top of the page, a push up goes to the end of the page before.
    cx.simulate_keystrokes("pagedown left");
    cx.simulate_event(started(60.));
    let (_, page, lay) = state(&app, cx);
    assert_eq!(page, 0, "a push up at the top flips back");
    assert_eq!(lay.scroll.1, lay.max_scroll.1, "to the end of that page");
    cx.simulate_keystrokes("cmd-0 home");
    assert_eq!(page_of(&app, cx), 0);

    // Text keys and a save have no effect on the tab or on the file.
    cx.simulate_input("x");
    cx.simulate_keystrokes("cmd-s cmd-v cmd-z backspace enter cmd-f");
    app.update_in(cx, |app, _w, cx| {
        app.editor_save(cx);
        let tab = app.editor.active_tab().unwrap();
        assert_eq!(tab.buffer.to_string(), "");
        assert!(!tab.buffer.is_dirty());
        assert!(app.find.is_none(), "no find bar on a page view");
        app.toggle_history();
        assert!(!app.history_active(), "no text history of a PDF");
    });
    assert_eq!(
        std::fs::read(&pdf).unwrap(),
        bytes,
        "nothing writes the PDF"
    );

    // A build writes the file again: the tab shows the new document at the
    // same page.
    std::fs::write(&pdf, crate::pdf::sample_pdf(&[(200, 100, 0); 5])).unwrap();
    app.update_in(cx, |app, _w, cx| {
        app.pdf_go_to(&pdf, 2);
        app.pdf_refresh_from_disk();
        cx.notify();
    });
    pdf_settle(&app, cx);
    app.read_with(cx, |app, _| {
        let st = &app.pdf.docs[&pdf];
        assert_eq!((st.page_count(), st.page), (5, 2));
        let pages: Vec<usize> = st.image_keys().iter().map(|k| k.0).collect();
        assert_eq!(pages, vec![2, 3, 1], "the page, then the two next to it");
    });

    // A closed tab gives its document and its images back, and keeps its
    // page for the next open.
    app.update_in(cx, |app, _w, cx| {
        let i = app.editor.active.unwrap();
        app.close_tab(i);
        cx.notify();
    });
    pdf_settle(&app, cx);
    app.read_with(cx, |app, _| {
        let st = &app.pdf.docs[&pdf];
        assert_eq!((st.page_count(), st.image_keys().len(), st.page), (0, 0, 2));
    });
    app.update_in(cx, |app, _w, cx| {
        app.open_file(pdf.clone());
        cx.notify();
    });
    pdf_settle(&app, cx);
    app.read_with(cx, |app, _| {
        let st = &app.pdf.docs[&pdf];
        assert_eq!((st.page_count(), st.page), (5, 2));
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// A PDF tab in a pane that does not have the keyboard still shows its
/// page, and a click on it gives that pane the keyboard.
#[gpui::test]
async fn pdf_shows_in_a_background_pane(cx: &mut TestAppContext) {
    let (dir, file) = test_workspace();
    let pdf = dir.join("board.pdf");
    std::fs::write(
        &pdf,
        crate::pdf::sample_pdf(&[(200, 100, 0), (200, 100, 0)]),
    )
    .unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));

    app.update_in(cx, |app, _w, cx| {
        app.open_file(pdf.clone());
        app.split_pane();
        app.open_file(file.clone());
        assert_eq!(app.focused_pane(), 1);
        assert!(!app.pdf_active() && app.pane_shows_pdf(0));
        cx.notify();
    });
    pdf_settle(&app, cx);
    app.read_with(cx, |app, _| {
        let st = &app.pdf.docs[&pdf];
        assert_eq!(st.page_count(), 2);
        assert!(st.image_keys().iter().any(|k| k.0 == 0), "page 1 is drawn");
    });
    let page = cx
        .debug_bounds("pdf-page")
        .expect("the page in the other pane");
    assert!(
        cx.debug_bounds("code-cell-0").is_some(),
        "the code pane has its rows"
    );

    // Keys go to the code pane, not to the pages.
    cx.simulate_keystrokes("right");
    assert_eq!(app.read_with(cx, |app, _| app.pdf.docs[&pdf].page), 0);

    cx.simulate_click(page.center(), Modifiers::default());
    app.read_with(cx, |app, _| {
        assert_eq!(app.focused_pane(), 0);
        assert!(app.pdf_active());
    });
    pdf_settle(&app, cx);
    cx.simulate_keystrokes("right");
    assert_eq!(app.read_with(cx, |app, _| app.pdf.docs[&pdf].page), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `.pdf` file that is not a PDF shows a message, not rows of bytes. A
/// good file that takes its place then shows its pages.
#[gpui::test]
async fn a_bad_pdf_shows_a_message(cx: &mut TestAppContext) {
    let (dir, _file) = test_workspace();
    let pdf = dir.join("notes.pdf");
    std::fs::write(&pdf, "these bytes are not a PDF\n").unwrap();
    let (deps, app_rx) = test_deps(dir.clone());
    let (app, cx) = cx.add_window_view(|_window, cx| JadeApp::new(cx, deps, app_rx));

    app.update_in(cx, |app, _w, cx| {
        app.open_file(pdf.clone());
        cx.notify();
    });
    pdf_settle(&app, cx);
    app.read_with(cx, |app, _| {
        let st = &app.pdf.docs[&pdf];
        assert_eq!(st.error(), Some("This file is not a PDF document."));
        assert_eq!(app.editor.active_tab().unwrap().buffer.to_string(), "");
    });
    assert!(cx.debug_bounds("pdf-view").is_some());
    assert!(cx.debug_bounds("pdf-page").is_none(), "no page");
    assert!(cx.debug_bounds("code-cell-0").is_none(), "no rows of text");

    std::fs::write(&pdf, crate::pdf::sample_pdf(&[(200, 100, 0)])).unwrap();
    app.update_in(cx, |app, _w, cx| {
        app.pdf_refresh_from_disk();
        cx.notify();
    });
    pdf_settle(&app, cx);
    app.read_with(cx, |app, _| {
        let st = &app.pdf.docs[&pdf];
        assert_eq!((st.error(), st.page_count()), (None, 1));
    });
    assert!(cx.debug_bounds("pdf-page").is_some());
    // A document of one page has no track.
    assert!(cx.debug_bounds("pdf-track").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}
