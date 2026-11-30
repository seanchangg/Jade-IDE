//! Integration test against a real `gopls` (the Go language server).
//!
//! Skips (prints and returns) when no `gopls` is on the PATH or in the
//! `go install` directories, so a machine without it stays green. It starts
//! gopls with the same [`ServerSpec`] that the app builds
//! (`crates/jade/src/go_lsp.rs`): the settings reach it, a Go document opens,
//! and diagnostics, completion, and hover come back.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jade_lsp::{HoverContents, LspClient, LspEvent, Position, ServerSpec, TextDocumentSyncKind};
use serde_json::json;

/// gopls loads the std packages before the first diagnostics. On a cold cache
/// that takes many seconds.
const DIAGNOSTICS_TIMEOUT: Duration = Duration::from_secs(60);

/// The `go install` directories: `GOBIN`, then `bin` in each `GOPATH` entry,
/// then `~/go/bin` (the default `GOPATH`).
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

fn find_gopls() -> Option<PathBuf> {
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':')
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .chain(go_bin_dirs())
        .chain([PathBuf::from("/opt/homebrew/bin")])
        .map(|d| d.join("gopls"))
        .find(|p| p.is_file())
}

#[tokio::test]
async fn gopls_end_to_end() {
    let Some(program) = find_gopls() else {
        eprintln!("SKIP: no gopls");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("go.mod"), "module example.com/demo\n\ngo 1.20\n").unwrap();
    let file = root.join("main.go");
    let text = "package main\n\
                \n\
                import \"fmt\"\n\
                \n\
                // greet returns a greeting for name.\n\
                func greet(name string) string {\n\
                \treturn \"hello, \" + name\n\
                }\n\
                \n\
                func main() {\n\
                \tfmt.Println(greet(\"jade\"))\n\
                \tmissingHelper()\n\
                \tfmt.Printl\n\
                }\n";
    std::fs::write(&file, text).unwrap();

    // The spec that `go_lsp::server_spec` builds: gopls reads the settings
    // from `initializationOptions`, and it asks for the `gopls` section again
    // in `workspace/configuration`.
    let settings = json!({ "gopls": {
        "completeUnimported": false,
        "usePlaceholders": false,
        "linksInHover": false,
    }});
    let spec = ServerSpec {
        name: "gopls".into(),
        program,
        args: Vec::new(),
        init_options: settings["gopls"].clone(),
        settings,
    };
    let started = Instant::now();
    let mut handle = LspClient::initialize_server(&root, &spec)
        .await
        .expect("gopls starts");
    let mut events = handle.take_events().unwrap();
    // gopls accepts range edits, so the editor can send incremental changes.
    assert_eq!(handle.sync_kind(), TextDocumentSyncKind::INCREMENTAL);
    handle.did_open(&file, text, 1).unwrap();

    // The type checker reports the undefined name `missingHelper`. gopls can
    // publish an empty set first, so wait for the set that names it.
    let diagnostics = wait_diagnostics(&mut events, &file, "missingHelper")
        .await
        .expect("diagnostics");
    let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    eprintln!("diagnostics in {:?}: {messages:?}", started.elapsed());
    assert!(
        diagnostics.iter().any(|d| d.message.contains("undefined: missingHelper")),
        "{diagnostics:?}"
    );

    // gopls completes `fmt.Printl` to `fmt.Println`. Line 12 is `\tfmt.Printl`.
    let items = handle
        .completion(&file, Position::new(12, 11))
        .await
        .expect("completion");
    assert!(items.iter().any(|i| i.label == "Println"), "{} items", items.len());

    // Hover on `greet` in `\tfmt.Println(greet("jade"))` (line 10) shows the
    // signature of the function.
    let hover = handle
        .hover(&file, Position::new(10, 14))
        .await
        .expect("hover")
        .expect("hover content");
    let hover_text = match hover.contents {
        HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(hover_text.contains("func greet(name string) string"), "{hover_text}");

    eprintln!("gopls end to end in {:?}", started.elapsed());
    handle.shutdown().await;
}

/// Wait for the diagnostics of `path` that have a message with `needle` in it.
async fn wait_diagnostics(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<LspEvent>,
    path: &Path,
    needle: &str,
) -> Option<Vec<jade_lsp::Diagnostic>> {
    let deadline = tokio::time::Instant::now() + DIAGNOSTICS_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Some(LspEvent::Diagnostics { path: p, diagnostics }))
                if p == path && diagnostics.iter().any(|d| d.message.contains(needle)) =>
            {
                return Some(diagnostics);
            }
            Ok(Some(_)) => continue,
            _ => return None,
        }
    }
}
