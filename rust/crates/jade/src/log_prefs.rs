//! Project log prefs (global, not per-workspace), in `~/.config/jade/log.json`.
//!
//! The Notion token is NOT here, for the reasons `jade_ai::chat::key` gives:
//! it comes from `NOTION_TOKEN` or the keychain. This file names only the
//! parent page that the integration can see; Jade creates one database per
//! workspace below it.
//!
//! A workspace can override any key in `<workspace>/.jade/log.json`
//! ([`LogPrefs::for_workspace`]): its own Notion page, or no log at all.
//!
//! Follows `ai_prefs.rs`: load swallows every error to defaults, save
//! swallows errors too.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LogPrefs {
    /// Record builds, runs, notes and sessions at all.
    pub enabled: bool,
    /// The URL or the id of where the pages go in Notion: a database, used
    /// as it is, or a page, which gets a new database below it.
    /// Empty: capture continues into the outbox and nothing is sent.
    pub notion_url: String,
    /// Let the local chat model decide the unclear cases and write the
    /// titles. Off: the rules decide, and the user is asked about the rest.
    pub use_model: bool,
    /// Read the Claude Code sessions of the workspace.
    pub claude_transcripts: bool,
    /// Also turn the sessions from before the first run into pages. Off: a
    /// session file is read from where it ends when Jade first sees it.
    pub transcript_backfill: bool,
    /// When the URL is a page: write the entries to the page itself as a
    /// running journal. Off: the page gets a database below it, one row per
    /// entry, which can be sorted and filtered. No effect on a database URL.
    pub journal: bool,
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl Default for LogPrefs {
    fn default() -> Self {
        LogPrefs {
            enabled: true,
            notion_url: String::new(),
            use_model: true,
            claude_transcripts: true,
            transcript_backfill: false,
            journal: false,
            path: None,
        }
    }
}

impl LogPrefs {
    /// Default path: `~/.config/jade/log.json`.
    pub fn default_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        Some(PathBuf::from(home).join(".config/jade/log.json"))
    }

    /// Load from the default path, swallowing all errors to defaults.
    pub fn load() -> LogPrefs {
        match Self::default_path() {
            Some(path) => Self::load_from(&path),
            None => LogPrefs::default(),
        }
    }

    /// Load from an explicit path (test seam). Missing/corrupt → defaults, but
    /// the path is retained so a later [`save`](Self::save) writes it back.
    pub fn load_from(path: &PathBuf) -> LogPrefs {
        let mut prefs = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<LogPrefs>(&s).ok())
            .unwrap_or_default();
        prefs.path = Some(path.clone());
        prefs
    }

    /// The per-workspace file: `<workspace>/.jade/log.json`.
    pub fn workspace_path(workspace_root: &Path) -> PathBuf {
        workspace_root.join(".jade").join("log.json")
    }

    /// These prefs with the workspace file laid over them. The file has the
    /// same keys; a key that it holds wins, every other key keeps the global
    /// value. So one project can log to its own Notion page, or turn the
    /// log off, with one line. A missing or corrupt file changes nothing.
    pub fn for_workspace(&self, workspace_root: &Path) -> LogPrefs {
        let overlay = std::fs::read_to_string(Self::workspace_path(workspace_root))
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
        let (Some(serde_json::Value::Object(overlay)), Ok(serde_json::Value::Object(mut merged))) =
            (overlay, serde_json::to_value(self))
        else {
            return self.clone();
        };
        merged.extend(overlay);
        let mut prefs: LogPrefs = match serde_json::from_value(serde_json::Value::Object(merged)) {
            Ok(p) => p,
            // One key of the wrong type: ignore the whole file, do not guess.
            Err(_) => return self.clone(),
        };
        prefs.path = self.path.clone();
        prefs
    }

    /// Write every key to the workspace file. This is what the in-app
    /// settings do: a project is its directory, and after one change there
    /// the directory holds all of its settings.
    pub fn save_for_workspace(&self, workspace_root: &Path) {
        let path = Self::workspace_path(workspace_root);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }

    /// Persist to the configured path (creating parent dirs). Errors swallowed.
    pub fn save(&self) {
        let Some(path) = &self.path else { return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_gives_defaults_and_a_partial_file_keeps_the_rest() {
        let dir = std::env::temp_dir().join(format!("jade-logprefs-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("log.json");
        let _ = std::fs::remove_file(&path);

        let mut p = LogPrefs::load_from(&path);
        assert!(p.enabled && p.use_model && p.claude_transcripts);
        assert!(!p.transcript_backfill);
        p.notion_url = "abc".into();
        p.save();
        assert_eq!(LogPrefs::load_from(&path).notion_url, "abc");

        std::fs::write(&path, r#"{"useModel": false}"#).unwrap();
        let p = LogPrefs::load_from(&path);
        assert!(!p.use_model);
        assert!(p.enabled, "a key that is absent keeps its default");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_workspace_file_overrides_only_its_own_keys() {
        let dir = std::env::temp_dir().join(format!("jade-logprefs-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".jade")).unwrap();
        let global = LogPrefs {
            notion_url: "global-page".into(),
            use_model: false,
            ..LogPrefs::default()
        };
        assert_eq!(global.for_workspace(&dir), global, "no file, no change");

        let file = LogPrefs::workspace_path(&dir);
        std::fs::write(&file, r#"{"notionUrl": "metal-llm-page", "transcriptBackfill": true}"#).unwrap();
        let p = global.for_workspace(&dir);
        assert_eq!(p.notion_url, "metal-llm-page");
        assert!(p.transcript_backfill);
        assert!(!p.use_model, "the global value stays");

        std::fs::write(&file, r#"{"enabled": "yes"}"#).unwrap();
        assert_eq!(global.for_workspace(&dir), global, "a bad file is ignored");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
