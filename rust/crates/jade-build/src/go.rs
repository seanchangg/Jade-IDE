//! Go files (docs/go-mode.md): where the toolchain is, the build that Build
//! does, the compiler error reader, the panic trace reader, and the test
//! failure reader.
//!
//! Build compiles the package of the active file with `go build`. A `main`
//! package gives an executable, and a `_test.go` file gives the test binary of
//! its package (`go test -c`). With no module, the `main` files of the
//! directory go on the command line. A file with a `//go:build ignore` line
//! builds by itself. The executable goes to a temporary directory, so the
//! project gets no new files. Run starts that executable through the same
//! [`crate::BuildEngine::run`] path as a native program, without the dylib
//! injection.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

use regex::Regex;

use crate::compile::OutputSink;
use crate::embedded::{error_line, notice};
use crate::types::{BuildError, BuildResult, Severity};
use crate::venv::find_program;

const TAG: &str = "go";

/// The install directory of the official Go package, which is not always on
/// the PATH of a GUI app.
const GO_INSTALL_BIN: &str = "/usr/local/go/bin";

/// True for a path that Build and Run handle as Go.
pub fn is_go(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("go"))
}

/// True for a Go test file (`*_test.go`).
pub fn is_test_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with("_test.go"))
}

/// The program at the path in the environment variable `var`, if it exists.
fn from_env(var: &str) -> Option<PathBuf> {
    let explicit = std::env::var(var).ok()?;
    let program = PathBuf::from(&explicit);
    (!explicit.is_empty() && program.exists()).then_some(program)
}

/// The `go` command: `JADE_GO` (must exist), then the PATH and the usual
/// install directories, then the directory of the official Go package.
pub fn toolchain() -> Option<PathBuf> {
    from_env("JADE_GO")
        .or_else(|| find_program(&["go"], &[]).map(|(program, _)| program))
        .or_else(|| find_program(&["go"], &[PathBuf::from(GO_INSTALL_BIN)]).map(|(p, _)| p))
}

/// The directories where `go install` puts programs: `GOBIN`, then `bin` in
/// each `GOPATH` entry, then `~/go/bin` (the default `GOPATH`).
fn go_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(gobin) = std::env::var("GOBIN") {
        if !gobin.is_empty() {
            dirs.push(PathBuf::from(gobin));
        }
    }
    if let Ok(gopath) = std::env::var("GOPATH") {
        dirs.extend(gopath.split(':').filter(|d| !d.is_empty()).map(|d| Path::new(d).join("bin")));
    }
    if let Ok(home) = std::env::var("HOME") {
        dirs.push(Path::new(&home).join("go/bin"));
    }
    dirs
}

/// The Go language server (`gopls`): `JADE_GO_LSP` (must exist), then the
/// `go install` directories, the PATH, and the usual install directories.
pub fn language_server() -> Option<PathBuf> {
    from_env("JADE_GO_LSP")
        .or_else(|| find_program(&["gopls"], &go_bin_dirs()).map(|(program, _)| program))
}

/// The `gofmt` command: the one next to the `go` command, then the PATH and
/// the usual install directories. Each save of a Go file asks for it, so the
/// lookup runs one time for each process. The clang-format lookup does the
/// same (crates/jade/src/clang_format.rs).
pub fn formatter() -> Option<PathBuf> {
    static GOFMT: OnceLock<Option<PathBuf>> = OnceLock::new();
    GOFMT.get_or_init(find_formatter).clone()
}

/// The `gofmt` lookup of [`formatter`], with no cache.
fn find_formatter() -> Option<PathBuf> {
    let beside: Vec<PathBuf> = toolchain()
        .and_then(|go| go.parent().map(Path::to_path_buf))
        .into_iter()
        .chain([PathBuf::from(GO_INSTALL_BIN)])
        .collect();
    find_program(&["gofmt"], &beside).map(|(program, _)| program)
}

/// The module that `file` is in: the nearest directory above it with a
/// `go.mod` file.
pub fn module_root(file: &Path) -> Option<PathBuf> {
    file.parent()?
        .ancestors()
        .find(|dir| dir.join("go.mod").is_file())
        .map(Path::to_path_buf)
}

