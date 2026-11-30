//! The language servers that run next to clangd: one for Python
//! ([`crate::python_lsp`]) and one for Go ([`crate::go_lsp`]).
//!
//! clangd starts for each workspace. A side server starts only when the first
//! file of its language opens, and only if the machine has the server. Each
//! one has its own session ([`SideSession`]) on the same [`jade_lsp`] client.
//!
//! Pure module: no GPUI. The app owns the sessions.

use std::path::Path;
use std::sync::Arc;

use jade_lsp::{LspHandle, ServerSpec, TextDocumentSyncKind};

/// A language that has a side server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideServer {
    Python,
    Go,
}

impl SideServer {
    /// Every side server. The order is the index order of the session table.
    pub const ALL: [SideServer; 2] = [SideServer::Python, SideServer::Go];

    /// The side server that handles `path`, or `None` for a clangd file or a
    /// file with no server.
    pub fn for_path(path: &Path) -> Option<SideServer> {
        if crate::python_lsp::is_python(path) {
            Some(SideServer::Python)
        } else if crate::go_lsp::is_go(path) {
            Some(SideServer::Go)
        } else {
            None
        }
    }

    /// The position of this server in the session table.
    pub fn index(self) -> usize {
        self as usize
    }

    /// The language name for messages.
    pub fn label(self) -> &'static str {
        match self {
            SideServer::Python => "Python",
            SideServer::Go => "Go",
        }
    }

    /// The server to start for a project in `root`, or `None` when the
    /// machine has no server for this language.
    pub fn spec(self, root: &Path) -> Option<ServerSpec> {
        match self {
            SideServer::Python => crate::python_lsp::server_spec(root),
            SideServer::Go => crate::go_lsp::server_spec(),
        }
    }

    /// The command that installs a server for this language.
    pub fn install_hint(self) -> &'static str {
        match self {
            SideServer::Python => "uv tool install basedpyright",
            SideServer::Go => "go install golang.org/x/tools/gopls@latest",
        }
    }

    /// True when `c` starts a completion request after the user types it.
    /// Each language has one trigger: `.` (member access, or a package name).
    /// The other trigger characters are C/C++ forms (`::`, `->`,
    /// `#include <` / `"`, a path `/`); after a Python `:` the server answers
    /// with every builtin, `abs` first.
    pub fn is_trigger(self, c: char) -> bool {
        c == '.'
    }
}

/// The state of one side server in the open workspace.
pub struct SideSession {
    /// The live handle, once the server is ready.
    pub handle: Option<Arc<LspHandle>>,
    pub sync_kind: TextDocumentSyncKind,
    /// True once the server start ran (one time for each workspace).
    pub init_started: bool,
}

impl Default for SideSession {
    fn default() -> Self {
        SideSession {
            handle: None,
            sync_kind: TextDocumentSyncKind::FULL,
            init_started: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_path_has_one_server() {
        assert_eq!(SideServer::for_path(Path::new("train.py")), Some(SideServer::Python));
        assert_eq!(SideServer::for_path(Path::new("stubs/torch.pyi")), Some(SideServer::Python));
        assert_eq!(SideServer::for_path(Path::new("cmd/main.go")), Some(SideServer::Go));
        assert_eq!(SideServer::for_path(Path::new("main.cpp")), None);
        assert_eq!(SideServer::for_path(Path::new("go.mod")), None);
    }

    #[test]
    fn the_index_follows_the_table_order() {
        for (i, server) in SideServer::ALL.into_iter().enumerate() {
            assert_eq!(server.index(), i);
        }
    }
}
