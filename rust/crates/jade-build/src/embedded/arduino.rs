//! The Arduino driver: `arduino-cli` (§3.2, §3.3, §3.5 to §3.7, §3.9).
//!
//! arduino-cli reads its own configuration file. Jade passes no config flag:
//! the CLI and the Arduino IDE share the data directory `~/Library/Arduino15`,
//! so the installed cores are the same in both.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use regex::Regex;
use serde_json::Value;

use super::process::{find_program, run_capture, run_capture_blocking, run_streaming};
use super::{
    error_line, failed_build, home_dir, notice, parse_diagnostics, ports, sketch_db,
    upload_failure_message, BoardEntry, BoardOption, DriverId, EmbeddedDriver, EmbeddedRequest,
    MonitorCommand, ToolStatus, UploadError,
};
use crate::compile::OutputSink;
use crate::types::{BuildResult, SizeReport};

const INSTALL_HINT: &str = "brew install arduino-cli";
const BUILD_DIR_NAME: &str = ".jade-build";
const TAG: &str = "arduino";
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// Places to look for arduino-cli after `$PATH`. The GUI app does not inherit
/// the shell PATH. The last entry is the copy inside the Arduino IDE 2 bundle.
const FALLBACKS: &[&str] = &[
    "/opt/homebrew/bin/arduino-cli",
    "/usr/local/bin/arduino-cli",
    "/Applications/Arduino IDE.app/Contents/Resources/app/lib/backend/resources/arduino-cli",
];

/// Find the arduino-cli binary.
pub(crate) fn find_arduino_cli() -> Option<PathBuf> {
    let fallbacks: Vec<PathBuf> = FALLBACKS.iter().map(PathBuf::from).collect();
    find_program(
        "arduino-cli",
        std::env::var_os("PATH").as_deref(),
        &fallbacks,
    )
}

/// The `arduino-cli` driver. Keep one instance for the session: it caches the
/// tool version and the size report of each project root.
#[derive(Default)]
pub struct ArduinoDriver {
    version: OnceLock<String>,
    sizes: Mutex<HashMap<PathBuf, SizeReport>>,
}

impl ArduinoDriver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add the `.ino` entries to the compile database (§3.10) and report the
    /// count. A failure is one notice line: the build itself succeeded.
    fn add_sketch_entries(&self, req: &EmbeddedRequest, out: &OutputSink) {
        match sketch_db::add_sketch_entries(&self.build_dir(&req.root), &req.root) {
            Ok(n) => notice(out, TAG, &format!("compile database: {n} sketch file(s) for clangd")),
            Err(e) => notice(out, TAG, &format!("compile database: {e}")),
        }
    }
}

#[async_trait]
impl EmbeddedDriver for ArduinoDriver {
    fn id(&self) -> DriverId {
        DriverId::Arduino
    }

    fn tool_status(&self) -> ToolStatus {
        // Only a found tool is cached, so an install during the session shows.
        let Some(cli) = find_arduino_cli() else {
            return ToolStatus::Missing {
                install_hint: INSTALL_HINT.to_string(),
            };
        };
        let version = self.version.get_or_init(|| {
            let args = ["version", "--format", "json"].map(String::from);
            run_capture_blocking(&cli, &args, &[], VERSION_TIMEOUT)
                .and_then(|c| parse_version(&c.stdout))
                .unwrap_or_else(|| "unknown".to_string())
        });
        ToolStatus::Found {
            version: version.clone(),
        }
    }

    async fn boards(&self) -> Vec<BoardEntry> {
        let Some(cli) = find_arduino_cli() else {
            return Vec::new();
        };
        let run = |args: [&str; 4]| {
            let cli = cli.clone();
            let args = args.map(String::from);
            async move {
                run_capture(&cli, &args, None, &[], QUERY_TIMEOUT)
                    .await
                    .filter(|c| c.code == 0)
                    .map(|c| c.stdout)
            }
        };
        let (listall, cores, search) = tokio::join!(
            run(["board", "listall", "--format", "json"]),
            run(["core", "list", "--format", "json"]),
            run(["board", "search", "--format", "json"]),
        );
        let installed = cores.as_deref().and_then(parse_installed_cores);
        merge_catalog(
            listall.as_deref().map(parse_board_list).unwrap_or_default(),
            search.as_deref().map(parse_board_list).unwrap_or_default(),
            installed.as_ref(),
        )
    }

