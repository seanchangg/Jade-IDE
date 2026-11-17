//! Incidents: a failed build or run, every repeat of the same failure, and
//! the passing run that ended it.
//!
//! The state machine is pure. [`step`] takes the open incident and one
//! finished build or run, and says what changed. The caller does the slow
//! parts (the git checkpoint, the decision, the page).

use serde::{Deserialize, Serialize};

/// What produced an outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Build,
    Run,
    Debug,
}

impl Phase {
    /// A debug session and a plain run fail and pass for the same reasons.
    fn is_run(self) -> bool {
        !matches!(self, Phase::Build)
    }
}

/// One finished build or run, reduced to what the log needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    pub phase: Phase,
    pub ok: bool,
    /// The user pressed Stop. Never a failure, never a fix.
    pub stopped: bool,
    pub signal: Option<i32>,
    /// One line that names the failure: the first compiler error, or
    /// [`headline_from_stderr`] for a run.
    pub headline: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    /// The compiler errors or the stderr of the run.
    pub error_text: String,
    /// The last lines of the output panel.
    pub output_tail: String,
    pub epoch: i64,
}

/// A question to Claude Code that was asked while the incident was open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub prompt: String,
    pub reply: String,
}

/// A failure that has not passed yet. Serialized into the outbox so that it
/// survives a restart of the app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incident {
    pub signature: String,
    pub phase: Phase,
    pub headline: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub error_text: String,
    pub output_tail: String,
    pub signal: Option<i32>,
    pub opened_epoch: i64,
    pub last_epoch: i64,
    pub attempts: u32,
    /// The checkpoint commit taken when the incident opened.
    pub open_sha: Option<String>,
    /// The lines around the error, for a workspace that is not a git repo.
    pub excerpt: Option<String>,
    pub questions: Vec<Question>,
}

/// The longest error text and output tail that an incident keeps.
const MAX_ERROR_BYTES: usize = 6000;
const MAX_TAIL_LINES: usize = 30;

impl Incident {
    fn open(o: &RunOutcome) -> Self {
        Incident {
            signature: signature(o),
            phase: o.phase,
            headline: o.headline.clone(),
            file: o.file.clone(),
            line: o.line,
            error_text: head(&o.error_text, MAX_ERROR_BYTES),
            output_tail: tail_lines(&o.output_tail, MAX_TAIL_LINES),
            signal: o.signal,
            opened_epoch: o.epoch,
            last_epoch: o.epoch,
            attempts: 1,
            open_sha: None,
            excerpt: None,
            questions: Vec::new(),
        }
    }
}

/// What one outcome did to the open incident.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Step {
    /// The incident that this outcome ended: a passing run, or a different
    /// failure that took its place.
    pub closed: Option<Incident>,
    /// A new incident is open and needs a checkpoint.
    pub opened: bool,
}

/// Apply one finished build or run.
///
/// - A stopped run changes nothing.
/// - A failure opens an incident, or adds an attempt to the open one when
///   the signature matches. A different signature closes the open incident
///   (that error is gone) and opens a new one.
/// - A pass closes the incident of the same phase. A passing build does not
///   close a run incident: only a passing run shows that the crash is gone.
pub fn step(open: &mut Option<Incident>, o: &RunOutcome) -> Step {
    if o.stopped {
        return Step::default();
    }
    if o.ok {
        let closes = open
            .as_ref()
            .is_some_and(|inc| inc.phase.is_run() == o.phase.is_run());
        return Step {
            closed: if closes { open.take() } else { None },
            opened: false,
        };
    }
    let sig = signature(o);
    match open {
        Some(inc) if inc.signature == sig => {
            inc.attempts += 1;
            inc.last_epoch = o.epoch;
            inc.error_text = head(&o.error_text, MAX_ERROR_BYTES);
            inc.output_tail = tail_lines(&o.output_tail, MAX_TAIL_LINES);
            inc.signal = inc.signal.or(o.signal);
            Step::default()
        }
        _ => {
            let closed = open.replace(Incident::open(o));
            Step { closed, opened: true }
        }
    }
}

/// The identity of a failure: the phase, the file name and the headline with
/// every path cut to its file name and every number replaced by `#`. Two
/// builds that fail on the same error give the same signature when the line
/// number moved.
pub fn signature(o: &RunOutcome) -> String {
    let phase = if o.phase.is_run() { "run" } else { "build" };
    let file = o.file.as_deref().map(base_name).unwrap_or("");
    let mut words = Vec::new();
    for token in o.headline.split_whitespace() {
        let token = if token.contains('/') { base_name(token) } else { token };
        let mut word = String::new();
        let mut in_number = false;
        for c in token.chars() {
            if c.is_ascii_digit() {
                if !in_number {
                    word.push('#');
                }
                in_number = true;
            } else {
                in_number = false;
                word.push(c);
            }
        }
        words.push(word);
    }
    let signal = o.signal.map(|s| format!(" sig{s}")).unwrap_or_default();
    format!("{phase}|{file}|{}{signal}", words.join(" "))
}