/// True when the first package clause of `text` is `package main`.
pub fn is_main_package(text: &str) -> bool {
    header(text).package == Some("main")
}

/// The facts that Build reads from the start of a Go file: the package
/// clause, and the comments before it.
struct Header<'a> {
    /// The name in the package clause. `None` when the file has no package
    /// clause.
    package: Option<&'a str>,
    /// True when a `//go:build ignore` line (or the old `// +build ignore`
    /// line) comes before the package clause.
    ignored: bool,
}

/// Read the start of the Go source `text`. Only white space and comments can
/// come before the package clause, so the reader stops at the first other
/// text. A raw string below the package clause cannot change the result.
fn header(text: &str) -> Header<'_> {
    let mut ignored = false;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let package = skip_comments(text, |comment| ignored |= is_ignore_constraint(comment))
        .and_then(|rest| rest.strip_prefix("package"))
        .filter(|rest| rest.starts_with(|c: char| c.is_whitespace() || c == '/'))
        .and_then(|rest| skip_comments(rest, |_| {}))
        .map(|rest| {
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            &rest[..end]
        })
        .filter(|name| !name.is_empty());
    Header { package, ignored }
}

/// Skip the white space and the comments at the start of `s`. `line` gets the
/// text of each `//` comment, without the `//`. `None` when a `/*` comment
/// has no end.
fn skip_comments<'a>(mut s: &'a str, mut line: impl FnMut(&str)) -> Option<&'a str> {
    loop {
        s = s.trim_start();
        if let Some(after) = s.strip_prefix("//") {
            let end = after.find('\n').unwrap_or(after.len());
            line(&after[..end]);
            s = &after[end..];
        } else if let Some(after) = s.strip_prefix("/*") {
            s = &after[after.find("*/")? + 2..];
        } else {
            return Some(s);
        }
    }
}

/// True for the text of a `//` comment that is the build constraint
/// `go:build ignore` (or the old form `+build ignore`). Go does not build a
/// file with this constraint as a part of its package. Only the constraint
/// `ignore` by itself counts.
fn is_ignore_constraint(comment: &str) -> bool {
    comment
        .strip_prefix("go:build")
        .or_else(|| comment.trim_start().strip_prefix("+build"))
        .is_some_and(|expr| expr.starts_with([' ', '\t']) && expr.trim() == "ignore")
}

/// Where the executable of the package in `dir` goes: a file in the temporary
/// directory, with a name that is the same for each build of that package.
fn executable_path(dir: &Path, name: &str) -> PathBuf {
    // FNV-1a, 64-bit, of the package directory.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in dir.to_string_lossy().bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    std::env::temp_dir()
        .join("jade-go")
        .join(format!("{hash:016x}"))
        .join(name)
}

/// The `go` arguments that build `file` (`text` is its source), and the
/// executable they make (if they make one). The arguments are for a `go`
/// that runs in the directory of `file`.
fn build_plan(file: &Path, text: &str) -> (Vec<String>, Option<PathBuf>) {
    let dir = file.parent().unwrap_or(Path::new("."));
    let stem = file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "main".to_string());
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".to_string());
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    if is_test_file(file) {
        let exe = executable_path(dir, &format!("{stem}.test"));
        let mut a = args(&["test", "-c", "-o"]);
        a.push(exe.to_string_lossy().into_owned());
        a.push(".".to_string());
        return (a, Some(exe));
    }
    let head = header(text);
    let main = head.package == Some("main");
    if head.ignored {
        // Go leaves this file out of its package (a generator program, for
        // example), so the file builds by itself, also in a module. A
        // library gets no `-o`, because `-o` writes its archive.
        let exe = main.then(|| executable_path(dir, &stem));
        let mut a = args(&["build"]);
        if let Some(exe) = &exe {
            a.push("-o".to_string());
            a.push(exe.to_string_lossy().into_owned());
        }
        a.push(name);
        return (a, exe);
    }
    if !main {
        return (args(&["build", "."]), None);
    }
    let exe = executable_path(dir, &stem);
    let mut a = args(&["build", "-o"]);
    a.push(exe.to_string_lossy().into_owned());
    // In a module, the package builds. With no module, `go build .` fails,
    // so the files of the package go on the command line.
    if module_root(file).is_some() {
        a.push(".".to_string());
    } else {
        a.extend(main_files(dir, &name));
    }
    (a, Some(exe))
}

