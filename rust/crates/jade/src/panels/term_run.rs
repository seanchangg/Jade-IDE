//! The click-to-run path for the TERMINAL panel.
//!
//! A click on a command line in the grid (see `term_commands`) runs it at
//! once. A sensitive command needs a double click; the panel enforces that
//! before it calls [`JadeApp::run_term_command`]. Two targets:
//!
//! - [`RunTarget::Same`]: type the command into the terminal that showed it.
//!   When that terminal looks like a Claude Code session the text gets the
//!   `!` prefix, so Claude Code runs it and keeps the output in the
//!   conversation.
//! - [`RunTarget::NewTab`] (⌘-click): open one more shell in the usual
//!   terminal cwd and type the command there, without the prefix.
//!
//! The bytes go out in stages with a short pause between them
//! ([`RunPlan`]). Claude Code treats one large input chunk as a paste, and a
//! `!` that arrives in the same chunk as the text does not switch it to shell
//! mode, so the prefix, the text, and the Enter are three writes.

use std::sync::Arc;
use std::time::Duration;

use jade_term::{TermId, TermManager};

use crate::app::JadeApp;
use crate::panels::term_commands::{looks_like_claude_code, CommandHit};

/// Where the command goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunTarget {
    /// The terminal that showed the command.
    Same,
    /// A fresh shell tab.
    NewTab,
}

/// The writes a run sends to a PTY, in order. Each stage waits `pause` before
/// it goes out. Pure, so tests can check it without a PTY.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPlan {
    pub target: RunTarget,
    pub stages: Vec<Vec<u8>>,
    pub pause: Duration,
}

/// Pause between the stages of a run into a live terminal. Ink polls stdin
/// per tick; 60 ms keeps the `!`, the text, and the Enter as three inputs.
const STAGE_PAUSE: Duration = Duration::from_millis(60);
/// A new shell needs longer before its first input: zsh reads its rc files
/// and prints the prompt first, and input typed before that can be dropped.
const NEW_SHELL_PAUSE: Duration = Duration::from_millis(400);

/// Build the plan for `text`. A `!` prefix is its own stage; the Enter is the
/// last one. Newlines in the text become CR, like the paste path.
pub fn run_plan(text: &str, via_claude: bool, target: RunTarget) -> RunPlan {
    let body = text.trim().replace("\r\n", "\r").replace('\n', "\r");
    let mut stages = Vec::new();
    if via_claude && target == RunTarget::Same {
        stages.push(b"!".to_vec());
        stages.push(format!(" {body}").into_bytes());
    } else {
        stages.push(body.into_bytes());
    }
    stages.push(b"\r".to_vec());
    RunPlan {
        target,
        stages,
        pause: if target == RunTarget::NewTab {
            NEW_SHELL_PAUSE
        } else {
            STAGE_PAUSE
        },
    }
}

/// Send a plan to terminal `id` from a helper thread, so the UI thread never
/// sleeps. The first stage also waits `pause` (a new shell needs it; a live
/// one does not mind).
pub(crate) fn send_plan(term: Arc<TermManager>, id: TermId, plan: RunPlan) {
    std::thread::spawn(move || {
        for stage in plan.stages {
            std::thread::sleep(plan.pause);
            term.write(id, &stage);
        }
    });
}

impl JadeApp {
    /// Run `hit` from the active terminal's grid. Returns the plan that went
    /// out (tests read it; it is also kept in `term_last_run`), or `None`
    /// when there is no active terminal or the text is empty. `NewTab` opens
    /// the shell first and makes it the active tab.
    pub fn run_term_command(&mut self, hit: &CommandHit, target: RunTarget) -> Option<RunPlan> {
        if hit.text.trim().is_empty() {
            return None;
        }
        let session = self.active_term()?;
        let via_claude = session
            .snapshot
            .as_ref()
            .is_some_and(looks_like_claude_code);
        let id = match target {
            RunTarget::Same => session.id,
            RunTarget::NewTab => {
                self.spawn_terminal();
                self.active_term().map(|s| s.id)?
            }
        };
        let plan = run_plan(&hit.text, via_claude, target);
        send_plan(self.term.clone(), id, plan.clone());
        self.pin_terminal_to_bottom();
        self.term_last_run = Some(plan.clone());
        Some(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_splits_the_prefix_from_the_text() {
        let p = run_plan("cargo build --release", true, RunTarget::Same);
        assert_eq!(
            p.stages,
            vec![
                b"!".to_vec(),
                b" cargo build --release".to_vec(),
                b"\r".to_vec()
            ]
        );
        assert_eq!(p.pause, STAGE_PAUSE);
        // A plain shell gets the text and the Enter only.
        let p = run_plan("  git status ", false, RunTarget::Same);
        assert_eq!(p.stages, vec![b"git status".to_vec(), b"\r".to_vec()]);
        // A new tab never gets the prefix, and waits for the shell.
        let p = run_plan("git status", true, RunTarget::NewTab);
        assert_eq!(p.stages, vec![b"git status".to_vec(), b"\r".to_vec()]);
        assert_eq!(p.pause, NEW_SHELL_PAUSE);
        // Newlines become CR like a keyboard.
        let p = run_plan("a\nb", false, RunTarget::Same);
        assert_eq!(p.stages[0], b"a\rb".to_vec());
    }
}
