//! Embedded mode (`docs/embedded-mode.md` §2, §3.1 to §3.9).
//!
//! Two drivers build and flash microcontroller projects. [`ArduinoDriver`]
//! runs `arduino-cli`. [`IdfDriver`] runs ESP-IDF's `idf.py`. The app talks to
//! the [`EmbeddedDriver`] trait only.
//!
//! - [`detect`] finds the project root and the driver for an active file.
//! - [`driver_for`] makes a driver. Keep the `Arc` for the session, because
//!   each driver caches its tool version, its environment, and its size reports.
//! - [`scan_ports`], [`auto_detect`], and [`resolve_port`] find the serial port.
//! - [`is_toolchain_path`] tells the editor which diagnostics are read-only.
//!
//! The engine holds no board facts. A board is a setting.

mod arduino;
mod idf;
mod ports;
mod process;
mod sketch_db;

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::compile::OutputSink;
use crate::parse::parse_compiler_errors;
use crate::types::{BuildError, BuildResult, EmbeddedSettings, Severity, SizeReport};

pub use arduino::ArduinoDriver;
pub use idf::IdfDriver;
pub use ports::{auto_detect, resolve_port, scan_ports};
pub use sketch_db::sketch_entry_count;

/// Detection walks up at most this number of directories (§3.1).
const MAX_DETECT_LEVELS: usize = 8;

/// The tool chain that builds and flashes a project (§2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriverId {
    Arduino,
    Idf,
}

impl DriverId {
    /// The settings value: `"arduino"` or `"idf"`.
    pub fn as_str(&self) -> &'static str {
        match self {
            DriverId::Arduino => "arduino",
            DriverId::Idf => "idf",
        }
    }

    /// Parse a settings value. The match ignores case and outer spaces.
    pub fn parse(s: &str) -> Option<DriverId> {
        match s.trim().to_ascii_lowercase().as_str() {
            "arduino" => Some(DriverId::Arduino),
            "idf" | "esp-idf" => Some(DriverId::Idf),
            _ => None,
        }
    }
}

/// The state of a driver's tool (§3.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolStatus {
    Found { version: String },
    Missing { install_hint: String },
}

/// One row of the board catalog (§3.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardEntry {
    pub name: String,
    /// The Arduino FQBN or the IDF chip target. For an Arduino board from a
    /// core that is not installed, this is empty: the index gives no FQBN
    /// until the core is installed.
    pub id: String,
    /// The Arduino core (platform) id, for example `arduino:avr`. `None` for IDF.
    pub core: Option<String>,
    /// False when the board's core is not installed. The picker shows the row
    /// grey and offers `arduino-cli core install <core>`.
    pub installed: bool,
}

/// One board menu option (§3.3), for example `UploadSpeed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardOption {
    pub key: String,
    pub label: String,
    /// `(value, label)` pairs, in the order the core gives them.
    pub values: Vec<(String, String)>,
    /// The default value of the core.
    pub selected: Option<String>,
}

/// One serial port (§3.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortEntry {
    /// A `/dev/cu.*` path on macOS.
    pub path: String,
    /// The USB product name, a matched board name, or the port kind.
    pub description: String,
    /// USB vendor id as `0xXXXX`.
    pub vid: Option<String>,
    /// USB product id as `0xXXXX`.
    pub pid: Option<String>,
    /// The FQBN that arduino-cli matched to this port, if any.
    pub matched_board: Option<String>,
}

/// The result of port auto-detection (§3.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PortChoice {
    Port(String),
    /// No port qualifies. The upload stops and the UI lists the candidates.
    None {
        candidates: Vec<PortEntry>,
    },
}

/// Input to a driver's build, upload, and monitor calls.
#[derive(Debug, Clone, Default)]
pub struct EmbeddedRequest {
    /// The project root from [`detect`].
    pub root: PathBuf,
    /// The active file.
    pub file: PathBuf,
    pub settings: EmbeddedSettings,
    /// The ESP-IDF install directory. When it is set, it overrides the path
    /// that the IDF driver got at construction. The Arduino driver ignores it.
    pub idf_path: Option<PathBuf>,
}

