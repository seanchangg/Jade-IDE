//! clang-format on save for the C family and Metal.
//!
//! ⌘S runs the buffer through `clang-format` before the write when the file
//! has a C, C++, Objective-C, or Metal extension and the workspace's
//! [`FormatStyle`] says how. The style is a per-workspace choice made from the
//! status bar: one of clang-format's built-in styles (LLVM, Google, ...), the
//! project's own `.clang-format` file, or off. The default is the project
//! file, which means no change to a project that has none.
//!
//! The binary comes from, in order: `$JADE_CLANG_FORMAT`, the copy bundled in
//! `Jade.app/Contents/Resources/bin`, `clang-format` on `$PATH`, the Homebrew
//! LLVM kegs, and `xcrun --find clang-format` (the copy inside Xcode). The
//! lookup runs once per process.
//!
//! The caret rides along: `--cursor=<byte>` makes clang-format print a JSON
//! header with the caret's new byte offset before the formatted text.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// Which style ⌘S formats with. Persisted per workspace as its
/// [`token`](Self::token).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FormatStyle {
    /// No format pass on save.
    Off,
    /// The nearest `.clang-format` above the file; no file means no pass.
    #[default]
    Project,
    Llvm,
    Google,
    Chromium,
    Mozilla,
    WebKit,
    Microsoft,
    Gnu,
}

impl FormatStyle {
    /// Every choice, in menu order.
    pub const ALL: [FormatStyle; 9] = [
        FormatStyle::Project,
        FormatStyle::Llvm,
        FormatStyle::Google,
        FormatStyle::Chromium,
        FormatStyle::Mozilla,
        FormatStyle::WebKit,
        FormatStyle::Microsoft,
        FormatStyle::Gnu,
        FormatStyle::Off,
    ];

    /// The persisted form (lowercase, stable).
    pub fn token(self) -> &'static str {
        match self {
            FormatStyle::Off => "off",
            FormatStyle::Project => "project",
            FormatStyle::Llvm => "llvm",
            FormatStyle::Google => "google",
            FormatStyle::Chromium => "chromium",
            FormatStyle::Mozilla => "mozilla",
            FormatStyle::WebKit => "webkit",
            FormatStyle::Microsoft => "microsoft",
            FormatStyle::Gnu => "gnu",
        }
    }

    /// Parse a persisted token. Unknown text reads as the default.
    pub fn from_token(s: &str) -> FormatStyle {
        FormatStyle::ALL
            .into_iter()
            .find(|st| st.token() == s.trim().to_ascii_lowercase())
            .unwrap_or_default()
    }

    /// The menu and status-bar label.
    pub fn label(self) -> &'static str {
        match self {
            FormatStyle::Off => "Off",
            FormatStyle::Project => "Project .clang-format",
            FormatStyle::Llvm => "LLVM",
            FormatStyle::Google => "Google",
            FormatStyle::Chromium => "Chromium",
            FormatStyle::Mozilla => "Mozilla",
            FormatStyle::WebKit => "WebKit",
            FormatStyle::Microsoft => "Microsoft",
            FormatStyle::Gnu => "GNU",
        }
    }

    /// The short status-bar value.
    pub fn short_label(self) -> &'static str {
        match self {
            FormatStyle::Project => "Project",
            other => other.label(),
        }
    }

    /// The `--style=` argument. `None` for [`Off`](Self::Off).
    fn style_arg(self) -> Option<&'static str> {
        match self {
            FormatStyle::Off => None,
            FormatStyle::Project => Some("file"),
            FormatStyle::Llvm => Some("LLVM"),
            FormatStyle::Google => Some("Google"),
            FormatStyle::Chromium => Some("Chromium"),
            FormatStyle::Mozilla => Some("Mozilla"),
            FormatStyle::WebKit => Some("WebKit"),
            FormatStyle::Microsoft => Some("Microsoft"),
            FormatStyle::Gnu => Some("GNU"),
        }
    }
}

/// Files clang-format handles. Matches the editor's C-family set plus
/// `.metal`; clang-format treats an unknown extension as C++, which is right
/// for Metal Shading Language.
pub fn eligible(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    matches!(
        ext.as_deref(),
        Some(
            "c" | "cc"
                | "cpp"
                | "cxx"
                | "c++"
                | "h"
                | "hpp"
                | "hxx"
                | "hh"
                | "inl"
                | "m"
                | "mm"
                | "metal"
        )
    )
}

/// The nearest `.clang-format` or `_clang-format` in `path`'s parent
/// directories, the same search clang-format does for `--style=file`.
pub fn config_file(path: &Path) -> Option<PathBuf> {
    let mut dir = path.parent();
    while let Some(d) = dir {
        for name in [".clang-format", "_clang-format"] {
            let cand = d.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
        dir = d.parent();
    }
    None
}

/// Where the binary came from, for the menu footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinarySource {
    EnvVar,
    Bundled,
    Path,
    Homebrew,
    Xcode,
}

