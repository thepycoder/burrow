//! Copilot CLI session store: `<COPILOT_HOME>/session-state/<id>/events.jsonl`
//! → the same [`ParsedSession`] the Claude parser produces, so the daemon's
//! views, anchors and fork rules work unchanged.
//!
//! Format notes (verified against Copilot CLI 1.0.109–1.0.111 sessions):
//! * One event per line: `{"type", "data", "id", "timestamp", "parentId"}`.
//!   Ids are UUIDs; events form a chain in file order (`parentId` is the
//!   previous event, give or take bookkeeping written out of order).
//! * `user.message` is a prompt (`data.content`). `data.delivery` other than
//!   `idle` marks a message delivered while a turn ran.
//! * `assistant.message` is one model response: `data.reasoningText`, the
//!   text in `data.content` and the calls in `data.toolRequests`, sharing
//!   `data.messageId`, which is also the `messageId` of the ACP stream's
//!   chunks. It becomes up to three kinds of records here: thinking (block
//!   0), text (block 1, uuid = the event id) and one per tool call (blocks
//!   2…), so a streamed block and its record share `messageId#block`.
//! * `tool.execution_complete` is a tool result (`toolCallId`, `success`).
//! * A `task_complete` call (how an autopilot turn ends) carries the reply
//!   the user is meant to read in `arguments.summary`: it becomes a text
//!   record in place of the tool step (same uuid and block), and its result
//!   is hidden.
//! * Events with a top-level `agentId` (or `data.parentToolCallId`) are a
//!   subagent's: hidden, like Claude's sidechains.
//! * `session.usage_record` (one per model call: `usage.inputTokens`, cached
//!   parts included, `outputTokens`, `maxPromptTokens`) and a compaction's
//!   `postCompactionTokens` / `tokenLimit` say how full the context is.
//! * Compaction doesn't remove events: a fork copies the events it keeps
//!   (see [`super::fork`]), so a passage before a compaction can still be
//!   branched from. Nothing is marked pre-compact.

use std::collections::HashSet;

use burrow_protocol::Message;
use serde_json::Value;

use crate::claude::incremental::LineFeed;
use crate::claude::transcript::{ChainRecord, ParsedSession, RecKind};
use crate::tool_summary::{full_tool_detail, summarize_tool_input, truncate_chars};
use crate::touch::{Touch, first_changed_line};

/// Separates an `assistant.message` event id from the part of it a record
/// shows (`<event id>:think`, `<event id>:tool<n>`); the text part has the
/// bare event id. [`event_id`] maps a record uuid back to its event.
pub const PART_SEP: char = ':';

/// The event a record uuid belongs to.
pub fn event_id(record_uuid: &str) -> &str {
    record_uuid.split(PART_SEP).next().unwrap_or(record_uuid)
}

/// Block index of an assistant message's text: thinking is 0, tool calls
/// follow from 2.
pub const TEXT_BLOCK: u32 = 1;
pub const THINKING_BLOCK: u32 = 0;
const FIRST_TOOL_BLOCK: u32 = 2;

/// Copilot's tool that ends an autopilot turn; its `summary` is the reply.
pub const TASK_COMPLETE: &str = "task_complete";

/// The reply of a `task_complete` call's arguments, if it has one.
pub fn task_complete_summary(arguments: &Value) -> Option<&str> {
    arguments
        .get("summary")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

/// An RFC 3339 timestamp as Unix ms.
pub(crate) fn parse_ts_str(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis())
}

/// A session's title made from its first prompt: one line, at most 90
/// chars (as the Claude parser makes them).
pub(crate) fn prompt_title(text: &str) -> String {
    truncate_chars(&text.split_whitespace().collect::<Vec<_>>().join(" "), 90)
}

fn str_field<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// The `type` of an event line without parsing it, when it is written
/// first (Copilot always does).
fn quick_type(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("{\"type\":\"")?;
    rest.split('"').next()
}

/// The last `"timestamp":"…"` of a line, which is the event's own (it is
/// written after `data`).
fn quick_timestamp(line: &str) -> Option<i64> {
    const KEY: &str = "\"timestamp\":\"";
    let at = line.rfind(KEY)? + KEY.len();
    parse_ts_str(line[at..].split('"').next()?)
}

