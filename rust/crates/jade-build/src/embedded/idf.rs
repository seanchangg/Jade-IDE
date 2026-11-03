//! The ESP-IDF driver: `idf.py` with the environment of `<idf>/export.sh`
//! (§3.2, §3.5 to §3.7, §3.9).

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use regex::Regex;
use serde_json::Value;

use super::process::{find_program, run_capture, run_capture_blocking, run_streaming, Env};
use super::{
    error_line, failed_build, home_dir, notice, parse_diagnostics, ports, resolve_idf_path,
    upload_failure_message, BoardEntry, BoardOption, DriverId, EmbeddedDriver, EmbeddedRequest,
    MonitorCommand, ToolStatus, UploadError,
};
use crate::compile::OutputSink;
use crate::types::{BuildResult, SizeReport};

const INSTALL_HINT: &str =
    "https://docs.espressif.com/projects/esp-idf/en/stable/esp32/get-started/";
const BUILD_DIR_NAME: &str = "build";
const TAG: &str = "idf";
/// `export.sh` can install Python packages on its first run, so the limit is long.
const ENV_TIMEOUT: Duration = Duration::from_secs(300);
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);
const SIZE_TIMEOUT: Duration = Duration::from_secs(300);
/// The marker before the `env -0` dump. Text that a login profile writes to
/// stdout comes before it, so the parser can skip that text.
const ENV_MARK: &str = "__JADE_ENV_BEGIN__";
/// Variables that belong to the capture shell, not to ESP-IDF. The PTY sets
/// its own terminal variables.
const ENV_SKIP: &[&str] = &["PWD", "OLDPWD", "SHLVL", "_", "TERM", "COLUMNS", "LINES"];

type EnvCache = Mutex<HashMap<PathBuf, Arc<Env>>>;

/// The `idf.py` driver. Keep one instance for the session: it caches the
/// exported environment, the tool version, and the size report of each root.
pub struct IdfDriver {
    idf_path: Option<PathBuf>,
    env_cache: Arc<EnvCache>,
    version: OnceLock<String>,
    sizes: Mutex<HashMap<PathBuf, SizeReport>>,
}

impl IdfDriver {
    /// `idf_path` is the ESP-IDF directory. `None` uses [`resolve_idf_path`].
    pub fn new(idf_path: Option<PathBuf>) -> Self {
        let idf_path = idf_path
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| resolve_idf_path(None, &home_dir()));
        IdfDriver {
            idf_path,
            env_cache: Arc::new(Mutex::new(HashMap::new())),
            version: OnceLock::new(),
            sizes: Mutex::new(HashMap::new()),
        }
    }

    /// The request's IDF path, else the driver's. Only a path with
    /// `export.sh` counts.
    fn idf_for(&self, req: Option<&EmbeddedRequest>) -> Option<PathBuf> {
        req.and_then(|r| r.idf_path.clone())
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| self.idf_path.clone())
            .filter(|p| p.join("export.sh").is_file())
    }

    /// The exported environment. This blocks on the first call for a path.
    fn env_blocking(&self, idf: &Path) -> Option<Arc<Env>> {
        env_for(&self.env_cache, idf)
    }

    async fn env_async(&self, idf: &Path) -> Option<Arc<Env>> {
        let cache = self.env_cache.clone();
        let idf = idf.to_path_buf();
        tokio::task::spawn_blocking(move || env_for(&cache, &idf))
            .await
            .ok()
            .flatten()
    }

    /// The IDF path, the environment, and the `idf.py` path, or the reason
    /// that they are not available.
    async fn tool(
        &self,
        req: Option<&EmbeddedRequest>,
    ) -> Result<(PathBuf, Arc<Env>, PathBuf), String> {
        let Some(idf) = self.idf_for(req) else {
            return Err(format!(
                "ESP-IDF not found. Set idfPath, set $IDF_PATH, or install it to ~/esp/esp-idf: {INSTALL_HINT}"
            ));
        };
        let Some(env) = self.env_async(&idf).await else {
            return Err(format!(
                "Could not load the ESP-IDF environment from {}. Run install.sh in that directory: {INSTALL_HINT}",
                idf.join("export.sh").display()
            ));
        };
        let prog = idf_py(&env, &idf);
        Ok((idf, env, prog))
    }

    /// A PTY command for `idf.py <args>`. Without IDF, the program is the bare name.
    fn pty_command(&self, req: &EmbeddedRequest, args: Vec<String>) -> MonitorCommand {
        let (program, env) = match self.idf_for(Some(req)) {
            Some(idf) => match self.env_blocking(&idf) {
                Some(env) => (
                    idf_py(&env, &idf).to_string_lossy().into_owned(),
                    env.as_ref().clone(),
                ),
                None => (
                    idf.join("tools/idf.py").to_string_lossy().into_owned(),
                    Vec::new(),
                ),
            },
            None => ("idf.py".to_string(), Vec::new()),
        };
        MonitorCommand {
            program,
            args,
            env,
            cwd: req.root.clone(),
        }
    }
}