/// The files of the `main` package in `dir`, for a build with no module, in
/// name order. The list has the active file `name`, and each other `.go` file
/// with `package main` that Go puts in the package: not a test file, not a
/// name that starts with `.` or `_`, and no `//go:build ignore` line. Go does
/// not read the other build constraints of a file on the command line.
fn main_files(dir: &Path, name: &str) -> Vec<String> {
    let others = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let other = entry.file_name().into_string().ok()?;
            let candidate = other != name
                && other.ends_with(".go")
                && !other.ends_with("_test.go")
                && !other.starts_with(['.', '_']);
            if !candidate || !entry.path().is_file() {
                return None;
            }
            let text = std::fs::read_to_string(entry.path()).ok()?;
            let head = header(&text);
            (head.package == Some("main") && !head.ignored).then_some(other)
        });
    let mut names: Vec<String> = std::iter::once(name.to_string()).chain(others).collect();
    names.sort();
    names
}

/// Build the package of `file`. The result has an executable for a `main`
/// package and for a test file. `project_root` of the result is the
/// directory to run from: the package directory for a test file, else the
/// module root ([`module_root`]), else `root` for a file with no module.
pub async fn build(file: &Path, root: &Path, out: &OutputSink) -> BuildResult {
    let start = Instant::now();
    let dir = file.parent().unwrap_or(root).to_path_buf();
    // A test runs from the directory of its package, as `go test` does. A
    // program runs from the root of its module, where a user usually types
    // `go run ./cmd/x`.
    let run_root = if is_test_file(file) {
        dir.clone()
    } else {
        module_root(file).unwrap_or_else(|| root.to_path_buf())
    };
    let result = |executable: Option<PathBuf>, errors: Vec<BuildError>| BuildResult {
        success: errors.iter().all(|e| e.severity != Severity::Error),
        executable,
        errors,
        duration: start.elapsed(),
        project_root: Some(run_root.clone()),
    };
    let fail = |message: String| {
        result(
            None,
            vec![BuildError {
                file: file.to_path_buf(),
                line: 1,
                column: 1,
                message,
                severity: Severity::Error,
            }],
        )
    };
    let Some(go) = toolchain() else {
        let message = "No go command found. Install Go, or point JADE_GO at one.";
        error_line(out, TAG, message);
        return fail(message.to_string());
    };
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let (args, exe) = build_plan(file, &text);
    if let Some(parent) = exe.as_deref().and_then(Path::parent) {
        let _ = std::fs::create_dir_all(parent);
    }
    notice(out, TAG, &format!("go {}", args.join(" ")));
    let output = tokio::process::Command::new(&go)
        .args(&args)
        .current_dir(&dir)
        .output()
        .await;
    let output = match output {
        Ok(o) => o,
        Err(e) => {
            let message = format!("Failed to start {}: {e}", go.display());
            error_line(out, TAG, &message);
            return fail(message);
        }
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Each line goes to the output. The error list keeps only the first
    // line of an error, and the lines below it (`go get ...`, `have (...)`,
    // `want (...)`) tell how to correct it.
    for line in stderr.lines() {
        let _ = out.send(format!("{line}\n"));
    }
    if output.status.success() {
        return result(exe, Vec::new());
    }
    let errors = parse_errors(&stderr, &dir);
    if !errors.is_empty() {
        return result(None, errors);
    }
    // Not a compiler error: no module, a package that is not there, …
    fail(failure_message(&stderr).to_string())
}

/// The message for a failed build with no compiler error: the first line of
/// `stderr` that has text, is not a `# package` header line, and is not a
/// `go: downloading` or `go: finding` progress line.
fn failure_message(stderr: &str) -> &str {
    stderr
        .lines()
        .map(str::trim)
        .find(|l| {
            !l.is_empty()
                && !l.starts_with('#')
                && !l.starts_with("go: downloading ")
                && !l.starts_with("go: finding ")
        })
        .unwrap_or("The build failed")
}

/// Read the `file.go:line:column: message` lines of the Go compiler. A
/// relative path is relative to `dir`, the directory that `go` ran in.
/// [`normalize`] resolves the `.` and `..` parts of the path by text alone,
/// because an error in another package of the module has a path such as
/// `../../internal/lib/lib.go`.
pub fn parse_errors(stderr: &str, dir: &Path) -> Vec<BuildError> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^(?:vet: )?(\S.*?\.go):(\d+)(?::(\d+))?: (.*)$").unwrap()
    });
    stderr
        .lines()
        .filter_map(|l| re.captures(l.trim_end()))
        .filter_map(|c| {
            Some(BuildError {
                // `join` keeps an absolute path as it is.
                file: normalize(&dir.join(&c[1])),
                line: c[2].parse().ok()?,
                column: c.get(3).and_then(|m| m.as_str().parse().ok()).unwrap_or(1),
                message: c[4].to_string(),
                severity: Severity::Error,
            })
        })
        .collect()
}

