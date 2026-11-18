//! The draft of a log entry: the prompts for the model and the parser for
//! its reply.
//!
//! Two requests use the same system prompt and the same reply format:
//! - [`draft_prompt`]: the user opened the entry field. The model reads the
//!   context and suggests an entry, or says that it sees nothing useful.
//! - [`compose_prompt`]: the user spoke or typed. The model writes the final
//!   entry from those words, the draft, and the context. The words win.

use serde_json::Value;

use crate::{clip, Context, Entry, Kind};

/// The longest diff text that a prompt carries.
const MAX_DIFF: usize = 12 * 1024;
/// The latest Claude Code turns that a prompt carries.
const MAX_TURNS: usize = 12;

pub const SYSTEM: &str = "You write entries for the project log of one developer. \
The log is a record of notable milestones, logic bugs, and their solutions. The developer reads it months \
later to prepare a presentation.\n\
An entry reads like a good commit message:\n\
- title: one plain statement of what happened, 70 characters maximum, no period at the end.\n\
- body: 1 to 5 short sentences. For a bug: the symptom, the cause, the fix. For a milestone: what works now \
and what made it work. Give exact names and values.\n\
Rules:\n\
- Use only facts from the context and from the words of the developer. Do not invent a cause.\n\
- The words of the developer have priority over the context and over an earlier draft. They can come from \
speech recognition: correct clear recognition errors and remove filler words, but keep the meaning.\n\
- A syntax error, a typo, a missing import, or a failed build is not a logic bug. Do not make it the topic.\n\
- kind: Solution = a bug with its fix. Problem = a bug that is not fixed. Milestone = a thing that works \
now. Note = all other entries.\n\
- useful: false when the context shows nothing that is worth an entry and the developer gave no words.\n\
- output: true only when the program output is evidence that the entry needs.\n\
Reply with one JSON object and no other text:\n\
{\"useful\": true, \"kind\": \"Solution\", \"title\": \"...\", \"body\": \"...\", \"output\": false}";

/// The reply format as a JSON schema, for a model that takes one.
pub fn schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "useful": { "type": "boolean" },
            "kind": { "type": "string", "enum": ["Milestone", "Note", "Problem", "Solution"] },
            "title": { "type": "string" },
            "body": { "type": "string" },
            "output": { "type": "boolean" }
        },
        "required": ["useful", "kind", "title", "body", "output"]
    })
}

/// A model reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// False: the model found nothing to suggest.
    pub useful: bool,
    pub entry: Entry,
}

fn context_text(ctx: &Context) -> String {
    let mut out = String::new();
    if let Some(d) = &ctx.diff {
        out.push_str("## Code change since the last entry\n");
        out.push_str(d.stat.trim_end());
        out.push_str("\n```diff\n");
        out.push_str(head(&d.text, MAX_DIFF));
        out.push_str("\n```\n\n");
    }
    if !ctx.output.trim().is_empty() {
        out.push_str("## End of the last build or run output\n```\n");
        out.push_str(ctx.output.trim_end());
        out.push_str("\n```\n\n");
    }
    if !ctx.turns.is_empty() {
        out.push_str("## Conversation with Claude Code since the last entry\n");
        let skip = ctx.turns.len().saturating_sub(MAX_TURNS);
        for t in &ctx.turns[skip..] {
            out.push_str(&format!("Developer: {}\n", clip(&t.prompt, 500)));
            if !t.reply.trim().is_empty() {
                out.push_str(&format!("Claude: {}\n", clip(&t.reply, 700)));
            }
        }
        out.push('\n');
    }
    if let Some(sel) = &ctx.selection {
        let at = ctx.file.as_deref().unwrap_or("the editor");
        out.push_str(&format!("## Code that the developer selected in {at}\n```\n"));
        out.push_str(&clip(sel, 2000));
        out.push_str("\n```\n\n");
    } else if let (Some(f), Some(l)) = (&ctx.file, ctx.line) {
        out.push_str(&format!("The caret is at {f}:{l}.\n\n"));
    }
    if out.is_empty() {
        out.push_str("(no context)\n\n");
    }
    out
}

/// The request for a suggestion, with no words from the user yet.
pub fn draft_prompt(ctx: &Context) -> String {
    format!(
        "{}The developer asked for a log entry and gave no words yet. Suggest the entry.",
        context_text(ctx)
    )
}

