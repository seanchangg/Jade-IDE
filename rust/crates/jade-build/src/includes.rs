//! The `#include` lines of a source file: the local headers that it uses and
//! the system frameworks that it needs at link time.
//!
//! A C++ file that includes `<Network/Network.h>` does not link without
//! `-framework Network`: only Objective-C modules link their framework by
//! themselves. Jade makes the link line for a file with no CMake project, so
//! it has to find the frameworks.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

static INCLUDE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?m)^\s*#\s*(?:include|import)\s*[<"]([^>"]+)[>"]"#).unwrap());

const FRAMEWORKS_DIR: &str = "/System/Library/Frameworks";

/// A limit for a header tree with very many files.
const MAX_FILES: usize = 2000;

/// What a source file includes, directly or through its local headers.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Includes {
    /// The file itself and each local header that exists.
    pub files: BTreeSet<PathBuf>,
    /// The names of the frameworks (`Network`, `Metal`).
    pub frameworks: BTreeSet<String>,
}

/// Read `file` and the local headers that it includes. A header is local when
/// it is next to the file that includes it, or in one of `include_dirs`.
pub fn scan(file: &Path, include_dirs: &[PathBuf]) -> Includes {
    let mut found = Includes::default();
    let mut next = vec![file.to_path_buf()];
    while let Some(path) = next.pop() {
        if found.files.len() >= MAX_FILES || found.files.contains(&path) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        for caps in INCLUDE_RE.captures_iter(&text) {
            let name = &caps[1];
            if let Some(framework) = framework_of(name) {
                found.frameworks.insert(framework.to_string());
            }
            let header = path
                .parent()
                .into_iter()
                .chain(include_dirs.iter().map(PathBuf::as_path))
                .map(|dir| dir.join(name))
                .find(|p| p.is_file());
            next.extend(header);
        }
        found.files.insert(path);
    }
    found
}

/// The framework of `Network/Network.h`, when the system has it. The C++
/// headers of Metal (`Metal/Metal.hpp`) have the same form.
fn framework_of(include: &str) -> Option<&str> {
    let (name, _) = include.split_once('/')?;
    let dir = Path::new(FRAMEWORKS_DIR).join(format!("{name}.framework"));
    (!name.is_empty() && dir.is_dir()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_headers_and_frameworks_through_local_headers() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        // The headers include each other, as `init.h` and `globals.h` can.
        let globals = write(
            "globals.h",
            "#pragma once\n#include <Network/Network.h>\n#include \"init.h\"\n#include <vector>\n",
        );
        let init = write(
            "init.h",
            "  #  include \"globals.h\"\n#import <Metal/Metal.h>\n",
        );
        let main = write(
            "peer.cpp",
            "#include \"init.h\"\n// #include <CoreML/CoreML.h>\n#include \"gone.h\"\nint main() {}\n",
        );
        let found = scan(&main, &[]);
        assert_eq!(found.files, BTreeSet::from([globals, init, main]));
        assert_eq!(
            found.frameworks,
            BTreeSet::from(["Metal".to_string(), "Network".to_string()])
        );
    }

    #[test]
    fn looks_in_the_include_directories() {
        let dir = tempfile::tempdir().unwrap();
        let include = dir.path().join("include");
        std::fs::create_dir(&include).unwrap();
        let header = include.join("idetools.h");
        std::fs::write(&header, "#include <sys/types.h>\n").unwrap();
        let main = dir.path().join("a.cpp");
        std::fs::write(&main, "#include \"idetools.h\"\n").unwrap();
        let found = scan(&main, &[include]);
        assert!(found.files.contains(&header));
        assert!(found.frameworks.is_empty(), "sys is not a framework");
    }
}