/// An upload failure (§3.6). Upload failures are not compiler diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadError {
    /// No port is set and auto-detection found no single port.
    NoPort { candidates: Vec<PortEntry> },
    /// The tool is not installed. The value is the install hint.
    ToolMissing(String),
    /// The tool ran and failed. `message` is one line from the §3.6 table, or
    /// `upload failed (exit N)`. `output` is the full tool output.
    Failed { message: String, output: String },
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UploadError::NoPort { candidates } if candidates.is_empty() => {
                write!(
                    f,
                    "No serial port found. Connect the board, then press Detect."
                )
            }
            UploadError::NoPort { candidates } => {
                let paths: Vec<&str> = candidates.iter().map(|p| p.path.as_str()).collect();
                write!(f, "Choose a port. Candidates: {}", paths.join(", "))
            }
            UploadError::ToolMissing(hint) => write!(f, "Tool not found. Install it: {hint}"),
            UploadError::Failed { message, .. } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for UploadError {}

/// A command for the app to run in a PTY (monitor, menuconfig). This is a
/// plain description, so the app and the tests can read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorCommand {
    /// An absolute path when the driver found the tool, else the bare name.
    pub program: String,
    pub args: Vec<String>,
    /// Variables to set on top of the app's environment.
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
}

/// One embedded tool chain (§2.2). The app and the engine use this trait only.
#[async_trait]
pub trait EmbeddedDriver: Send + Sync {
    fn id(&self) -> DriverId;
    /// The tool state. The first call can run the tool, so it can block for a
    /// few seconds. Later calls use the cached version.
    fn tool_status(&self) -> ToolStatus;
    /// The board catalog for the picker.
    async fn boards(&self) -> Vec<BoardEntry>;
    /// The menu options of one board. Empty for IDF.
    async fn board_options(&self, board: &str) -> Vec<BoardOption>;
    /// Build. Streams merged stdout and stderr to `out`.
    async fn build(&self, req: &EmbeddedRequest, out: &OutputSink) -> BuildResult;
    /// Make `compile_commands.json` in the build directory without a build
    /// (§3.10). Arduino runs `compile --only-compilation-database` and adds
    /// an entry per `.ino` file. IDF runs `idf.py reconfigure`. Streams the
    /// tool output to `out`. Err holds the cause in one line.
    async fn compile_database(
        &self,
        req: &EmbeddedRequest,
        out: &OutputSink,
    ) -> Result<(), String>;
    /// Flash the last build. An empty `port` runs [`resolve_port`] first.
    /// Give a resolved port, because the monitor needs the same port.
    async fn upload(
        &self,
        req: &EmbeddedRequest,
        port: &str,
        out: &OutputSink,
    ) -> Result<(), UploadError>;
    /// The serial monitor command. `port` must be a resolved port.
    fn monitor_command(&self, req: &EmbeddedRequest, port: &str) -> MonitorCommand;
    /// The configuration TUI (IDF menuconfig). `None` for Arduino.
    fn config_command(&self, req: &EmbeddedRequest) -> Option<MonitorCommand>;
    /// The build directory. `compile_commands.json` is in this directory.
    fn build_dir(&self, root: &Path) -> PathBuf;
    /// The size report of the last successful build of `root`.
    fn size_report(&self, root: &Path) -> Option<SizeReport>;
    /// The glob for `clangd --query-driver` (§3.10).
    fn query_driver_glob(&self) -> String;
}

/// Find the embedded project that owns `active_file` (§3.1).
///
/// The walk starts at the file's directory and goes up at most 8 levels. It
/// examines `home` and `/`, but does not go above them. In each directory the
/// IDF rule comes first, because an IDF project also has a CMakeLists.txt.
/// The first match wins. A file under `~/Library/Arduino15` or `~/.espressif`
/// is tool chain source, not a project, so the result for it is `None`.
pub fn detect(active_file: &Path, home: &Path) -> Option<(DriverId, PathBuf)> {
    if is_toolchain_path(active_file, home, None) {
        return None;
    }
    let mut dir = if active_file.is_dir() {
        active_file.to_path_buf()
    } else {
        active_file.parent()?.to_path_buf()
    };
    for _ in 0..MAX_DETECT_LEVELS {
        if is_idf_root(&dir) {
            return Some((DriverId::Idf, dir));
        }
        if is_arduino_root(&dir) {
            return Some((DriverId::Arduino, dir));
        }
        if dir == home || dir == Path::new("/") {
            break;
        }
        match dir.parent() {
            Some(parent) if parent != dir && !parent.as_os_str().is_empty() => {
                dir = parent.to_path_buf()
            }
            _ => break,
        }
    }
    None
}