impl BinarySource {
    pub fn label(self) -> &'static str {
        match self {
            BinarySource::EnvVar => "JADE_CLANG_FORMAT",
            BinarySource::Bundled => "bundled with Jade",
            BinarySource::Path => "from PATH",
            BinarySource::Homebrew => "from Homebrew",
            BinarySource::Xcode => "from Xcode",
        }
    }
}

/// The `clang-format` binary and where it came from, found once and cached.
/// `None` when this machine has none.
pub fn binary_with_source() -> Option<(&'static Path, BinarySource)> {
    static BIN: OnceLock<Option<(PathBuf, BinarySource)>> = OnceLock::new();
    BIN.get_or_init(find_binary)
        .as_ref()
        .map(|(p, s)| (p.as_path(), *s))
}

/// The `clang-format` binary. `None` when this machine has none.
pub fn binary() -> Option<&'static Path> {
    binary_with_source().map(|(p, _)| p)
}

/// `.../Jade.app/Contents/MacOS/jade` → `.../Jade.app/Contents/Resources/bin/clang-format`.
fn bundled_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let contents = exe.parent()?.parent()?;
    Some(contents.join("Resources").join("bin").join("clang-format"))
}

fn find_binary() -> Option<(PathBuf, BinarySource)> {
    if let Some(p) = std::env::var_os("JADE_CLANG_FORMAT") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some((p, BinarySource::EnvVar));
        }
    }
    if let Some(p) = bundled_path() {
        if p.is_file() {
            return Some((p, BinarySource::Bundled));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let cand = dir.join("clang-format");
            if cand.is_file() {
                return Some((cand, BinarySource::Path));
            }
        }
    }
    for cand in [
        "/opt/homebrew/opt/llvm/bin/clang-format",
        "/usr/local/opt/llvm/bin/clang-format",
    ] {
        let cand = PathBuf::from(cand);
        if cand.is_file() {
            return Some((cand, BinarySource::Homebrew));
        }
    }
    let out = Command::new("xcrun")
        .args(["--find", "clang-format"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let p = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    p.is_file().then_some((p, BinarySource::Xcode))
}

/// The result of one format pass.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The style is [`FormatStyle::Off`].
    Off,
    /// The file is not a C-family or Metal file.
    NotEligible,
    /// Style is Project and no `.clang-format` sits above the file.
    NoConfig,
    /// This machine has no `clang-format`.
    NoBinary,
    /// clang-format ran and the text did not change.
    Unchanged,
    /// clang-format changed the text. `cursor` is the caret's new byte offset.
    Formatted { text: String, cursor: usize },
    /// clang-format exited with an error (its first stderr line).
    Failed(String),
}

/// Format `text` as the file at `path` in `style`, with the caret at byte
/// `cursor`. Synchronous: clang-format takes a few milliseconds on an
/// editor-size file.
pub fn format_text(path: &Path, text: &str, cursor: usize, style: FormatStyle) -> Outcome {
    let Some(style_arg) = style.style_arg() else {
        return Outcome::Off;
    };
    if !eligible(path) {
        return Outcome::NotEligible;
    }
    if style == FormatStyle::Project && config_file(path).is_none() {
        return Outcome::NoConfig;
    }
    let Some(bin) = binary() else {
        return Outcome::NoBinary;
    };
    run(bin, path, text, cursor, style_arg)
}

fn run(bin: &Path, path: &Path, text: &str, cursor: usize, style_arg: &str) -> Outcome {
    use std::io::Write;

    let cursor = cursor.min(text.len());
    let mut child = match Command::new(bin)
        .arg(format!("--style={style_arg}"))
        .arg("--fallback-style=none")
        .arg(format!("--assume-filename={}", path.display()))
        .arg(format!("--cursor={cursor}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return Outcome::Failed(format!("spawn clang-format: {e}")),
    };
    // Write on a thread: a large file could fill the stdin pipe before
    // clang-format starts to read, and the output side would then wait on us.
    let mut stdin = child.stdin.take().expect("stdin piped");
    let input = text.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => return Outcome::Failed(format!("clang-format: {e}")),
    };
    let _ = writer.join();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let first = err.lines().next().unwrap_or("exit failure").to_string();
        return Outcome::Failed(first);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let Some((new_cursor, formatted)) = split_cursor_header(&stdout) else {
        return Outcome::Failed("clang-format: no cursor header".to_string());
    };
    if formatted == text {
        Outcome::Unchanged
    } else {
        Outcome::Formatted {
            text: formatted.to_string(),
            cursor: new_cursor.min(formatted.len()),
        }
    }
}

