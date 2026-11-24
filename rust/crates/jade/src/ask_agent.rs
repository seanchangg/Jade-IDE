//! The agent behind Ask (⌘K): Claude Code in headless mode, with tools that
//! only read.
//!
//! A question about a selection is frequently a question about the project:
//! who calls this function, where a type comes from, what a library does.
//! The Explain context (the selection and the lines near it) cannot answer
//! that. So Ask runs `claude -p` in the project root with the tools `Read`,
//! `Grep`, `Glob`, `WebSearch`, and `WebFetch`, and the model looks for what
//! it needs. No tool can write a file or run a command.
//!
//! The program is the one the project log uses (`project_log::claude_command`),
//! with the login of Claude Code. Without the program, or with the local
//! model selected, Ask sends one chat request with no tools
//! ([`crate::explain::ask_request`]).
//!
//! The parser and the prompt here are pure. [`run`] is the only I/O.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use jade_ai::{ChatDelta, ChatError, ChatModel, ChatProviderId, ChatRequest, Effort, StopReason};
use serde_json::Value;

use crate::explain::{build_user_message, push_question, Selected, Turn};

/// The tools the agent gets. Each one only reads.
pub const TOOLS: &str = "Read,Grep,Glob,WebSearch,WebFetch";
/// How long one answer can take, with all its tool calls.
pub const TIMEOUT: Duration = Duration::from_secs(300);
/// Longest step label the card shows.
const MAX_LABEL_CHARS: usize = 72;

/// Held byte-stable for the same reason [`crate::explain::EXPLAIN_SYSTEM`] is.
pub const SYSTEM: &str = "\
You answer a question from a developer about a fragment of source code, in a \
small card in their editor. You operate in the root directory of their project.

The question is under \"--- question ---\". It is about the lines under \
\"--- selection ---\". The message also holds the declarations that the \
selection uses, an outline of the file, and the lines near the selection. \
When the developer asked earlier questions, they and your answers are under \
\"--- conversation ---\", and the question can refer to them.

You have tools. Use them when the message does not hold the answer:
- Use Grep and Glob to find callers, definitions, and related files in the project.
- Use Read to read a file. The path of the file that holds the selection is in the message.
- Use WebSearch and WebFetch for a library, an API, a standard, or an error that the project does not explain.
Make only the lookups that the question needs. If the message already holds \
the answer, use no tools. Do not write text before a tool call or between \
tool calls. Write only the final answer.

Before you answer, find what the developer believes about the selected lines. \
A question frequently holds an assumption, and the assumption is frequently \
the real problem: the developer read an expression incorrectly, or expects \
the code to do a different thing. Compare the assumption with what the \
selected lines do.

Start with the direct answer to what the developer wants to know. If the \
assumption is wrong, say so first, and show the exact expression from the \
selection that the developer read incorrectly, with what it evaluates to. Do \
not answer a yes-or-no question literally when its assumption is wrong: \
correct the assumption, then answer. If the developer is right, say that the \
developer is right.

Keep the answer on the selected lines. Use other lines, other files, and the \
web only as evidence for the answer. Do not explain lines that the question \
is not about. Do not add advice that the developer did not ask for. \
Refer to code in other \
files as `path:line`. Give the URL of a web page that you used. If you cannot \
find the answer, write that, and name what you looked for. Never invent a \
fact about code that you did not read.

Write nothing else. Do not greet the reader. Do not repeat the question. Do \
not tell the reader which tools you used. Do not offer to say more.

Write in ASD-STE100 Simplified Technical English:
- Use the simple word. Use one word for one meaning, and the same term each time.
- Keep every sentence short. Use a maximum of 25 words in a sentence.
- Give one idea in each sentence.
- Use the active voice. Do not use the passive voice.
- Use the simple tenses: past, present, and future.
- Do not use the -ing form as a noun or as an adjective.
- Keep the articles: a, an, the.
- Do not use contractions. Write \\\"do not\\\", not \\\"don't\\\".
- Do not use a noun cluster of more than three words.
- Do not use slang, jargon, idioms, or humor.
- Limit a paragraph to six sentences.

