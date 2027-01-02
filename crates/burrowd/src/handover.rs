//! Continuing a session on another agent ([`ClientMsg::ContinueOn`],
//! docs/PROFILES.md step 4): what the new agent is told. It gets the end of
//! the old session inline and reads the rest with the Burrow MCP tools.
//!
//! [`ClientMsg::ContinueOn`]: burrow_protocol::ClientMsg::ContinueOn

use burrow_protocol::{Message, MessageKind, Role, Thread, ThreadState, backends};

/// How much of the old session goes into the first message: about 30k
/// tokens, which every agent's window takes with room to work. A longer
/// session goes without its tool calls, then only its end.
const TAIL_CHARS: usize = 120_000;

/// A thread's messages as plain text: user and assistant messages, and
/// with `tools` the tool calls and (the start of) their results.
pub fn transcript_text(msgs: &[Message], tools: bool) -> String {
    let mut out = String::new();
    for m in msgs {
        let line = match (&m.role, &m.kind) {
            (Role::User, MessageKind::Text) => match &m.note {
                Some(note) => format!("User: [Burrow's note]\n{note}\n\n{}\n\n", m.markdown),
                None => format!("User: {}\n\n", m.markdown),
            },
            (Role::Assistant, MessageKind::Text) => format!("Assistant: {}\n\n", m.markdown),
            (_, MessageKind::ToolUse { .. }) if tools => format!("[tool] {}\n", m.markdown),
            (_, MessageKind::ToolResult { is_error, .. }) if tools => format!(
                "[tool result{}] {}\n",
                if *is_error { ", error" } else { "" },
                excerpt(&m.markdown, 200)
            ),
            (_, MessageKind::Notice) => format!("[{}]\n", excerpt(&m.markdown, 200)),
            _ => continue,
        };
        out.push_str(&line);
    }
    out
}

/// What the agent taking `parent` over is told, before the user's message:
/// whose session it was, where, why it stopped, how to read all of it, and
/// its last turns.
pub fn context(parent: &Thread, view: &[Message], mcp: bool) -> String {
    build_context(parent, view, mcp, false)
}

/// What an agent opened as a branch from `parent` (a different backend than
/// `parent`) is told, with `view` sliced up through the branch point's turn.
pub fn branch_context(parent: &Thread, view: &[Message], mcp: bool) -> String {
    build_context(parent, view, mcp, true)
}

fn build_context(parent: &Thread, view: &[Message], mcp: bool, branch: bool) -> String {
    let from = backends::label(&parent.backend);
    let mut out = if branch {
        format!(
            "The user worked on this with {from} in Burrow, and opened a branch with you \
             from this point of the conversation. It ran in {} (your working folder too).",
            parent.cwd
        )
    } else {
        format!(
            "The user worked on this with {from} in Burrow, and now continues with you. \
             It ran in {} (your working folder too).",
            parent.cwd
        )
    };
    if let Some(title) = parent.title.as_deref().filter(|t| !t.trim().is_empty()) {
        out.push_str(&format!(" Its title: {:?}.", excerpt(title, 120)));
    }
    if parent.state == ThreadState::Error
        && let Some(e) = parent.error.as_deref()
    {
        out.push_str(&format!(" Its last turn failed: {}", excerpt(e, 300)));
    }
    if mcp {
        out.push_str(&format!(
            "\n\nIts Burrow thread id is {id}: burrow_read_thread(\"{id}\") reads all of it \
             (offset=0 from the start), burrow_tree(\"{id}\") shows its branches.",
            id = parent.id
        ));
    }
    let mut text = transcript_text(view, true);
    if text.chars().count() > TAIL_CHARS {
        text = transcript_text(view, false);
    }
    let total = text.chars().count();
    let tail: String = text
        .chars()
        .skip(total.saturating_sub(TAIL_CHARS))
        .collect();
    if tail.trim().is_empty() {
        out.push_str("\n\nIt had no messages yet.");
    } else {
        out.push_str(&format!(
            "\n\nThe conversation{}:\n\n<previous-session agent=\"{}\">\n{}\n</previous-session>",
            match (branch, total > TAIL_CHARS) {
                (true, true) => {
                    " up to the branch point (its last part, without tool calls; read the rest as above)"
                }
                (true, false) => " up to the branch point",
                (false, true) => {
                    " so far (its last part, without tool calls; read the rest as above)"
                }
                (false, false) => " so far",
            },
            parent.backend,
            tail.trim()
        ));
    }
    out.push_str(if branch {
        "\n\nThe files may have changed since: look at them rather than trusting the transcript."
    } else {
        "\n\nPick the work up from there. The files may have changed since: look at them \
         rather than trusting the transcript."
    });
    out
}

fn excerpt(s: &str, max: usize) -> String {
    burrow_adapter::tool_summary::truncate_chars(
        &s.split_whitespace().collect::<Vec<_>>().join(" "),
        max,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(role: &str, text: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "uuid": text, "role": role, "kind": "text", "markdown": text, "turn": 0,
        }))
        .unwrap()
    }

    #[test]
    fn tells_where_things_stand() {
        let mut t: Thread = serde_json::from_value(serde_json::json!({
            "id": "T1", "backend": "codex", "session_id": "s", "cwd": "/w/proj", "tree_id": "T1",
            "title": "Fix the parser", "state": "error", "created_at": 0, "updated_at": 0,
            "error": "You've hit your usage limit.",
        }))
        .unwrap();
        let view = [
            said("user", "Fix the parser"),
            said("assistant", "Half done: lexer.rs"),
        ];
        let c = context(&t, &view, true);
        for s in [
            "with Codex",
            "/w/proj",
            "\"Fix the parser\"",
            "usage limit",
            "burrow_read_thread(\"T1\")",
            "User: Fix the parser",
            "Assistant: Half done: lexer.rs",
            "<previous-session agent=\"codex\">",
        ] {
            assert!(c.contains(s), "{s}: {c}");
        }
        assert!(!context(&t, &view, false).contains("burrow_read_thread"));
        t.state = ThreadState::Idle;
        assert!(!context(&t, &view, true).contains("failed"));
        let long = said("assistant", &"x".repeat(200_000));
        let c = context(&t, &[long], true);
        assert!(
            c.len() < 130_000 && c.contains("its last part"),
            "{}",
            c.len()
        );
        assert!(context(&t, &[], true).contains("no messages yet"));
    }

    #[test]
    fn the_prompt_strips_back_to_the_question() {
        let p = burrow_protocol::handover_prompt(
            "Context.\n\nThe user's message now: not this",
            "Go on",
        );
        assert_eq!(burrow_protocol::strip_handover(&p), Some("Go on"));
        assert_eq!(burrow_protocol::strip_handover("Go on"), None);
    }
}
