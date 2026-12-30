//! The text side of the lldb protocol: bytes to text, and text to replies.
//!
//! lldb echoes each command after its prompt at the time when it READS the
//! command, thus after the command before it is complete. The driver sends a
//! comment line (`# jade-done-7`) after each command. The text between the echo
//! of the command and the echo of the comment is the full reply. All other text
//! is asynchronous: lldb printed it with no request from the driver.

use std::sync::LazyLock;

use regex::Regex;

use crate::parse::stop_reason;

/// The prompt that the driver gives to lldb. It is different from `(lldb)`, so
/// the echo of a command is easy to find.
pub(crate) const PROMPT: &str = "JADE_LLDB> ";

/// The comment that ends a reply. The number of the command follows it.
pub(crate) const MARKER: &str = "# jade-done-";

static STOPPED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Process \d+ stopped$").unwrap());
static STOP_END_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Target \d+: \(.*\) stopped\.$").unwrap());
static EXITED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Process \d+ exited with status = (-?\d+)").unwrap());

/// Changes chunks of bytes to text. It keeps an incomplete code point at the
/// end of a chunk until the other bytes of it arrive.
#[derive(Default)]
pub(crate) struct Utf8Stream {
    tail: Vec<u8>,
}

impl Utf8Stream {
    pub(crate) fn push(&mut self, bytes: &[u8]) -> String {
        let mut data = std::mem::take(&mut self.tail);
        data.extend_from_slice(bytes);
        let mut text = String::with_capacity(data.len());
        let mut rest = data.as_slice();
        while let Err(error) = std::str::from_utf8(rest) {
            let (good, bad) = rest.split_at(error.valid_up_to());
            text.push_str(&String::from_utf8_lossy(good));
            match error.error_len() {
                Some(len) => {
                    text.push(char::REPLACEMENT_CHARACTER);
                    rest = &bad[len..];
                }
                None => {
                    self.tail = bad.to_vec();
                    return text;
                }
            }
        }
        text.push_str(&String::from_utf8_lossy(rest));
        text
    }

    /// The bytes that never became a full code point.
    pub(crate) fn finish(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.tail)).into_owned()
    }
}

/// Splits the text of lldb into replies and asynchronous text, and finds each
/// stop and each exit in both of them.
#[derive(Default)]
pub(crate) struct Framer {
    /// The last line, until its line break arrives.
    line: String,
    /// The number of the last command that the driver sent.
    sent: u64,
    /// The number of the last marker that came back.
    seen: u64,
    /// lldb read a command, and the marker of that command did not come back.
    echoed: bool,
    /// The last command starts the program again (`continue`, `next`, ...).
    resumes: bool,
    reply: String,
    /// The current line is in the text block of a stop.
    in_stop: bool,
    /// A stop that the driver did not report. The text is the stop reason of
    /// the block, and it can be empty.
    stop: Option<String>,
    /// A stop that came before the last resume command ran. That command made
    /// it obsolete, but only when the command did not fail.
    stale_stop: Option<String>,
    pub(crate) exit: Option<i32>,
    pub(crate) running: bool,
}

impl Framer {
    /// Register a new command and return its number.
    pub(crate) fn begin(&mut self, resumes: bool) -> u64 {
        // The banner of lldb has the default prompt, so all text before the
        // first marker is the reply of the first command.
        if self.sent == 0 {
            self.echoed = true;
        }
        self.sent += 1;
        self.resumes = resumes;
        self.stale_stop = None;
        self.reply.clear();
        self.sent
    }

    /// The reply of the last command is complete.
    pub(crate) fn done(&self) -> bool {
        self.seen >= self.sent
    }

    pub(crate) fn take_reply(&mut self) -> String {
        std::mem::take(&mut self.reply)
    }

    pub(crate) fn has_stop(&self) -> bool {
        self.stop.is_some()
    }

    pub(crate) fn take_stop(&mut self) -> Option<String> {
        self.stop.take()
    }

    /// The last resume command failed: go back to the state before it.
    pub(crate) fn resume_failed(&mut self, was_running: bool) {
        let stale = self.stale_stop.take();
        self.running = was_running && stale.is_none() && self.stop.is_none();
        self.stop = self.stop.take().or(stale);
    }

    /// Add text of lldb. Returns the asynchronous part of it.
    pub(crate) fn feed(&mut self, text: &str) -> String {
        let mut output = String::new();
        self.line.push_str(text);
        let buffered = std::mem::take(&mut self.line);
        for piece in buffered.split_inclusive('\n') {
            match piece.strip_suffix('\n') {
                Some(line) => self.on_line(line.strip_suffix('\r').unwrap_or(line), &mut output),
                None => self.line = piece.to_string(),
            }
        }
        output
    }