/// Event types that make a record or carry session metadata; every other
/// line only counts for its timestamp.
fn interesting(t: &str) -> bool {
    matches!(
        t,
        "session.start"
            | "session.resume"
            | "user.message"
            | "assistant.message"
            | "tool.execution_complete"
            | "abort"
            | "session.compaction_complete"
            | "session.error"
            | "session.usage_record"
    )
}

/// One-line summary of a Copilot tool call (`bash: ls`, `view: /a`); the
/// shared summary knows Copilot's lower-case tool names.
pub fn summarize_copilot_tool(name: &str, input: &Value) -> String {
    summarize_tool_input(name, input)
}

/// Parse state of an `events.jsonl`, fed lines as they are appended.
#[derive(Debug, Clone, Default)]
pub struct EventLines {
    chain: Vec<ChainRecord>,
    session_id: Option<String>,
    cwd: Option<String>,
    updated_at: i64,
    lines: usize,
    /// `task_complete` calls shown as replies: their results are hidden.
    task_completes: HashSet<String>,
    /// As of the last model call or compaction of the main agent.
    context: Option<burrow_protocol::ContextUsage>,
    /// Read this subagent's events (by `agentId`) instead of the main
    /// agent's.
    agent: Option<String>,
}

impl EventLines {
    /// Reads subagent `agent_id`'s events: its prompt, thinking, tool calls
    /// and replies, as if it were the session.
    pub fn for_agent(agent_id: &str) -> Self {
        Self {
            agent: Some(agent_id.to_string()),
            ..Self::default()
        }
    }

    pub fn feed(&mut self, chunk: &str) {
        for line in chunk.lines() {
            let line_no = self.lines;
            self.lines += 1;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(t) = quick_type(line)
                && !interesting(t)
            {
                if let Some(ts) = quick_timestamp(line) {
                    self.updated_at = self.updated_at.max(ts);
                }
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue; // torn last line of a session being written
            };
            self.event(&v, line_no);
        }
    }