    async fn board_options(&self, board: &str) -> Vec<BoardOption> {
        let board = board.trim();
        let Some(cli) = find_arduino_cli().filter(|_| !board.is_empty()) else {
            return Vec::new();
        };
        let args = ["board", "details", "--fqbn", board, "--format", "json"].map(String::from);
        run_capture(&cli, &args, None, &[], QUERY_TIMEOUT)
            .await
            .filter(|c| c.code == 0)
            .map(|c| parse_board_details(&c.stdout))
            .unwrap_or_default()
    }

    async fn build(&self, req: &EmbeddedRequest, out: &OutputSink) -> BuildResult {
        let start = Instant::now();
        let Some(cli) = find_arduino_cli() else {
            let msg = format!("arduino-cli not found. Install it: {INSTALL_HINT}");
            error_line(out, TAG, &msg);
            return failed_build(req, msg, start);
        };
        if req.settings.board.trim().is_empty() {
            let msg = "No board is set. Choose a board in the BOARD section.".to_string();
            error_line(out, TAG, &msg);
            return failed_build(req, msg, start);
        }
        let args = compile_args(req);
        notice(out, TAG, &format!("arduino-cli {}", args.join(" ")));
        let (code, output) = run_streaming(&cli, &args, &req.root, &[], out).await;
        let errors = parse_diagnostics(&output, &req.root);
        let success = code == 0;
        if success {
            let mut sizes = self.sizes.lock().unwrap();
            match parse_size_report(&output) {
                Some(report) => sizes.insert(req.root.clone(), report),
                None => sizes.remove(&req.root),
            };
        }
        if success {
            // Each compile rewrites the database, so the sketch entries go in
            // again (§3.10).
            self.add_sketch_entries(req, out);
        }
        BuildResult {
            success,
            executable: if success {
                find_elf(&self.build_dir(&req.root), &req.root)
            } else {
                None
            },
            errors,
            duration: start.elapsed(),
            project_root: Some(req.root.clone()),
        }
    }

    async fn compile_database(
        &self,
        req: &EmbeddedRequest,
        out: &OutputSink,
    ) -> Result<(), String> {
        let Some(cli) = find_arduino_cli() else {
            return Err(format!("arduino-cli not found. Install it: {INSTALL_HINT}"));
        };
        if req.settings.board.trim().is_empty() {
            return Err("No board is set. Choose a board in the BOARD section.".to_string());
        }
        let args = database_args(req);
        notice(out, TAG, &format!("arduino-cli {}", args.join(" ")));
        let (code, output) = run_streaming(&cli, &args, &req.root, &[], out).await;
        if code != 0 {
            let last = output
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim();
            return Err(format!("arduino-cli exited with {code}: {last}"));
        }
        self.add_sketch_entries(req, out);
        Ok(())
    }

    async fn upload(
        &self,
        req: &EmbeddedRequest,
        port: &str,
        out: &OutputSink,
    ) -> Result<(), UploadError> {
        let Some(cli) = find_arduino_cli() else {
            error_line(
                out,
                TAG,
                &format!("arduino-cli not found. Install it: {INSTALL_HINT}"),
            );
            return Err(UploadError::ToolMissing(INSTALL_HINT.to_string()));
        };
        let port = ports::resolve_port(port, &req.settings.board).await?;
        let args = upload_args(req, &port);
        notice(out, TAG, &format!("arduino-cli {}", args.join(" ")));
        let (code, output) = run_streaming(&cli, &args, &req.root, &[], out).await;
        if code == 0 {
            return Ok(());
        }
        let message = upload_failure_message(&output, &port, code);
        error_line(out, TAG, &message);
        Err(UploadError::Failed { message, output })
    }