/// Resolve the `.` and `..` parts of `path` by text alone. This function does
/// not read the disk, so a symbolic link stays as it is.
/// `/p/cmd/app/../../lib/a.go` gives `/p/lib/a.go`.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                // The parent of the root is the root.
                Some(Component::RootDir | Component::Prefix(_)) => {}
                // A relative path that starts above its start keeps the `..`.
                _ => out.push(".."),
            },
            other => out.push(other),
        }
    }
    out
}

/// `path` with its symbolic links resolved, or `path` itself when it does
/// not exist.
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The line of the first frame of a panic trace whose path is `file`. That
/// frame is the nearest one to the panic in `file`. `None` when the trace has
/// no frame in `file`.
///
/// Go writes the real path into the binary (`/private/tmp/...` for a
/// `/tmp/...` workspace), so this function compares canonical paths. A
/// trace is long, so only a frame with the same file name as `file` gets a
/// canonical path.
pub fn panic_frame(stderr: &str, file: &Path) -> Option<u32> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?m)^\s+(/\S.*?\.go):(\d+)").unwrap());
    let name = file.file_name()?;
    let real = canonical(file);
    re.captures_iter(stderr).find_map(|c| {
        let path = Path::new(&c[1]);
        if path.file_name() != Some(name) || canonical(path) != real {
            return None;
        }
        c[2].parse().ok()
    })
}

/// The line of the first test failure in `file`, from the output of a test
/// binary. `t.Errorf` writes a failure as `    sum_test.go:7: message`: an
/// indent, the bare file name, the line, and a colon. `None` when the output
/// has no failure in a file with the file name of `file`.
pub fn test_failure_line(output: &str, file: &Path) -> Option<u32> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?m)^[ \t]+([^\s/:]+_test\.go):(\d+):").unwrap());
    let name = file.file_name()?.to_str()?;
    re.captures_iter(output)
        .filter(|c| &c[1] == name)
        .find_map(|c| c[2].parse().ok())
}

