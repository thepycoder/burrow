//! Antigravity's conversation logs,
//! `<app data>/brain/<id>/.system_generated/logs/transcript_full.jsonl`,
//! parsed into the same [`ParsedSession`] as Claude Code's transcripts.
//!
//! One line per step of the conversation's trajectory:
//!
//! ```json
//! {"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
//!  "created_at": "2026-12-08T08:00:03Z", "content": "<USER_REQUEST>\n…\n</USER_REQUEST>…"}
//! {"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "model": "…",
//!  "thinking": "…", "content": "…", "tool_calls": [{"name": "read_file", "args": {…}}]}
//! {"step_index": 2, "source": "MODEL", "type": "GENERIC", "content": "Created At: …\n…"}
//! ```
//!
//! A planner step also says what its model call took in and wrote
//! (`input_tokens`, `cache_read_tokens`, `output_tokens`; Antigravity CLI
//! 1.6.1), which is how full the context is after it. The window isn't
//! logged (`session/update` `usage_update` has it live).
//!
//! A planner step's tool calls carry no ids: their results are the
//! tool steps (`GENERIC`, `ASK_QUESTION`, `INVOKE_SUBAGENT`, ...) that follow,
//! in order. Records are keyed by step:
//! `s<index>` (the step's text), `s<index>:think`, `s<index>:t<n>` (its
//! n-th call, also the call's id). Measured on the Antigravity 2.0 app's
//! logs (2.37, the CLI's engine); `transcript.jsonl` is the same with long
//! fields cut.

use std::collections::VecDeque;
use std::path::Path;

use serde_json::Value;

use super::tools::normalize;
use crate::claude::transcript::{ChainRecord, ParsedSession, RecKind};
use crate::tool_summary::{full_tool_detail, summarize_tool_input, truncate_chars};
use crate::touch::Touch;

/// Between a record's step and its part.
pub const PART_SEP: char = ':';
/// How much of a tool's output a result record keeps.
const RESULT_CHARS: usize = 600;

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn parse_ts(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis())
}

/// A session title from a prompt: one line, at most 90 chars.
pub fn prompt_title(text: &str) -> String {
    truncate_chars(&text.split_whitespace().collect::<Vec<_>>().join(" "), 90)
}

/// What the user typed, from a `USER_INPUT` step: the harness wraps it in
/// `<USER_REQUEST>` and appends metadata blocks (`<ADDITIONAL_METADATA>`,
/// `<USER_SETTINGS_CHANGE>`, ...).
pub fn user_text(content: &str) -> String {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    if let Some(start) = content.find(OPEN) {
        let rest = &content[start + OPEN.len()..];
        let end = rest.find(CLOSE).unwrap_or(rest.len());
        return rest[..end].trim().to_string();
    }
    // No wrapper: drop any trailing `<UPPER_CASE>…</UPPER_CASE>` blocks.
    let mut text = content;
    while let Some(open) = text.rfind("\n<") {
        let tag = text[open + 2..].trim_start_matches('/');
        let is_block = tag.split('>').next().is_some_and(|t| {
            !t.is_empty() && t.chars().all(|c| c.is_ascii_uppercase() || c == '_')
        });
        if !is_block {
            break;
        }
        text = &text[..open];
    }
    text.trim().to_string()
}

