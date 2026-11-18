//! The Python language server (docs/python-mode.md).
//!
//! Jade ships no Python server. It starts one that the machine already has:
//! `basedpyright-langserver`, `pyright-langserver`, or `pylsp`
//! ([`jade_build::python::language_server`] has the search order). The server
//! runs next to clangd, on the same [`jade_lsp`] client, and serves the `.py`
//! and `.pyi` tabs: diagnostics, completion, hover, signature help, and
//! go-to-definition.
//!
//! Pure module: no GPUI. [`server_spec`] turns the found program into a
//! [`ServerSpec`]; the app owns the session.

use std::path::Path;

use jade_lsp::ServerSpec;
use serde_json::{json, Value};

/// True for a file the Python server handles.
pub fn is_python(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("py") || e.eq_ignore_ascii_case("pyi"))
}

/// The server to start for a project in `root`, or `None` when the machine
/// has no Python language server.
pub fn server_spec(root: &Path) -> Option<ServerSpec> {
    let (program, name) = jade_build::python::language_server(root)?;
    let venv = jade_build::python::project_venv(root);
    let python = jade_build::python::interpreter(root);
    let (args, settings) = if name == "pylsp" {
        (Vec::new(), pylsp_settings(venv.as_deref()))
    } else {
        (vec!["--stdio".to_string()], pyright_settings(python.as_deref()))
    };
    Some(ServerSpec {
        name,
        program,
        args,
        init_options: Value::Null,
        settings,
    })
}

/// pylsp settings: pyflakes finds the errors (undefined names, unused
/// imports, syntax errors). The style checkers stay off, because a line-length
/// warning on every long line hides the real problems. jedi reads the packages
/// of the project venv, so completion knows the installed libraries.
fn pylsp_settings(venv: Option<&Path>) -> Value {
    let mut jedi = json!({});
    if let Some(venv) = venv {
        jedi["environment"] = json!(venv.display().to_string());
    }
    json!({ "pylsp": { "plugins": {
        "pyflakes": { "enabled": true },
        "pycodestyle": { "enabled": false },
        "mccabe": { "enabled": false },
        "pylint": { "enabled": false },
        "flake8": { "enabled": false },
        "pydocstyle": { "enabled": false },
        "autopep8": { "enabled": false },
        "yapf": { "enabled": false },
        "jedi": jedi,
    }}})
}

/// pyright / basedpyright settings: the interpreter of the project, so the
/// imports resolve against its packages, and diagnostics for the open files
/// only.
fn pyright_settings(python: Option<&Path>) -> Value {
    let mut py = json!({ "analysis": {
        "autoSearchPaths": true,
        "useLibraryCodeForTypes": true,
        "diagnosticMode": "openFilesOnly",
    }});
    if let Some(python) = python {
        py["pythonPath"] = json!(python.display().to_string());
    }
    let analysis = py["analysis"].clone();
    json!({ "python": py, "basedpyright": { "analysis": analysis } })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_paths() {
        assert!(is_python(Path::new("train.py")));
        assert!(is_python(Path::new("stubs/torch.PYI")));
        assert!(!is_python(Path::new("main.cpp")));
        assert!(!is_python(Path::new("py")));
    }

    #[test]
    fn pylsp_settings_keep_pyflakes_and_drop_the_style_checkers() {
        let s = pylsp_settings(Some(Path::new("/proj/.venv")));
        let plugins = &s["pylsp"]["plugins"];
        assert_eq!(plugins["pyflakes"]["enabled"], json!(true));
        assert_eq!(plugins["pycodestyle"]["enabled"], json!(false));
        assert_eq!(plugins["jedi"]["environment"], json!("/proj/.venv"));
        assert!(pylsp_settings(None)["pylsp"]["plugins"]["jedi"]
            .get("environment")
            .is_none());
    }

    #[test]
    fn pyright_settings_carry_the_interpreter() {
        let s = pyright_settings(Some(Path::new("/proj/.venv/bin/python")));
        assert_eq!(s["python"]["pythonPath"], json!("/proj/.venv/bin/python"));
        assert_eq!(s["python"]["analysis"]["diagnosticMode"], json!("openFilesOnly"));
    }
}