/// One line that names a failed run, from its stderr: the first line that
/// reads like an error, else the last line with text.
pub fn headline_from_stderr(stderr: &str, exit_code: i32, signal: Option<i32>) -> String {
    const MARKS: [&str; 8] = [
        "ERROR:",
        "error:",
        "Assertion",
        "assertion",
        "panicked",
        "terminating",
        "Segmentation",
        "fatal",
    ];
    let lines: Vec<&str> = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if let Some(l) = lines.iter().find(|l| MARKS.iter().any(|m| l.contains(m))) {
        return crate::clip(l, 200);
    }
    match (signal, lines.last()) {
        (Some(s), _) => format!("Run ended with signal {s} ({})", signal_name(s)),
        (None, Some(l)) => crate::clip(l, 200),
        (None, None) => format!("Run ended with exit code {exit_code}"),
    }
}

fn signal_name(signal: i32) -> &'static str {
    match signal {
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        8 => "SIGFPE",
        9 => "SIGKILL",
        10 => "SIGBUS",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        15 => "SIGTERM",
        _ => "signal",
    }
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The first `max` bytes of `s`, cut at a line end when there is one.
fn head(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let cut = s[..end].rfind('\n').unwrap_or(end);
    format!("{}\n…", &s[..cut])
}

fn tail_lines(s: &str, max: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(max)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fail(phase: Phase, headline: &str, epoch: i64) -> RunOutcome {
        RunOutcome {
            phase,
            ok: false,
            stopped: false,
            signal: None,
            headline: headline.to_string(),
            file: Some("/w/src/model.cpp".to_string()),
            line: Some(10),
            error_text: headline.to_string(),
            output_tail: String::new(),
            epoch,
        }
    }

    fn pass(phase: Phase, epoch: i64) -> RunOutcome {
        RunOutcome {
            ok: true,
            headline: String::new(),
            file: None,
            line: None,
            ..fail(phase, "", epoch)
        }
    }

    #[test]
    fn signature_ignores_line_numbers_and_directories() {
        let a = fail(Phase::Build, "/w/src/model.cpp:10:4: no member named 'x' in 'Buf12'", 0);
        let mut b = fail(Phase::Build, "/other/src/model.cpp:42:9: no member named 'x' in 'Buf7'", 0);
        b.file = Some("/other/src/model.cpp".to_string());
        assert_eq!(signature(&a), signature(&b));
        let c = fail(Phase::Build, "use of undeclared identifier 'y'", 0);
        assert_ne!(signature(&a), signature(&c));
    }

    #[test]
    fn fail_fail_pass_is_one_incident_with_two_attempts() {
        let mut open = None;
        let s = step(&mut open, &fail(Phase::Build, "no member named 'x'", 100));
        assert!(s.opened && s.closed.is_none());
        let s = step(&mut open, &fail(Phase::Build, "no member named 'x'", 160));
        assert_eq!(s, Step::default());
        let s = step(&mut open, &pass(Phase::Build, 220));
        let closed = s.closed.expect("the pass closes the incident");
        assert_eq!((closed.attempts, closed.opened_epoch, closed.last_epoch), (2, 100, 160));
        assert!(open.is_none());
    }

    #[test]
    fn a_stop_is_neither_a_failure_nor_a_fix() {
        let mut open = None;
        let mut stopped = fail(Phase::Run, "", 5);
        stopped.stopped = true;
        assert_eq!(step(&mut open, &stopped), Step::default());
        assert!(open.is_none());

        step(&mut open, &fail(Phase::Run, "Assertion failed: (n > 0)", 10));
        let mut stopped = pass(Phase::Run, 20);
        stopped.stopped = true;
        assert_eq!(step(&mut open, &stopped), Step::default());
        assert!(open.is_some());
    }

    #[test]
    fn a_passing_build_leaves_a_run_incident_open() {
        let mut open = None;
        step(&mut open, &fail(Phase::Run, "Assertion failed: (n > 0)", 10));
        assert!(step(&mut open, &pass(Phase::Build, 20)).closed.is_none());
        assert!(step(&mut open, &pass(Phase::Debug, 30)).closed.is_some());
    }

    #[test]
    fn a_different_failure_replaces_the_open_one() {
        let mut open = None;
        step(&mut open, &fail(Phase::Build, "no member named 'x'", 10));
        let s = step(&mut open, &fail(Phase::Build, "expected ';'", 20));
        assert!(s.opened);
        assert_eq!(s.closed.map(|i| i.headline), Some("no member named 'x'".to_string()));
        assert_eq!(open.map(|i| i.headline), Some("expected ';'".to_string()));
    }

    #[test]
    fn stderr_headline_prefers_the_error_line() {
        let err = "loading weights\n==1==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x1\n#0 0x1 in f";
        assert!(headline_from_stderr(err, -1, None).contains("heap-buffer-overflow"));
        assert_eq!(headline_from_stderr("", -1, Some(11)), "Run ended with signal 11 (SIGSEGV)");
        assert_eq!(headline_from_stderr("", 3, None), "Run ended with exit code 3");
        assert_eq!(headline_from_stderr("bad shape\n", 1, None), "bad shape");
    }
}