    fn monitor_command(&self, req: &EmbeddedRequest, port: &str) -> MonitorCommand {
        MonitorCommand {
            program: program_name(),
            args: monitor_args(port, req.settings.monitor_baud),
            env: Vec::new(),
            cwd: req.root.clone(),
        }
    }

    fn config_command(&self, _req: &EmbeddedRequest) -> Option<MonitorCommand> {
        None
    }

    fn build_dir(&self, root: &Path) -> PathBuf {
        root.join(BUILD_DIR_NAME)
    }

    fn size_report(&self, root: &Path) -> Option<SizeReport> {
        self.sizes.lock().unwrap().get(root).copied()
    }

    fn query_driver_glob(&self) -> String {
        home_dir()
            .join("Library/Arduino15/packages/*/tools/*/*/bin/*")
            .to_string_lossy()
            .into_owned()
    }
}

fn program_name() -> String {
    find_arduino_cli()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "arduino-cli".to_string())
}

// ── Pure helpers ───────────────────────────────────────────────────────────

/// `k=v,k2=v2`, or `None` when no option is set.
fn board_options_arg(opts: &BTreeMap<String, String>) -> Option<String> {
    let parts: Vec<String> = opts
        .iter()
        .filter(|(k, v)| !k.trim().is_empty() && !v.trim().is_empty())
        .map(|(k, v)| format!("{}={}", k.trim(), v.trim()))
        .collect();
    (!parts.is_empty()).then(|| parts.join(","))
}

fn push_board(args: &mut Vec<String>, req: &EmbeddedRequest) {
    args.push("--fqbn".into());
    args.push(req.settings.board.trim().to_string());
    if let Some(opts) = board_options_arg(&req.settings.board_options) {
        args.push("--board-options".into());
        args.push(opts);
    }
}

/// `compile --fqbn <board> [--board-options k=v,...] --build-path <root>/.jade-build
/// --warnings default <root>`.
fn compile_args(req: &EmbeddedRequest) -> Vec<String> {
    let mut args = vec!["compile".to_string()];
    push_board(&mut args, req);
    args.extend([
        "--build-path".into(),
        req.root.join(BUILD_DIR_NAME).to_string_lossy().into_owned(),
        "--warnings".into(),
        "default".into(),
        req.root.to_string_lossy().into_owned(),
    ]);
    args
}

/// `compile --only-compilation-database --fqbn <board> [--board-options k=v,...]
/// --build-path <root>/.jade-build <root>`. This writes the compile database
/// and the preprocessed sketch, but compiles nothing (§3.10).
fn database_args(req: &EmbeddedRequest) -> Vec<String> {
    let mut args = vec!["compile".to_string(), "--only-compilation-database".to_string()];
    push_board(&mut args, req);
    args.extend([
        "--build-path".into(),
        req.root.join(BUILD_DIR_NAME).to_string_lossy().into_owned(),
        req.root.to_string_lossy().into_owned(),
    ]);
    args
}

/// `upload --fqbn <board> [--board-options k=v,...] -p <port> --input-dir
/// <root>/.jade-build <root>`. The board options go to the upload too, because
/// the upload recipe reads some of them, for example `UploadSpeed`.
fn upload_args(req: &EmbeddedRequest, port: &str) -> Vec<String> {
    let mut args = vec!["upload".to_string()];
    push_board(&mut args, req);
    args.extend([
        "-p".into(),
        port.to_string(),
        "--input-dir".into(),
        req.root.join(BUILD_DIR_NAME).to_string_lossy().into_owned(),
        req.root.to_string_lossy().into_owned(),
    ]);
    args
}

/// `monitor -p <port> -c baudrate=<baud>`.
fn monitor_args(port: &str, baud: u32) -> Vec<String> {
    vec![
        "monitor".into(),
        "-p".into(),
        port.to_string(),
        "-c".into(),
        format!("baudrate={baud}"),
    ]
}