fn is_idf_root(dir: &Path) -> bool {
    if dir.join("sdkconfig").is_file() || dir.join("sdkconfig.defaults").is_file() {
        return true;
    }
    std::fs::read(dir.join("CMakeLists.txt"))
        .map(|bytes| String::from_utf8_lossy(&bytes).contains("project.cmake"))
        .unwrap_or(false)
}

fn is_arduino_root(dir: &Path) -> bool {
    if dir.join("sketch.yaml").is_file() {
        return true;
    }
    match dir.file_name() {
        Some(name) => {
            let mut ino = name.to_os_string();
            ino.push(".ino");
            dir.join(ino).is_file()
        }
        None => false,
    }
}

/// Make the driver for `id`. The IDF driver uses `idf_path`, else
/// [`resolve_idf_path`] with no setting.
pub fn driver_for(id: DriverId, idf_path: Option<PathBuf>) -> Arc<dyn EmbeddedDriver> {
    match id {
        DriverId::Arduino => Arc::new(ArduinoDriver::new()),
        DriverId::Idf => Arc::new(IdfDriver::new(idf_path)),
    }
}

/// True when `path` is tool chain source (§3.8): under `<home>/Library/Arduino15`,
/// `<home>/.espressif`, or `idf_path`. The editor shows diagnostics in such a
/// file but does not open the file on click.
pub fn is_toolchain_path(path: &Path, home: &Path, idf_path: Option<&Path>) -> bool {
    let path = normalize(path);
    let under = |root: &Path| !root.as_os_str().is_empty() && path.starts_with(normalize(root));
    under(&home.join("Library/Arduino15"))
        || under(&home.join(".espressif"))
        || idf_path.is_some_and(under)
}

/// The ESP-IDF install directory (§2.3): the setting, then `$IDF_PATH`, then
/// `<home>/esp/esp-idf`. The first directory that exists wins.
pub fn resolve_idf_path(setting: Option<&Path>, home: &Path) -> Option<PathBuf> {
    let env = std::env::var_os("IDF_PATH").map(PathBuf::from);
    resolve_idf_path_from(setting, env.as_deref(), home)
}

fn resolve_idf_path_from(
    setting: Option<&Path>,
    env: Option<&Path>,
    home: &Path,
) -> Option<PathBuf> {
    [
        setting.map(Path::to_path_buf),
        env.map(Path::to_path_buf),
        Some(home.join("esp/esp-idf")),
    ]
    .into_iter()
    .flatten()
    .find(|p| !p.as_os_str().is_empty() && p.is_dir())
}

// ── Shared helpers ─────────────────────────────────────────────────────────

pub(crate) fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Remove `.` and resolve `..` without access to the disk.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => out.push(".."),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// GCC diagnostics from a tool log, with relative paths resolved against
/// `base` and normalized.
pub(crate) fn parse_diagnostics(output: &str, base: &Path) -> Vec<BuildError> {
    parse_compiler_errors(output, base)
        .into_iter()
        .map(|mut e| {
            e.file = normalize(&e.file);
            e
        })
        .collect()
}

/// A failed [`BuildResult`] with one error that names the cause.
pub(crate) fn failed_build(req: &EmbeddedRequest, message: String, start: Instant) -> BuildResult {
    BuildResult {
        success: false,
        executable: None,
        errors: vec![BuildError {
            file: req.file.clone(),
            line: 0,
            column: 0,
            message,
            severity: Severity::Error,
        }],
        duration: start.elapsed(),
        project_root: Some(req.root.clone()),
    }
}