/// Format Go source with `gofmt`. `Err` has the first line of the `gofmt`
/// message (a syntax error, for example).
pub fn format(gofmt: &Path, text: &str) -> Result<String, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new(gofmt)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to start {}: {e}", gofmt.display()))?;
    // A thread writes the text, so a full stdout pipe cannot stop the write.
    let mut stdin = child.stdin.take().expect("stdin piped");
    let input = text.to_string();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    let _ = writer.join();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first = stderr.lines().next().unwrap_or("gofmt failed");
        return Err(first.trim_start_matches("<standard input>:").to_string());
    }
    String::from_utf8(output.stdout).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_paths() {
        assert!(is_go(Path::new("main.go")) && is_go(Path::new("a/B.GO")));
        assert!(!is_go(Path::new("go.mod")) && !is_go(Path::new("go")));
        assert!(is_test_file(Path::new("pkg/sum_test.go")));
        assert!(!is_test_file(Path::new("pkg/sum.go")));
    }

    #[test]
    fn main_package_is_read_from_the_package_clause() {
        assert!(is_main_package("// Command x.\npackage main\n\nfunc main() {}\n"));
        assert!(!is_main_package("package mainframe\n"));
        assert!(!is_main_package("package sum\n// package main\n"));
        // A raw string with `package main` at the start of a line.
        assert!(!is_main_package("package lib\n\nconst s = `\npackage main\n`\n"));
        // Comments before the clause, and comments that look like a clause.
        assert!(is_main_package("/*\nLicense.\n*/\n\n// Command x.\npackage   main // x\n"));
        assert!(is_main_package("\u{feff}package main\n"));
        assert!(!is_main_package("/* package main */\npackage lib\n"));
        assert!(!is_main_package("// package main\n"));
        assert!(!is_main_package("/* package main\n"));
        assert!(!is_main_package("var x = 1\npackage main\n"));
    }

    #[test]
    fn only_an_ignore_line_before_the_clause_counts() {
        assert!(header("//go:build ignore\n\npackage main\n").ignored);
        assert!(header("// Generator.\n\n//go:build ignore\r\n\npackage main\n").ignored);
        assert!(header("// +build ignore\n\npackage main\n").ignored);
        assert!(!header("package main\n\n//go:build ignore\n").ignored);
        assert!(!header("//go:build !ignore\n\npackage main\n").ignored);
        assert!(!header("//go:build linux\n\npackage main\n").ignored);
        assert!(!header("// go:build ignore\n\npackage main\n").ignored);
        assert!(!header("/*\n//go:build ignore\n*/\npackage main\n").ignored);
        assert_eq!(header("//go:build ignore\n\npackage main\n").package, Some("main"));
    }

    #[test]
    fn errors_give_the_place_and_the_message() {
        let text = "# example.com/m\n./main.go:6:2: undefined: foo\nutil/a.go:9: too many errors\n/abs/b.go:1:1: syntax error: package statement must be first\n";
        let errors = parse_errors(text, Path::new("/p"));
        assert_eq!(errors.len(), 3);
        assert_eq!(errors[0].file, PathBuf::from("/p/main.go"));
        assert_eq!((errors[0].line, errors[0].column), (6, 2));
        assert_eq!(errors[0].message, "undefined: foo");
        assert_eq!(errors[1].file, PathBuf::from("/p/util/a.go"));
        assert_eq!((errors[1].line, errors[1].column), (9, 1));
        assert_eq!(errors[2].file, PathBuf::from("/abs/b.go"));
        assert!(parse_errors("go: go.mod file not found\n", Path::new("/p")).is_empty());
    }

    #[test]
    fn an_error_path_above_the_directory_is_resolved() {
        let text = "# example.com/m/internal/lib\n../../internal/lib/lib.go:3:23: cannot use \"x\"\n";
        let errors = parse_errors(text, Path::new("/p/cmd/app"));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].file, PathBuf::from("/p/internal/lib/lib.go"));
        assert_eq!((errors[0].line, errors[0].column), (3, 23));
        assert_eq!(normalize(Path::new("/p/./a/../b.go")), PathBuf::from("/p/b.go"));
        assert_eq!(normalize(Path::new("/../a.go")), PathBuf::from("/a.go"));
        assert_eq!(normalize(Path::new("a/../../b.go")), PathBuf::from("../b.go"));
    }

    #[test]
    fn the_failure_message_is_the_first_line_with_text() {
        let text = "# example.com/m\nruntime.main_main·f: function main is undeclared in the main package\n";
        assert_eq!(
            failure_message(text),
            "runtime.main_main·f: function main is undeclared in the main package"
        );
        let text = "go: downloading example.com/x v1.0.0\ngo: example.com/x@v1.0.0: missing go.sum entry\n\tgo mod download example.com/x\n";
        assert_eq!(failure_message(text), "go: example.com/x@v1.0.0: missing go.sum entry");
        assert_eq!(failure_message("\n  \n"), "The build failed");
    }

    #[test]
    fn panic_frame_is_the_first_one_in_the_file() {
        let trace = "panic: runtime error: index out of range [3] with length 1\n\ngoroutine 1 [running]:\nruntime.gopanic({0x1, 0x2})\n\t/opt/go/src/runtime/panic.go:770 +0x124\nmain.pick(...)\n\t/p/pick.go:7 +0x1c\nmain.main()\n\t/p/main.go:12 +0x20\nmain.main()\n\t/p/main.go:30 +0x20\nexit status 2\n";
        assert_eq!(panic_frame(trace, Path::new("/p/pick.go")), Some(7));
        assert_eq!(panic_frame(trace, Path::new("/p/main.go")), Some(12));
        assert_eq!(panic_frame(trace, Path::new("/q/main.go")), None);
        assert_eq!(panic_frame("signal: killed\n", Path::new("/p/main.go")), None);
    }

    #[test]
    fn panic_frame_follows_a_symbolic_link() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(real_dir.join("main.go"), "package main\n").unwrap();
        std::fs::create_dir(real_dir.join("other")).unwrap();
        std::fs::write(real_dir.join("other/main.go"), "package main\n").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real_dir, &link).unwrap();
        // The trace has the real path. The editor has the path through the link.
        let real = std::fs::canonicalize(real_dir.join("main.go")).unwrap();
        let other = std::fs::canonicalize(real_dir.join("other/main.go")).unwrap();
        let trace = format!(
            "goroutine 1 [running]:\nmain.f()\n\t{}:4 +0x1c\nmain.main()\n\t{}:9 +0x20\n",
            other.display(),
            real.display()
        );
        assert_eq!(panic_frame(&trace, &link.join("main.go")), Some(9));
        assert_eq!(panic_frame(&trace, &link.join("other/main.go")), Some(4));
    }

    #[test]
    fn test_failure_line_is_the_first_one_in_the_file() {
        let output = "--- FAIL: TestSum (0.00s)\n    sum_test.go:7: bad\nFAIL\n";
        assert_eq!(test_failure_line(output, Path::new("/p/sum_test.go")), Some(7));
        assert_eq!(test_failure_line(output, Path::new("/p/other_test.go")), None);
        // A subtest has a deeper indent. A line with no indent is not a failure.
        let output = "=== RUN   TestA/sub\n    helper_test.go:3: x\n        sum_test.go:12: sub bad\n";
        assert_eq!(test_failure_line(output, Path::new("/p/sum_test.go")), Some(12));
        assert_eq!(test_failure_line("sum_test.go:7: bad\n", Path::new("sum_test.go")), None);
        assert_eq!(test_failure_line("    /p/sum_test.go:7: bad\n", Path::new("/p/sum_test.go")), None);
    }

    #[test]
    fn the_formatter_lookup_is_kept() {
        assert_eq!(formatter(), find_formatter());
        assert_eq!(formatter(), formatter());
    }

    #[test]
    fn the_plan_follows_the_kind_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        let tail = |args: &[String], n: usize| args[args.len() - n..].to_vec();
        let main = file("main.go", "package main\n");
        file("util.go", "// Help.\npackage main\n");
        file("lib.go", "package lib\n");
        file("main_test.go", "package main\n");
        file("_skip.go", "package main\n");
        file("notes.txt", "package main\n");
        let gen_text = "//go:build ignore\n\npackage main\n";
        let gen = file("gen.go", gen_text);
        let ignored_lib_text = "//go:build ignore\n\npackage lib\n";
        let ignored_lib = file("ignored_lib.go", ignored_lib_text);
        // No module: the `main` files of the directory, in name order.
        let (args, exe) = build_plan(&main, "package main\n");
        assert_eq!(&args[..2], ["build", "-o"]);
        assert_eq!(tail(&args, 2), ["main.go", "util.go"]);
        assert!(exe.unwrap().ends_with("main"));
        let (args, _) = build_plan(&dir.path().join("util.go"), "package main\n");
        assert_eq!(tail(&args, 2), ["main.go", "util.go"]);
        // A file with `//go:build ignore` builds by itself.
        let (args, exe) = build_plan(&gen, gen_text);
        let exe = exe.unwrap();
        assert!(exe.ends_with("gen"));
        assert_eq!(args, ["build", "-o", &*exe.to_string_lossy(), "gen.go"]);
        let (args, exe) = build_plan(&ignored_lib, ignored_lib_text);
        assert_eq!(args, ["build", "ignored_lib.go"]);
        assert!(exe.is_none());
        // In a module: the package builds, and an ignored file builds by itself.
        file("go.mod", "module example.com/m\n");
        assert_eq!(module_root(&main), Some(dir.path().to_path_buf()));
        let (args, _) = build_plan(&main, "package main\n");
        assert_eq!(args.last().map(String::as_str), Some("."));
        let (args, _) = build_plan(&gen, gen_text);
        assert_eq!(args.last().map(String::as_str), Some("gen.go"));
        // A library has no executable. A test file gives the test binary.
        let (args, exe) = build_plan(&dir.path().join("sum.go"), "package sum\n");
        assert_eq!(args, vec!["build", "."]);
        assert!(exe.is_none());
        let (args, exe) = build_plan(&dir.path().join("sum_test.go"), "package sum\n");
        assert_eq!(&args[..2], ["test", "-c"]);
        assert!(exe.unwrap().ends_with("sum_test.test"));
    }

    #[tokio::test]
    async fn build_gives_an_executable_and_places_an_error() {
        if toolchain().is_none() {
            return; // no Go on this machine
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("go.mod"), "module example.com/m\n\ngo 1.20\n").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let file = root.join("main.go");
        std::fs::write(&file, "package main\n\nimport \"fmt\"\n\nfunc main() {\n\tfmt.Println(\"ok\")\n}\n").unwrap();
        let res = build(&file, root, &tx).await;
        assert!(res.success, "{:?}", res.errors);
        assert_eq!(res.project_root.as_deref(), Some(root));
        let exe = res.executable.expect("a main package gives an executable");
        let run = std::process::Command::new(&exe).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&run.stdout), "ok\n");

        std::fs::write(&file, "package main\n\nfunc main() {\n\tmissing()\n}\n").unwrap();
        let res = build(&file, root, &tx).await;
        assert!(!res.success && res.executable.is_none());
        assert_eq!(res.errors[0].file, file);
        assert_eq!(res.errors[0].line, 4);
        assert!(res.errors[0].message.contains("undefined: missing"));
        let _ = std::fs::remove_file(exe);
    }

    /// The messages that a build sent to the output.
    fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> Vec<String> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[tokio::test]
    async fn each_stderr_line_goes_to_the_output() {
        if toolchain().is_none() {
            return; // no Go on this machine
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("go.mod"), "module example.com/m\n\ngo 1.20\n").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let file = root.join("main.go");
        std::fs::write(&file, "package main\n\nfunc f(a int) {}\n\nfunc main() {\n\tf(\"x\", 2)\n}\n")
            .unwrap();
        let res = build(&file, root, &tx).await;
        assert!(!res.success);
        assert_eq!(res.errors[0].line, 6);
        let lines = drain(&mut rx);
        assert!(lines.iter().any(|l| l == "# example.com/m\n"), "{lines:?}");
        assert!(lines.iter().any(|l| l.starts_with("\thave (") && l.ends_with(")\n")), "{lines:?}");
        assert!(lines.iter().any(|l| l.starts_with("\twant (") && l.ends_with(")\n")), "{lines:?}");
    }

    #[tokio::test]
    async fn build_with_no_module_uses_the_main_files_of_the_directory() {
        if toolchain().is_none() {
            return; // no Go on this machine
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |name: &str, text: &str| {
            let path = root.join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        let main = write("main.go", "package main\n\nfunc main() { hello() }\n");
        write("hello.go", "package main\n\nimport \"fmt\"\n\nfunc hello() { fmt.Println(\"hi\") }\n");
        write("lib.go", "package lib\n");
        write("main_test.go", "package main\n\nimport \"testing\"\n\nfunc TestX(t *testing.T) {}\n");
        let gen = write(
            "gen.go",
            "//go:build ignore\n\npackage main\n\nimport \"fmt\"\n\nfunc main() { fmt.Println(\"gen\") }\n",
        );
        assert_eq!(module_root(&main), None);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        for (file, expected) in [(&main, "hi\n"), (&gen, "gen\n")] {
            let res = build(file, root, &tx).await;
            assert!(res.success, "{:?}", res.errors);
            assert_eq!(res.project_root.as_deref(), Some(root));
            let exe = res.executable.expect("a main file gives an executable");
            let run = std::process::Command::new(&exe).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&run.stdout), expected);
            let _ = std::fs::remove_file(exe);
        }
    }

    #[tokio::test]
    async fn a_module_build_places_errors_panics_and_test_failures() {
        if toolchain().is_none() {
            return; // no Go on this machine
        }
        // The temporary directory is below `/var`, a symbolic link to
        // `/private/var`, so the panic trace has the other path.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("cmd/app")).unwrap();
        std::fs::create_dir_all(root.join("internal/lib")).unwrap();
        std::fs::write(root.join("go.mod"), "module example.com/m\n\ngo 1.20\n").unwrap();
        let lib = root.join("internal/lib/lib.go");
        std::fs::write(&lib, "package lib\n\nfunc F() int { return \"x\" }\n").unwrap();
        let main = root.join("cmd/app/main.go");
        std::fs::write(
            &main,
            "package main\n\nimport \"example.com/m/internal/lib\"\n\nfunc pick(a []int) int {\n\treturn a[3]\n}\n\nfunc main() {\n\t_ = pick([]int{lib.F()})\n}\n",
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        // The workspace root is not the module root.
        let workspace = root.join("cmd");

        // An error in another package of the module.
        let res = build(&main, &workspace, &tx).await;
        assert!(!res.success);
        assert_eq!(res.errors[0].file, lib, "{:?}", res.errors);
        assert_eq!(res.errors[0].line, 3);
        assert_eq!(res.project_root.as_deref(), Some(root));

        // A panic: the frame in main.go nearest to the panic.
        std::fs::write(&lib, "package lib\n\nfunc F() int { return 1 }\n").unwrap();
        let res = build(&main, &workspace, &tx).await;
        assert!(res.success, "{:?}", res.errors);
        assert_eq!(res.project_root.as_deref(), Some(root));
        let exe = res.executable.unwrap();
        let run = std::process::Command::new(&exe).output().unwrap();
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert_eq!(panic_frame(&stderr, &main), Some(6), "{stderr}");
        let _ = std::fs::remove_file(exe);

        // A test failure: the test runs from its package directory.
        let test = root.join("cmd/app/app_test.go");
        std::fs::write(
            &test,
            "package main\n\nimport \"testing\"\n\nfunc TestPick(t *testing.T) {\n\tif pick([]int{1, 2, 3, 4}) != 5 {\n\t\tt.Errorf(\"bad\")\n\t}\n}\n",
        )
        .unwrap();
        let res = build(&test, &workspace, &tx).await;
        assert!(res.success, "{:?}", res.errors);
        let package_dir = root.join("cmd/app");
        assert_eq!(res.project_root.as_deref(), Some(package_dir.as_path()));
        let exe = res.executable.unwrap();
        let run = std::process::Command::new(&exe)
            .arg("-test.v")
            .current_dir(&package_dir)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&run.stdout);
        assert_eq!(test_failure_line(&stdout, &test), Some(7), "{stdout}");
        let _ = std::fs::remove_file(exe);
    }

    #[test]
    fn gofmt_formats_and_reports_a_syntax_error() {
        let Some(gofmt) = formatter() else {
            return; // no gofmt on this machine
        };
        let out = format(&gofmt, "package main\nfunc main(){\nx:=1\n_ = x\n}\n").unwrap();
        assert_eq!(out, "package main\n\nfunc main() {\n\tx := 1\n\t_ = x\n}\n");
        let err = format(&gofmt, "package main\nfunc {\n").unwrap_err();
        assert!(err.starts_with("2:"), "{err}");
    }
}