    fn event(&mut self, v: &Value, line: usize) {
        let timestamp = str_field(v, "timestamp").and_then(parse_ts_str);
        if let Some(ts) = timestamp {
            self.updated_at = self.updated_at.max(ts);
        }
        let null = Value::Null;
        let data = v.get("data").unwrap_or(&null);
        let agent = v.get("agentId").filter(|a| !a.is_null());
        let shown = match &self.agent {
            Some(want) => agent.and_then(Value::as_str) == Some(want.as_str()),
            None => agent.is_none() && data.get("parentToolCallId").is_none_or(Value::is_null),
        };
        if !shown {
            return;
        }
        let Some(id) = str_field(v, "id") else {
            return;
        };
        let parent = str_field(v, "parentId").map(str::to_string);
        let rec = |uuid: String, rtype: &str, kind: RecKind, text: String| ChainRecord {
            uuid,
            parent: parent.clone(),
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
        match str_field(v, "type").unwrap_or("") {
            "session.start" | "session.resume" => {
                if let Some(s) = str_field(data, "sessionId") {
                    self.session_id = Some(s.to_string());
                }
                if let Some(c) = data.pointer("/context/cwd").and_then(Value::as_str) {
                    self.cwd = Some(normalize_cwd(c));
                }
            }
            "user.message" => {
                let content = str_field(data, "content").unwrap_or("").trim();
                let attachments = data
                    .get("attachments")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let text = if content.is_empty() && attachments > 0 {
                    if attachments == 1 {
                        "[attachment]".to_string()
                    } else {
                        format!("[{attachments} attachments]")
                    }
                } else {
                    content.to_string()
                };
                if text.is_empty() {
                    return;
                }
                let mid_turn = str_field(data, "delivery").is_some_and(|d| d != "idle");
                let kind = if mid_turn {
                    RecKind::MidTurnPrompt
                } else {
                    RecKind::UserPrompt
                };
                self.chain.push(rec(id.to_string(), "user", kind, text));
            }
            "assistant.message" => {
                let api_id = str_field(data, "messageId").map(str::to_string);
                let mut parts = Vec::new();
                if let Some(r) = str_field(data, "reasoningText").filter(|r| !r.trim().is_empty()) {
                    let mut r = rec(
                        format!("{id}{PART_SEP}think"),
                        "assistant",
                        RecKind::Thinking,
                        r.to_string(),
                    );
                    r.block_index = Some(THINKING_BLOCK);
                    parts.push(r);
                }
                let content = str_field(data, "content").unwrap_or("");
                if !content.trim().is_empty() {
                    let mut r = rec(
                        id.to_string(),
                        "assistant",
                        RecKind::AssistantText,
                        content.to_string(),
                    );
                    r.block_index = Some(TEXT_BLOCK);
                    parts.push(r);
                }
                let tools = data.get("toolRequests").and_then(Value::as_array);
                for (i, t) in tools.into_iter().flatten().enumerate() {
                    let name = str_field(t, "name").unwrap_or("tool").to_string();
                    let call_id = str_field(t, "toolCallId").unwrap_or("").to_string();
                    let args = t.get("arguments").unwrap_or(&null);
                    let uuid = format!("{id}{PART_SEP}tool{i}");
                    if name == TASK_COMPLETE
                        && let Some(reply) = task_complete_summary(args)
                    {
                        self.task_completes.insert(call_id);
                        let mut r =
                            rec(uuid, "assistant", RecKind::AssistantText, reply.to_string());
                        r.block_index = Some(FIRST_TOOL_BLOCK + i as u32);
                        parts.push(r);
                        continue;
                    }
                    let summary = summarize_copilot_tool(&name, args);
                    let detail = full_tool_detail(&name, args);
                    let touch = Touch::of(&name, args);
                    let mut r = rec(
                        uuid,
                        "assistant",
                        RecKind::ToolUse {
                            tool_use_id: call_id,
                            name,
                        },
                        summary,
                    );
                    r.detail = detail;
                    r.touch = touch;
                    r.block_index = Some(FIRST_TOOL_BLOCK + i as u32);
                    parts.push(r);
                }
                if parts.is_empty() {
                    // Nothing to show, but a valid place to cut a fork.
                    parts.push(rec(
                        id.to_string(),
                        "assistant",
                        RecKind::Hidden,
                        String::new(),
                    ));
                }
                for mut p in parts {
                    p.api_id = api_id.clone();
                    self.chain.push(p);
                }
            }
            "tool.execution_complete" => {
                let call_id = str_field(data, "toolCallId").unwrap_or("");
                if self.task_completes.contains(call_id) {
                    // "✓ Task completed: …" repeats the reply; kept on the
                    // chain as the turn's last record (its fork point).
                    self.chain
                        .push(rec(id.to_string(), "user", RecKind::Hidden, String::new()));
                    return;
                }
                let success = data.get("success").and_then(Value::as_bool).unwrap_or(true);
                let text = data
                    .pointer("/result/content")
                    .and_then(Value::as_str)
                    .or_else(|| data.pointer("/error/message").and_then(Value::as_str))
                    .unwrap_or("");
                let mut r = rec(
                    id.to_string(),
                    "user",
                    RecKind::ToolResult {
                        tool_use_id: str_field(data, "toolCallId").unwrap_or("").to_string(),
                        is_error: !success,
                    },
                    truncate_chars(text, 600),
                );
                // An edit's diff. (A file viewed has one too, of no change.)
                r.changed_line = data
                    .pointer("/result/detailedContent")
                    .and_then(Value::as_str)
                    .filter(|d| d.trim_start().starts_with("diff --git "))
                    .and_then(first_changed_line);
                self.chain.push(r);
            }
            "abort" => self.chain.push(rec(
                id.to_string(),
                "system",
                RecKind::Interrupted,
                "Interrupted".into(),
            )),
            "session.usage_record" => {
                let u = data.get("usage").unwrap_or(&null);
                let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
                let used = n("inputTokens") + n("outputTokens");
                if used > 0 {
                    self.context = Some(burrow_protocol::ContextUsage {
                        used,
                        window: Some(n("maxPromptTokens")).filter(|w| *w > 0),
                    });
                }
            }
            "session.compaction_complete" => {
                let n = |k: &str| data.get(k).and_then(Value::as_u64).filter(|n| *n > 0);
                if let Some(used) = n("postCompactionTokens") {
                    self.context = Some(burrow_protocol::ContextUsage {
                        used,
                        window: n("tokenLimit").or(self.context.and_then(|c| c.window)),
                    });
                }
                if data.get("success").and_then(Value::as_bool) != Some(false) {
                    self.chain.push(rec(
                        id.to_string(),
                        "system",
                        RecKind::CompactBoundary,
                        "Conversation compacted".into(),
                    ));
                }
            }
            "session.error" => {
                let text = str_field(data, "message")
                    .or_else(|| str_field(data, "errorType"))
                    .unwrap_or("Error");
                self.chain.push(rec(
                    id.to_string(),
                    "system",
                    RecKind::ApiError,
                    text.to_string(),
                ));
            }
            _ => {}
        }
    }

    pub fn finish(&self) -> ParsedSession {
        ParsedSession {
            session_id: self.session_id.clone(),
            cwd: self.cwd.clone(),
            title: self
                .chain
                .iter()
                .find(|r| r.kind == RecKind::UserPrompt)
                .map(|r| prompt_title(&r.text)),
            updated_at: self.updated_at,
            chain: self.chain.clone(),
            context: self.context,
            // Copilot keeps its to-do list in `session.db`, not here.
            plan: None,
        }
    }

    /// User prompts so far (the session list's message count).
    pub fn prompt_count(&self) -> u32 {
        self.chain
            .iter()
            .filter(|r| r.kind == RecKind::UserPrompt)
            .count() as u32
    }
}

impl LineFeed for EventLines {
    fn feed(&mut self, chunk: &str) {
        EventLines::feed(self, chunk)
    }
    fn finish(&self) -> ParsedSession {
        EventLines::finish(self)
    }
}

/// VS Code writes the cwd with a trailing slash; the CLI without one.
pub fn normalize_cwd(c: &str) -> String {
    let t = c.trim_end_matches('/');
    if t.is_empty() {
        c.to_string()
    } else {
        t.to_string()
    }
}

/// Parses a whole `events.jsonl` text.
pub fn parse_str(raw: &str) -> ParsedSession {
    let mut st = EventLines::default();
    st.feed(raw);
    st.finish()
}

/// Parses subagent `agent_id`'s part of a whole `events.jsonl` text.
pub fn parse_agent_str(raw: &str, agent_id: &str) -> ParsedSession {
    let mut st = EventLines::for_agent(agent_id);
    st.feed(raw);
    st.finish()
}

/// What Burrow reads from a session's `workspace.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Workspace {
    pub id: Option<String>,
    pub client_name: Option<String>,
    pub cwd: Option<String>,
    pub name: Option<String>,
    pub user_named: bool,
    pub created_at: Option<i64>,
    pub updated_at: Option<i64>,
}