#[async_trait]
impl EmbeddedDriver for IdfDriver {
    fn id(&self) -> DriverId {
        DriverId::Idf
    }

    fn tool_status(&self) -> ToolStatus {
        let missing = || ToolStatus::Missing {
            install_hint: INSTALL_HINT.to_string(),
        };
        let Some(idf) = self.idf_for(None) else {
            return missing();
        };
        if let Some(v) = self.version.get() {
            return ToolStatus::Found { version: v.clone() };
        }
        // Only a found tool is cached, so a repair during the session shows.
        let Some(env) = self.env_blocking(&idf) else {
            return missing();
        };
        let prog = idf_py(&env, &idf);
        let version = run_capture_blocking(&prog, &["--version".to_string()], &env, QUERY_TIMEOUT)
            .filter(|c| c.code == 0)
            .and_then(|c| parse_version(&c.stdout))
            .unwrap_or_else(|| "unknown".to_string());
        ToolStatus::Found {
            version: self.version.get_or_init(|| version).clone(),
        }
    }

    async fn boards(&self) -> Vec<BoardEntry> {
        let Ok((_, env, prog)) = self.tool(None).await else {
            return Vec::new();
        };
        run_capture(
            &prog,
            &["--list-targets".to_string()],
            None,
            &env,
            QUERY_TIMEOUT,
        )
        .await
        .filter(|c| c.code == 0)
        .map(|c| parse_targets(&c.stdout))
        .unwrap_or_default()
    }

    async fn board_options(&self, _board: &str) -> Vec<BoardOption> {
        // IDF options live in sdkconfig. Configure opens menuconfig for them.
        Vec::new()
    }

    async fn build(&self, req: &EmbeddedRequest, out: &OutputSink) -> BuildResult {
        let start = Instant::now();
        let (_, env, prog) = match self.tool(Some(req)).await {
            Ok(t) => t,
            Err(msg) => {
                error_line(out, TAG, &msg);
                return failed_build(req, msg, start);
            }
        };
        let root = &req.root;
        let build_dir = self.build_dir(root);
        let fail = |log: &str| BuildResult {
            success: false,
            executable: None,
            errors: parse_diagnostics(log, &build_dir),
            duration: start.elapsed(),
            project_root: Some(root.clone()),
        };

        let board = req.settings.board.trim();
        if !board.is_empty() && needs_set_target(root, board) {
            let args = set_target_args(root, board);
            notice(out, TAG, &format!("idf.py {}", args.join(" ")));
            let (code, log) = run_streaming(&prog, &args, root, &env, out).await;
            if code != 0 {
                return fail(&log);
            }
        }

        let args = build_args(root);
        notice(out, TAG, &format!("idf.py {}", args.join(" ")));
        let (code, log) = run_streaming(&prog, &args, root, &env, out).await;
        if code != 0 {
            return fail(&log);
        }

        let args = size_args(root);
        let report = run_capture(&prog, &args, Some(root), &env, SIZE_TIMEOUT)
            .await
            .filter(|c| c.code == 0)
            .and_then(|c| parse_size(&c.stdout, &log));
        {
            let mut sizes = self.sizes.lock().unwrap();
            match report {
                Some(r) => sizes.insert(root.clone(), r),
                None => sizes.remove(root),
            };
        }

        BuildResult {
            success: true,
            executable: find_elf(&build_dir),
            errors: parse_diagnostics(&log, &build_dir),
            duration: start.elapsed(),
            project_root: Some(root.clone()),
        }
    }