/// Split clang-format's `--cursor` output: a one-line JSON header
/// `{ "Cursor": N, "IncompleteFormat": false }`, then the text.
fn split_cursor_header(out: &str) -> Option<(usize, &str)> {
    let (header, rest) = out.split_once('\n')?;
    let header = header.trim();
    if !header.starts_with('{') {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(header).ok()?;
    let cursor = v.get("Cursor")?.as_u64()? as usize;
    Some((cursor, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eligible_covers_c_family_and_metal() {
        for f in [
            "a.cpp", "a.cc", "a.h", "a.hpp", "a.mm", "a.m", "a.c", "a.metal", "A.CPP",
        ] {
            assert!(eligible(Path::new(f)), "{f}");
        }
        for f in ["a.rs", "a.py", "a.v", "a.md", "Makefile", "a"] {
            assert!(!eligible(Path::new(f)), "{f}");
        }
    }

    #[test]
    fn style_tokens_roundtrip_and_unknown_is_project() {
        for st in FormatStyle::ALL {
            assert_eq!(FormatStyle::from_token(st.token()), st);
        }
        assert_eq!(FormatStyle::from_token("GOOGLE"), FormatStyle::Google);
        assert_eq!(FormatStyle::from_token("nope"), FormatStyle::Project);
        assert_eq!(FormatStyle::default(), FormatStyle::Project);
    }

    #[test]
    fn config_file_walks_up_to_the_nearest() {
        let dir = std::env::temp_dir().join(format!("jade-cf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let deep = dir.join("src").join("gpu");
        std::fs::create_dir_all(&deep).unwrap();
        let file = deep.join("k.metal");
        std::fs::write(&file, "").unwrap();
        assert_eq!(config_file(&file), None);
        std::fs::write(dir.join(".clang-format"), "BasedOnStyle: LLVM\n").unwrap();
        assert_eq!(config_file(&file), Some(dir.join(".clang-format")));
        std::fs::write(deep.join("_clang-format"), "BasedOnStyle: Google\n").unwrap();
        assert_eq!(config_file(&file), Some(deep.join("_clang-format")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cursor_header_splits_off() {
        let out = "{ \"Cursor\": 18, \"IncompleteFormat\": false }\nint main() {\n}\n";
        assert_eq!(split_cursor_header(out), Some((18, "int main() {\n}\n")));
        assert_eq!(split_cursor_header("int x;\n"), None);
        assert_eq!(split_cursor_header(""), None);
    }

    #[test]
    fn format_text_gates_on_style_extension_and_config() {
        let dir = std::env::temp_dir().join(format!("jade-cf2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cpp = dir.join("a.cpp");
        assert_eq!(
            format_text(&cpp, "int x;", 0, FormatStyle::Off),
            Outcome::Off
        );
        assert_eq!(
            format_text(&dir.join("a.rs"), "fn x(){}", 0, FormatStyle::Llvm),
            Outcome::NotEligible
        );
        assert_eq!(
            format_text(&cpp, "int x;", 0, FormatStyle::Project),
            Outcome::NoConfig
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Needs a real clang-format. Skips (passes) on a machine without one.
    #[test]
    fn formats_with_a_config_and_moves_the_caret() {
        if binary().is_none() {
            eprintln!("clang-format not found; skipping");
            return;
        }
        let dir = std::env::temp_dir().join(format!("jade-cf3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".clang-format"), "BasedOnStyle: LLVM\n").unwrap();
        let src = "int main(){int x=1;\nreturn x;}\n";
        // Caret just before `x=1`.
        let caret = src.find("x=1").unwrap();
        match format_text(&dir.join("k.metal"), src, caret, FormatStyle::Project) {
            Outcome::Formatted { text, cursor } => {
                assert_eq!(text, "int main() {\n  int x = 1;\n  return x;\n}\n");
                assert_eq!(&text[cursor..cursor + 1], "x", "caret stays on x");
            }
            other => panic!("expected Formatted, got {other:?}"),
        }
        let tidy = "int main() {\n  int x = 1;\n  return x;\n}\n";
        assert_eq!(
            format_text(&dir.join("k.cpp"), tidy, 0, FormatStyle::Project),
            Outcome::Unchanged
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A built-in style needs no `.clang-format`. Skips without a binary.
    #[test]
    fn builtin_style_formats_without_a_config() {
        if binary().is_none() {
            eprintln!("clang-format not found; skipping");
            return;
        }
        let dir = std::env::temp_dir().join(format!("jade-cf4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = "int main(){int x=1;\nreturn x;}\n";
        // Google and LLVM both use 2-space indent; GNU puts the brace on its own line.
        match format_text(&dir.join("k.metal"), src, 0, FormatStyle::Google) {
            Outcome::Formatted { text, .. } => {
                assert_eq!(text, "int main() {\n  int x = 1;\n  return x;\n}\n");
            }
            other => panic!("expected Formatted, got {other:?}"),
        }
        match format_text(&dir.join("k.cpp"), src, 0, FormatStyle::Gnu) {
            Outcome::Formatted { text, .. } => {
                assert!(text.starts_with("int\nmain ()\n{"), "GNU style: {text:?}");
            }
            other => panic!("expected Formatted, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
