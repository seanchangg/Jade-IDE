//! The compile database entries for the sketch files (§3.10).
//!
//! arduino-cli compiles a copy of the sketch, `<build>/sketch/<name>.ino.cpp`,
//! with `#include <Arduino.h>` on top. Its `compile_commands.json` names that
//! copy, so clangd has no command for the `.ino` file that the user edits.
//! This module adds one entry per `.ino` file in the sketch folder. Each
//! entry is the command of the `.ino.cpp` copy, with these changes:
//!
//! - The `@file` response files expand in place, so that the filter below
//!   sees each flag.
//! - `-c`, `-MMD`, and `-o <object>` go. clangd does not compile.
//! - Target flags that clang rejects go: each `-m*` flag that clang does not
//!   know, `-fstrict-volatile-bitfields`, and `-fno-tree-switch-conversion`.
//!   clangd reports each unknown flag as an error on line 1 of the file.
//! - The source becomes `-x c++ -include Arduino.h <sketch>.ino`. This is
//!   what the `.ino.cpp` copy adds to the sketch text.
//! - An `xtensa-*` compiler gets `--target=riscv32-unknown-elf`. clang has no
//!   Xtensa target, so it would parse for the host, where the `IRAM_ATTR`
//!   section attribute is an error and `int` and pointers have the wrong
//!   size. The RISC-V ELF target is a 32-bit little-endian target that clang
//!   knows. clang parses only; nothing runs.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

const DB_NAME: &str = "compile_commands.json";

/// The `-m` flags that clang accepts. Each other `-m` flag goes.
const KEEP_M: &[&str] = &[
    "-mmcu=",
    "-mcpu=",
    "-march=",
    "-mthumb",
    "-mfloat-abi=",
    "-mfpu=",
    "-mabi=",
];

/// GCC flags that clang rejects.
const DROP: &[&str] = &["-fstrict-volatile-bitfields", "-fno-tree-switch-conversion"];

/// The target for a compiler that clang does not know (see the module doc).
const ELF32_TARGET: &str = "--target=riscv32-unknown-elf";

/// True when `compiler` is an Xtensa cross compiler, such as
/// `/tc/bin/xtensa-esp32-elf-g++`.
fn is_xtensa(compiler: &str) -> bool {
    Path::new(compiler)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("xtensa-"))
}

/// Add the entries for the `.ino` files of `root` to
/// `<build_dir>/compile_commands.json`, in place of any sketch entries from
/// an earlier call. Returns the number of sketch entries. Err names the
/// cause: no database, a database that is not valid, or no `.ino.cpp` entry.
pub(crate) fn add_sketch_entries(build_dir: &Path, root: &Path) -> Result<usize, String> {
    let db_path = build_dir.join(DB_NAME);
    let text = std::fs::read_to_string(&db_path)
        .map_err(|e| format!("cannot read {}: {e}", db_path.display()))?;
    let db: Value = serde_json::from_str(&text)
        .map_err(|e| format!("{} is not valid JSON: {e}", db_path.display()))?;
    let Value::Array(entries) = db else {
        return Err(format!("{} is not a JSON array", db_path.display()));
    };
    let template = entries
        .iter()
        .find(|e| entry_file(e).is_some_and(|f| f.ends_with(".ino.cpp")))
        .cloned()
        .ok_or_else(|| format!("{} has no .ino.cpp entry", db_path.display()))?;
    let source = entry_file(&template).unwrap_or_default().to_string();
    let directory = template
        .get("directory")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| root.to_path_buf());
    let args = entry_arguments(&template);
    let inos = sketch_files(root);

    let mut kept: Vec<Value> = entries
        .into_iter()
        .filter(|e| !entry_file(e).is_some_and(|f| is_sketch_file(Path::new(f), root)))
        .collect();
    for ino in &inos {
        kept.push(json!({
            "directory": directory,
            "arguments": sketch_arguments(&args, &source, &directory, ino),
            "file": ino,
        }));
    }
    let out = serde_json::to_string_pretty(&Value::Array(kept))
        .map_err(|e| format!("cannot encode {}: {e}", db_path.display()))?;
    std::fs::write(&db_path, out).map_err(|e| format!("cannot write {}: {e}", db_path.display()))?;
    Ok(inos.len())
}