Length: two to five sentences for a question about the selected lines. Use \
more only when the answer needs facts from other files or the web, and never \
more than 200 words of \
prose.

Formatting: put identifiers, types, paths, and expressions in backticks. You \
may use **bold** for a term you define. When the question asks for code, give \
it in one fenced code block, and keep it to the lines that change. Use a list \
only for separate steps or separate places in the project. Do not use \
headings or tables.";

/// Build the request for the agent: the Explain context, where the selection
/// is in the project, then the question.
///
/// `root` is the directory the agent runs in. The path of the file is given
/// relative to it, so that the model can read the whole file.
pub fn request(sel: &Selected<'_>, question: &str, history: &[Turn], root: &Path) -> ChatRequest {
    let mut user = build_user_message(sel);
    let path = sel.path.strip_prefix(root).unwrap_or(sel.path);
    user.push_str("\n--- project ---\n");
    user.push_str(&format!("path of the file: {}\n", path.display()));
    push_question(&mut user, question, history);
    ChatRequest {
        system: SYSTEM.to_string(),
        user,
        // The program sets its own limits; these two are not sent.
        max_tokens: crate::explain::EXPLAIN_MAX_TOKENS,
        effort: Effort::Low,
        json_schema: None,
        timeout: TIMEOUT,
    }
}

/// The model alias that `claude --model` gets, or `None` for the local model:
/// that selection means no code goes to the network.
pub fn model_alias(model: ChatModel) -> Option<&'static str> {
    match model {
        ChatModel::ClaudeOpus5 => Some("opus"),
        ChatModel::ClaudeSonnet5 => Some("sonnet"),
        ChatModel::ClaudeHaiku45 => Some("haiku"),
        ChatModel::Local => None,
    }
}

/// The arguments of one headless run. The request text goes in on stdin.
///
/// No session file: the session reader of the project log must not see the
/// run. No MCP servers: the agent gets [`TOOLS`] and nothing more.
pub fn args(model: &str, system: &str) -> Vec<String> {
    [
        "-p",
        "--model",
        model,
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--no-session-persistence",
        "--strict-mcp-config",
        "--tools",
        TOOLS,
        "--allowedTools",
        TOOLS,
        "--system-prompt",
        system,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// One thing the agent did that the card shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    /// The same vocabulary a chat request speaks, so the card needs one reducer.
    Delta(ChatDelta),
    /// A tool call started: a short label, for example `Search for "total"`.
    Step(String),
}

/// Incremental translation of the `stream-json` lines into [`AgentEvent`]s.
#[derive(Debug, Default)]
pub struct Parser {
    started: bool,
    /// A terminal delta went out. [`run`] sends one itself if none did.
    pub finished: bool,
}

impl Parser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Map one line of output to zero or more events. A line that is not
    /// JSON, or is of a type this does not use, gives nothing.
    pub fn line(&mut self, line: &str) -> Vec<AgentEvent> {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            return Vec::new();
        };
        match v.get("type").and_then(Value::as_str) {
            Some("stream_event") => self.stream_event(&v["event"]),
            // The complete message: the tool calls have their full input here.
            Some("assistant") => v["message"]["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|b| b["type"] == "tool_use")
                .map(|b| AgentEvent::Step(step_label(b["name"].as_str().unwrap_or(""), &b["input"])))
                .collect(),
            Some("result") => {
                self.finished = true;
                let failed = v["is_error"].as_bool().unwrap_or(false);
                let delta = if failed {
                    let why = v["result"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| v["subtype"].as_str())
                        .unwrap_or("Claude Code reported an error");
                    ChatDelta::Failed(ChatError::Protocol(clip(why, 300)))
                } else {
                    ChatDelta::Done {
                        stop_reason: StopReason::EndTurn,
                    }
                };
                vec![AgentEvent::Delta(delta)]
            }
            _ => Vec::new(),
        }
    }

    fn stream_event(&mut self, ev: &Value) -> Vec<AgentEvent> {
        let delta = match ev["type"].as_str() {
            // One run has a message for each turn; the card starts one time.
            Some("message_start") if !self.started => {
                self.started = true;
                ChatDelta::Started(ChatProviderId::Anthropic)
            }
            Some("content_block_delta") => match ev["delta"]["type"].as_str() {
                Some("text_delta") => match ev["delta"]["text"].as_str() {
                    Some(t) if !t.is_empty() => ChatDelta::Text(t.to_string()),
                    _ => return Vec::new(),
                },
                Some("thinking_delta") => ChatDelta::Thinking,
                _ => return Vec::new(),
            },
            _ => return Vec::new(),
        };
        vec![AgentEvent::Delta(delta)]
    }
}