/// A tool result's text without the harness's `Created At:` and
/// `Completed At:` lines.
pub fn result_text(content: &str) -> String {
    content
        .lines()
        .skip_while(|l| l.starts_with("Created At:") || l.starts_with("Completed At:"))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Whether a step `status` means it failed.
fn failed(status: &str) -> bool {
    let s = status.to_ascii_uppercase();
    s.contains("ERROR") || s.contains("FAIL")
}

/// Whether a step `status` is still running or awaiting user input.
fn in_flight(status: &str) -> bool {
    matches!(
        status.to_ascii_uppercase().as_str(),
        "PENDING" | "QUEUED" | "GENERATING" | "RUNNING" | "WAITING"
    )
}

/// Whether a step is the execution/result step of a planner tool call.
fn is_tool_step(step_type: &str, source: &str) -> bool {
    matches!(
        step_type,
        "GENERIC"
            | "ASK_QUESTION"
            | "INVOKE_SUBAGENT"
            | "SEARCH_WEB"
            | "LIST_RESOURCES"
            | "READ_RESOURCE"
            | "MCP_TOOL"
    ) || (source == "MODEL"
        && !matches!(
            step_type,
            "" | "USER_INPUT"
                | "PLANNER_RESPONSE"
                | "SYSTEM_MESSAGE"
                | "EPHEMERAL_MESSAGE"
                | "CHECKPOINT"
                | "DIRECTORY_RULES"
                | "CONVERSATION_HISTORY"
                | "BRAIN_UPDATE"
                | "KNOWLEDGE_ARTIFACTS"
        ))
}

/// Parses a conversation log.
pub fn parse(raw: &str) -> ParsedSession {
    let mut out = ParsedSession::default();
    // Calls whose results are still to come, oldest first.
    let mut waiting: VecDeque<String> = VecDeque::new();
    for (line, l) in raw.lines().enumerate() {
        let Ok(v) = serde_json::from_str::<Value>(l) else {
            continue;
        };
        let Some(idx) = v.get("step_index").and_then(Value::as_u64) else {
            continue;
        };
        let timestamp = str_of(&v, "created_at").and_then(parse_ts);
        if let Some(t) = timestamp {
            out.updated_at = out.updated_at.max(t);
        }
        let content = str_of(&v, "content").unwrap_or("");
        let status = str_of(&v, "status").unwrap_or("");
        let step = format!("s{idx}");
        let rec = |uuid: String, rtype: &str, kind: RecKind, text: String| ChainRecord {
            uuid,
            parent: None,
            rtype: rtype.to_string(),
            kind,
            text,
            detail: None,
            touch: None,
            changed_line: None,
            api_id: None,
            block_index: None,
            timestamp,
            pre_compact: false,
            off_path: false,
            line,
            images: Vec::new(),
            questions: Vec::new(),
        };
        match str_of(&v, "type").unwrap_or("") {
            "USER_INPUT" => {
                let text = user_text(content);
                if text.is_empty() {
                    continue;
                }
                // Calls left without a result were cut off.
                waiting.clear();
                if out.title.is_none() {
                    out.title = Some(prompt_title(&text));
                }
                out.chain.push(rec(step, "user", RecKind::UserPrompt, text));
            }
            "PLANNER_RESPONSE" => {
                // Any earlier call without a result step was cut off.
                waiting.clear();
                let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
                let used = n("input_tokens") + n("cache_read_tokens") + n("output_tokens");
                if used > 0 {
                    out.context = Some(burrow_protocol::ContextUsage { used, window: None });
                }
                if let Some(t) = str_of(&v, "thinking").filter(|t| !t.trim().is_empty()) {
                    out.chain.push(rec(
                        format!("{step}{PART_SEP}think"),
                        "assistant",
                        RecKind::Thinking,
                        t.to_string(),
                    ));
                }
                if !content.trim().is_empty() {
                    out.chain.push(rec(
                        step.clone(),
                        "assistant",
                        RecKind::AssistantText,
                        content.to_string(),
                    ));
                }
                let calls = v.get("tool_calls").and_then(Value::as_array);
                for (n, c) in calls.into_iter().flatten().enumerate() {
                    let name = str_of(c, "name").unwrap_or("tool");
                    // The plan: the last `update_steps` call's.
                    if let Some(plan) =
                        crate::plan::from_tool(name, c.get("args").unwrap_or(&Value::Null))
                    {
                        out.plan = Some(plan);
                    }
                    let (name, input) = normalize(name, c.get("args").unwrap_or(&Value::Null));
                    let id = format!("{step}{PART_SEP}t{n}");
                    waiting.push_back(id.clone());
                    let mut r = rec(
                        id.clone(),
                        "assistant",
                        RecKind::ToolUse {
                            tool_use_id: id,
                            name: name.clone(),
                        },
                        summarize_tool_input(&name, &input),
                    );
                    r.detail = full_tool_detail(&name, &input);
                    r.touch = Touch::of(&name, &input);
                    out.chain.push(r);
                }
            }
            t if t.contains("ERROR") => {
                let text = if content.trim().is_empty() {
                    "Error".to_string()
                } else {
                    content.trim().to_string()
                };
                out.chain.push(rec(step, "system", RecKind::ApiError, text));
            }
            t if is_tool_step(t, str_of(&v, "source").unwrap_or("")) => {
                // A step still waiting (an open question) has no result
                // yet: its call stays open for the step's final line.
                let text = result_text(content);
                if in_flight(status) && text.is_empty() {
                    continue;
                }
                let Some(call) = waiting.pop_front() else {
                    continue;
                };
                out.chain.push(rec(
                    step,
                    "user",
                    RecKind::ToolResult {
                        tool_use_id: call,
                        is_error: failed(status),
                    },
                    truncate_chars(&text, RESULT_CHARS),
                ));
            }
            // SYSTEM_MESSAGE and the harness's other bookkeeping steps.
            _ => {}
        }
    }
    out
}

/// Reads and parses a conversation log.
pub fn parse_file(path: &Path) -> anyhow::Result<ParsedSession> {
    let raw = std::fs::read_to_string(path)?;
    Ok(parse(&raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-08T08:00:03Z","content":"<USER_REQUEST>\nWhat is in   notes.txt?\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-08T09:00:03+01:00.\n</ADDITIONAL_METADATA>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-08T08:00:04Z","model":"gemini-4-neon-high","thinking":"I should read it.","tool_calls":[{"name":"read_file","args":{"Path":"/p/notes.txt"}},{"name":"run_command","args":{"CommandLine":"wc -l notes.txt","Cwd":"/p"}}]}
{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-08T08:00:05Z","content":"Created At: 2026-12-08T09:00:05+01:00\nCompleted At: 2026-12-08T09:00:05+01:00\nhello"}
{"step_index":3,"source":"MODEL","type":"GENERIC","status":"ERROR","created_at":"2026-12-08T08:00:06Z","content":"Created At: x\nCommand output: no such file"}
{"step_index":4,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-08T08:00:06Z","content":"The following is a <SYSTEM_MESSAGE>"}
{"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-08T08:00:07Z","content":"It says hello."}
{"step_index":6,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-08T08:01:00Z","content":"<USER_REQUEST>\nThanks\n</USER_REQUEST>"}
{"step_index":7,"source":"MODEL","type":"PLANNER_RESPONSE","status":"RUNNING","created_at":"2026-12-08T08:01:01Z","tool_calls":[{"name":"run_command","args":{"CommandLine":"sleep 60"}}]}
"#;

    #[test]
    fn the_last_update_steps_is_the_plan() {
        assert_eq!(parse(LOG).plan, None);
        // agy 1.6.1's steps, trimmed.
        let log = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\nGo\n</USER_REQUEST>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"update_steps","args":{"steps":[{"status":"in_progress","title":"Survey"},{"status":"pending","title":"Build"}]}}]}
{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","content":"ok"}
{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"update_steps","args":{"steps":[{"status":"done","title":"Survey"},{"status":"in_progress","title":"Build"}]}},{"name":"run_command","args":{"CommandLine":"make"}}]}
"#;
        let plan = parse(log).plan.unwrap();
        let got: Vec<_> = plan.iter().map(|s| (s.text.as_str(), s.status)).collect();
        use burrow_protocol::PlanStatus::*;
        assert_eq!(got, [("Survey", Completed), ("Build", InProgress)]);
    }

    #[test]
    fn steps_become_records() {
        let p = parse(LOG);
        let got: Vec<(&str, &RecKind, &str)> = p
            .chain
            .iter()
            .map(|r| (r.uuid.as_str(), &r.kind, r.text.as_str()))
            .collect();
        let tool = |id: &str, name: &str| RecKind::ToolUse {
            tool_use_id: id.into(),
            name: name.into(),
        };
        let result = |id: &str, is_error| RecKind::ToolResult {
            tool_use_id: id.into(),
            is_error,
        };
        assert_eq!(
            got,
            vec![
                ("s0", &RecKind::UserPrompt, "What is in   notes.txt?"),
                ("s1:think", &RecKind::Thinking, "I should read it."),
                ("s1:t0", &tool("s1:t0", "view"), "view: /p/notes.txt"),
                ("s1:t1", &tool("s1:t1", "bash"), "bash: wc -l notes.txt"),
                ("s2", &result("s1:t0", false), "hello"),
                ("s3", &result("s1:t1", true), "Command output: no such file"),
                ("s5", &RecKind::AssistantText, "It says hello."),
                ("s6", &RecKind::UserPrompt, "Thanks"),
                ("s7:t0", &tool("s7:t0", "bash"), "bash: sleep 60"),
            ]
        );
        assert_eq!(p.title.as_deref(), Some("What is in notes.txt?"));
        assert_eq!(p.prompt_count(), 2);
        assert_eq!(p.updated_at, parse_ts("2026-12-08T08:01:01Z").unwrap());
    }

    #[test]
    fn user_text_without_the_wrapper() {
        assert_eq!(user_text("plain"), "plain");
        assert_eq!(
            user_text("hi there\n<ADDITIONAL_METADATA>\nx\n</ADDITIONAL_METADATA>"),
            "hi there"
        );
        assert_eq!(user_text("a <b>tag</b> stays"), "a <b>tag</b> stays");
    }

    #[test]
    fn ask_question_steps_pair_with_tool_calls() {
        let waiting_log = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-10T08:00:00Z","content":"<USER_REQUEST>\nHelp me choose\n</USER_REQUEST>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-10T08:00:01Z","tool_calls":[{"name":"ask_question","args":{"questions":[{"question":"Which option?","options":["A","B"],"is_multi_select":false}]}}]}
{"step_index":2,"source":"MODEL","type":"ASK_QUESTION","status":"WAITING","created_at":"2026-12-10T08:00:01Z","content":"Created At: 2026-12-10T09:00:01+01:00"}
"#;
        let p = parse(waiting_log);
        assert_eq!(p.chain.len(), 2);
        assert_eq!(
            (&p.chain[1].kind, p.chain[1].text.as_str()),
            (
                &RecKind::ToolUse {
                    tool_use_id: "s1:t0".into(),
                    name: "AskUserQuestion".into(),
                },
                "AskUserQuestion: Which option?",
            )
        );

        let answered_log = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-10T08:00:00Z","content":"<USER_REQUEST>\nHelp me choose\n</USER_REQUEST>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-10T08:00:01Z","tool_calls":[{"name":"ask_question","args":{"questions":[{"question":"Which option?","options":["A","B"],"is_multi_select":false}]}},{"name":"read_file","args":{"Path":"/p/a.txt"}}]}
{"step_index":2,"source":"MODEL","type":"ASK_QUESTION","status":"DONE","created_at":"2026-12-10T08:00:05Z","content":"Created At: 2026-12-10T09:00:01+01:00\nCompleted At: 2026-12-10T09:00:05+01:00\nA1: B"}
{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-10T08:00:06Z","content":"Created At: x\nok"}
"#;
        let p = parse(answered_log);
        assert_eq!(
            (&p.chain[3].kind, p.chain[3].text.as_str()),
            (
                &RecKind::ToolResult {
                    tool_use_id: "s1:t0".into(),
                    is_error: false,
                },
                "A1: B",
            )
        );
        assert_eq!(
            (&p.chain[4].kind, p.chain[4].text.as_str()),
            (
                &RecKind::ToolResult {
                    tool_use_id: "s1:t1".into(),
                    is_error: false,
                },
                "ok",
            )
        );
    }

    #[test]
    fn planner_steps_say_how_full_the_context_is() {
        assert_eq!(parse(LOG).context, None);
        // Two turns on Antigravity CLI 1.6.1 (fields cut).
        let log = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-22T09:05:08Z","content":"<USER_REQUEST>\nSay hi\n</USER_REQUEST>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-22T09:05:08Z","model":"gemini-4-neon-high","input_tokens":15253,"cache_read_tokens":0,"output_tokens":30,"content":"Hi there!"}
{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-22T09:05:11Z","model":"gemini-4-neon-high","input_tokens":2303,"cache_read_tokens":13058,"output_tokens":28,"content":"Bye now!"}
"#;
        assert_eq!(
            parse(log).context,
            Some(burrow_protocol::ContextUsage {
                used: 15389,
                window: None
            })
        );
    }
}