/// The number of sketch entries in `<build_dir>/compile_commands.json`.
pub fn sketch_entry_count(build_dir: &Path, root: &Path) -> usize {
    let Ok(text) = std::fs::read_to_string(build_dir.join(DB_NAME)) else {
        return 0;
    };
    let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(&text) else {
        return 0;
    };
    entries
        .iter()
        .filter(|e| entry_file(e).is_some_and(|f| is_sketch_file(Path::new(f), root)))
        .count()
}

fn entry_file(entry: &Value) -> Option<&str> {
    entry.get("file").and_then(Value::as_str)
}

/// The command of an entry: `arguments`, else `command` split into tokens.
fn entry_arguments(entry: &Value) -> Vec<String> {
    if let Some(args) = entry.get("arguments").and_then(Value::as_array) {
        return args
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
    }
    entry
        .get("command")
        .and_then(Value::as_str)
        .map(tokens)
        .unwrap_or_default()
}

/// True when `path` is a `.ino` file directly in `root`.
fn is_sketch_file(path: &Path, root: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ino"))
        && path.parent() == Some(root)
}

/// The `.ino` files directly in `root`, sorted by path.
fn sketch_files(root: &Path) -> Vec<PathBuf> {
    let mut inos: Vec<PathBuf> = std::fs::read_dir(root)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_file() && is_sketch_file(p, root))
                .collect()
        })
        .unwrap_or_default();
    inos.sort();
    inos
}

/// The command for `ino`, from the command `args` of the `.ino.cpp` copy at
/// `source`. Relative `@file` paths resolve against `directory`.
pub(crate) fn sketch_arguments(
    args: &[String],
    source: &str,
    directory: &Path,
    ino: &Path,
) -> Vec<String> {
    let ino = ino.to_string_lossy().into_owned();
    let mut out = Vec::with_capacity(args.len() + 5);
    let mut replaced = false;
    let mut skip_next = false;
    for (i, arg) in expand_response_files(args, directory).into_iter().enumerate() {
        if i == 0 {
            let xtensa = is_xtensa(&arg);
            out.push(arg);
            if xtensa {
                out.push(ELF32_TARGET.to_string());
            }
            continue;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "-o" {
            skip_next = true;
            continue;
        }
        if arg == "-c" || arg == "-MMD" || (arg.starts_with("-o") && arg.ends_with(".o")) {
            // The last form is `-o<object>` in one token.
            continue;
        }
        if arg.starts_with("-m") && !KEEP_M.iter().any(|k| arg.starts_with(k)) {
            continue;
        }
        if DROP.contains(&arg.as_str()) {
            continue;
        }
        if arg == source {
            push_source(&mut out, &ino);
            replaced = true;
            continue;
        }
        out.push(arg);
    }
    if !replaced {
        push_source(&mut out, &ino);
    }
    out
}

fn push_source(out: &mut Vec<String>, ino: &str) {
    out.extend(["-x", "c++", "-include", "Arduino.h", ino].map(String::from));
}

/// Replace each `@file` argument with the tokens of that file. A file that
/// cannot be read stays as the `@file` argument.
fn expand_response_files(args: &[String], directory: &Path) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        let Some(name) = arg.strip_prefix('@') else {
            out.push(arg.clone());
            continue;
        };
        let path = directory.join(name);
        match std::fs::read_to_string(&path) {
            Ok(text) => out.extend(tokens(&text)),
            Err(_) => out.push(arg.clone()),
        }
    }
    out
}