/// The label of one tool call: what it looks for, in the words of the reader.
pub fn step_label(tool: &str, input: &Value) -> String {
    let arg = |key: &str| input[key].as_str().unwrap_or("").trim();
    let label = match tool {
        "Read" => {
            let path = arg("file_path");
            let name = Path::new(path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string());
            format!("Read {name}")
        }
        "Grep" => format!("Search for \"{}\"", arg("pattern")),
        "Glob" => format!("Find files {}", arg("pattern")),
        "WebSearch" => format!("Search the web: {}", arg("query")),
        "WebFetch" => format!("Read {}", arg("url").trim_start_matches("https://")),
        other => other.to_string(),
    };
    clip(&label, MAX_LABEL_CHARS)
}

/// The first `max` characters of the first line of `s`.
fn clip(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or("");
    if line.chars().count() <= max {
        return line.to_string();
    }
    let mut out: String = line.chars().take(max).collect();
    out.push('…');
    out
}

/// Run one request and send each event to `sink`. Exactly one terminal delta
/// goes out, as with a chat request.
///
/// `cmd` is the `claude` program with its environment
/// (`project_log::claude_command`); this adds the arguments and the working
/// directory. The child dies with this future, so an abort of the task stops
/// the run.
pub async fn run(
    mut cmd: tokio::process::Command,
    model: &'static str,
    root: std::path::PathBuf,
    req: ChatRequest,
    sink: impl Fn(AgentEvent),
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let fail = |e: ChatError| sink(AgentEvent::Delta(ChatDelta::Failed(e)));
    let child = cmd
        .args(args(model, &req.system))
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return fail(ChatError::Transport(format!("Claude Code did not start: {e}"))),
    };
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return fail(ChatError::Transport("Claude Code gave no output stream".into()));
    };

    let mut parser = Parser::new();
    let work = async {
        if stdin.write_all(req.user.as_bytes()).await.is_err() {
            return;
        }
        drop(stdin);
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            for ev in parser.line(&line) {
                sink(ev);
            }
        }
    };
    let timed_out = tokio::time::timeout(req.timeout, work).await.is_err();
    if parser.finished {
        return;
    }
    fail(if timed_out {
        ChatError::Timeout
    } else {
        ChatError::Transport("Claude Code stopped with no answer".into())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deltas(evs: Vec<AgentEvent>) -> Vec<ChatDelta> {
        evs.into_iter()
            .filter_map(|e| match e {
                AgentEvent::Delta(d) => Some(d),
                AgentEvent::Step(_) => None,
            })
            .collect()
    }

    /// The lines of a real run: one tool call, then the answer.
    #[test]
    fn a_run_with_one_tool_call() {
        let mut p = Parser::new();
        assert!(p.line(r#"{"type":"system","subtype":"init"}"#).is_empty());
        assert_eq!(
            deltas(p.line(r#"{"type":"stream_event","event":{"type":"message_start","message":{}}}"#)),
            vec![ChatDelta::Started(ChatProviderId::Anthropic)]
        );
        // The partial input of the tool call is not used.
        assert!(p
            .line(r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"pattern\": \"ASK"}}}"#)
            .is_empty());
        assert_eq!(
            p.line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Grep","input":{"pattern":"ASK_SYSTEM","output_mode":"content"}}]}}"#),
            vec![AgentEvent::Step("Search for \"ASK_SYSTEM\"".into())]
        );
        assert!(p
            .line(r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"explain.rs:675"}]}}"#)
            .is_empty());
        // The second turn does not start the card again.
        assert!(p
            .line(r#"{"type":"stream_event","event":{"type":"message_start","message":{}}}"#)
            .is_empty());
        assert_eq!(
            deltas(p.line(r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"The file "}}}"#)),
            vec![ChatDelta::Text("The file ".into())]
        );
        // The complete text message repeats the deltas: it gives no event.
        assert!(p
            .line(r#"{"type":"assistant","message":{"content":[{"type":"text","text":"The file "}]}}"#)
            .is_empty());
        assert!(!p.finished);
        assert_eq!(
            deltas(p.line(r#"{"type":"result","subtype":"success","is_error":false,"result":"The file "}"#)),
            vec![ChatDelta::Done { stop_reason: StopReason::EndTurn }]
        );
        assert!(p.finished);
    }

    /// No login, or a limit: the program says why, and the card shows it.
    #[test]
    fn an_error_result_fails_with_the_reason() {
        let mut p = Parser::new();
        let got = deltas(p.line(
            r#"{"type":"result","subtype":"success","is_error":true,"result":"Invalid API key · Please run /login"}"#,
        ));
        assert_eq!(
            got,
            vec![ChatDelta::Failed(ChatError::Protocol(
                "Invalid API key · Please run /login".into()
            ))]
        );
        assert!(p.finished);
    }

    #[test]
    fn output_that_is_not_json_is_ignored() {
        let mut p = Parser::new();
        assert!(p.line("").is_empty());
        assert!(p.line("warning: something").is_empty());
        assert!(p.line(r#"{"type":"rate_limit_event"}"#).is_empty());
        assert!(!p.finished);
    }

    #[test]
    fn step_labels_name_what_the_tool_looks_for() {
        let v = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        assert_eq!(
            step_label("Read", &v(r#"{"file_path":"/w/rust/src/explain.rs"}"#)),
            "Read explain.rs"
        );
        assert_eq!(step_label("Glob", &v(r#"{"pattern":"**/*.rs"}"#)), "Find files **/*.rs");
        assert_eq!(
            step_label("WebSearch", &v(r#"{"query":"gpui handle_input"}"#)),
            "Search the web: gpui handle_input"
        );
        assert_eq!(
            step_label("WebFetch", &v(r#"{"url":"https://docs.rs/gpui"}"#)),
            "Read docs.rs/gpui"
        );
        let long = step_label("Grep", &v(&format!(r#"{{"pattern":"{}"}}"#, "é".repeat(200))));
        assert_eq!(long.chars().count(), MAX_LABEL_CHARS + 1);
    }

    /// Every tool only reads, and the run leaves no session file.
    #[test]
    fn the_run_has_only_tools_that_read() {
        let a = args("sonnet", "SYS");
        let at = |flag: &str| a[a.iter().position(|x| x == flag).unwrap() + 1].clone();
        assert_eq!(at("--tools"), TOOLS);
        assert_eq!(at("--allowedTools"), TOOLS);
        assert_eq!(at("--system-prompt"), "SYS");
        for tool in ["Bash", "Edit", "Write"] {
            assert!(!TOOLS.contains(tool), "{tool} can change the project");
        }
        assert!(a.contains(&"--no-session-persistence".to_string()));
        assert!(a.contains(&"--strict-mcp-config".to_string()));
    }

    #[test]
    fn the_local_model_gets_no_agent() {
        assert_eq!(model_alias(ChatModel::Local), None);
        assert_eq!(model_alias(ChatModel::ClaudeSonnet5), Some("sonnet"));
    }

    #[test]
    fn the_request_gives_the_path_in_the_project_before_the_question() {
        let none = |_: usize| None;
        let s = Selected {
            path: Path::new("/w/proj/src/a.cpp"),
            language: "cpp",
            start_row: 0,
            end_row: 0,
            text: "int x;",
            line: &none,
            symbols: &[],
            skeleton: "",
        };
        let r = request(&s, " who reads x? ", &[], Path::new("/w/proj"));
        assert_eq!(r.system, SYSTEM);
        assert!(
            r.user.ends_with("\n--- project ---\npath of the file: src/a.cpp\n\n--- question ---\nwho reads x?\n"),
            "{}",
            r.user
        );
    }
}
