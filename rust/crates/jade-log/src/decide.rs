//! The model side of the decision: the prompts, the schemas, and a parser
//! that accepts what a small local model writes.
//!
//! The local server does not always hold a model to a schema, so
//! [`parse`] reads the first JSON object it finds and treats every missing
//! or odd field as "unsure". A reply that cannot be read is `None`; the
//! caller then asks the user.

use serde_json::{json, Value};

use crate::incident::Incident;
use crate::snapshot::Diff;
use crate::transcript::Session;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    Yes,
    No,
    Unsure,
}

/// What the model said about one incident or one chat session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub keep: Keep,
    pub title: String,
    /// An incident only.
    pub problem: String,
    pub solution: String,
    /// A chat session only: one to three summary lines.
    pub points: Vec<String>,
}

impl Decision {
    /// The decision when no model answered: ask the user.
    pub fn unsure(title: impl Into<String>) -> Self {
        Decision {
            keep: Keep::Unsure,
            title: title.into(),
            problem: String::new(),
            solution: String::new(),
            points: Vec::new(),
        }
    }
}

/// The most diff and error text that a prompt carries. The local tier has a
/// small context window.
const PROMPT_DIFF_BYTES: usize = 3000;
const PROMPT_ERROR_BYTES: usize = 1500;

const KEEP_RULE: &str = "Answer \"yes\" when a developer would want to remember this in a project \
retrospective: a real bug, a wrong assumption, a design problem, a crash, a hard-won fix. Answer \
\"no\" for a typo, a missing include or semicolon, a renamed symbol, or routine work. Answer \
\"unsure\" when you cannot tell.";

pub const INCIDENT_SYSTEM: &str = "You keep the development log of a C++ project. You get one \
build or run failure and the code change that fixed it. Reply with one JSON object and nothing \
else: {\"keep\": \"yes\" | \"no\" | \"unsure\", \"title\": string, \"problem\": string, \
\"solution\": string}. The title is at most 10 words and names the bug, not the symptom. The \
problem and the solution are one or two plain sentences each.";

pub const CHAT_SYSTEM: &str = "You keep the development log of a software project. You get the \
questions that the developer asked an AI assistant in one session, with the start of each \
answer. Reply with one JSON object and nothing else: {\"keep\": \"yes\" | \"no\" | \"unsure\", \
\"title\": string, \"points\": [string]}. The title is at most 10 words. The points are one to \
three short sentences: what the developer wanted and what the answer was.";

pub fn incident_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "keep": { "type": "string", "enum": ["yes", "no", "unsure"] },
            "title": { "type": "string" },
            "problem": { "type": "string" },
            "solution": { "type": "string" }
        },
        "required": ["keep", "title", "problem", "solution"],
        "additionalProperties": false
    })
}

pub fn chat_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "keep": { "type": "string", "enum": ["yes", "no", "unsure"] },
            "title": { "type": "string" },
            "points": { "type": "array", "items": { "type": "string" } }
        },
        "required": ["keep", "title", "points"],
        "additionalProperties": false
    })
}

/// The user message for one closed incident.
pub fn incident_prompt(inc: &Incident, closed_epoch: i64, diff: Option<&Diff>) -> String {
    let mut p = format!(
        "{KEEP_RULE}\n\nFailed attempts: {}\nTime from the first failure to the fix: {}\n\nError:\n{}\n",
        inc.attempts,
        crate::time::span(closed_epoch - inc.opened_epoch),
        head(&inc.error_text, PROMPT_ERROR_BYTES),
    );
    if !inc.questions.is_empty() {
        p.push_str("\nThe developer asked an assistant:\n");
        for q in inc.questions.iter().take(4) {
            p.push_str(&format!("- {}\n", crate::clip(&q.prompt, 300)));
        }
    }
    match diff {
        Some(d) if !d.text.is_empty() => {
            p.push_str(&format!("\nFix ({} changed lines):\n{}\n", d.lines, head(&d.text, PROMPT_DIFF_BYTES)));
        }
        _ => p.push_str("\nThe fix is not available.\n"),
    }
    p
}

/// The user message for one chat session.
pub fn chat_prompt(session: &Session) -> String {
    let mut p = format!("{KEEP_RULE}\n\nSession:\n");
    for t in session.turns.iter().take(12) {
        p.push_str(&format!("Q: {}\n", crate::clip(&t.prompt, 400)));
        if !t.reply.trim().is_empty() {
            p.push_str(&format!("A: {}\n", crate::clip(&t.reply, 300)));
        }
    }
    p
}

/// Read a model reply. `None` when it holds no JSON object.
pub fn parse(reply: &str) -> Option<Decision> {
    let start = reply.find('{')?;
    let end = reply.rfind('}')?;
    let v: Value = serde_json::from_str(reply.get(start..=end)?).ok()?;
    let obj = v.as_object()?;
    let text = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let keep = match obj.get("keep") {
        Some(Value::Bool(true)) => Keep::Yes,
        Some(Value::Bool(false)) => Keep::No,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "yes" | "true" | "keep" => Keep::Yes,
            "no" | "false" | "skip" => Keep::No,
            _ => Keep::Unsure,
        },
        _ => Keep::Unsure,
    };
    let points = obj
        .get("points")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .take(3)
                .collect()
        })
        .unwrap_or_default();
    Some(Decision {
        keep,
        title: crate::clip(&text("title"), 120),
        problem: text("problem"),
        solution: text("solution"),
        points,
    })
}

fn head(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_clean_reply() {
        let d = parse(r#"{"keep":"yes","title":"KV cache reused stale offsets","problem":"p","solution":"s"}"#).unwrap();
        assert_eq!(d.keep, Keep::Yes);
        assert_eq!(d.title, "KV cache reused stale offsets");
        assert_eq!((d.problem.as_str(), d.solution.as_str()), ("p", "s"));
    }

    #[test]
    fn reads_a_reply_with_prose_and_a_fence_around_it() {
        let reply = "Sure, here it is:\n```json\n{\"keep\": false, \"title\": \"typo\", \"points\": [\" a \", \"\", \"b\"]}\n```";
        let d = parse(reply).unwrap();
        assert_eq!(d.keep, Keep::No);
        assert_eq!(d.points, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn odd_or_missing_keep_is_unsure() {
        assert_eq!(parse(r#"{"keep":"maybe","title":"t"}"#).unwrap().keep, Keep::Unsure);
        assert_eq!(parse(r#"{"title":"t"}"#).unwrap().keep, Keep::Unsure);
        assert_eq!(parse("I cannot answer."), None);
        assert_eq!(parse("{broken"), None);
    }
}