/// Reads the flat `key: value` lines of a `workspace.yaml`, including a
/// `|-` / `|` block scalar (Copilot writes long names that way) and quoted
/// values. Anything else is ignored.
pub fn parse_workspace(raw: &str) -> Workspace {
    let mut w = Workspace::default();
    let lines: Vec<&str> = raw.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if line.starts_with([' ', '\t', '#']) {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let value = if value.starts_with('|') || value.starts_with('>') {
            let folded = value.starts_with('>');
            let mut block = Vec::new();
            while i < lines.len() && (lines[i].starts_with([' ', '\t']) || lines[i].is_empty()) {
                block.push(lines[i].trim());
                i += 1;
            }
            while block.last().is_some_and(|l| l.is_empty()) {
                block.pop();
            }
            block.join(if folded { " " } else { "\n" })
        } else {
            unquote(value)
        };
        match key.trim() {
            "id" => w.id = Some(value),
            "client_name" => w.client_name = Some(value),
            "cwd" => w.cwd = Some(normalize_cwd(&value)),
            "name" => w.name = Some(value).filter(|n| !n.is_empty()),
            "user_named" => w.user_named = value == "true",
            "created_at" => w.created_at = parse_ts_str(&value),
            "updated_at" => w.updated_at = parse_ts_str(&value),
            _ => {}
        }
    }
    w
}

