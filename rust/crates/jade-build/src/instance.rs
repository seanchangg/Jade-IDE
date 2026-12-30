//! Build for the Instances window (docs/instances.md): one program that runs
//! many times at once.
//!
//! It is different from [`crate::BuildEngine::compile`] in three ways:
//! - The output goes to a cache folder. A Build of the main window does not
//!   replace a program that an instance runs, and the source folder stays
//!   clean.
//! - A file with no CMake project does not get a `CMakeLists.txt`. Jade
//!   compiles the file by itself.
//! - The program always comes from the selected file. Two panes can have
//!   `client.cpp` and `server.cpp` of the same folder.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::cmake::{find_cmake_root, find_owning_executable};
use crate::compile::{build_project, compile, home_dir, run_tool, OutputSink};
use crate::includes::{self, Includes};
use crate::parse::parse_compiler_errors;
use crate::types::*;
use crate::BuildEngine;

/// Build `file` with debug information and no optimization, below `cache`.
/// `project_root` of the result is the directory to run the program in.
pub async fn build_instance(
    engine: &BuildEngine,
    file: &Path,
    cache: &Path,
    out: &OutputSink,
) -> BuildResult {
    let start = Instant::now();
    let folder = file.parent().unwrap_or(Path::new("."));
    let req = CompileRequest {
        file: file.to_path_buf(),
        flags: vec!["-O0".to_string()],
        ..Default::default()
    };
    if let Some(root) = find_cmake_root(folder, &home_dir()) {
        let build_dir = cache.join(format!("cmake-{}", key(&root)));
        let mut res = build_project(engine, &req, &root, &build_dir, out).await;
        if !res.success {
            return res;
        }
        res.executable = find_owning_executable(&build_dir, &root, file);
        if res.executable.is_some() {
            res.duration = start.elapsed();
            return res;
        }
        let _ = out.send(format!(
            "[jade] {} has no target with {}. Jade compiles the file by itself.\n",
            root.join("CMakeLists.txt").display(),
            name(file),
        ));
    } else if has_shader(folder) {
        // The shaders need the steps of the generated CMake project.
        return compile(engine, &req, out).await;
    }
    let mut res = build_single(engine, file, folder, cache, out).await;
    res.duration = start.elapsed();
    res
}

/// Compile and link one file. The program of the last build stays when no
/// source of it changed.
async fn build_single(
    engine: &BuildEngine,
    file: &Path,
    folder: &Path,
    cache: &Path,
    out: &OutputSink,
) -> BuildResult {
    let include_dir = engine.config.jade_include_dir.clone();
    let found = includes::scan(file, std::slice::from_ref(&include_dir));
    let dir = cache.join(format!("file-{}", key(file)));
    let program = dir.join(file.file_stem().unwrap_or_default());
    let mut res = BuildResult {
        success: true,
        executable: Some(program.clone()),
        errors: Vec::new(),
        duration: Default::default(),
        project_root: Some(folder.to_path_buf()),
    };
    if up_to_date(&program, &found) {
        return res;
    }
    if let Err(e) = std::fs::create_dir_all(&dir) {
        let message = format!("Cannot make {}: {e}", dir.display());
        let _ = out.send(format!("[jade] {message}\n"));
        return failed(res, file, message);
    }
    // The new program gets a new file: a process that runs keeps the old one.
    let _ = std::fs::remove_file(&program);

    let c = matches!(ext(file).as_str(), "c" | "m");
    let compiler = if c { "clang" } else { "clang++" };
    let mut args: Vec<String> = ["-g", "-O0", "-fno-omit-frame-pointer"]
        .map(String::from)
        .into();
    if !c {
        args.push("-std=c++17".into());
    }
    args.push(format!("-I{}", include_dir.display()));
    args.push(file.display().to_string());
    args.extend(["-o".into(), program.display().to_string()]);
    for framework in &found.frameworks {
        args.extend(["-framework".into(), framework.clone()]);
    }
    let _ = out.send(format!("[jade] {compiler} {}\n", args.join(" ")));
    let (code, output) = run_tool(compiler, &args, folder, out).await;
    res.errors = parse_compiler_errors(&output, folder);
    if code != 0 {
        let message = output
            .lines()
            .last()
            .unwrap_or("The build failed")
            .to_string();
        return failed(res, file, message);
    }
    res
}

/// `res` as a failure. It gets one error when the compiler text had none, for
/// example after a link error.
fn failed(mut res: BuildResult, file: &Path, message: String) -> BuildResult {
    res.success = false;
    res.executable = None;
    if res.errors.is_empty() {
        res.errors.push(BuildError {
            file: file.to_path_buf(),
            line: 0,
            column: 0,
            message,
            severity: Severity::Error,
        });
    }
    res
}

/// True when `program` is newer than the file and its local headers.
fn up_to_date(program: &Path, found: &Includes) -> bool {
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let Some(built) = modified(program) else {
        return false;
    };
    found
        .files
        .iter()
        .all(|f| modified(f).is_some_and(|changed| changed < built))
}

fn has_shader(folder: &Path) -> bool {
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| ext(&e.path()) == "metal")
}

fn ext(path: &Path) -> String {
    path.extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
}

fn name(path: &Path) -> std::borrow::Cow<'_, str> {
    path.file_name().unwrap_or_default().to_string_lossy()
}

/// A folder name for `path`: readable, and different for each path.
fn key(path: &Path) -> String {
    let mut hasher = std::hash::DefaultHasher::new();
    path.hash(&mut hasher);
    format!("{}-{:016x}", name(path), hasher.finish())
}

/// The cache folder of the instance builds, for each user.
pub fn default_cache() -> PathBuf {
    home_dir().join("Library/Caches/com.jade.ide/instances")
}