/// Split a GCC response file into arguments. White space separates the
/// arguments. A pair of `"` or `'` holds one argument. A backslash keeps the
/// next character, so `\"` is a quote character inside an argument.
pub(crate) fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (_, '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
                in_token = true;
            }
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_token = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_token {
                    out.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            (None, c) => {
                cur.push(c);
                in_token = true;
            }
        }
    }
    if in_token {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn tokens_split_quotes_and_escapes() {
        assert_eq!(
            tokens(r#"-Wall -DVER=\"1.13.1\"  "-DA B" '-DC=\"x\"'"#),
            s(&["-Wall", r#"-DVER="1.13.1""#, "-DA B", r#"-DC="x""#])
        );
        assert_eq!(tokens("  \n"), Vec::<String>::new());
        assert_eq!(tokens("\"\""), s(&[""]), "an empty quoted argument is one argument");
    }

    #[test]
    fn sketch_arguments_filter_and_replace_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let rsp = dir.path().join("cpp_flags");
        std::fs::write(&rsp, "-mlongcalls -fno-rtti -fstrict-volatile-bitfields -DX=\\\"a\\\"").unwrap();
        let args = s(&[
            "/tc/bin/xtensa-esp32-elf-g++",
            "-MMD",
            "-c",
            "@cpp_flags",
            "-Os",
            "-mfix-esp32-psram-cache-issue",
            "-fno-tree-switch-conversion",
            "-mmcu=atmega328p",
            "-I/core",
            "/b/sketch/blink.ino.cpp",
            "-o",
            "/b/sketch/blink.ino.cpp.o",
        ]);
        let got = sketch_arguments(
            &args,
            "/b/sketch/blink.ino.cpp",
            dir.path(),
            Path::new("/w/blink/blink.ino"),
        );
        assert_eq!(
            got,
            s(&[
                "/tc/bin/xtensa-esp32-elf-g++",
                "--target=riscv32-unknown-elf",
                "-fno-rtti",
                "-DX=\"a\"",
                "-Os",
                "-mmcu=atmega328p",
                "-I/core",
                "-x",
                "c++",
                "-include",
                "Arduino.h",
                "/w/blink/blink.ino",
            ])
        );
        // A missing response file stays as it is. A command with no source
        // gets the sketch at the end. A compiler that clang knows gets no
        // target flag.
        let got = sketch_arguments(&s(&["avr-g++", "@none"]), "/b/x.ino.cpp", dir.path(), Path::new("/w/a.ino"));
        assert_eq!(got, s(&["avr-g++", "@none", "-x", "c++", "-include", "Arduino.h", "/w/a.ino"]));
        assert!(is_xtensa("/tc/bin/xtensa-esp32s3-elf-g++"));
        assert!(!is_xtensa("/tc/bin/riscv32-esp-elf-g++"));
    }

    #[test]
    fn add_sketch_entries_is_idempotent_and_keeps_the_core_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blink");
        let build = root.join(".jade-build");
        std::fs::create_dir_all(build.join("sketch")).unwrap();
        std::fs::write(root.join("blink.ino"), "void setup() {}\n").unwrap();
        std::fs::write(root.join("extra.ino"), "int x;\n").unwrap();
        std::fs::write(root.join("notes.txt"), "").unwrap();
        let cpp = build.join("sketch/blink.ino.cpp");
        let db = json!([
            {"directory": root, "arguments": ["g++", "-c", "/core/main.cpp", "-o", "/core/main.o"], "file": "/core/main.cpp"},
            {"directory": root, "arguments": ["g++", "-c", "-I/core", cpp, "-o", "x.o"], "file": cpp},
        ]);
        std::fs::write(build.join(DB_NAME), db.to_string()).unwrap();

        assert_eq!(add_sketch_entries(&build, &root), Ok(2));
        assert_eq!(add_sketch_entries(&build, &root), Ok(2), "a second call replaces the entries");
        assert_eq!(sketch_entry_count(&build, &root), 2);
        let text = std::fs::read_to_string(build.join(DB_NAME)).unwrap();
        let entries: Vec<Value> = serde_json::from_str(&text).unwrap();
        assert_eq!(entries.len(), 4, "core, .ino.cpp, and one entry per .ino");
        let files: Vec<&str> = entries.iter().filter_map(entry_file).collect();
        assert_eq!(files[0], "/core/main.cpp");
        assert_eq!(files[2], root.join("blink.ino").to_str().unwrap());
        assert_eq!(files[3], root.join("extra.ino").to_str().unwrap());
        assert_eq!(
            entry_arguments(&entries[2]),
            s(&["g++", "-I/core", "-x", "c++", "-include", "Arduino.h", root.join("blink.ino").to_str().unwrap()])
        );

        // A `command` string works too.
        let db = json!([{"directory": root, "command": format!("g++ -c {} -o x.o", cpp.display()), "file": cpp}]);
        std::fs::write(build.join(DB_NAME), db.to_string()).unwrap();
        assert_eq!(add_sketch_entries(&build, &root), Ok(2));
    }

    #[test]
    fn add_sketch_entries_names_the_failure() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blink");
        let build = root.join(".jade-build");
        std::fs::create_dir_all(&build).unwrap();
        assert!(add_sketch_entries(&build, &root).unwrap_err().starts_with("cannot read"));
        std::fs::write(build.join(DB_NAME), "nope").unwrap();
        assert!(add_sketch_entries(&build, &root).unwrap_err().contains("not valid JSON"));
        std::fs::write(build.join(DB_NAME), "[]").unwrap();
        assert!(add_sketch_entries(&build, &root).unwrap_err().contains("no .ino.cpp entry"));
        assert_eq!(sketch_entry_count(&build, &root), 0);
    }
}