/// Send a cyan engine notice to the build output.
pub(crate) fn notice(out: &OutputSink, tag: &str, text: &str) {
    let _ = out.send(format!("\x1b[36m[{tag}]\x1b[0m {text}\n"));
}

/// Send a red engine error to the build output.
pub(crate) fn error_line(out: &OutputSink, tag: &str, text: &str) {
    let _ = out.send(format!("\x1b[31m[{tag}]\x1b[0m {text}\n"));
}

/// Map an esptool or avrdude failure to one line (§3.6). The order matters:
/// esptool writes "A fatal error occurred: Failed to connect ... Timed out",
/// and that text must give the connect message.
pub(crate) fn upload_failure_message(output: &str, port: &str, exit_code: i32) -> String {
    if output.contains("Resource busy") {
        return format!(
            "Another program holds {port}. Close the Arduino IDE, a serial monitor, \
             or a script that reads the board."
        );
    }
    if !port.is_empty()
        && output
            .lines()
            .any(|l| l.contains("No such file or directory") && l.contains(port))
    {
        return format!("{port} is not present. Reconnect the board, then press Detect.");
    }
    if output.contains("Failed to connect") {
        return "The board did not enter download mode. Check the cable and the port. \
                Some boards need the BOOT button."
            .to_string();
    }
    if output.lines().any(|l| {
        l.contains("A fatal error occurred") && l.to_ascii_lowercase().contains("timed out")
    }) {
        return "The upload speed is too high for this board. Lower UploadSpeed.".to_string();
    }
    format!("upload failed (exit {exit_code})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn touch(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn driver_id_round_trip() {
        assert_eq!(DriverId::parse("arduino"), Some(DriverId::Arduino));
        assert_eq!(DriverId::parse(" IDF "), Some(DriverId::Idf));
        assert_eq!(DriverId::parse("cmake"), None);
        assert_eq!(DriverId::Arduino.as_str(), "arduino");
        assert_eq!(DriverId::Idf.as_str(), "idf");
    }

    #[test]
    fn detect_arduino_sketch_by_ino_name() {
        let home = tempfile::tempdir().unwrap();
        let sketch = home.path().join("projects/arduino/sketch_oct20a");
        let ino = sketch.join("sketch_oct20a.ino");
        touch(&ino, "void setup() {}\nvoid loop() {}\n");
        assert_eq!(detect(&ino, home.path()), Some((DriverId::Arduino, sketch)));
    }

    #[test]
    fn detect_arduino_sketch_yaml_from_subdir() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("p");
        touch(&root.join("sketch.yaml"), "default_fqbn: x:y:z\n");
        let file = root.join("src/util.cpp");
        touch(&file, "");
        assert_eq!(detect(&file, home.path()), Some((DriverId::Arduino, root)));
    }

    #[test]
    fn detect_idf_beats_arduino_in_same_dir() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("both");
        touch(&root.join("both.ino"), "");
        touch(
            &root.join("CMakeLists.txt"),
            "cmake_minimum_required(VERSION 3.16)\ninclude($ENV{IDF_PATH}/tools/cmake/project.cmake)\nproject(both)\n",
        );
        let file = root.join("main/main.c");
        touch(&file, "");
        // main/ has a component CMakeLists.txt without project.cmake.
        touch(
            &root.join("main/CMakeLists.txt"),
            "idf_component_register(SRCS main.c)\n",
        );
        assert_eq!(
            detect(&file, home.path()),
            Some((DriverId::Idf, root.clone()))
        );
        assert_eq!(
            detect(&root.join("both.ino"), home.path()),
            Some((DriverId::Idf, root))
        );
    }

    #[test]
    fn detect_idf_by_sdkconfig_files() {
        let home = tempfile::tempdir().unwrap();
        let a = home.path().join("a");
        touch(&a.join("sdkconfig"), "CONFIG_IDF_TARGET=\"esp32\"\n");
        touch(&a.join("main/x.c"), "");
        assert_eq!(
            detect(&a.join("main/x.c"), home.path()),
            Some((DriverId::Idf, a))
        );
        let b = home.path().join("b");
        touch(&b.join("sdkconfig.defaults"), "");
        touch(&b.join("x.c"), "");
        assert_eq!(
            detect(&b.join("x.c"), home.path()),
            Some((DriverId::Idf, b))
        );
    }

    #[test]
    fn detect_plain_cmake_project_is_not_embedded() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("host");
        touch(
            &root.join("CMakeLists.txt"),
            "project(host)\nadd_executable(host main.cpp)\n",
        );
        touch(&root.join("main.cpp"), "");
        assert_eq!(detect(&root.join("main.cpp"), home.path()), None);
    }

    #[test]
    fn detect_nearest_match_wins() {
        let home = tempfile::tempdir().unwrap();
        let outer = home.path().join("outer");
        touch(&outer.join("sdkconfig"), "");
        let inner = outer.join("inner");
        touch(&inner.join("inner.ino"), "");
        assert_eq!(
            detect(&inner.join("inner.ino"), home.path()),
            Some((DriverId::Arduino, inner))
        );
    }

    #[test]
    fn detect_stops_after_eight_levels() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("r");
        touch(&root.join("sketch.yaml"), "");
        // From r/d0/../d6 the walk examines d6, d5, ..., d0, then r: 8 directories.
        let mut seven = root.clone();
        for i in 0..7 {
            seven = seven.join(format!("d{i}"));
        }
        touch(&seven.join("f.cpp"), "");
        assert_eq!(
            detect(&seven.join("f.cpp"), home.path()),
            Some((DriverId::Arduino, root.clone()))
        );
        let eight = seven.join("d7");
        touch(&eight.join("f.cpp"), "");
        assert_eq!(detect(&eight.join("f.cpp"), home.path()), None);
    }

    #[test]
    fn detect_does_not_go_above_home() {
        let tmp = tempfile::tempdir().unwrap();
        // A marker above home must not match.
        touch(&tmp.path().join("sdkconfig"), "");
        let home = tmp.path().join("home");
        let file = home.join("projects/x/x.cpp");
        touch(&file, "");
        assert_eq!(detect(&file, &home), None);
    }

    #[test]
    fn detect_skips_toolchain_files() {
        let home = tempfile::tempdir().unwrap();
        let core = home
            .path()
            .join("Library/Arduino15/packages/esp32/tools/esp32-libs/3/esp32");
        touch(&core.join("sdkconfig"), "");
        touch(&core.join("include/a.h"), "");
        assert_eq!(detect(&core.join("include/a.h"), home.path()), None);
    }

    #[test]
    fn toolchain_paths() {
        let home = Path::new("/Users/u");
        let idf = Path::new("/Users/u/esp/esp-idf");
        assert!(is_toolchain_path(
            Path::new("/Users/u/Library/Arduino15/packages/esp32/hardware/esp32/3.3.12/cores/esp32/Arduino.h"),
            home,
            None
        ));
        assert!(is_toolchain_path(
            Path::new("/Users/u/.espressif/tools/xtensa-esp-elf/x/include/stdio.h"),
            home,
            None
        ));
        assert!(is_toolchain_path(
            Path::new("/Users/u/esp/esp-idf/components/log/log.c"),
            home,
            Some(idf)
        ));
        assert!(!is_toolchain_path(
            Path::new("/Users/u/esp/esp-idf/components/log/log.c"),
            home,
            None
        ));
        assert!(!is_toolchain_path(
            Path::new("/Users/u/projects/arduino/s/s.ino"),
            home,
            Some(idf)
        ));
        // A lexical `..` that leaves the tool chain does not count.
        assert!(!is_toolchain_path(
            Path::new("/Users/u/Library/Arduino15/../Arduino/s.ino"),
            home,
            None
        ));
        // A prefix of a directory name is not a parent directory.
        assert!(!is_toolchain_path(
            Path::new("/Users/u/.espressif2/x.h"),
            home,
            None
        ));
        // An empty IDF path matches nothing.
        assert!(!is_toolchain_path(
            Path::new("/Users/u/x.c"),
            home,
            Some(Path::new(""))
        ));
    }

    #[test]
    fn normalize_is_lexical() {
        assert_eq!(
            normalize(Path::new("/a/b/../c/./d")),
            PathBuf::from("/a/c/d")
        );
        assert_eq!(normalize(Path::new("/../a")), PathBuf::from("/a"));
        assert_eq!(normalize(Path::new("../a")), PathBuf::from("../a"));
    }

    #[test]
    fn idf_path_resolution_order() {
        let home = tempfile::tempdir().unwrap();
        let setting = home.path().join("custom-idf");
        let env = home.path().join("env-idf");
        let default = home.path().join("esp/esp-idf");
        assert_eq!(
            resolve_idf_path_from(Some(&setting), Some(&env), home.path()),
            None
        );
        fs::create_dir_all(&default).unwrap();
        assert_eq!(
            resolve_idf_path_from(Some(&setting), Some(&env), home.path()),
            Some(default.clone())
        );
        fs::create_dir_all(&env).unwrap();
        assert_eq!(
            resolve_idf_path_from(Some(&setting), Some(&env), home.path()),
            Some(env.clone())
        );
        fs::create_dir_all(&setting).unwrap();
        assert_eq!(
            resolve_idf_path_from(Some(&setting), Some(&env), home.path()),
            Some(setting)
        );
        assert_eq!(
            resolve_idf_path_from(Some(Path::new("")), None, home.path()),
            Some(default)
        );
    }

    const PORT: &str = "/dev/cu.usbserial-110";

    #[test]
    fn upload_error_resource_busy() {
        let out = "Serial port /dev/cu.usbserial-110\nA fatal error occurred: Could not open /dev/cu.usbserial-110, the port is busy or doesn't exist.\n([Errno 16] could not open port /dev/cu.usbserial-110: [Errno 16] Resource busy: '/dev/cu.usbserial-110')\n";
        assert_eq!(
            upload_failure_message(out, PORT, 2),
            "Another program holds /dev/cu.usbserial-110. Close the Arduino IDE, a serial monitor, or a script that reads the board."
        );
    }

    #[test]
    fn upload_error_failed_to_connect_beats_timed_out() {
        let out = "Connecting......................................\nA fatal error occurred: Failed to connect to ESP32: Timed out waiting for packet header\n";
        assert_eq!(
            upload_failure_message(out, PORT, 2),
            "The board did not enter download mode. Check the cable and the port. Some boards need the BOOT button."
        );
    }

    #[test]
    fn upload_error_port_missing() {
        let out = "A fatal error occurred: Could not open /dev/cu.usbserial-110, the port doesn't exist\n[Errno 2] could not open port /dev/cu.usbserial-110: [Errno 2] No such file or directory: '/dev/cu.usbserial-110'\n";
        assert_eq!(
            upload_failure_message(out, PORT, 2),
            "/dev/cu.usbserial-110 is not present. Reconnect the board, then press Detect."
        );
        // The same text about another file does not name the port.
        let other = "cannot open file.bin: No such file or directory\n";
        assert_eq!(
            upload_failure_message(other, PORT, 1),
            "upload failed (exit 1)"
        );
    }

    #[test]
    fn upload_error_fatal_timeout() {
        let out = "Writing at 0x00010000... (3 %)\nA fatal error occurred: Packet content transfer stopped (received 8 bytes) or timed out\n";
        assert_eq!(
            upload_failure_message(out, PORT, 2),
            "The upload speed is too high for this board. Lower UploadSpeed."
        );
    }

    #[test]
    fn upload_error_generic() {
        assert_eq!(
            upload_failure_message(
                "avrdude: stk500_recv(): programmer is not responding\n",
                PORT,
                1
            ),
            "upload failed (exit 1)"
        );
    }

    #[test]
    fn diagnostics_are_normalized() {
        let log = "../main/app.c:10:5: error: 'x' undeclared (first use in this function)\n";
        let errs = parse_diagnostics(log, Path::new("/p/build"));
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].file, PathBuf::from("/p/main/app.c"));
        assert_eq!(errs[0].line, 10);
    }
}
