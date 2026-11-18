//! Python files (docs/python-mode.md): which interpreter runs a file, the
//! syntax check that Build does, and the traceback reader.
//!
//! A Python file has no build step. Build compiles the file to bytecode in
//! memory, so a syntax error shows as a build error and nothing is written to
//! disk (no `__pycache__`). Run starts the interpreter on the file through the
//! same [`crate::BuildEngine::run`] path as a native program, without the
//! dylib injection.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

use regex::Regex;

use crate::compile::OutputSink;
use crate::embedded::{error_line, notice};
use crate::types::{BuildError, BuildResult, Severity};
use crate::venv::find_python3;

const TAG: &str = "python";

/// The check program. It prints one `file:line:column: message` line, so the
/// parser does not depend on the traceback layout of a Python version.
const CHECK: &str = r#"
import sys
f = sys.argv[1]
try:
    compile(open(f, 'rb').read(), f, 'exec')
except SyntaxError as e:
    sys.stderr.write('%s:%s:%s: %s\n' % (e.filename or f, e.lineno or 1, e.offset or 1, e.msg))
    sys.exit(1)
"#;

/// The interpreter for a file in `root`: `JADE_PYTHON` (must exist), then the
/// virtual environment of the project (`.venv`, then `venv`), then the first
/// `python3` that [`find_python3`] gives.
pub fn interpreter(root: &Path) -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("JADE_PYTHON") {
        if !explicit.is_empty() && Path::new(&explicit).exists() {
            return Some(PathBuf::from(explicit));
        }
    }
    for dir in [".venv", "venv"] {
        let candidate = root.join(dir).join("bin/python");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    find_python3()
}

/// The virtual environment of the project (`.venv`, then `venv`), if one
/// exists.
pub fn project_venv(root: &Path) -> Option<PathBuf> {
    [".venv", "venv"]
        .iter()
        .map(|dir| root.join(dir))
        .find(|dir| dir.join("bin/python").is_file())
}

/// The language server programs that Jade can drive, best first.
pub const LANGUAGE_SERVERS: [&str; 3] = ["basedpyright-langserver", "pyright-langserver", "pylsp"];

/// The Python language server for a project in `root`, as `(program, name)`
/// with `name` from [`LANGUAGE_SERVERS`]. `JADE_PYTHON_LSP` (must exist) wins.
/// Then the search covers the project venv, the PATH, and the usual install
/// directories.
pub fn language_server(root: &Path) -> Option<(PathBuf, String)> {
    if let Ok(explicit) = std::env::var("JADE_PYTHON_LSP") {
        let program = PathBuf::from(&explicit);
        if !explicit.is_empty() && program.exists() {
            let file = program.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let name = LANGUAGE_SERVERS
                .iter()
                .find(|n| file.starts_with(*n))
                .unwrap_or(&"pylsp");
            return Some((program, name.to_string()));
        }
    }
    let venv_bin: Vec<PathBuf> = project_venv(root).map(|v| v.join("bin")).into_iter().collect();
    crate::venv::find_program(&LANGUAGE_SERVERS, &venv_bin)
}

/// True for a path that Build and Run handle as Python.
pub fn is_python(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("py"))
}

/// Check the syntax of `file`. The result has no executable: Run starts the
/// interpreter on the file itself.
pub async fn check(file: &Path, root: &Path, out: &OutputSink) -> BuildResult {
    let start = Instant::now();
    let fail = |message: String, line: u32, column: u32| BuildResult {
        success: false,
        executable: None,
        errors: vec![BuildError {
            file: file.to_path_buf(),
            line,
            column,
            message,
            severity: Severity::Error,
        }],
        duration: start.elapsed(),
        project_root: Some(root.to_path_buf()),
    };
    let Some(python) = interpreter(root) else {
        let message = "No python3 found. Install Python 3, or point JADE_PYTHON at one.";
        error_line(out, TAG, message);
        return fail(message.to_string(), 1, 1);
    };
    notice(out, TAG, &format!("{} (syntax check)", python.display()));
    let output = tokio::process::Command::new(&python)
        .args(["-c", CHECK])
        .arg(file)
        .current_dir(root)
        .output()
        .await;
    let output = match output {
        Ok(o) => o,
        Err(e) => {
            let message = format!("Failed to start {}: {e}", python.display());
            error_line(out, TAG, &message);
            return fail(message, 1, 1);
        }
    };
    if output.status.success() {
        return BuildResult {
            success: true,
            executable: None,
            errors: Vec::new(),
            duration: start.elapsed(),
            project_root: Some(root.to_path_buf()),
        };
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    match parse_check_line(&stderr) {
        Some(mut error) => {
            let mut res = fail(String::new(), 1, 1);
            if error.file.as_os_str().is_empty() {
                error.file = file.to_path_buf();
            }
            res.errors = vec![error];
            res
        }
        // Not a syntax error: the file is not there, or it is not UTF-8.
        None => fail(
            stderr
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("The syntax check failed")
                .trim()
                .to_string(),
            1,
            1,
        ),
    }
}

/// Read the `file:line:column: message` line that [`CHECK`] prints.
pub fn parse_check_line(stderr: &str) -> Option<BuildError> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(.*):(\d+):(\d+): (.*)$").unwrap());
    let caps = stderr.lines().find_map(|l| re.captures(l.trim_end()))?;
    Some(BuildError {
        file: PathBuf::from(&caps[1]),
        line: caps[2].parse().ok()?,
        column: caps[3].parse().ok()?,
        message: format!("SyntaxError: {}", &caps[4]),
        severity: Severity::Error,
    })
}