/// The request for the final entry. `draft` is the suggestion that the user
/// saw, if there was one. `kind` is set when the user selected the kind.
pub fn compose_prompt(ctx: &Context, draft: Option<&Entry>, words: &str, kind: Option<Kind>) -> String {
    let mut out = context_text(ctx);
    if let Some(d) = draft {
        out.push_str(&format!(
            "## Draft that the developer saw\nkind: {}\ntitle: {}\nbody: {}\n\n",
            d.kind.label(),
            d.title,
            d.body
        ));
    }
    out.push_str(&format!("## Words of the developer\n{}\n\n", words.trim()));
    if let Some(k) = kind {
        out.push_str(&format!("The developer selected the kind {}. Use it.\n", k.label()));
    }
    out.push_str(if draft.is_some() {
        "Write the final entry. Change the draft as the words say. If the words describe a different topic, \
         write the entry from the words."
    } else {
        "Write the final entry from the words. Use the context only where it supports them."
    });
    out
}

/// Read a model reply. `None` when it holds no JSON object or no title.
pub fn parse(reply: &str) -> Option<Reply> {
    let start = reply.find('{')?;
    let end = reply.rfind('}')?;
    let v: Value = serde_json::from_str(reply.get(start..=end)?).ok()?;
    let obj = v.as_object()?;
    let text = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let flag = |k: &str, default: bool| match obj.get(k) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "yes"),
        _ => default,
    };
    let title = clip(&text("title"), 120);
    let useful = flag("useful", true) && !title.is_empty();
    if title.is_empty() && flag("useful", true) {
        return None;
    }
    Some(Reply {
        useful,
        entry: Entry {
            kind: Kind::from_label(&text("kind")).unwrap_or(Kind::Note),
            title,
            body: text("body"),
            with_output: flag("output", false),
        },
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
    use crate::{Diff, Turn};

    #[test]
    fn reads_a_clean_reply() {
        let r = parse(r#"{"useful":true,"kind":"solution","title":"KV cache reused stale offsets","body":"b","output":true}"#)
            .unwrap();
        assert!(r.useful);
        assert_eq!(r.entry.kind, Kind::Solution);
        assert_eq!(r.entry.title, "KV cache reused stale offsets");
        assert!(r.entry.with_output);
    }

    #[test]
    fn reads_a_reply_with_prose_and_a_fence_around_it() {
        let reply = "Here it is:\n```json\n{\"title\": \"First token out\", \"body\": \"It works.\"}\n```";
        let r = parse(reply).unwrap();
        assert!(r.useful, "useful is the default");
        assert_eq!(r.entry.kind, Kind::Note, "an unknown kind is a note");
        assert!(!r.entry.with_output);
    }

    #[test]
    fn nothing_useful_and_bad_replies() {
        let r = parse(r#"{"useful": false, "title": "", "body": ""}"#).unwrap();
        assert!(!r.useful);
        assert_eq!(parse(r#"{"useful": true, "title": ""}"#), None);
        assert_eq!(parse("I cannot answer."), None);
        assert_eq!(parse("{broken"), None);
    }

    #[test]
    fn prompts_carry_the_context_the_draft_and_the_words() {
        let ctx = Context {
            diff: Some(Diff {
                stat: " src/kv.cpp | 2 +-".into(),
                text: "-old\n+new".into(),
                ..Diff::default()
            }),
            output: "loss nan".into(),
            turns: vec![Turn {
                epoch: 1,
                prompt: "why is the loss nan?".into(),
                reply: "The learning rate is too high.".into(),
            }],
            ..Context::default()
        };
        let p = draft_prompt(&ctx);
        assert!(p.contains("src/kv.cpp") && p.contains("loss nan") && p.contains("learning rate"));

        let draft = Entry::from_words(Kind::Solution, "Loss was NaN");
        let p = compose_prompt(&ctx, Some(&draft), "it was the warmup, not the rate", Some(Kind::Problem));
        assert!(p.contains("Loss was NaN") && p.contains("it was the warmup"));
        assert!(p.contains("selected the kind Problem"));
        assert!(draft_prompt(&Context::default()).contains("(no context)"));
    }
}
