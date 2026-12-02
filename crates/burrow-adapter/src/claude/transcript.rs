//! Claude Code session JSONL → linear chain of records → protocol messages,
//! plus the fork-point rules of SPEC §5.3.
//!
//! Format notes (verified against CLI 2.1.x transcripts; parser ideas from
//! Agentree `electron/transcripts.ts`, MIT):
//! * One JSON object per line. Records with a `uuid` form a tree through
//!   `parentUuid`; a `system/compact_boundary` has `parentUuid: null` and the
//!   pre-compaction tip in `logicalParentUuid`.
//! * One record per *content block*: thinking, text and each tool_use of one
//!   API message are separate `assistant` records sharing `message.id`.
//! * Parallel tool calls make the tree branch: each `tool_result` record's
//!   parent is its own `tool_use` record, and the conversation continues from
//!   the last result. Walking back from the leaf therefore misses all but one
//!   result; those are re-attached as siblings.
//! * `isSidechain` records are subagent traffic: hidden.
//! * `attachment` records with `attachment.type == "queued_command"` are
//!   messages the user typed mid-turn. Not resumable anchors.
//! * Everything before the last compact boundary cannot be resumed at.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use burrow_protocol::{Message, MessageKind, Role, Unanchorable};
use serde_json::Value;

use super::clean::clean_text;
use crate::tool_summary::{summarize_tool_input, truncate_chars};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecKind {
    /// A real user prompt (turn boundary).
    UserPrompt,
    /// A user prompt that is only slash-command plumbing; still a boundary.
    CommandPrompt,
    /// Mid-turn message (queued_command attachment).
    MidTurnPrompt,
    ToolResult {
        tool_use_id: String,
        is_error: bool,
    },
    AssistantText,
    Thinking,
    ToolUse {
        tool_use_id: String,
        name: String,
    },
    CompactBoundary,
    CompactSummary,
    Interrupted,
    ApiError,
    /// Attachments, hooks, system bookkeeping, meta messages: on the chain,
    /// not displayed.
    Hidden,
}

#[derive(Debug, Clone)]
pub struct ChainRecord {
    pub uuid: String,
    pub parent: Option<String>,
    /// JSONL `type` (`user`, `assistant`, `attachment`, `system`, ...).
    pub rtype: String,
    pub kind: RecKind,
    /// Display text (cleaned for user prompts, verbatim for assistant text).
    pub text: String,
    pub api_id: Option<String>,
    pub block_index: Option<u32>,
    pub timestamp: Option<i64>,
    pub pre_compact: bool,
    /// Line number in the file (0-based), for ordering.
    pub line: usize,
}