    /// lldb closed its output: use the last line without a line break.
    pub(crate) fn finish(&mut self) -> String {
        let mut output = String::new();
        let line = std::mem::take(&mut self.line);
        if !line.is_empty() {
            self.on_line(&line, &mut output);
        }
        output
    }

    fn on_line(&mut self, line: &str, output: &mut String) {
        let Some((before, command)) = split_prompt(line) else {
            return self.on_text(line, output);
        };
        if !before.is_empty() {
            self.on_text(before, output);
        }
        if STOPPED_RE.is_match(command) || EXITED_RE.is_match(command) {
            return self.on_text(command, output);
        }
        self.in_stop = false;
        let marker = command
            .strip_prefix(MARKER)
            .and_then(|n| n.trim().parse::<u64>().ok());
        if let Some(number) = marker {
            self.seen = self.seen.max(number);
            self.echoed = false;
            return;
        }
        self.echoed = true;
        if self.resumes && self.waits() {
            self.stale_stop = self.stop.take();
            self.running = true;
        }
    }

    fn on_text(&mut self, line: &str, output: &mut String) {
        let mut asynchronous = !self.echoed;
        if let Some(found) = EXITED_RE.captures(line) {
            self.exit.get_or_insert(found[1].parse().unwrap_or(-1));
            self.running = false;
            asynchronous = true;
        } else if STOPPED_RE.is_match(line) {
            self.stop = Some(String::new());
            self.running = false;
            self.in_stop = true;
            asynchronous = true;
        } else if self.in_stop {
            // lldb writes the block of a stop in one piece, so no line of a
            // reply can be between its first line and its `Target` line.
            if let (Some(reason), Some(text)) = (stop_reason(line), self.stop.as_mut()) {
                if text.is_empty() {
                    *text = reason;
                }
            }
            self.in_stop = !STOP_END_RE.is_match(line);
            asynchronous = true;
        }

        if asynchronous {
            output.push_str(line);
            output.push('\n');
        } else if self.waits() {
            self.reply.push_str(line);
            self.reply.push('\n');
        }
        // All other text is the late reply of a command that had a timeout.
    }

    /// The current text belongs to the command that the driver waits for.
    fn waits(&self) -> bool {
        self.echoed && self.seen + 1 == self.sent
    }
}