    async fn compile_database(
        &self,
        req: &EmbeddedRequest,
        out: &OutputSink,
    ) -> Result<(), String> {
        let (_, env, prog) = self.tool(Some(req)).await?;
        let root = &req.root;
        let board = req.settings.board.trim();
        // `set-target` configures the project, which writes the database.
        let args = if !board.is_empty() && needs_set_target(root, board) {
            set_target_args(root, board)
        } else {
            reconfigure_args(root)
        };
        notice(out, TAG, &format!("idf.py {}", args.join(" ")));
        let (code, _) = run_streaming(&prog, &args, root, &env, out).await;
        if code != 0 {
            return Err(format!("idf.py {} exited with {code}", args[2]));
        }
        Ok(())
    }

    async fn upload(
        &self,
        req: &EmbeddedRequest,
        port: &str,
        out: &OutputSink,
    ) -> Result<(), UploadError> {
        let (_, env, prog) = match self.tool(Some(req)).await {
            Ok(t) => t,
            Err(msg) => {
                error_line(out, TAG, &msg);
                return Err(UploadError::ToolMissing(INSTALL_HINT.to_string()));
            }
        };
        let port = ports::resolve_port(port, &req.settings.board).await?;
        let args = flash_args(&req.root, &port);
        notice(out, TAG, &format!("idf.py {}", args.join(" ")));
        let (code, output) = run_streaming(&prog, &args, &req.root, &env, out).await;
        if code == 0 {
            return Ok(());
        }
        let message = upload_failure_message(&output, &port, code);
        error_line(out, TAG, &message);
        Err(UploadError::Failed { message, output })
    }

    /// `idf.py -C <root> -p <port> monitor`. The IDF monitor takes its baud
    /// rate from sdkconfig, so `monitorBaud` does not apply.
    fn monitor_command(&self, req: &EmbeddedRequest, port: &str) -> MonitorCommand {
        self.pty_command(req, monitor_args(&req.root, port))
    }

    fn config_command(&self, req: &EmbeddedRequest) -> Option<MonitorCommand> {
        Some(self.pty_command(req, menuconfig_args(&req.root)))
    }

    fn build_dir(&self, root: &Path) -> PathBuf {
        root.join(BUILD_DIR_NAME)
    }

    fn size_report(&self, root: &Path) -> Option<SizeReport> {
        self.sizes.lock().unwrap().get(root).copied()
    }

    fn query_driver_glob(&self) -> String {
        home_dir()
            .join(".espressif/tools/*/*/*/bin/*")
            .to_string_lossy()
            .into_owned()
    }
}

// ── Environment ────────────────────────────────────────────────────────────