impl ChainRecord {
    /// Records the CLI's resume loader indexes (valid `--resume-session-at`
    /// targets): user/assistant messages, not attachments or system records.
    pub fn is_indexable(&self) -> bool {
        (self.rtype == "user" || self.rtype == "assistant") && self.kind != RecKind::MidTurnPrompt
    }
    pub fn is_turn_boundary(&self) -> bool {
        matches!(self.kind, RecKind::UserPrompt | RecKind::CommandPrompt)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ParsedSession {
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    /// `/rename` title, else the first real prompt (trimmed to 90 chars).
    pub title: Option<String>,
    /// Newest record timestamp (Unix ms).
    pub updated_at: i64,
    /// The active conversation, in file order.
    pub chain: Vec<ChainRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkPoint {
    /// Resume at this record.
    At(String),
    /// The anchored turn is the last one and is still running: fork at its
    /// end once the parent's turn completes.
    AfterRunningTurn,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForkError {
    #[error("message {0} is not in this transcript")]
    NotFound(String),
    #[error("this passage predates the session's last /compact; Claude Code cannot resume there")]
    PreCompact,
    #[error("this message was delivered mid-turn and cannot anchor a fork")]
    MidTurn,
    #[error("only text (a prompt or a reply) can anchor a fork")]
    NotText,
    #[error("no resumable record in this turn")]
    NoIndexableRecord,
}

fn parse_ts(v: &Value) -> Option<i64> {
    let s = v.get("timestamp")?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis())
}

fn str_field<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// Text of a tool_result `content` (string or array of blocks).
fn tool_result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|b| match str_field(b, "type") {
                Some("text") => str_field(b, "text").map(str::to_string),
                Some("image") => Some("[image]".to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Classify one JSONL record. Returns `None` for records without a uuid or
/// that are sidechain traffic.
fn classify(v: &Value) -> (RecKind, String) {
    let rtype = str_field(v, "type").unwrap_or("");
    match rtype {
        "user" => {
            if v.get("isCompactSummary").and_then(Value::as_bool) == Some(true) {
                let msg = v.get("message").cloned().unwrap_or(Value::Null);
                let text = match msg.get("content") {
                    Some(c) => tool_result_text(c),
                    None => String::new(),
                };
                return (RecKind::CompactSummary, text);
            }
            if v.get("isMeta").and_then(Value::as_bool) == Some(true) {
                return (RecKind::Hidden, String::new());
            }
            let content = v
                .pointer("/message/content")
                .cloned()
                .unwrap_or(Value::Null);
            match &content {
                Value::String(s) => classify_prompt_text(s),
                Value::Array(blocks) => {
                    if let Some(tr) = blocks
                        .iter()
                        .find(|b| str_field(b, "type") == Some("tool_result"))
                    {
                        let id = str_field(tr, "tool_use_id").unwrap_or("").to_string();
                        let is_error = tr.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                        let text = tr.get("content").map(tool_result_text).unwrap_or_default();
                        return (
                            RecKind::ToolResult {
                                tool_use_id: id,
                                is_error,
                            },
                            truncate_chars(&text, 600),
                        );
                    }
                    let mut text = String::new();
                    let mut media = 0;
                    for b in blocks {
                        match str_field(b, "type") {
                            Some("text") => {
                                if !text.is_empty() {
                                    text.push_str("\n\n");
                                }
                                text.push_str(str_field(b, "text").unwrap_or(""));
                            }
                            Some("image") | Some("document") => media += 1,
                            _ => {}
                        }
                    }
                    let (kind, mut t) = classify_prompt_text(&text);
                    if t.is_empty() && media > 0 {
                        t = if media > 1 {
                            format!("[{media} attachments]")
                        } else {
                            "[image]".into()
                        };
                        return (RecKind::UserPrompt, t);
                    }
                    (kind, t)
                }
                _ => (RecKind::Hidden, String::new()),
            }
        }
        "assistant" => {
            if v.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true) {
                let text = v
                    .pointer("/message/content")
                    .map(tool_result_text)
                    .unwrap_or_default();
                return (RecKind::ApiError, text);
            }
            let blocks = v.pointer("/message/content").and_then(Value::as_array);
            let Some(b) = blocks.and_then(|b| b.first()) else {
                return (RecKind::Hidden, String::new());
            };
            // Records normally hold one block; if a writer packed several,
            // concatenate text blocks and classify by the first block.
            match str_field(b, "type") {
                Some("text") => {
                    let text: String = blocks
                        .unwrap()
                        .iter()
                        .filter(|b| str_field(b, "type") == Some("text"))
                        .filter_map(|b| str_field(b, "text"))
                        .collect::<Vec<_>>()
                        .join("");
                    (RecKind::AssistantText, text)
                }
                Some("thinking") => (
                    RecKind::Thinking,
                    str_field(b, "thinking").unwrap_or("").to_string(),
                ),
                Some("redacted_thinking") => (RecKind::Hidden, String::new()),
                Some("tool_use") | Some("server_tool_use") | Some("mcp_tool_use") => {
                    let name = str_field(b, "name").unwrap_or("tool").to_string();
                    let id = str_field(b, "id").unwrap_or("").to_string();
                    let input = b.get("input").cloned().unwrap_or(Value::Null);
                    let summary = summarize_tool_input(&name, &input);
                    (
                        RecKind::ToolUse {
                            tool_use_id: id,
                            name,
                        },
                        summary,
                    )
                }
                _ => (RecKind::Hidden, String::new()),
            }
        }
        "system" => {
            if str_field(v, "subtype") == Some("compact_boundary") {
                (
                    RecKind::CompactBoundary,
                    "Conversation compacted".to_string(),
                )
            } else {
                (RecKind::Hidden, String::new())
            }
        }
        "attachment" => {
            let a = v.get("attachment").cloned().unwrap_or(Value::Null);
            let is_queued = str_field(&a, "type") == Some("queued_command");
            let human = a
                .pointer("/origin/kind")
                .and_then(Value::as_str)
                .map(|k| k == "human")
                .unwrap_or(true);
            let notif = str_field(&a, "commandMode") == Some("task-notification");
            if is_queued && human && !notif {
                let prompt = match a.get("prompt") {
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => tool_result_text(other),
                    None => String::new(),
                };
                let c = clean_text(&prompt);
                if !c.text.is_empty() {
                    return (RecKind::MidTurnPrompt, c.text);
                }
            }
            (RecKind::Hidden, String::new())
        }
        _ => (RecKind::Hidden, String::new()),
    }
}

fn classify_prompt_text(raw: &str) -> (RecKind, String) {
    if raw.starts_with("[Request interrupted by user") {
        return (RecKind::Interrupted, raw.trim().to_string());
    }
    let c = clean_text(raw);
    if c.text.is_empty() {
        return (RecKind::Hidden, String::new());
    }
    if c.synthetic {
        (RecKind::CommandPrompt, c.text)
    } else {
        (RecKind::UserPrompt, c.text)
    }
}

/// What parsing a session file's lines has found so far. JSONL session
/// files only grow at the end, so this can be fed new lines as they are
/// appended ([`LineState::feed`]) and turned into a [`ParsedSession`]
/// cheaply ([`LineState::finish`]) without re-reading the file.
#[derive(Debug, Clone, Default)]
pub struct LineState {
    all: Vec<ChainRecord>,
    custom_title: Option<String>,
    updated_at: i64,
    session_id: Option<String>,
    cwd: Option<String>,
    last_compact_line: Option<usize>,
    /// Lines seen so far (the next line's number).
    lines: usize,
}

impl LineState {
    /// Parses whole lines. A line that isn't valid JSON (a torn write) is
    /// skipped, as a full parse would.
    pub fn feed(&mut self, chunk: &str) {
        for line in chunk.lines() {
            let line_no = self.lines;
            self.lines += 1;
            if line.trim().is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue; // torn last line of a session being written
            };
            if let Some(ts) = parse_ts(&v) {
                self.updated_at = self.updated_at.max(ts);
            }
            let rtype = str_field(&v, "type").unwrap_or("").to_string();
            if rtype == "custom-title" {
                if let Some(t) = str_field(&v, "customTitle") {
                    self.custom_title = Some(t.to_string());
                }
                continue;
            }
            let Some(uuid) = str_field(&v, "uuid").map(str::to_string) else {
                continue;
            };
            if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if self.session_id.is_none() {
                self.session_id = str_field(&v, "sessionId").map(str::to_string);
            }
            if self.cwd.is_none() {
                self.cwd = str_field(&v, "cwd").map(str::to_string);
            }
            let parent = str_field(&v, "parentUuid")
                .or_else(|| str_field(&v, "logicalParentUuid"))
                .map(str::to_string);
            let (kind, text) = classify(&v);
            if kind == RecKind::CompactBoundary {
                self.last_compact_line = Some(line_no);
            }
            let api_id = v
                .pointer("/message/id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let block_index = v
                .get("apiBlockIndex")
                .and_then(Value::as_u64)
                .map(|n| n as u32);
            self.all.push(ChainRecord {
                uuid,
                parent,
                rtype,
                kind,
                text,
                api_id: if v.get("type").and_then(Value::as_str) == Some("assistant") {
                    api_id
                } else {
                    None
                },
                block_index,
                timestamp: parse_ts(&v),
                pre_compact: false,
                line: line_no,
            });
        }
    }

    /// The session as parsed so far: the active chain, title and metadata.
    pub fn finish(&self) -> ParsedSession {
        let mut out = ParsedSession {
            session_id: self.session_id.clone(),
            cwd: self.cwd.clone(),
            updated_at: self.updated_at,
            ..Default::default()
        };
        let all = &self.all;
        // Active chain: ancestors of the leaf (last record in file order),
        // plus tool_result siblings hanging off an ancestor.
        let Some(leaf) = all.last().map(|r| r.uuid.as_str()) else {
            out.title = self.custom_title.clone();
            return out;
        };
        let parent_of: HashMap<&str, Option<&str>> = all
            .iter()
            .map(|r| (r.uuid.as_str(), r.parent.as_deref()))
            .collect();
        let mut ancestors: HashSet<&str> = HashSet::new();
        let mut cur = Some(leaf);
        while let Some(u) = cur {
            if !ancestors.insert(u) {
                break; // cycle guard
            }
            cur = parent_of.get(u).copied().flatten();
        }
        // Block indexes: if the writer didn't record apiBlockIndex, number
        // the records of each API message in order (over all records).
        let mut seen_per_msg: HashMap<&str, u32> = HashMap::new();
        let mut chain: Vec<ChainRecord> = Vec::new();
        for r in all {
            let mut block_index = r.block_index;
            if let Some(id) = &r.api_id {
                let n = seen_per_msg.entry(id.as_str()).or_insert(0);
                if block_index.is_none() {
                    block_index = Some(*n);
                }
                *n += 1;
            }
            let keep = ancestors.contains(r.uuid.as_str())
                || (matches!(r.kind, RecKind::ToolResult { .. })
                    && r.parent.as_deref().is_some_and(|p| ancestors.contains(p)));
            if keep {
                let mut r = r.clone();
                r.block_index = block_index;
                r.pre_compact = self.last_compact_line.is_some_and(|l| r.line < l);
                chain.push(r);
            }
        }
        out.title = self.custom_title.clone().or_else(|| {
            chain
                .iter()
                .find(|r| r.kind == RecKind::UserPrompt)
                .map(|r| {
                    truncate_chars(&r.text.split_whitespace().collect::<Vec<_>>().join(" "), 90)
                })
        });
        out.chain = chain;
        out
    }
}

impl ParsedSession {
    pub fn parse_file(path: &Path) -> std::io::Result<Self> {
        let raw = std::fs::read_to_string(path)?;
        Ok(Self::parse_str(&raw))
    }

    pub fn parse_str(raw: &str) -> Self {
        let mut st = LineState::default();
        st.feed(raw);
        st.finish()
    }

    pub fn index_of(&self, uuid: &str) -> Option<usize> {
        self.chain.iter().position(|r| r.uuid == uuid)
    }

    pub fn get(&self, uuid: &str) -> Option<&ChainRecord> {
        self.chain.iter().find(|r| r.uuid == uuid)
    }

    /// Last record of the chain (the session's current tip).
    pub fn leaf(&self) -> Option<&ChainRecord> {
        self.chain.last()
    }

    /// Last indexable record — what a "fork from the tip" resumes at.
    pub fn last_indexable(&self) -> Option<&ChainRecord> {
        self.chain.iter().rev().find(|r| r.is_indexable())
    }

    /// Where a fork anchored in `message_uuid` must resume (SPEC §5.3): the
    /// last indexable record of the turn containing the passage. If that turn
    /// is the last one and `last_turn_running`, the cut point is the end of
    /// that turn, known only once it completes.
    pub fn fork_point(
        &self,
        message_uuid: &str,
        last_turn_running: bool,
    ) -> Result<ForkPoint, ForkError> {
        let i = self
            .index_of(message_uuid)
            .ok_or_else(|| ForkError::NotFound(message_uuid.to_string()))?;
        let rec = &self.chain[i];
        match rec.kind {
            RecKind::UserPrompt | RecKind::AssistantText => {}
            RecKind::MidTurnPrompt => return Err(ForkError::MidTurn),
            _ => return Err(ForkError::NotText),
        }
        if rec.pre_compact {
            return Err(ForkError::PreCompact);
        }
        // Turn end: the record before the next turn boundary.
        let next_boundary = self.chain[i + 1..]
            .iter()
            .position(|r| r.is_turn_boundary())
            .map(|p| i + 1 + p);
        if next_boundary.is_none() && last_turn_running {
            return Ok(ForkPoint::AfterRunningTurn);
        }
        let end = next_boundary.unwrap_or(self.chain.len());
        self.chain[i..end]
            .iter()
            .rev()
            .find(|r| r.is_indexable())
            .map(|r| ForkPoint::At(r.uuid.clone()))
            .ok_or(ForkError::NoIndexableRecord)
    }

    /// Display messages. With `after = Some(uuid)` only records strictly
    /// after that record are returned (a fork's own part of the conversation).
    /// Returns `None` if `after` is not on the chain.
    pub fn messages_after(&self, after: Option<&str>) -> Option<Vec<Message>> {
        let start = match after {
            None => 0,
            Some(u) => self.index_of(u)? + 1,
        };
        Some(self.to_messages(start))
    }

    /// Display messages from records with a timestamp at or after `since_ms`
    /// (fallback for forks whose fork point uuid was rewritten).
    pub fn messages_since(&self, since_ms: i64) -> Vec<Message> {
        let start = self
            .chain
            .iter()
            .position(|r| r.is_turn_boundary() && r.timestamp.is_some_and(|t| t >= since_ms))
            .unwrap_or(self.chain.len());
        self.to_messages(start)
    }

    fn to_messages(&self, start: usize) -> Vec<Message> {
        let mut out = Vec::new();
        let mut turn: i64 = -1;
        for r in &self.chain[start..] {
            if r.is_turn_boundary() {
                turn += 1;
            }
            let t = turn.max(0) as u32;
            let (role, kind, unanchorable) = match &r.kind {
                RecKind::Hidden => continue,
                RecKind::UserPrompt => (Role::User, MessageKind::Text, None),
                RecKind::CommandPrompt => {
                    (Role::User, MessageKind::Notice, Some(Unanchorable::NotText))
                }
                RecKind::MidTurnPrompt => {
                    (Role::User, MessageKind::Text, Some(Unanchorable::MidTurn))
                }
                RecKind::AssistantText => (Role::Assistant, MessageKind::Text, None),
                RecKind::Thinking => (
                    Role::Assistant,
                    MessageKind::Thinking,
                    Some(Unanchorable::NotText),
                ),
                RecKind::ToolUse { tool_use_id, name } => (
                    Role::Assistant,
                    MessageKind::ToolUse {
                        tool_use_id: tool_use_id.clone(),
                        name: name.clone(),
                    },
                    Some(Unanchorable::NotText),
                ),
                RecKind::ToolResult {
                    tool_use_id,
                    is_error,
                } => (
                    Role::User,
                    MessageKind::ToolResult {
                        tool_use_id: tool_use_id.clone(),
                        is_error: *is_error,
                    },
                    Some(Unanchorable::NotText),
                ),
                RecKind::CompactBoundary
                | RecKind::CompactSummary
                | RecKind::Interrupted
                | RecKind::ApiError => (
                    Role::System,
                    MessageKind::Notice,
                    Some(Unanchorable::NotText),
                ),
            };
            if matches!(kind, MessageKind::Text) && r.text.trim().is_empty() {
                continue;
            }
            let unanchorable = match unanchorable {
                None if r.pre_compact => Some(Unanchorable::PreCompact),
                other => other,
            };
            out.push(Message {
                uuid: r.uuid.clone(),
                role,
                kind,
                markdown: r.text.clone(),
                turn: t,
                api_id: r.api_id.clone(),
                block_index: r.block_index,
                unanchorable,
                timestamp: r.timestamp,
                is_fork_prompt: false,
                html: None,
            });
        }
        out
    }

    /// First line of the newest assistant text (for right-bar cards).
    pub fn last_answer_line(&self) -> Option<String> {
        self.chain
            .iter()
            .rev()
            .find(|r| r.kind == RecKind::AssistantText && !r.text.trim().is_empty())
            .and_then(|r| r.text.lines().map(str::trim).find(|l| !l.is_empty()))
            .map(|l| truncate_chars(l, 160))
    }

    /// Number of user prompts on the chain.
    pub fn prompt_count(&self) -> usize {
        self.chain
            .iter()
            .filter(|r| r.kind == RecKind::UserPrompt)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> ParsedSession {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        ParsedSession::parse_file(&p).unwrap()
    }

    fn uuids(p: &ParsedSession) -> Vec<&str> {
        p.chain.iter().map(|r| r.uuid.as_str()).collect()
    }

    #[test]
    fn simple_two_turns() {
        let p = fixture("simple.jsonl");
        assert_eq!(p.session_id.as_deref(), Some("s-simple"));
        assert_eq!(p.cwd.as_deref(), Some("/work/proj"));
        assert_eq!(p.title.as_deref(), Some("Review this PR"));
        let msgs = p.messages_after(None).unwrap();
        assert_eq!(msgs[1].kind, MessageKind::Thinking);
        let msgs: Vec<_> = msgs
            .into_iter()
            .filter(|m| m.kind == MessageKind::Text)
            .collect();
        let shape: Vec<_> = msgs
            .iter()
            .map(|m| (m.role, m.turn, m.markdown.as_str()))
            .collect();
        assert_eq!(
            shape,
            vec![
                (Role::User, 0, "Review this PR"),
                (
                    Role::Assistant,
                    0,
                    "Main points:\n\n- **A** is risky\n- B is fine"
                ),
                (Role::User, 1, "And tests?"),
                (Role::Assistant, 1, "Tests are thin."),
            ]
        );
        // system reminder stripped from the prompt, hidden attachment skipped
        assert!(msgs.iter().all(|m| !m.markdown.contains("system-reminder")));
        assert_eq!(p.last_answer_line().as_deref(), Some("Tests are thin."));
        assert_eq!(msgs[1].api_id.as_deref(), Some("msg_a1"));
        assert_eq!(msgs[1].block_index, Some(1));
    }

    #[test]
    fn fork_point_is_last_record_of_turn() {
        let p = fixture("simple.jsonl");
        // Anchored in turn 0's reply: resume at that turn's last indexable
        // record (the text block), not the attachment that follows it.
        assert_eq!(
            p.fork_point("a1-text", false),
            Ok(ForkPoint::At("a1-text".into()))
        );
        // Anchored in the user's own prompt: same turn end.
        assert_eq!(
            p.fork_point("u1", false),
            Ok(ForkPoint::At("a1-text".into()))
        );
        // Last turn, finished.
        assert_eq!(p.fork_point("a2", false), Ok(ForkPoint::At("a2".into())));
        // Last turn, still running.
        assert_eq!(p.fork_point("a2", true), Ok(ForkPoint::AfterRunningTurn));
        // Earlier turns are fixed even while the parent runs.
        assert_eq!(
            p.fork_point("a1-text", true),
            Ok(ForkPoint::At("a1-text".into()))
        );
        // Thinking is not anchorable.
        assert_eq!(p.fork_point("a1-think", false), Err(ForkError::NotText));
        assert!(matches!(
            p.fork_point("nope", false),
            Err(ForkError::NotFound(_))
        ));
    }

    #[test]
    fn tool_turn_and_parallel_results() {
        let p = fixture("tools.jsonl");
        // Both parallel results are on the chain, in file order.
        assert_eq!(
            uuids(&p),
            vec![
                "u1", "a-think", "a-tool1", "a-tool2", "r1", "r2", "a-text", "u2", "b-text"
            ]
        );
        let msgs = p.messages_after(None).unwrap();
        let tool_uses: Vec<_> = msgs
            .iter()
            .filter_map(|m| match &m.kind {
                MessageKind::ToolUse { name, .. } => Some((name.as_str(), m.markdown.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            tool_uses,
            vec![
                ("Bash", "Bash: ls -la"),
                ("Read", "Read: /work/proj/src/main.rs")
            ]
        );
        // A passage in the text after the tools forks at the end of that turn.
        assert_eq!(
            p.fork_point("a-text", false),
            Ok(ForkPoint::At("a-text".into()))
        );
        // The prompt of turn 0 also forks at the end of turn 0.
        assert_eq!(
            p.fork_point("u1", false),
            Ok(ForkPoint::At("a-text".into()))
        );
        assert_eq!(p.fork_point("r1", false), Err(ForkError::NotText));
    }

    #[test]
    fn compact_boundary_blocks_earlier_anchors() {
        let p = fixture("compact.jsonl");
        // Compact boundary bridges via logicalParentUuid: one connected chain.
        assert_eq!(uuids(&p), vec!["u1", "a1", "cb", "cs", "u2", "a2"]);
        assert_eq!(p.fork_point("a1", false), Err(ForkError::PreCompact));
        assert_eq!(p.fork_point("a2", false), Ok(ForkPoint::At("a2".into())));
        let msgs = p.messages_after(None).unwrap();
        assert_eq!(msgs[1].unanchorable, Some(Unanchorable::PreCompact));
        assert_eq!(msgs.last().unwrap().unanchorable, None);
        assert!(msgs.iter().any(|m| m.markdown == "Conversation compacted"));
    }

    #[test]
    fn sidechains_rewinds_and_queued() {
        let p = fixture("branches.jsonl");
        // The rewound branch (u2-old/a2-old) and the sidechain are not shown;
        // the queued mid-turn message is.
        assert_eq!(uuids(&p), vec!["u1", "a1", "u2", "q1", "a2"]);
        let msgs = p.messages_after(None).unwrap();
        let q = msgs.iter().find(|m| m.uuid == "q1").unwrap();
        assert_eq!(q.unanchorable, Some(Unanchorable::MidTurn));
        assert_eq!(q.markdown, "also check docs");
        assert_eq!(p.fork_point("q1", false), Err(ForkError::MidTurn));
        // The queued message is absorbed into turn 1; its end is a2.
        assert_eq!(p.fork_point("u2", false), Ok(ForkPoint::At("a2".into())));
        // custom-title wins
        assert_eq!(p.title.as_deref(), Some("Renamed"));
    }

    #[test]
    fn messages_after_fork_point() {
        let p = fixture("simple.jsonl");
        let after = p.messages_after(Some("a1-text")).unwrap();
        assert_eq!(after.first().unwrap().uuid, "u2");
        assert_eq!(after.first().unwrap().turn, 0);
        assert!(p.messages_after(Some("missing")).is_none());
    }

    /// A background task's result that Claude Code delivers as its own turn
    /// (`origin.kind: task-notification`) is a notice, not the user's prompt:
    /// no bubble, no Edit, no branching from it, and not the title.
    #[test]
    fn task_notification_turns_are_notices() {
        let p = ParsedSession::parse_str(concat!(
            r#"{"type":"user","uuid":"u1","parentUuid":null,"message":{"content":"Build it"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"id":"m1","content":[{"type":"text","text":"Building."}]}}"#,
            "\n",
            r#"{"type":"user","uuid":"n1","parentUuid":"a1","origin":{"kind":"task-notification"},"promptSource":"system","message":{"content":"<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n<summary>Background command \"Build\" completed (exit code 0)</summary>\n</task-notification>"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a2","parentUuid":"n1","message":{"id":"m2","content":[{"type":"text","text":"Installed."}]}}"#,
            "\n",
        ));
        let msgs = p.messages_after(None).unwrap();
        let n = msgs.iter().find(|m| m.uuid == "n1").unwrap();
        assert_eq!((n.role, n.kind.clone()), (Role::User, MessageKind::Notice));
        assert_eq!(
            n.markdown,
            "Background command \"Build\" completed (exit code 0)"
        );
        assert_eq!(p.fork_point("n1", false), Err(ForkError::NotText));
        assert_eq!(p.title.as_deref(), Some("Build it"));
        // Still a turn boundary: the reply after it is its own turn.
        assert_eq!(p.fork_point("a1", false), Ok(ForkPoint::At("a1".into())));
    }

    #[test]
    fn tolerates_garbage_and_torn_lines() {
        let p = ParsedSession::parse_str(
            "not json\n{\"type\":\"user\",\"uuid\":\"x\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n{\"type\":\"assis",
        );
        assert_eq!(uuids(&p), vec!["x"]);
    }
}