/// Split a line at the prompt into the text before it and the echo after it.
/// The echo is at the start of a line, but a text without a line break can be
/// before a marker.
fn split_prompt(line: &str) -> Option<(&str, &str)> {
    if let Some(mut echo) = line.strip_prefix(PROMPT) {
        while let Some(rest) = echo.strip_prefix(PROMPT) {
            echo = rest;
        }
        return Some(("", echo));
    }
    let at = line.find(PROMPT)?;
    let echo = &line[at + PROMPT.len()..];
    echo.starts_with(MARKER).then(|| (&line[..at], echo))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STOP: &str = "Process 71 stopped\n\
        * thread #1, queue = 'com.apple.main-thread', stop reason = breakpoint 1.1\n    \
        frame #0: 0x000000010000054c prog`main at prog.cpp:15:15\n\
        Target 0: (prog) stopped.\n";

    /// A framer after the handshake.
    fn ready() -> Framer {
        let mut framer = Framer::default();
        framer.begin(false);
        let output = framer.feed(
            "(lldb) target create \"./p\"\nCurrent executable set to './p' (arm64).\n\
             (lldb) settings set prompt \"JADE_LLDB> \"\nJADE_LLDB> # jade-done-1\n",
        );
        assert_eq!(output, "");
        assert!(framer.done());
        assert!(framer
            .take_reply()
            .contains("Current executable set to './p'"));
        framer
    }

    #[test]
    fn a_code_point_is_never_split() {
        let mut stream = Utf8Stream::default();
        let bytes = "a é € 🙂".as_bytes();
        let text: String = bytes.iter().map(|b| stream.push(&[*b])).collect();
        assert_eq!(text, "a é € 🙂");
        assert_eq!(stream.finish(), "");
    }

    #[test]
    fn a_wrong_byte_does_not_block_the_stream() {
        let mut stream = Utf8Stream::default();
        assert_eq!(stream.push(b"a\xffb\xe2\x82"), "a\u{FFFD}b");
        assert_eq!(stream.push(b"\xacc"), "€c");
        assert_eq!(stream.push(b"\xe2"), "");
        assert_eq!(stream.finish(), "\u{FFFD}");
    }

    #[test]
    fn a_reply_is_the_text_between_the_echo_and_the_marker() {
        let mut framer = ready();
        framer.begin(false);
        // The chunks do not agree with the lines.
        let text = "async one\nJADE_LLDB> bt\nerror: Command requires a current process.\n\
                    JADE_LLDB> # jade-done-2\nasync two\n";
        let mut output = String::new();
        for c in text.chars() {
            output.push_str(&framer.feed(&c.to_string()));
        }
        assert!(framer.done());
        assert_eq!(
            framer.take_reply(),
            "error: Command requires a current process.\n"
        );
        assert_eq!(output, "async one\nasync two\n");
        assert!(!framer.has_stop());
    }

    #[test]
    fn a_stop_in_a_reply_is_found_and_removed_from_the_reply() {
        let mut framer = ready();
        framer.running = true;
        framer.begin(false);
        let output = framer.feed(&format!(
            "JADE_LLDB> breakpoint list\nCurrent breakpoints:\n{STOP}\
             1: file = 'p.cpp', line = 22\nJADE_LLDB> # jade-done-2\n"
        ));
        assert_eq!(output, STOP);
        assert_eq!(
            framer.take_reply(),
            "Current breakpoints:\n1: file = 'p.cpp', line = 22\n"
        );
        assert_eq!(framer.take_stop().as_deref(), Some("breakpoint 1.1"));
        assert!(!framer.has_stop());
        assert!(!framer.running);
    }

    #[test]
    fn the_backtrace_and_the_locals_do_not_give_a_stop() {
        let mut framer = ready();
        framer.begin(false);
        framer.feed(
            "JADE_LLDB> bt 256\n* thread #1, stop reason = breakpoint 1.1\n  \
             * frame #0: 0x1 p`main at p.cpp:3:1\nJADE_LLDB> # jade-done-2\n",
        );
        framer.begin(false);
        framer.feed(
            "JADE_LLDB> frame variable -T\n(std::string) s = \"Process 1 stopped\\n\
             Process 1 exited with status = 3\"\nJADE_LLDB> # jade-done-3\n",
        );
        assert!(framer.done() && !framer.has_stop());
        assert_eq!(framer.exit, None);
    }

    #[test]
    fn an_exit_is_found_in_a_reply_and_in_asynchronous_text() {
        let line = "Process 71 exited with status = 9 (0x00000009) killed\n";
        let mut framer = ready();
        framer.feed(line);
        assert_eq!(framer.exit, Some(9));

        let mut framer = ready();
        framer.begin(true);
        let output = framer.feed(&format!("JADE_LLDB> continue\nProcess 71 resuming\n{line}"));
        assert_eq!(framer.exit, Some(9));
        assert_eq!(output, line);
    }

    #[test]
    fn a_restarted_process_is_not_a_stop() {
        let mut framer = ready();
        framer.feed("Process 71 stopped and restarted: thread 1 received signal: SIGCHLD\n");
        assert!(!framer.has_stop());
    }

    #[test]
    fn a_late_reply_is_not_the_reply_of_the_next_command() {
        let mut framer = ready();
        framer.begin(false);
        framer.feed("JADE_LLDB> bt\nhalf\n");
        assert!(!framer.done());
        // The timeout occurs here.
        framer.begin(false);
        let output = framer
            .feed("late\nJADE_LLDB> # jade-done-2\nJADE_LLDB> frame variable -T\n(int) x = 7\n");
        assert_eq!(output, "");
        assert!(!framer.done());
        framer.feed("JADE_LLDB> # jade-done-3\n");
        assert!(framer.done());
        assert_eq!(framer.take_reply(), "(int) x = 7\n");
    }

    #[test]
    fn a_resume_command_removes_the_stop_before_it() {
        let mut framer = ready();
        framer.begin(true);
        framer.feed(&format!(
            "{STOP}JADE_LLDB> continue\nProcess 71 resuming\nJADE_LLDB> # jade-done-2\n"
        ));
        assert!(framer.running && !framer.has_stop());

        // The command failed, so the stop is real.
        framer.begin(true);
        framer.feed(&format!(
            "{STOP}JADE_LLDB> finish\nerror: invalid thread\nJADE_LLDB> # jade-done-3\n"
        ));
        framer.resume_failed(true);
        assert!(!framer.running && framer.has_stop());
    }

    #[test]
    fn a_marker_after_text_without_a_line_break_ends_the_reply() {
        let mut framer = ready();
        framer.begin(false);
        framer.feed("JADE_LLDB> x\nno line breakJADE_LLDB> # jade-done-2\n");
        assert!(framer.done());
        assert_eq!(framer.take_reply(), "no line break\n");
    }

    #[test]
    fn the_last_line_is_not_lost_at_the_end() {
        let mut framer = ready();
        assert_eq!(framer.feed("the end"), "");
        assert_eq!(framer.finish(), "the end\n");
    }
}