/// The frame of a traceback that is nearest to the error and in the project:
/// the last `File "<path>", line N` whose file is below `root` and not in a
/// virtual environment. `None` when the text has no such frame.
pub fn traceback_frame(stderr: &str, root: &Path) -> Option<(PathBuf, u32)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"File "([^"]+)", line (\d+)"#).unwrap());
    let real_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    re.captures_iter(stderr)
        .filter_map(|c| {
            let path = PathBuf::from(&c[1]);
            let path = if path.is_absolute() { path } else { root.join(path) };
            let rel = path
                .strip_prefix(root)
                .or_else(|_| path.strip_prefix(&real_root))
                .ok()?;
            let library = rel.components().any(|part| {
                matches!(part.as_os_str().to_str(), Some(".venv" | "venv" | "site-packages"))
            });
            if library {
                return None;
            }
            Some((path.clone(), c[2].parse().ok()?))
        })
        .last()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_line_gives_the_place_and_the_message() {
        let e = parse_check_line("/p/train.py:12:9: '(' was never closed\n").unwrap();
        assert_eq!(e.file, PathBuf::from("/p/train.py"));
        assert_eq!((e.line, e.column), (12, 9));
        assert_eq!(e.message, "SyntaxError: '(' was never closed");
        assert!(parse_check_line("FileNotFoundError: no file\n").is_none());
    }

    #[test]
    fn traceback_frame_is_the_last_one_in_the_project() {
        let tb = "Traceback (most recent call last):\n  File \"/p/train.py\", line 40, in <module>\n    main()\n  File \"/p/model.py\", line 7, in forward\n    return torch.add(x)\n  File \"/p/.venv/lib/python3.12/site-packages/torch/x.py\", line 99, in add\n    raise ValueError(\"bad\")\nValueError: bad\n";
        assert_eq!(
            traceback_frame(tb, Path::new("/p")),
            Some((PathBuf::from("/p/model.py"), 7))
        );
        assert_eq!(traceback_frame("Killed\n", Path::new("/p")), None);
    }

    #[test]
    fn the_project_environment_comes_before_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join(".venv/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("python"), "").unwrap();
        if std::env::var_os("JADE_PYTHON").is_none() {
            assert_eq!(interpreter(dir.path()), Some(bin.join("python")));
        }
        assert!(is_python(Path::new("a.PY")) && !is_python(Path::new("a.pyc")));
    }

    #[tokio::test]
    async fn a_plain_run_gives_the_output_and_the_traceback() {
        use crate::{BuildEngine, EngineConfig, RunConfig, RunEvent};
        let dir = tempfile::tempdir().unwrap();
        let Some(python) = interpreter(dir.path()) else {
            return; // no Python on this machine
        };
        let file = dir.path().join("train.py");
        std::fs::write(&file, "print('step 1')\nraise ValueError('bad')\n").unwrap();
        let engine = BuildEngine::new(EngineConfig::new(PathBuf::new(), PathBuf::new(), PathBuf::new()));
        let mut handle = engine.run(RunConfig {
            executable: python,
            args: vec!["-u".into(), file.to_string_lossy().into_owned()],
            cwd: Some(dir.path().to_path_buf()),
            plain: true,
            ..Default::default()
        });
        let mut output = String::new();
        while let Some(ev) = handle.events.recv().await {
            if let RunEvent::Output(s) = ev {
                output.push_str(&s);
            }
        }
        let res = handle.result.await.unwrap();
        assert_eq!(res.exit_code, 1);
        assert!(!res.interpose_active);
        assert!(output.contains("step 1"), "{output}");
        let stderr = res.sanitizer_output.unwrap();
        assert!(stderr.trim_end().ends_with("ValueError: bad"), "{stderr}");
        let frame = traceback_frame(&stderr, dir.path()).map(|(_, line)| line);
        assert_eq!(frame, Some(2));
    }

    #[tokio::test]
    async fn check_passes_good_code_and_places_a_syntax_error() {
        let dir = tempfile::tempdir().unwrap();
        if interpreter(dir.path()).is_none() {
            return; // no Python on this machine
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let good = dir.path().join("good.py");
        std::fs::write(&good, "print('ok')\n").unwrap();
        assert!(check(&good, dir.path(), &tx).await.success);

        let bad = dir.path().join("bad.py");
        std::fs::write(&bad, "x = 1\ndef f(:\n    pass\n").unwrap();
        let res = check(&bad, dir.path(), &tx).await;
        assert!(!res.success);
        assert_eq!(res.errors[0].line, 2);
        assert!(res.errors[0].message.starts_with("SyntaxError"));
        assert!(!dir.path().join("__pycache__").exists());
    }
}