/// `<build>/<sketch>.ino.elf`, else the first `.elf` in the build directory.
fn find_elf(build_dir: &Path, root: &Path) -> Option<PathBuf> {
    if let Some(name) = root.file_name() {
        let mut file = name.to_os_string();
        file.push(".ino.elf");
        let elf = build_dir.join(file);
        if elf.is_file() {
            return Some(elf);
        }
    }
    let mut elfs: Vec<PathBuf> = std::fs::read_dir(build_dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "elf") && p.is_file())
        .collect();
    elfs.sort();
    elfs.into_iter().next()
}

/// The version from `arduino-cli version --format json` (`VersionString`), or
/// from the plain text form `arduino-cli  Version: 1.5.1 Commit: ...`.
fn parse_version(stdout: &str) -> Option<String> {
    if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
        if let Some(s) = v.get("VersionString").and_then(Value::as_str) {
            return Some(s.to_string());
        }
    }
    if let Some(c) = VERSION_RE.captures(stdout) {
        return Some(c[1].to_string());
    }
    let t = stdout.trim();
    (!t.is_empty() && !t.contains('\n')).then(|| t.to_string())
}

static VERSION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Version:\s*(\S+)").unwrap());

// `Sketch uses N bytes (P%) of program storage space. Maximum is M bytes.`
static FLASH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Sketch uses (\d+) bytes(?: \(\d+%\))? of program storage space\.(?: Maximum is (\d+) bytes)?")
        .unwrap()
});

// `Global variables use N bytes (P%) of dynamic memory, leaving L bytes for
// local variables. Maximum is M bytes.`
static RAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"Global variables use (\d+) bytes(?: \(\d+%\))? of dynamic memory(?:, leaving -?\d+ bytes for local variables)?\.(?: Maximum is (\d+) bytes)?",
    )
    .unwrap()
});

/// Parse the two size lines that arduino-cli prints after a build (§3.9).
/// The flash line must be present. A missing maximum or RAM line gives 0.
fn parse_size_report(output: &str) -> Option<SizeReport> {
    let num =
        |c: &regex::Captures, i: usize| c.get(i).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
    let f = FLASH_RE.captures_iter(output).last()?;
    let r = RAM_RE.captures_iter(output).last();
    Some(SizeReport {
        flash_used: num(&f, 1),
        flash_total: num(&f, 2),
        ram_used: r.as_ref().map(|c| num(c, 1)).unwrap_or(0),
        ram_total: r.as_ref().map(|c| num(c, 2)).unwrap_or(0),
    })
}

/// One board row from `board listall` or `board search`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ListedBoard {
    name: String,
    fqbn: String,
    platform: String,
    /// `platform.release.installed`, or `platform.installed` in older output.
    installed_flag: Option<bool>,
}

