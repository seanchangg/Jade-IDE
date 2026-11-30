//! The Go language server (docs/go-mode.md).
//!
//! Jade ships no Go server. It starts `gopls` when the machine has it
//! ([`jade_build::go::language_server`] has the search order). The server
//! runs next to clangd, on the same [`jade_lsp`] client, and serves the `.go`
//! tabs: diagnostics, completion, hover, signature help, and go-to-definition.
//!
//! Pure module: no GPUI. [`server_spec`] turns the found program into a
//! [`ServerSpec`]; the app owns the session.

use std::path::Path;

use jade_lsp::ServerSpec;
use serde_json::{json, Value};

/// True for a file the Go server handles.
pub fn is_go(path: &Path) -> bool {
    jade_build::go::is_go(path)
}

/// The server to start, or `None` when the machine has no `gopls`.
pub fn server_spec() -> Option<ServerSpec> {
    let program = jade_build::go::language_server()?;
    let settings = gopls_settings();
    Some(ServerSpec {
        name: "gopls".to_string(),
        program,
        args: Vec::new(),
        // gopls reads its settings from `initializationOptions`. `settings`
        // has the same tree for a `workspace/configuration` request; gopls
        // sends none to this client, which does not declare that capability.
        init_options: settings["gopls"].clone(),
        settings,
    })
}

/// gopls settings. Completion offers only the packages that the file already
/// imports: an item from another package needs an import edit, and the editor
/// applies only the main edit of a completion. Placeholders stay off, so an
/// accepted function inserts `name()` and not its parameter names. Hover text
/// has no links: the hover card shows a `file://` link as its raw text.
fn gopls_settings() -> Value {
    json!({ "gopls": {
        "completeUnimported": false,
        "usePlaceholders": false,
        "linksInHover": false,
    }})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_paths() {
        assert!(is_go(Path::new("main.go")));
        assert!(!is_go(Path::new("go.mod")));
        assert!(!is_go(Path::new("train.py")));
    }

    #[test]
    fn settings_go_in_both_places() {
        let s = gopls_settings();
        assert_eq!(s["gopls"]["completeUnimported"], json!(false));
        if let Some(spec) = server_spec() {
            assert_eq!(spec.init_options, s["gopls"]);
            assert_eq!(spec.settings, s);
        }
    }
}
