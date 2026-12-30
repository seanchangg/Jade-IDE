//! The build of the Instances window (`BuildEngine::build_instance`) with the
//! real compiler.

use std::path::{Path, PathBuf};
use std::process::Command;

use jade_build::{BuildEngine, BuildResult, EngineConfig};

fn engine(root: &Path) -> BuildEngine {
    BuildEngine::new(EngineConfig::from_repo_root(root))
}

async fn build(engine: &BuildEngine, file: &Path, cache: &Path) -> (BuildResult, String) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let res = engine.build_instance(file, cache, &tx).await;
    drop(tx);
    let mut log = String::new();
    while let Some(line) = rx.recv().await {
        log.push_str(&line);
    }
    (res, log)
}

fn say(exe: &Path) -> String {
    let out = Command::new(exe).output().expect("the program starts");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path
}

#[tokio::test]
async fn each_file_of_a_folder_with_no_project_is_its_own_program() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("communication");
    std::fs::create_dir(&src).unwrap();
    let cache = tmp.path().join("cache");
    let header = write(
        &src,
        "globals.h",
        "#pragma once\n#include <Network/Network.h>\n#include <cstdio>\n#define TEXT \"one\"\n",
    );
    // `nw_error_get_error_code` does not link without `-framework Network`.
    let peer = write(
        &src,
        "peer.cpp",
        "#include \"globals.h\"\nint main(int n, char**) { if (n > 9) nw_error_get_error_code(nullptr); puts(\"peer \" TEXT); }\n",
    );
    let server = write(
        &src,
        "server.cpp",
        "#include <cstdio>\nint main() { puts(\"server\"); }\n",
    );
    let engine = engine(tmp.path());

    let ((a, log), (b, _)) = tokio::join!(
        build(&engine, &peer, &cache),
        build(&engine, &server, &cache)
    );
    let exe = a
        .executable
        .unwrap_or_else(|| panic!("peer did not build: {log}"));
    assert_eq!(say(&exe), "peer one\n");
    assert_eq!(say(&b.executable.unwrap()), "server\n");
    assert_eq!(a.project_root.as_deref(), Some(src.as_path()));
    assert!(
        !src.join("CMakeLists.txt").exists(),
        "the source folder stays clean"
    );
    assert_eq!(std::fs::read_dir(&src).unwrap().count(), 3);

    // Nothing changed: no second compile. A changed header: a new compile.
    let (again, log) = build(&engine, &peer, &cache).await;
    assert_eq!((again.executable.as_ref(), log.as_str()), (Some(&exe), ""));
    let text = std::fs::read_to_string(&header).unwrap();
    std::fs::write(&header, text.replace("one", "two")).unwrap();
    let (changed, _) = build(&engine, &peer, &cache).await;
    assert_eq!(say(&changed.executable.unwrap()), "peer two\n");

    // A program that does not compile gives the error, and not the old program.
    write(&src, "peer.cpp", "int main() { return gone; }\n");
    let (bad, _) = build(&engine, &peer, &cache).await;
    assert!(!bad.success && bad.executable.is_none());
    assert!(bad.errors[0].message.contains("gone"), "{:?}", bad.errors);
    assert_eq!(bad.errors[0].line, 1);
}

#[tokio::test]
async fn a_cmake_project_gives_the_program_of_the_file_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("app");
    std::fs::create_dir(&root).unwrap();
    let cache = tmp.path().join("cache");
    write(
        &root,
        "CMakeLists.txt",
        "cmake_minimum_required(VERSION 3.20)\nproject(app CXX)\nadd_executable(first a.cpp)\nadd_executable(second b.cpp)\n",
    );
    write(
        &root,
        "a.cpp",
        "#include <cstdio>\nint main() { puts(\"a\"); }\n",
    );
    let b = write(
        &root,
        "b.cpp",
        "#include <cstdio>\nint main() { puts(\"b\"); }\n",
    );
    let c = write(
        &root,
        "c.cpp",
        "#include <cstdio>\nint main() { puts(\"c\"); }\n",
    );
    let engine = engine(tmp.path());

    let (res, log) = build(&engine, &b, &cache).await;
    let exe = res
        .executable
        .unwrap_or_else(|| panic!("b did not build: {log}"));
    assert_eq!(exe.file_name().unwrap(), "second");
    assert_eq!(say(&exe), "b\n");
    assert!(!root.join("cmake-build-jade").exists());

    // `c.cpp` is in no target. The first executable of the project would be
    // the wrong program.
    let (res, log) = build(&engine, &c, &cache).await;
    assert_eq!(say(&res.executable.unwrap()), "c\n");
    assert!(log.contains("no target with c.cpp"), "{log}");
}