fn unquote(v: &str) -> String {
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        // YAML double quotes use JSON-like escapes.
        serde_json::from_str::<String>(v).unwrap_or_else(|_| v[1..v.len() - 1].to_string())
    } else if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        v[1..v.len() - 1].replace("''", "'")
    } else {
        v.to_string()
    }
}

/// A value for `workspace.yaml`: plain when that's safe, else double-quoted.
pub fn yaml_value(v: &str) -> String {
    let plain = !v.is_empty()
        && !v.contains(['\n', '"', '\'', '#', ':', '\\'])
        && !v.starts_with([
            ' ', '-', '?', '!', '&', '*', '[', '{', '|', '>', '%', '@', '`',
        ])
        && !v.ends_with(' ');
    if plain {
        v.to_string()
    } else {
        serde_json::to_string(v).unwrap_or_default()
    }
}

/// Display messages of a parse (used by tests and the summary tools).
pub fn messages(p: &ParsedSession) -> Vec<Message> {
    p.messages_after(None).unwrap_or_default()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::claude::transcript::ForkPoint;
    use burrow_protocol::{MessageKind, Role};
    use serde_json::json;

    fn ev(t: &str, id: &str, parent: Option<&str>, data: Value) -> String {
        json!({"type": t, "data": data, "id": id, "timestamp": "2026-12-02T06:46:16.135Z", "parentId": parent})
            .to_string()
    }

    /// A two-prompt session like the CLI writes it: a tool call in turn 0,
    /// a subagent's events, bookkeeping lines.
    pub(crate) fn sample() -> String {
        [
            ev("session.start", "e0", None, json!({"sessionId": "S", "context": {"cwd": "/w/p/"}})),
            ev("hook.start", "h1", Some("e0"), json!({"hookType": "sessionStart"})),
            ev("user.message", "u1", Some("h1"), json!({"content": "Run cat note.txt", "messageId": "m-u1", "delivery": "idle"})),
            ev("assistant.turn_start", "ts1", Some("u1"), json!({"turnId": "0"})),
            ev("assistant.message", "a1", Some("ts1"), json!({
                "messageId": "M1", "content": "", "reasoningText": "Let me look.",
                "toolRequests": [{"toolCallId": "c1", "name": "bash", "arguments": {"command": "cat note.txt"}}]
            })),
            ev("tool.execution_start", "x1", Some("a1"), json!({"toolCallId": "c1"})),
            ev("tool.execution_complete", "r1", Some("x1"), json!({"toolCallId": "c1", "success": true, "result": {"content": "hello\n"}})),
            // A subagent's message: hidden.
            json!({"type": "assistant.message", "data": {"messageId": "SUB", "content": "sub text", "toolRequests": []}, "agentId": "ag", "id": "s1", "timestamp": "2026-12-02T06:46:17Z", "parentId": "r1"}).to_string(),
            ev("assistant.turn_end", "te1", Some("r1"), json!({"turnId": "0"})),
            ev("assistant.message", "a2", Some("te1"), json!({"messageId": "M2", "content": "It printed **hello**.", "toolRequests": []})),
            ev("assistant.turn_end", "te2", Some("a2"), json!({"turnId": "1"})),
            ev("session.shutdown", "sd", Some("te2"), json!({})),
            ev("user.message", "u2", Some("sd"), json!({"content": "And now?", "delivery": "idle"})),
            ev("assistant.message", "a3", Some("u2"), json!({"messageId": "M3", "content": "Done.", "toolRequests": []})),
        ]
        .join("\n")
            + "\n"
    }

    fn uuids(p: &ParsedSession) -> Vec<&str> {
        p.chain.iter().map(|r| r.uuid.as_str()).collect()
    }

    #[test]
    fn parses_turns_tools_and_hides_subagents() {
        let p = parse_str(&sample());
        assert_eq!(p.session_id.as_deref(), Some("S"));
        assert_eq!(p.cwd.as_deref(), Some("/w/p"));
        assert_eq!(p.title.as_deref(), Some("Run cat note.txt"));
        assert_eq!(
            uuids(&p),
            ["u1", "a1:think", "a1:tool0", "r1", "a2", "u2", "a3"]
        );
        let msgs = messages(&p);
        let shape: Vec<_> = msgs
            .iter()
            .map(|m| (m.role, m.turn, m.kind.clone(), m.markdown.as_str()))
            .collect();
        assert_eq!(
            shape[0],
            (Role::User, 0, MessageKind::Text, "Run cat note.txt")
        );
        assert_eq!(shape[1].2, MessageKind::Thinking);
        assert_eq!(
            shape[2].2,
            MessageKind::ToolUse {
                tool_use_id: "c1".into(),
                name: "bash".into(),
                detail: None,
                files: Vec::new(),
                line: None,
            }
        );
        assert_eq!(shape[2].3, "bash: cat note.txt");
        assert_eq!(
            shape[3].2,
            MessageKind::ToolResult {
                tool_use_id: "c1".into(),
                is_error: false,
                line: None,
            }
        );
        assert_eq!(
            shape[4],
            (
                Role::Assistant,
                0,
                MessageKind::Text,
                "It printed **hello**."
            )
        );
        assert_eq!(shape[5].1, 1);
        // Stream ids: text is block 1 of its message, thinking block 0.
        assert_eq!(msgs[4].api_id.as_deref(), Some("M2"));
        assert_eq!(msgs[4].block_index, Some(TEXT_BLOCK));
        assert_eq!(msgs[1].block_index, Some(THINKING_BLOCK));
        assert!(
            msgs.iter()
                .all(|m| m.unanchorable.is_none() || m.kind != MessageKind::Text)
        );
    }

    /// A subagent's events read on their own: its prompt, thinking, tool
    /// call and reply; the main agent's and other subagents' are left out.
    #[test]
    fn reads_one_subagent() {
        let sub = |t: &str, id: &str, agent: &str, data: Value| {
            json!({"type": t, "data": data, "agentId": agent, "id": id, "timestamp": "2026-12-02T06:46:17Z", "parentId": "x"}).to_string()
        };
        let raw = [
            sample(),
            sub("subagent.started", "g0", "sub1", json!({"toolCallId": "c9", "agentDisplayName": "docs"})),
            sub("user.message", "g1", "sub1", json!({"content": "Document the modes."})),
            sub("system.message", "g2", "sub1", json!({"content": "As a sub-agent, ..."})),
            sub("assistant.message", "g3", "sub1", json!({"messageId": "SM", "content": "", "reasoningText": "Reading the PLC.", "toolRequests": [{"toolCallId": "k1", "name": "bash", "arguments": {"command": "ls"}}]})),
            sub("assistant.message", "o1", "other", json!({"messageId": "OM", "content": "not mine", "toolRequests": []})),
            sub("tool.execution_complete", "g4", "sub1", json!({"toolCallId": "k1", "success": true, "result": {"content": "a\n"}})),
            sub("assistant.message", "g5", "sub1", json!({"messageId": "SM2", "content": "Wrote modes.md.", "toolRequests": []})),
        ]
        .join("\n");
        let p = parse_agent_str(&raw, "sub1");
        assert_eq!(uuids(&p), ["g1", "g3:think", "g3:tool0", "g4", "g5"]);
        let msgs = messages(&p);
        assert_eq!(msgs[0].role, Role::User);
        assert_eq!(msgs[0].markdown, "Document the modes.");
        assert_eq!(msgs.last().unwrap().markdown, "Wrote modes.md.");
        // The main agent's reading still hides it.
        assert!(!uuids(&parse_str(&raw)).contains(&"g5"));
    }

    #[test]
    fn fork_points_are_turn_ends() {
        let p = parse_str(&sample());
        assert_eq!(p.fork_point("u1", false), Ok(ForkPoint::At("a2".into())));
        assert_eq!(p.fork_point("a2", false), Ok(ForkPoint::At("a2".into())));
        assert_eq!(p.fork_point("a3", true), Ok(ForkPoint::AfterRunningTurn));
        assert_eq!(p.fork_point("a3", false), Ok(ForkPoint::At("a3".into())));
        assert_eq!(event_id("a1:tool0"), "a1");
        assert_eq!(event_id("a2"), "a2");
        // A fork's view: what follows the fork point.
        let after = p.messages_after(Some("a2")).unwrap();
        assert_eq!(after.first().unwrap().uuid, "u2");
    }

    #[test]
    fn incremental_feed_matches_full_parse() {
        let raw = sample();
        let mut st = EventLines::default();
        for line in raw.lines() {
            st.feed(&format!("{line}\n"));
        }
        let a = st.finish();
        let b = parse_str(&raw);
        assert_eq!(uuids(&a), uuids(&b));
        assert_eq!(st.prompt_count(), 2);
        // A torn line is skipped.
        let p = parse_str(&format!("{raw}{{\"type\":\"user.mess"));
        assert_eq!(uuids(&p), uuids(&b));
    }

    #[test]
    fn mid_turn_attachments_errors() {
        let raw = [
            ev("user.message", "u1", None, json!({"content": "", "attachments": [{"type": "file", "path": "/a"}, {"type": "file", "path": "/b"}]})),
            ev("user.message", "u2", Some("u1"), json!({"content": "also this", "delivery": "steering"})),
            ev("tool.execution_complete", "r1", Some("u2"), json!({"toolCallId": "c", "success": false, "error": {"message": "No match found"}})),
            ev("abort", "x", Some("r1"), json!({"reason": "user_initiated"})),
        ]
        .join("\n");
        let p = parse_str(&raw);
        let msgs = messages(&p);
        assert_eq!(msgs[0].markdown, "[2 attachments]");
        assert_eq!(
            msgs[1].unanchorable,
            Some(burrow_protocol::Unanchorable::MidTurn)
        );
        assert_eq!(
            msgs[2].kind,
            MessageKind::ToolResult {
                tool_use_id: "c".into(),
                is_error: true,
                line: None,
            }
        );
        assert_eq!(msgs[2].markdown, "No match found");
        assert_eq!(msgs[3].markdown, "Interrupted");
    }

    #[test]
    fn task_complete_summary_is_the_reply() {
        let raw = [
            ev("user.message", "u1", None, json!({"content": "What is left?", "delivery": "idle"})),
            ev("assistant.message", "a1", Some("u1"), json!({
                "messageId": "M1", "content": "",
                "toolRequests": [{"toolCallId": "c1", "name": "bash", "arguments": {"command": "cat TODO.md"}}]
            })),
            ev("tool.execution_complete", "r1", Some("a1"), json!({"toolCallId": "c1", "success": true, "result": {"content": "- [ ] x"}})),
            ev("assistant.message", "a2", Some("r1"), json!({
                "messageId": "M2", "content": "",
                "toolRequests": [{"toolCallId": "c2", "name": "task_complete", "arguments": {"summary": "One item is left:\n\n- **x**"}}]
            })),
            ev("tool.execution_start", "x2", Some("a2"), json!({"toolCallId": "c2", "toolName": "task_complete"})),
            ev("tool.execution_complete", "r2", Some("x2"), json!({"toolCallId": "c2", "success": true, "result": {"content": "One item is left", "detailedContent": "✓ Task completed: One item is left"}})),
            ev("session.task_complete", "t2", Some("r2"), json!({"summary": "One item is left", "success": true})),
            ev("assistant.turn_end", "te", Some("t2"), json!({"turnId": "0"})),
        ]
        .join("\n");
        let p = parse_str(&raw);
        let msgs = messages(&p);
        let shape: Vec<_> = msgs
            .iter()
            .map(|m| (m.uuid.as_str(), m.kind.clone(), m.markdown.as_str()))
            .collect();
        assert_eq!(shape.len(), 4, "{shape:?}");
        assert_eq!(
            shape[3],
            (
                "a2:tool0",
                MessageKind::Text,
                "One item is left:\n\n- **x**"
            )
        );
        assert_eq!(msgs[3].role, Role::Assistant);
        assert_eq!(msgs[3].unanchorable, None);
        // Its stream id is the call's block.
        assert_eq!(msgs[3].api_id.as_deref(), Some("M2"));
        assert_eq!(msgs[3].block_index, Some(FIRST_TOOL_BLOCK));
        // Branching from the reply cuts after the hidden result, the turn's
        // last event; the fork copies up to that event.
        assert_eq!(
            p.fork_point("a2:tool0", false),
            Ok(ForkPoint::At("r2".into()))
        );
        assert_eq!(p.fork_point("u1", false), Ok(ForkPoint::At("r2".into())));
        assert_eq!(event_id("a2:tool0"), "a2");
        assert_eq!(p.last_answer_line().as_deref(), Some("One item is left:"));
        // Without a summary it stays a tool step.
        let raw = ev(
            "assistant.message",
            "a9",
            None,
            json!({
                "messageId": "M9", "content": "",
                "toolRequests": [{"toolCallId": "c9", "name": "task_complete", "arguments": {}}]
            }),
        );
        let p = parse_str(&raw);
        assert!(matches!(messages(&p)[0].kind, MessageKind::ToolUse { .. }));
    }

    #[test]
    fn workspace_yaml() {
        let w = parse_workspace(
            "id: 35b5\ncwd: /home/u/CtS/\nclient_name: vscode\nname: |-\n  First line\n  second line\nuser_named: false\ncreated_at: 2026-11-26T09:45:58.636Z\nupdated_at: 2026-11-26T11:02:45.582Z\n",
        );
        assert_eq!(w.id.as_deref(), Some("35b5"));
        assert_eq!(w.cwd.as_deref(), Some("/home/u/CtS"));
        assert_eq!(w.name.as_deref(), Some("First line\nsecond line"));
        assert!(!w.user_named);
        assert_eq!(w.updated_at, Some(1795690965582));
        let w = parse_workspace("name: \"a: b \\\"q\\\"\"\nuser_named: true\n");
        assert_eq!(w.name.as_deref(), Some("a: b \"q\""));
        assert!(w.user_named);
        for v in ["plain", "a: b", "- x", "", "multi\nline", "it's"] {
            let w = parse_workspace(&format!("name: {}\n", yaml_value(v)));
            assert_eq!(w.name.as_deref().unwrap_or(""), v, "{v:?}");
        }
    }

    #[test]
    fn context_from_usage_records_and_compactions() {
        // Shapes from Copilot 1.0.118 sessions (most fields left out).
        let usage = |id: &str, input: u64, max: u64, sub: bool| {
            let mut v = json!({"type": "session.usage_record", "id": id, "timestamp": "2026-12-02T06:46:16.135Z", "data": {"apiCallIdFromUsageId": true, "usage": {"model": "claude-opus-5.5", "initiator": "agent", "inputTokens": input, "outputTokens": 635, "cacheReadTokens": 36443, "cacheWriteTokens": 1866, "maxPromptTokens": max}}});
            if sub {
                v["agentId"] = json!("ag1");
            }
            v.to_string()
        };
        let mut raw = vec![
            sample(),
            usage("ur1", 38311, 200000, false),
            // A subagent's call isn't the session's context.
            usage("ur2", 9000, 272000, true),
        ];
        let p = parse_str(&raw.join("\n"));
        assert_eq!(
            p.context,
            Some(burrow_protocol::ContextUsage {
                used: 38946,
                window: Some(200000)
            })
        );
        raw.push(ev(
            "session.compaction_complete",
            "cc",
            Some("ur1"),
            json!({"success": true, "tokenLimit": 200000, "preCompactionTokens": 190423, "postCompactionTokens": 40432}),
        ));
        let p = parse_str(&raw.join("\n"));
        assert_eq!(p.context.map(|c| c.used), Some(40432));
        assert_eq!(parse_str(&sample()).context, None);
    }
}