/// Get the cached environment for `idf`, or capture it. A failure is not
/// cached, so a repaired install works without a restart.
fn env_for(cache: &EnvCache, idf: &Path) -> Option<Arc<Env>> {
    let mut map = cache.lock().unwrap();
    if let Some(env) = map.get(idf) {
        return Some(env.clone());
    }
    let env = Arc::new(capture_env(idf)?);
    map.insert(idf.to_path_buf(), env.clone());
    Some(env)
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

/// Source `<idf>/export.sh` in a bash login shell and capture the result.
fn capture_env(idf: &Path) -> Option<Env> {
    let script = format!(
        "source {} >/dev/null 2>&1 && printf '{ENV_MARK}\\0' && env -0",
        shell_quote(&idf.join("export.sh"))
    );
    let mut cmd = std::process::Command::new("/bin/bash");
    cmd.arg("-lc")
        .arg(script)
        .current_dir(idf)
        .stdin(std::process::Stdio::null());
    let output = crate::util::output_with_timeout(cmd, ENV_TIMEOUT)?;
    if !output.status.success() {
        return None;
    }
    let env = parse_env0(&output.stdout);
    env.iter().any(|(k, _)| k == "PATH").then_some(env)
}

/// Parse `env -0` output: `KEY=VALUE` entries split by NUL. Text before the
/// marker is skipped. Shell-only variables and exported functions are dropped.
fn parse_env0(raw: &[u8]) -> Env {
    let text = String::from_utf8_lossy(raw);
    let mark = format!("{ENV_MARK}\0");
    let body = match text.find(&mark) {
        Some(i) => &text[i + mark.len()..],
        None => &text[..],
    };
    body.split('\0')
        .filter_map(|entry| {
            let (k, v) = entry.split_once('=')?;
            let skip = k.is_empty()
                || k.contains(char::is_whitespace)
                || k.starts_with("BASH_FUNC_")
                || ENV_SKIP.contains(&k);
            (!skip).then(|| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// `idf.py` on the exported PATH, else `<idf>/tools/idf.py`.
fn idf_py(env: &[(String, String)], idf: &Path) -> PathBuf {
    let fallback = idf.join("tools/idf.py");
    let path_var = env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| OsString::from(v));
    find_program(
        "idf.py",
        path_var.as_deref(),
        std::slice::from_ref(&fallback),
    )
    .unwrap_or(fallback)
}

// ── Pure helpers ───────────────────────────────────────────────────────────

fn root_arg(root: &Path) -> [String; 2] {
    ["-C".into(), root.to_string_lossy().into_owned()]
}

fn set_target_args(root: &Path, board: &str) -> Vec<String> {
    let mut a = root_arg(root).to_vec();
    a.extend(["set-target".into(), board.to_string()]);
    a
}

fn build_args(root: &Path) -> Vec<String> {
    let mut a = root_arg(root).to_vec();
    a.push("build".into());
    a
}

/// `reconfigure` runs the CMake configure step only. It writes
/// `build/compile_commands.json` without a build (§3.10).
fn reconfigure_args(root: &Path) -> Vec<String> {
    let mut a = root_arg(root).to_vec();
    a.push("reconfigure".into());
    a
}

fn size_args(root: &Path) -> Vec<String> {
    let mut a = root_arg(root).to_vec();
    a.extend(["size".into(), "--format".into(), "json".into()]);
    a
}

fn flash_args(root: &Path, port: &str) -> Vec<String> {
    let mut a = root_arg(root).to_vec();
    a.extend(["-p".into(), port.to_string(), "flash".into()]);
    a
}

fn monitor_args(root: &Path, port: &str) -> Vec<String> {
    let mut a = root_arg(root).to_vec();
    a.extend(["-p".into(), port.to_string(), "monitor".into()]);
    a
}

fn menuconfig_args(root: &Path) -> Vec<String> {
    let mut a = root_arg(root).to_vec();
    a.push("menuconfig".into());
    a
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The current chip target: `CONFIG_IDF_TARGET` in `<root>/sdkconfig`, else
/// `target` in `<root>/build/project_description.json`.
fn read_idf_target(root: &Path) -> Option<String> {
    if let Ok(text) = std::fs::read_to_string(root.join("sdkconfig")) {
        for line in text.lines() {
            if let Some(v) = line.trim().strip_prefix("CONFIG_IDF_TARGET=") {
                return Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    read_json(&root.join(BUILD_DIR_NAME).join("project_description.json"))?
        .get("target")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// True when `set-target` must run: the project shows another target, or
/// shows none yet.
fn needs_set_target(root: &Path, board: &str) -> bool {
    read_idf_target(root).as_deref() != Some(board)
}

/// The `.elf`: `app_elf` from `project_description.json`, else
/// `<project_name>.elf`, else the first `.elf` in the build directory.
fn find_elf(build_dir: &Path) -> Option<PathBuf> {
    if let Some(desc) = read_json(&build_dir.join("project_description.json")) {
        let named = desc
            .get("app_elf")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                desc.get("project_name")
                    .and_then(Value::as_str)
                    .map(|n| format!("{n}.elf"))
            });
        if let Some(elf) = named.map(|n| build_dir.join(n)).filter(|p| p.is_file()) {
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

/// `idf.py --version` prints `ESP-IDF v5.3.1`.
fn parse_version(stdout: &str) -> Option<String> {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines
        .iter()
        .rev()
        .find(|l| l.contains("ESP-IDF"))
        .or(lines.last())
        .map(|l| l.to_string())
}

/// `idf.py --list-targets` prints one chip target on each line.
fn parse_targets(stdout: &str) -> Vec<BoardEntry> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && l.starts_with(|c: char| c.is_ascii_lowercase())
                && l.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
        .map(|t| BoardEntry {
            name: t.to_string(),
            id: t.to_string(),
            core: None,
            installed: true,
        })
        .collect()
}

static APP_PARTITION_RE: LazyLock<Regex> = LazyLock::new(|| {
    // From the build: `app.bin binary size 0x2b6c0 bytes. Smallest app
    // partition is 0x100000 bytes. 0xd4940 bytes (83%) free.`
    Regex::new(
        r"binary size (0x[0-9a-fA-F]+) bytes\. Smallest app partition is (0x[0-9a-fA-F]+) bytes",
    )
    .unwrap()
});

fn hex(s: &str) -> Option<u64> {
    u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()
}

/// The first JSON object in a log. `idf.py` writes progress lines before it.
fn first_json_object(text: &str) -> Option<Value> {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with('{') {
            let mut it = serde_json::Deserializer::from_str(&text[offset..]).into_iter::<Value>();
            if let Some(Ok(v)) = it.next() {
                if v.is_object() {
                    return Some(v);
                }
            }
        }
        offset += line.len();
    }
    None
}

/// RAM used, RAM total, and image size from the JSON of `idf.py size`.
/// Two shapes exist. The legacy `idf_size.py` has flat keys (`used_dram`,
/// `dram_total` or `available_dram`, `total_size`). The newer esp-idf-size
/// has `memory_types`, an object or an array with `used` and `size`. RAM is
/// the DRAM region plus the DIRAM region (chips with shared IRAM and DRAM).
fn ram_and_image(v: &Value) -> Option<(u64, u64, Option<u64>)> {
    let num = |k: &str| v.get(k).and_then(Value::as_u64);
    if num("used_dram").is_some() || num("used_diram").is_some() {
        let region = |p: &str| -> (u64, u64) {
            let used = num(&format!("used_{p}")).unwrap_or(0);
            let total = num(&format!("{p}_total"))
                .or_else(|| num(&format!("available_{p}")).map(|a| used + a))
                .or_else(|| num(&format!("{p}_remain")).map(|r| used + r))
                .unwrap_or(0);
            (used, total)
        };
        let (du, dt) = region("dram");
        let (iu, it) = region("diram");
        return Some((du + iu, dt + it, num("total_size")));
    }
    let types = v.get("memory_types").or_else(|| v.get("layout"))?;
    let entries: Vec<(String, &Value)> = match types {
        Value::Object(m) => m.iter().map(|(k, e)| (k.clone(), e)).collect(),
        Value::Array(a) => a
            .iter()
            .filter_map(|e| Some((e.get("name")?.as_str()?.to_string(), e)))
            .collect(),
        _ => return None,
    };
    let (mut used, mut total, mut flash) = (0u64, 0u64, 0u64);
    let mut found = false;
    for (name, e) in entries {
        let get = |k: &str| e.get(k).and_then(Value::as_u64).unwrap_or(0);
        let upper = name.to_ascii_uppercase();
        if upper == "DRAM" || upper == "DIRAM" {
            found = true;
            used += get("used");
            total += if get("size") > 0 {
                get("size")
            } else {
                get("total")
            };
        } else if upper.starts_with("FLASH") {
            flash += get("used");
        }
    }
    let image = num("image_size").or((flash > 0).then_some(flash));
    found.then_some((used, total, image))
}

/// Make a [`SizeReport`] from the `idf.py size --format json` output and the
/// build log. The build log gives the flash use and the app partition size.
/// `None` when the JSON has no known shape.
fn parse_size(size_stdout: &str, build_log: &str) -> Option<SizeReport> {
    let v = first_json_object(size_stdout)?;
    let (ram_used, ram_total, image) = ram_and_image(&v)?;
    let partition = APP_PARTITION_RE
        .captures_iter(build_log)
        .last()
        .and_then(|c| Some((hex(&c[1])?, hex(&c[2])?)));
    let flash_used = partition.map(|p| p.0).or(image)?;
    Some(SizeReport {
        flash_used,
        flash_total: partition.map(|p| p.1).unwrap_or(0),
        ram_used,
        ram_total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env0_parse() {
        let mut raw = b"Welcome to bash\nPATH=/bad\n".to_vec();
        raw.extend_from_slice(format!("{ENV_MARK}\0").as_bytes());
        raw.extend_from_slice(
            b"PATH=/Users/u/.espressif/python_env/idf5.3_py3.12_env/bin:/Users/u/esp/esp-idf/tools:/usr/bin\0\
              IDF_PATH=/Users/u/esp/esp-idf\0\
              MULTI=line one\nline two\0\
              EMPTY=\0\
              PWD=/tmp\0SHLVL=2\0_=/usr/bin/env\0TERM=dumb\0\
              BASH_FUNC_x%%=() {  echo; }\0\
              noequals\0",
        );
        let env = parse_env0(&raw);
        let get = |k: &str| {
            env.iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("PATH"), Some("/Users/u/.espressif/python_env/idf5.3_py3.12_env/bin:/Users/u/esp/esp-idf/tools:/usr/bin"));
        assert_eq!(get("IDF_PATH"), Some("/Users/u/esp/esp-idf"));
        assert_eq!(get("MULTI"), Some("line one\nline two"));
        assert_eq!(get("EMPTY"), Some(""));
        for k in ["PWD", "SHLVL", "_", "TERM", "BASH_FUNC_x%%", "noequals"] {
            assert_eq!(get(k), None, "{k}");
        }
        assert_eq!(env.len(), 4);
        // Without the marker, the whole text is parsed.
        assert_eq!(
            parse_env0(b"A=1\0B=2\0"),
            vec![("A".into(), "1".into()), ("B".into(), "2".into())]
        );
    }

    #[test]
    fn shell_quote_escapes_quotes() {
        assert_eq!(
            shell_quote(Path::new("/a b/it's/export.sh")),
            r"'/a b/it'\''s/export.sh'"
        );
    }

    #[test]
    fn idf_py_lookup_falls_back_to_tools_dir() {
        let env = vec![("PATH".to_string(), "/nonexistent".to_string())];
        assert_eq!(
            idf_py(&env, Path::new("/x/esp-idf")),
            PathBuf::from("/x/esp-idf/tools/idf.py")
        );
    }

    #[test]
    fn command_args() {
        let root = Path::new("/p/hello_world");
        assert_eq!(
            set_target_args(root, "esp32"),
            ["-C", "/p/hello_world", "set-target", "esp32"]
        );
        assert_eq!(build_args(root), ["-C", "/p/hello_world", "build"]);
        assert_eq!(reconfigure_args(root), ["-C", "/p/hello_world", "reconfigure"]);
        assert_eq!(
            size_args(root),
            ["-C", "/p/hello_world", "size", "--format", "json"]
        );
        assert_eq!(
            flash_args(root, "/dev/cu.usbserial-110"),
            [
                "-C",
                "/p/hello_world",
                "-p",
                "/dev/cu.usbserial-110",
                "flash"
            ]
        );
        assert_eq!(
            monitor_args(root, "/dev/cu.usbserial-110"),
            [
                "-C",
                "/p/hello_world",
                "-p",
                "/dev/cu.usbserial-110",
                "monitor"
            ]
        );
        assert_eq!(
            menuconfig_args(root),
            ["-C", "/p/hello_world", "menuconfig"]
        );
    }

    #[test]
    fn pty_commands_without_idf() {
        let driver = IdfDriver {
            idf_path: None,
            env_cache: Arc::new(Mutex::new(HashMap::new())),
            version: OnceLock::new(),
            sizes: Mutex::new(HashMap::new()),
        };
        let req = EmbeddedRequest {
            root: PathBuf::from("/p/hello_world"),
            idf_path: Some(PathBuf::from("/nonexistent/esp-idf")),
            ..Default::default()
        };
        let mon = driver.monitor_command(&req, "/dev/cu.usbserial-110");
        assert_eq!(mon.program, "idf.py");
        assert_eq!(mon.args.last().map(String::as_str), Some("monitor"));
        assert_eq!(mon.cwd, req.root);
        let cfg = driver.config_command(&req).unwrap();
        assert_eq!(cfg.args, ["-C", "/p/hello_world", "menuconfig"]);
        assert_eq!(
            driver.build_dir(&req.root),
            PathBuf::from("/p/hello_world/build")
        );
        assert!(driver
            .query_driver_glob()
            .ends_with(".espressif/tools/*/*/*/bin/*"));
        assert!(matches!(driver.tool_status(), ToolStatus::Missing { .. }));
    }

    #[test]
    fn target_detection() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(read_idf_target(root), None);
        assert!(needs_set_target(root, "esp32"));
        std::fs::create_dir_all(root.join("build")).unwrap();
        std::fs::write(
            root.join("build/project_description.json"),
            r#"{"target": "esp32s3"}"#,
        )
        .unwrap();
        assert_eq!(read_idf_target(root).as_deref(), Some("esp32s3"));
        // sdkconfig wins over the build description.
        std::fs::write(
            root.join("sdkconfig"),
            "# comment\nCONFIG_IDF_TARGET_ARCH_XTENSA=y\nCONFIG_IDF_TARGET=\"esp32\"\n",
        )
        .unwrap();
        assert_eq!(read_idf_target(root).as_deref(), Some("esp32"));
        assert!(!needs_set_target(root, "esp32"));
        assert!(needs_set_target(root, "esp32c3"));
    }

    #[test]
    fn elf_from_project_description() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("build");
        std::fs::create_dir_all(&build).unwrap();
        assert_eq!(find_elf(&build), None);
        std::fs::write(build.join("a.elf"), b"").unwrap();
        assert_eq!(find_elf(&build), Some(build.join("a.elf")));
        std::fs::write(build.join("hello_world.elf"), b"").unwrap();
        std::fs::write(
            build.join("project_description.json"),
            r#"{"project_name": "hello_world"}"#,
        )
        .unwrap();
        assert_eq!(find_elf(&build), Some(build.join("hello_world.elf")));
        std::fs::write(build.join("app.elf"), b"").unwrap();
        std::fs::write(
            build.join("project_description.json"),
            r#"{"project_name": "hello_world", "app_elf": "app.elf"}"#,
        )
        .unwrap();
        assert_eq!(find_elf(&build), Some(build.join("app.elf")));
    }

    #[test]
    fn version_and_targets() {
        assert_eq!(
            parse_version("ESP-IDF v5.3.1\n").as_deref(),
            Some("ESP-IDF v5.3.1")
        );
        let targets = parse_targets("esp32\nesp32s2\nesp32c3\nesp32s3\nesp32c2\nesp32c6\nesp32h2\nesp32p4\n\nWARNING: Python 3.8 is old\n");
        let ids: Vec<&str> = targets.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "esp32", "esp32s2", "esp32c3", "esp32s3", "esp32c2", "esp32c6", "esp32h2",
                "esp32p4"
            ]
        );
        assert!(targets
            .iter()
            .all(|b| b.installed && b.core.is_none() && b.name == b.id));
    }

    const BUILD_LOG: &str = "[1012/1013] Generating binary image from built executable\n\
        esptool.py v4.8.1\n\
        Generated /p/hello_world/build/hello_world.bin\n\
        [1013/1013] cd /p/hello_world/build/esp-idf/esptool_py && python check_sizes.py --offset 0x8000 partition --type app /p/hello_world/build/partition_table/partition-table.bin /p/hello_world/build/hello_world.bin\n\
        hello_world.bin binary size 0x2b6c0 bytes. Smallest app partition is 0x100000 bytes. 0xd4940 bytes (83%) free.\n";

    #[test]
    fn size_legacy_json() {
        let stdout = "Executing action: size\nRunning ninja in directory /p/hello_world/build\n{\n  \"dram_data\": 9324,\n  \"dram_bss\": 8296,\n  \"used_dram\": 17620,\n  \"dram_total\": 180736,\n  \"used_iram\": 38932,\n  \"iram_total\": 131072,\n  \"flash_code\": 80802,\n  \"flash_rodata\": 31108,\n  \"total_size\": 168362\n}\n";
        assert_eq!(
            parse_size(stdout, BUILD_LOG),
            Some(SizeReport {
                flash_used: 0x2b6c0,
                flash_total: 0x100000,
                ram_used: 17620,
                ram_total: 180736
            })
        );
        // An older form with `available_dram`, and no partition line.
        let old = r#"{"used_dram": 100, "available_dram": 900, "total_size": 5000}"#;
        assert_eq!(
            parse_size(old, ""),
            Some(SizeReport {
                flash_used: 5000,
                flash_total: 0,
                ram_used: 100,
                ram_total: 1000
            })
        );
    }

    #[test]
    fn size_new_json() {
        let stdout = r#"{
          "version": "1.1", "target": "esp32c3", "image_size": 150000,
          "memory_types": {
            "Flash Code": {"size": 8388608, "used": 90000},
            "Flash Data": {"size": 8388608, "used": 30000},
            "DIRAM": {"size": 321296, "used": 60000},
            "IRAM": {"size": 16384, "used": 16384}
          }
        }"#;
        assert_eq!(
            parse_size(stdout, ""),
            Some(SizeReport {
                flash_used: 150000,
                flash_total: 0,
                ram_used: 60000,
                ram_total: 321296
            })
        );
        let array = r#"{"layout": [{"name": "DRAM", "total": 180736, "used": 11316}, {"name": "Flash Code", "used": 80000}]}"#;
        assert_eq!(
            parse_size(array, BUILD_LOG),
            Some(SizeReport {
                flash_used: 0x2b6c0,
                flash_total: 0x100000,
                ram_used: 11316,
                ram_total: 180736
            })
        );
    }

    #[test]
    fn size_bad_json_is_none() {
        assert_eq!(
            parse_size("ninja: error: unknown target 'size'\n", BUILD_LOG),
            None
        );
        assert_eq!(parse_size("{\"something\": 1}", BUILD_LOG), None);
    }
}