/// Parse `board listall --format json` or `board search --format json`: an
/// object with a `boards` array (or a bare array). Each item has `name`,
/// `fqbn` (absent for a core that is not installed), and `platform`.
fn parse_board_list(text: &str) -> Vec<ListedBoard> {
    let Ok(v) = serde_json::from_str::<Value>(text.trim()) else {
        return Vec::new();
    };
    let Some(items) = v
        .get("boards")
        .and_then(Value::as_array)
        .or_else(|| v.as_array())
    else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|b| {
            let name = b.get("name").and_then(Value::as_str)?.to_string();
            let fqbn = b
                .get("fqbn")
                .or_else(|| b.get("FQBN"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let platform = b.get("platform");
            let platform_id = platform
                .and_then(|p| {
                    p.pointer("/metadata/id")
                        .or_else(|| p.get("id"))
                        .and_then(Value::as_str)
                })
                .map(str::to_string)
                .or_else(|| {
                    // The core is the first two FQBN fields.
                    let mut it = fqbn.split(':');
                    match (it.next(), it.next()) {
                        (Some(a), Some(b)) if !a.is_empty() => Some(format!("{a}:{b}")),
                        _ => None,
                    }
                })
                .unwrap_or_default();
            let installed_flag = platform.and_then(|p| {
                p.pointer("/release/installed")
                    .or_else(|| p.get("installed"))
                    .and_then(Value::as_bool)
            });
            Some(ListedBoard {
                name,
                fqbn,
                platform: platform_id,
                installed_flag,
            })
        })
        .collect()
}

/// The installed core ids from `core list --format json`. 1.x writes an
/// object with `platforms`, 0.x a bare array. Without `--all` the command
/// lists installed cores only. An entry with an empty `installed_version`
/// is not installed.
fn parse_installed_cores(text: &str) -> Option<HashSet<String>> {
    let v: Value = serde_json::from_str(text.trim()).ok()?;
    let empty = Vec::new();
    let items = match (&v, v.get("platforms")) {
        (_, Some(Value::Array(a))) => a,
        (Value::Array(a), _) => a,
        (Value::Object(_), _) => &empty,
        _ => return None,
    };
    Some(
        items
            .iter()
            .filter(|p| {
                !matches!(p.get("installed_version").and_then(Value::as_str), Some(""))
                    && !matches!(p.get("installed").and_then(Value::as_str), Some(""))
            })
            .filter_map(|p| p.get("id").and_then(Value::as_str).map(str::to_string))
            .collect(),
    )
}

/// Build the catalog. `listall` gives the boards of installed cores (with an
/// FQBN). `search` adds the boards of cores that are not installed. A board
/// is installed when its core is in `installed`. When `core list` failed, the
/// flag in the board row decides, and a `listall` row counts as installed.
fn merge_catalog(
    listall: Vec<ListedBoard>,
    search: Vec<ListedBoard>,
    installed: Option<&HashSet<String>>,
) -> Vec<BoardEntry> {
    let is_installed = |b: &ListedBoard, default: bool| match installed {
        Some(set) => set.contains(&b.platform),
        None => b.installed_flag.unwrap_or(default),
    };
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut ready = Vec::new();
    let mut absent = Vec::new();
    for (b, default) in listall
        .into_iter()
        .map(|b| (b, true))
        .chain(search.into_iter().map(|b| (b, false)))
    {
        let key = (
            b.platform.clone(),
            if b.fqbn.is_empty() {
                b.name.clone()
            } else {
                b.fqbn.clone()
            },
        );
        if !seen.insert(key) {
            continue;
        }
        let installed = is_installed(&b, default);
        let entry = BoardEntry {
            name: b.name,
            id: b.fqbn,
            core: (!b.platform.is_empty()).then_some(b.platform),
            installed,
        };
        if installed {
            ready.push(entry);
        } else {
            absent.push(entry);
        }
    }
    let by_name =
        |a: &BoardEntry, b: &BoardEntry| a.name.to_lowercase().cmp(&b.name.to_lowercase());
    ready.sort_by(by_name);
    absent.sort_by(by_name);
    ready.extend(absent);
    ready
}

/// Parse `board details --fqbn <fqbn> --format json`: `config_options[]` with
/// `option`, `option_label`, and `values[] { value, value_label, selected }`.
fn parse_board_details(text: &str) -> Vec<BoardOption> {
    let Ok(v) = serde_json::from_str::<Value>(text.trim()) else {
        return Vec::new();
    };
    let Some(opts) = v.get("config_options").and_then(Value::as_array) else {
        return Vec::new();
    };
    opts.iter()
        .filter_map(|o| {
            let key = o.get("option").and_then(Value::as_str)?.to_string();
            let label = o
                .get("option_label")
                .and_then(Value::as_str)
                .unwrap_or(&key)
                .to_string();
            let mut selected = None;
            let values = o
                .get("values")
                .and_then(Value::as_array)
                .map(|vals| {
                    vals.iter()
                        .filter_map(|val| {
                            let value = val.get("value").and_then(Value::as_str)?.to_string();
                            let vlabel = val
                                .get("value_label")
                                .and_then(Value::as_str)
                                .unwrap_or(&value)
                                .to_string();
                            if val.get("selected").and_then(Value::as_bool) == Some(true) {
                                selected = Some(value.clone());
                            }
                            Some((value, vlabel))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(BoardOption {
                key,
                label,
                values,
                selected,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::EmbeddedSettings;

    fn request(opts: &[(&str, &str)]) -> EmbeddedRequest {
        let root = PathBuf::from("/Users/u/projects/arduino/sketch_oct20a");
        EmbeddedRequest {
            file: root.join("sketch_oct20a.ino"),
            root,
            settings: EmbeddedSettings {
                driver: Some("arduino".into()),
                board: "esp32:esp32:esp32da".into(),
                board_options: opts
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                port: "/dev/cu.usbserial-110".into(),
                monitor_baud: 115200,
            },
            idf_path: None,
        }
    }

    #[test]
    fn compile_args_without_options() {
        assert_eq!(
            compile_args(&request(&[])),
            [
                "compile",
                "--fqbn",
                "esp32:esp32:esp32da",
                "--build-path",
                "/Users/u/projects/arduino/sketch_oct20a/.jade-build",
                "--warnings",
                "default",
                "/Users/u/projects/arduino/sketch_oct20a",
            ]
        );
    }

    #[test]
    fn database_args_compile_nothing() {
        assert_eq!(
            database_args(&request(&[("UploadSpeed", "115200")])),
            [
                "compile",
                "--only-compilation-database",
                "--fqbn",
                "esp32:esp32:esp32da",
                "--board-options",
                "UploadSpeed=115200",
                "--build-path",
                "/Users/u/projects/arduino/sketch_oct20a/.jade-build",
                "/Users/u/projects/arduino/sketch_oct20a",
            ]
        );
    }

    #[test]
    fn compile_args_with_options() {
        let args = compile_args(&request(&[
            ("UploadSpeed", "115200"),
            ("FlashSize", "4M"),
            ("Empty", ""),
        ]));
        assert_eq!(
            &args[..5],
            [
                "compile",
                "--fqbn",
                "esp32:esp32:esp32da",
                "--board-options",
                "FlashSize=4M,UploadSpeed=115200"
            ]
        );
    }

    #[test]
    fn upload_and_monitor_args() {
        assert_eq!(
            upload_args(
                &request(&[("UploadSpeed", "115200")]),
                "/dev/cu.usbserial-110"
            ),
            [
                "upload",
                "--fqbn",
                "esp32:esp32:esp32da",
                "--board-options",
                "UploadSpeed=115200",
                "-p",
                "/dev/cu.usbserial-110",
                "--input-dir",
                "/Users/u/projects/arduino/sketch_oct20a/.jade-build",
                "/Users/u/projects/arduino/sketch_oct20a",
            ]
        );
        assert_eq!(
            monitor_args("/dev/cu.usbserial-110", 115200),
            [
                "monitor",
                "-p",
                "/dev/cu.usbserial-110",
                "-c",
                "baudrate=115200"
            ]
        );
        let driver = ArduinoDriver::new();
        let req = request(&[]);
        let mon = driver.monitor_command(&req, "/dev/cu.usbserial-110");
        assert!(mon.program.ends_with("arduino-cli"));
        assert_eq!(mon.args[0], "monitor");
        assert_eq!(mon.cwd, req.root);
        assert!(driver.config_command(&req).is_none());
        assert_eq!(driver.build_dir(&req.root), req.root.join(".jade-build"));
        assert!(driver
            .query_driver_glob()
            .ends_with("Library/Arduino15/packages/*/tools/*/*/bin/*"));
    }

    #[test]
    fn size_lines() {
        let out = "Linking everything together...\n\
            Sketch uses 290405 bytes (22%) of program storage space. Maximum is 1310720 bytes.\n\
            Global variables use 20696 bytes (6%) of dynamic memory, leaving 306984 bytes for local variables. Maximum is 327680 bytes.\n";
        assert_eq!(
            parse_size_report(out),
            Some(SizeReport {
                flash_used: 290405,
                flash_total: 1310720,
                ram_used: 20696,
                ram_total: 327680
            })
        );
    }

    #[test]
    fn size_lines_partial() {
        assert_eq!(
            parse_size_report(
                "Sketch uses 924 bytes (2%) of program storage space. Maximum is 32256 bytes.\n"
            ),
            Some(SizeReport {
                flash_used: 924,
                flash_total: 32256,
                ram_used: 0,
                ram_total: 0
            })
        );
        assert_eq!(
            parse_size_report("Sketch uses 1234 bytes of program storage space.\n"),
            Some(SizeReport {
                flash_used: 1234,
                flash_total: 0,
                ram_used: 0,
                ram_total: 0
            })
        );
        assert_eq!(
            parse_size_report("Compilation error: exit status 1\n"),
            None
        );
    }

    #[test]
    fn version_forms() {
        let json = r#"{"Application":"arduino-cli","VersionString":"1.5.1","Commit":"01f3d4f2b","Status":"","Date":"2026-06-05T10:21:41Z"}"#;
        assert_eq!(parse_version(json).as_deref(), Some("1.5.1"));
        assert_eq!(
            parse_version(
                "arduino-cli  Version: 0.35.3 Commit: 95cfd654 Date: 2024-02-19T13:24:24Z\n"
            )
            .as_deref(),
            Some("0.35.3")
        );
        assert_eq!(parse_version("").as_deref(), None);
    }

    const LISTALL: &str = r#"{"boards": [
      {"name": "Arduino Uno", "fqbn": "arduino:avr:uno",
       "platform": {"metadata": {"id": "arduino:avr"}, "release": {"name": "Arduino AVR Boards", "version": "1.8.8", "installed": true}}},
      {"name": "ESP32-WROOM-DA Module", "fqbn": "esp32:esp32:esp32da",
       "platform": {"metadata": {"id": "esp32:esp32"}, "release": {"name": "esp32", "version": "3.3.12", "installed": true}}},
      {"name": "ESP32 Dev Module", "fqbn": "esp32:esp32:esp32",
       "platform": {"metadata": {"id": "esp32:esp32"}, "release": {"installed": true}}}
    ]}"#;

    // `board search` also lists boards of cores that are not installed. Those
    // rows have no FQBN.
    const SEARCH: &str = r#"{"boards": [
      {"name": "Arduino Uno", "fqbn": "arduino:avr:uno",
       "platform": {"metadata": {"id": "arduino:avr"}, "release": {"installed": true}}},
      {"name": "Arduino Zero", "platform": {"metadata": {"id": "arduino:samd"}, "release": {"version": "1.8.14"}}},
      {"name": "Arduino MKR Zero", "platform": {"metadata": {"id": "arduino:samd"}, "release": {"version": "1.8.14"}}}
    ]}"#;

    const CORES: &str = r#"{"platforms": [
      {"id": "arduino:avr", "installed_version": "1.8.8", "latest_version": "1.8.8"},
      {"id": "esp32:esp32", "installed_version": "3.3.12", "latest_version": "3.3.12"}
    ]}"#;

    #[test]
    fn listall_parse() {
        let boards = parse_board_list(LISTALL);
        assert_eq!(boards.len(), 3);
        assert_eq!(boards[1].name, "ESP32-WROOM-DA Module");
        assert_eq!(boards[1].fqbn, "esp32:esp32:esp32da");
        assert_eq!(boards[1].platform, "esp32:esp32");
        assert_eq!(boards[1].installed_flag, Some(true));
        // An old row with only an FQBN takes the core from the FQBN.
        let old = parse_board_list(r#"[{"name": "Arduino Uno", "FQBN": "arduino:avr:uno"}]"#);
        assert_eq!(old[0].platform, "arduino:avr");
        assert!(parse_board_list("not json").is_empty());
    }

    #[test]
    fn core_list_parse() {
        let set = parse_installed_cores(CORES).unwrap();
        assert!(set.contains("arduino:avr") && set.contains("esp32:esp32"));
        let old = parse_installed_cores(
            r#"[{"id": "arduino:avr", "installed": "1.8.6"}, {"id": "x:y", "installed": ""}]"#,
        )
        .unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!(parse_installed_cores("{}"), Some(HashSet::new()));
        assert_eq!(parse_installed_cores("oops"), None);
    }

    #[test]
    fn catalog_merge_marks_missing_cores() {
        let installed = parse_installed_cores(CORES).unwrap();
        let catalog = merge_catalog(
            parse_board_list(LISTALL),
            parse_board_list(SEARCH),
            Some(&installed),
        );
        let names: Vec<(&str, bool)> = catalog
            .iter()
            .map(|b| (b.name.as_str(), b.installed))
            .collect();
        assert_eq!(
            names,
            [
                ("Arduino Uno", true),
                ("ESP32 Dev Module", true),
                ("ESP32-WROOM-DA Module", true),
                ("Arduino MKR Zero", false),
                ("Arduino Zero", false),
            ]
        );
        let zero = catalog.iter().find(|b| b.name == "Arduino Zero").unwrap();
        assert_eq!(zero.id, "");
        assert_eq!(zero.core.as_deref(), Some("arduino:samd"));
        // A core that `core list` does not show is not installed.
        let only_avr: HashSet<String> = ["arduino:avr".to_string()].into();
        let catalog = merge_catalog(parse_board_list(LISTALL), vec![], Some(&only_avr));
        assert!(catalog
            .iter()
            .filter(|b| b.core.as_deref() == Some("esp32:esp32"))
            .all(|b| !b.installed));
        // Without `core list`, a listall row counts as installed.
        let catalog = merge_catalog(
            parse_board_list(r#"[{"name": "A", "fqbn": "a:b:c"}]"#),
            vec![],
            None,
        );
        assert!(catalog[0].installed);
    }

    const DETAILS: &str = r#"{
      "fqbn": "esp32:esp32:esp32da", "name": "ESP32-WROOM-DA Module",
      "config_options": [
        {"option": "UploadSpeed", "option_label": "Upload Speed", "values": [
          {"value": "921600", "value_label": "921600", "selected": true},
          {"value": "115200", "value_label": "115200"},
          {"value": "230400", "value_label": "230400"}]},
        {"option": "CPUFreq", "option_label": "CPU Frequency", "values": [
          {"value": "240", "value_label": "240MHz (WiFi/BT)", "selected": true},
          {"value": "80", "value_label": "80MHz (WiFi/BT)"}]},
        {"option": "NoLabel", "values": [{"value": "a"}]}
      ]
    }"#;

    #[test]
    fn details_parse() {
        let opts = parse_board_details(DETAILS);
        assert_eq!(opts.len(), 3);
        assert_eq!(opts[0].key, "UploadSpeed");
        assert_eq!(opts[0].label, "Upload Speed");
        assert_eq!(opts[0].selected.as_deref(), Some("921600"));
        assert_eq!(
            opts[0].values[1],
            ("115200".to_string(), "115200".to_string())
        );
        assert_eq!(
            opts[1].values[0],
            ("240".to_string(), "240MHz (WiFi/BT)".to_string())
        );
        assert_eq!(opts[2].label, "NoLabel");
        assert_eq!(opts[2].values, [("a".to_string(), "a".to_string())]);
        assert_eq!(opts[2].selected, None);
        assert!(parse_board_details("{}").is_empty());
    }

    #[test]
    fn elf_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sketch_oct20a");
        let build = root.join(".jade-build");
        std::fs::create_dir_all(&build).unwrap();
        assert_eq!(find_elf(&build, &root), None);
        std::fs::write(build.join("other.elf"), b"").unwrap();
        assert_eq!(find_elf(&build, &root), Some(build.join("other.elf")));
        std::fs::write(build.join("sketch_oct20a.ino.elf"), b"").unwrap();
        assert_eq!(
            find_elf(&build, &root),
            Some(build.join("sketch_oct20a.ino.elf"))
        );
    }
}
