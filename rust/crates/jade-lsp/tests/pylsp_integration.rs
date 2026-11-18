//! Integration test against a real `pylsp` (python-lsp-server).
//!
//! Skips (prints and returns) when no `pylsp` is on the PATH or in the
//! Anaconda directory, so a machine without it stays green. It proves that
//! [`LspClient::initialize_server`] drives a server that is not clangd:
//! the settings reach it, a Python document opens, and diagnostics and
//! completion come back.

use std::path::{Path, PathBuf};
use std::time::Duration;

use jade_lsp::{LspClient, LspEvent, Position, ServerSpec};
use serde_json::json;

fn find_pylsp() -> Option<PathBuf> {
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':')
        .map(PathBuf::from)
        .chain([PathBuf::from("/opt/anaconda3/bin"), PathBuf::from("/opt/homebrew/bin")])
        .map(|d| d.join("pylsp"))
        .find(|p| p.is_file())
}

#[tokio::test]
async fn pylsp_end_to_end() {
    let Some(program) = find_pylsp() else {
        eprintln!("SKIP: no pylsp");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let file = root.join("demo.py");
    let text = "import os\n\n\ndef main():\n    value = 1\n    return valu\n\n\nos.pa\n";
    std::fs::write(&file, text).unwrap();

    let spec = ServerSpec {
        name: "pylsp".into(),
        program,
        args: Vec::new(),
        init_options: serde_json::Value::Null,
        settings: json!({ "pylsp": { "plugins": {
            "pyflakes": { "enabled": true },
            "pycodestyle": { "enabled": false },
            "mccabe": { "enabled": false },
        }}}),
    };
    let mut handle = LspClient::initialize_server(&root, &spec)
        .await
        .expect("pylsp starts");
    let mut events = handle.take_events().unwrap();
    handle.did_open(&file, text, 1).unwrap();

    // pyflakes reports the undefined name `valu`. No style warning comes with
    // it: pycodestyle is off.
    let diagnostics = wait_diagnostics(&mut events, &file).await.expect("diagnostics");
    assert!(
        diagnostics.iter().any(|d| d.message.contains("valu")),
        "{diagnostics:?}"
    );
    assert!(
        diagnostics.iter().all(|d| d.source.as_deref() != Some("pycodestyle")),
        "{diagnostics:?}"
    );

    // jedi completes `os.pa` to `os.path`.
    let items = handle
        .completion(&file, Position::new(8, 5))
        .await
        .expect("completion");
    assert!(items.iter().any(|i| i.label.starts_with("path")), "{} items", items.len());

    handle.shutdown().await;
}

async fn wait_diagnostics(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<LspEvent>,
    path: &Path,
) -> Option<Vec<jade_lsp::Diagnostic>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Some(LspEvent::Diagnostics { path: p, diagnostics }))
                if p == path && !diagnostics.is_empty() =>
            {
                return Some(diagnostics);
            }
            Ok(Some(_)) => continue,
            _ => return None,
        }
    }
}
