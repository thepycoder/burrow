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
//! * Parallel tool calls make the tree branch: the `tool_use` records of one
//!   API message are chained, each `tool_result` record's parent is its own
//!   `tool_use` record, and the conversation continues from the last result
//!   written (not always the last block's). Walking back from the leaf
//!   therefore misses the other results and any later `tool_use` blocks;
//!   blocks are re-attached by API message id, results as siblings.
//! * `isSidechain` records are subagent traffic: hidden.
//! * `attachment` records with `attachment.type == "queued_command"` are
//!   messages the user typed mid-turn. Not resumable anchors.
//! * Everything before the last compact boundary cannot be resumed at.

use std::path::Path;

use burrow_protocol::{Message, MessageKind, Role, Unanchorable};
use serde_json::Value;

use super::clean::clean_text;
use super::fxhash::FxHashMap;
use super::record::Head;
use super::uuids::{NONE, Uuids};
use crate::tool_summary::{full_tool_detail, summarize_tool_input, truncate_chars};
use crate::touch::{Touch, first_changed_line};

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
    /// A tool call's whole command where `text` shows only part of it.
    pub detail: Option<String>,
    /// A tool call's files and folder.
    pub touch: Option<Touch>,
    /// A tool result's first changed line in the call's file, 1-based.
    pub changed_line: Option<u32>,
    pub api_id: Option<String>,
    pub block_index: Option<u32>,
    pub timestamp: Option<i64>,
    pub pre_compact: bool,
    /// Shown, but not on the path back from the tip: another block of an
    /// API message on that path (parallel tool calls), or such a block's
    /// tool result. Resuming there would drop the rest of the path.
    pub off_path: bool,
    /// Line number in the file (0-based), for ordering.
    pub line: usize,
    /// Media types of the record's images ([`record_images`]).
    pub images: Vec<String>,
    /// Questions asked along with a reply ([`burrow_protocol::Message::questions`]).
    pub questions: Vec<burrow_protocol::ReplyQuestion>,
}

impl ChainRecord {
    /// Records the CLI's resume loader indexes (valid `--resume-session-at`
    /// targets): user/assistant messages, not attachments or system records,
    /// on the path back from the tip.
    pub fn is_indexable(&self) -> bool {
        !self.off_path
            && (self.rtype == "user" || self.rtype == "assistant")
            && self.kind != RecKind::MidTurnPrompt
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
    /// How full the context window was after the last model call (or
    /// compaction) of the active conversation, where the session file
    /// keeps it.
    pub context: Option<burrow_protocol::ContextUsage>,
    /// The agent's plan (to-do list) as the session file leaves it, when
    /// it keeps one; `None` when it says nothing about a plan.
    pub plan: Option<Vec<burrow_protocol::PlanStep>>,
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

/// A record's `timestamp` (RFC 3339) as Unix ms.
pub(crate) fn parse_ts_str(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis())
}

fn parse_ts(v: &Value) -> Option<i64> {
    parse_ts_str(v.get("timestamp")?.as_str()?)
}

fn str_field<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// The base64 images of a `user` record, in order: its prompt's image
/// blocks, and those inside its tool results. `(media type, base64 data)`.
/// [`burrow_protocol::Message::images`] index into this.
pub fn record_images(v: &Value) -> Vec<(&str, &str)> {
    fn push<'a>(blocks: &'a [Value], out: &mut Vec<(&'a str, &'a str)>) {
        for b in blocks {
            match str_field(b, "type") {
                Some("image") => {
                    let src = b.get("source").unwrap_or(&Value::Null);
                    if str_field(src, "type") == Some("base64")
                        && let (Some(t), Some(d)) =
                            (str_field(src, "media_type"), str_field(src, "data"))
                    {
                        out.push((t, d));
                    }
                }
                Some("tool_result") => {
                    if let Some(Value::Array(inner)) = b.get("content") {
                        push(inner, out);
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    if str_field(v, "type") == Some("user")
        && let Some(Value::Array(blocks)) = v.pointer("/message/content")
    {
        push(blocks, &mut out);
    }
    out
}

/// The images of record `uuid` in session file `path` ([`record_images`],
/// owned), or `None` when no record has that uuid.
pub fn find_record_images(
    path: &std::path::Path,
    uuid: &str,
) -> anyhow::Result<Option<Vec<(String, String)>>> {
    use std::io::BufRead;
    let file = std::io::BufReader::new(std::fs::File::open(path)?);
    for line in file.lines() {
        let line = line?;
        // Cheap test first: only that record's line is parsed.
        if !line.contains(uuid) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if str_field(&v, "uuid") == Some(uuid) {
            let images = record_images(&v)
                .into_iter()
                .map(|(t, d)| (t.to_string(), d.to_string()))
                .collect();
            return Ok(Some(images));
        }
    }
    Ok(None)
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
                let text = match v.get("message").and_then(|m| m.get("content")) {
                    Some(c) => tool_result_text(c),
                    None => String::new(),
                };
                return (RecKind::CompactSummary, text);
            }
            if v.get("isMeta").and_then(Value::as_bool) == Some(true) {
                return (RecKind::Hidden, String::new());
            }
            match v.pointer("/message/content") {
                Some(Value::String(s)) => classify_user_text(s, 0),
                Some(Value::Array(blocks)) => {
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
                    let mut prompt = PromptBlocks::default();
                    for b in blocks {
                        prompt.add(str_field(b, "type"), str_field(b, "text"));
                    }
                    prompt.classify()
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
                    let summary =
                        summarize_tool_input(&name, b.get("input").unwrap_or(&Value::Null));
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
            let a = v.get("attachment").unwrap_or(&Value::Null);
            let is_queued = str_field(a, "type") == Some("queued_command");
            let human = a
                .pointer("/origin/kind")
                .and_then(Value::as_str)
                .map(|k| k == "human")
                .unwrap_or(true);
            let notif = str_field(a, "commandMode") == Some("task-notification");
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

/// Where an Edit or Write changed its file: the first change of the
/// `structuredPatch` Claude Code keeps beside the tool's result.
fn patched_line(v: &Value) -> Option<u32> {
    let hunk = v.pointer("/toolUseResult/structuredPatch/0")?;
    let start = hunk.get("newStart")?.as_u64()?;
    let body: Vec<&str> = hunk
        .get("lines")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    first_changed_line(&format!("@@ -0 +{start} @@\n{}", body.join("\n")))
}

/// The text and attachments of a user record's content blocks, joined as
/// the transcript shows them. Shared by the full parse and the session
/// summaries, so both classify prompts the same way.
#[derive(Debug, Default)]
pub(crate) struct PromptBlocks {
    text: String,
    media: u32,
    /// A `tool_result` block: the record is a tool result, not a prompt.
    pub tool_result: bool,
}

impl PromptBlocks {
    pub fn add(&mut self, kind: Option<&str>, text: Option<&str>) {
        match kind {
            Some("text") => {
                if !self.text.is_empty() {
                    self.text.push_str("\n\n");
                }
                self.text.push_str(text.unwrap_or(""));
            }
            Some("image") | Some("document") => self.media += 1,
            Some("tool_result") => self.tool_result = true,
            _ => {}
        }
    }

    /// What a user record with these blocks (and no tool result) is.
    pub fn classify(&self) -> (RecKind, String) {
        classify_user_text(&self.text, self.media)
    }
}

/// What a user record with this text and `media` images or documents is: a
/// prompt (possibly only attachments), slash-command plumbing, an
/// interruption notice, or nothing to show.
pub(crate) fn classify_user_text(text: &str, media: u32) -> (RecKind, String) {
    let (kind, t) = classify_prompt_text(text);
    if t.is_empty() && media > 0 {
        let t = if media > 1 {
            format!("[{media} attachments]")
        } else {
            "[image]".into()
        };
        return (RecKind::UserPrompt, t);
    }
    (kind, t)
}

/// A session's title made from its first prompt: one line, at most 90 chars.
pub(crate) fn prompt_title(text: &str) -> String {
    truncate_chars(&text.split_whitespace().collect::<Vec<_>>().join(" "), 90)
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
    /// Per record of `all`: its uuid and parent as numbers from `uuids`.
    links: Vec<Link>,
    uuids: Uuids,
    /// Per uuid: the parent of the last record with that uuid (`NONE` for a
    /// root, or for a uuid only seen as a parent).
    parent_of: Vec<u32>,
    /// API message ids of assistant records, numbered in order of first
    /// sight, and how many records each has had so far (to number blocks
    /// when the writer didn't record `apiBlockIndex`).
    messages: FxHashMap<Box<str>, u32>,
    blocks_per_message: Vec<u32>,
    custom_title: Option<String>,
    updated_at: i64,
    session_id: Option<String>,
    cwd: Option<String>,
    last_compact_line: Option<usize>,
    /// Lines seen so far (the next line's number).
    lines: usize,
    /// Records (index in `all`) that say how full the context was: an
    /// assistant record's usage with its model, a compaction's result.
    usage: Vec<(usize, u64, Option<Box<str>>)>,
    /// The to-do tool calls' inputs (see [`super::plan`]), by tool use id,
    /// and their structured results: replayed along the chain by `finish`.
    plan_calls: std::collections::HashMap<String, Value>,
    plan_results: std::collections::HashMap<String, Value>,
    /// Keep `isSidechain` records: this is a subagent's own transcript.
    sidechain: bool,
}

#[derive(Debug, Clone, Copy)]
struct Link {
    node: u32,
    parent: u32,
    /// The API message (from `messages`), or `NONE`.
    message: u32,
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
            // Records without a uuid (API request logs are a quarter of the
            // bytes) count only for their timestamp or a custom title, which
            // the typed read finds without building a Value. Claude Code
            // writes `type` first in those and `parentUuid` first in the
            // others, so only those take this way; a uuid found anyway falls
            // through to the full parse.
            if line.starts_with("{\"type\":")
                && let Some(head) = Head::parse(line)
                && head.uuid.is_none()
            {
                if let Some(ts) = head.timestamp.as_deref().and_then(parse_ts_str) {
                    self.updated_at = self.updated_at.max(ts);
                }
                if head.rtype.as_deref() == Some("custom-title")
                    && let Some(t) = head.custom_title
                {
                    self.custom_title = Some(t.into_owned());
                }
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue; // torn last line of a session being written
            };
            let timestamp = parse_ts(&v);
            if let Some(ts) = timestamp {
                self.updated_at = self.updated_at.max(ts);
            }
            let rtype = str_field(&v, "type").unwrap_or("");
            if rtype == "custom-title" {
                if let Some(t) = str_field(&v, "customTitle") {
                    self.custom_title = Some(t.to_string());
                }
                continue;
            }
            let Some(uuid) = str_field(&v, "uuid") else {
                continue;
            };
            if !self.sidechain && v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if self.session_id.is_none() {
                self.session_id = str_field(&v, "sessionId").map(str::to_string);
            }
            if self.cwd.is_none() {
                self.cwd = str_field(&v, "cwd").map(str::to_string);
            }
            let parent = str_field(&v, "parentUuid").or_else(|| str_field(&v, "logicalParentUuid"));
            let node = self.node(uuid);
            let parent_node = parent.map_or(NONE, |p| self.node(p));
            self.parent_of[node as usize] = parent_node;
            let (kind, text) = classify(&v);
            match &kind {
                RecKind::ToolUse { tool_use_id, name } if super::plan::is_plan_tool(name) => {
                    if let Some(input) = v.pointer("/message/content/0/input") {
                        self.plan_calls.insert(tool_use_id.clone(), input.clone());
                    }
                }
                RecKind::ToolResult { tool_use_id, .. }
                    if self.plan_calls.contains_key(tool_use_id) =>
                {
                    if let Some(r) = v.get("toolUseResult") {
                        self.plan_results.insert(tool_use_id.clone(), r.clone());
                    }
                }
                _ => {}
            }
            let detail = match &kind {
                RecKind::ToolUse { name, .. } => v
                    .pointer("/message/content/0/input")
                    .and_then(|input| full_tool_detail(name, input)),
                _ => None,
            };
            let touch = match &kind {
                RecKind::ToolUse { name, .. } => {
                    let t = v
                        .pointer("/message/content/0/input")
                        .and_then(|input| Touch::of(name, input));
                    // Each record names the folder Claude Code is in.
                    let dir = str_field(&v, "cwd").map(str::to_string);
                    (t.is_some() || dir.is_some()).then(|| Touch {
                        dir,
                        ..t.unwrap_or_default()
                    })
                }
                _ => None,
            };
            let changed_line = match &kind {
                RecKind::ToolResult { .. } => patched_line(&v),
                _ => None,
            };
            let images = match kind {
                RecKind::UserPrompt | RecKind::ToolResult { .. } => record_images(&v)
                    .into_iter()
                    .map(|(t, _)| t.to_string())
                    .collect(),
                _ => Vec::new(),
            };
            if kind == RecKind::CompactBoundary {
                self.last_compact_line = Some(line_no);
            }
            let used = match rtype {
                "assistant" => v
                    .pointer("/message/usage")
                    .and_then(crate::context::claude_used),
                "system" => crate::context::claude_compacted(&v),
                _ => None,
            };
            if let Some(used) = used {
                let model = v.pointer("/message/model").and_then(Value::as_str);
                self.usage
                    .push((self.all.len(), used, model.map(Into::into)));
            }
            let api_id = match rtype {
                "assistant" => v.pointer("/message/id").and_then(Value::as_str),
                _ => None,
            };
            let mut block_index = v
                .get("apiBlockIndex")
                .and_then(Value::as_u64)
                .map(|n| n as u32);
            let message = match api_id {
                Some(id) => {
                    let m = match self.messages.get(id) {
                        Some(&m) => m,
                        None => {
                            let m = self.messages.len() as u32;
                            self.messages.insert(id.into(), m);
                            self.blocks_per_message.push(0);
                            m
                        }
                    };
                    let seen = &mut self.blocks_per_message[m as usize];
                    block_index = block_index.or(Some(*seen));
                    *seen += 1;
                    m
                }
                None => NONE,
            };
            self.links.push(Link {
                node,
                parent: parent_node,
                message,
            });
            self.all.push(ChainRecord {
                uuid: uuid.to_string(),
                parent: parent.map(str::to_string),
                rtype: rtype.to_string(),
                kind,
                text,
                detail,
                touch,
                changed_line,
                api_id: api_id.map(str::to_string),
                block_index,
                timestamp,
                pre_compact: false,
                off_path: false,
                line: line_no,
                images,
                questions: Vec::new(),
            });
        }
    }

    /// The plan the to-do tool calls on `chain` leave, in order; `None`
    /// when none worked.
    fn plan_along(&self, chain: &[ChainRecord]) -> Option<Vec<burrow_protocol::PlanStep>> {
        if self.plan_calls.is_empty() {
            return None;
        }
        let mut t = super::plan::PlanTracker::default();
        for r in chain {
            match &r.kind {
                RecKind::ToolUse { tool_use_id, name } => {
                    if let Some(input) = self.plan_calls.get(tool_use_id) {
                        t.tool_use(tool_use_id, name, input);
                    }
                }
                RecKind::ToolResult {
                    tool_use_id,
                    is_error,
                } => {
                    t.tool_result(tool_use_id, *is_error, self.plan_results.get(tool_use_id));
                }
                _ => {}
            }
        }
        t.plan()
    }

    fn node(&mut self, uuid: &str) -> u32 {
        let n = self.uuids.intern(uuid);
        if n as usize == self.parent_of.len() {
            self.parent_of.push(NONE);
        }
        n
    }

    /// The session as parsed so far: the active chain, title and metadata.
    pub fn finish(&self) -> ParsedSession {
        let mut out = ParsedSession {
            session_id: self.session_id.clone(),
            cwd: self.cwd.clone(),
            updated_at: self.updated_at,
            ..Default::default()
        };
        // Active chain: the path (records of the leaf's ancestors, the leaf
        // being the last record in file order, and tool_result siblings
        // hanging off them), plus the other blocks of the path's API
        // messages and their results, off the path.
        let Some(leaf) = self.links.last() else {
            out.title = self.custom_title.clone();
            return out;
        };
        let mut on_chain = vec![false; self.parent_of.len()];
        let mut cur = leaf.node;
        // A uuid seen twice ends the walk (cycle guard).
        while cur != NONE && !on_chain[cur as usize] {
            on_chain[cur as usize] = true;
            cur = self.parent_of[cur as usize];
        }
        // Parallel tool calls: Claude Code chains the tool_use blocks of one
        // API message (block n+1's parent is block n) and parents each
        // result on its own tool_use. While the results come in, the newest
        // one's ancestors stop at its own tool_use, so the later blocks
        // would drop out of the view until their results arrive. So they
        // are shown, with their results, off the path: they never become
        // resume points or turn boundaries. They are added record by record
        // (a record that only shares a block's uuid stays out) and once per
        // uuid (a block written again later doesn't land in a later turn).
        let mut message_on_chain = vec![false; self.blocks_per_message.len()];
        for l in &self.links {
            if l.message != NONE && on_chain[l.node as usize] {
                message_on_chain[l.message as usize] = true;
            }
        }
        let other_block = |l: &Link| {
            l.message != NONE && message_on_chain[l.message as usize] && !on_chain[l.node as usize]
        };
        let mut off_path_block = vec![false; on_chain.len()];
        for l in &self.links {
            if other_block(l) {
                off_path_block[l.node as usize] = true;
            }
        }
        let result_of = |r: &ChainRecord, l: &Link, nodes: &[bool]| {
            matches!(r.kind, RecKind::ToolResult { .. })
                && l.parent != NONE
                && nodes[l.parent as usize]
        };
        // Per record: Some(off_path) if kept.
        let mut shown_off_path = vec![false; on_chain.len()];
        let place: Vec<Option<bool>> = self
            .all
            .iter()
            .zip(&self.links)
            .map(|(r, l)| {
                if on_chain[l.node as usize] || result_of(r, l, &on_chain) {
                    Some(false)
                } else if (other_block(l) || result_of(r, l, &off_path_block))
                    && !std::mem::replace(&mut shown_off_path[l.node as usize], true)
                {
                    Some(true)
                } else {
                    None
                }
            })
            .collect();
        // The context as of the active conversation's last model call.
        // (A compaction names no model: the call before it does.)
        let mut on_path = self
            .usage
            .iter()
            .rev()
            .filter(|(i, ..)| place[*i] == Some(false));
        out.context = on_path.next().map(|(_, used, model)| {
            let model = model
                .as_deref()
                .or_else(|| on_path.find_map(|(_, _, m)| m.as_deref()));
            burrow_protocol::ContextUsage {
                used: *used,
                window: model.and_then(crate::context::claude_window),
            }
        });
        let mut chain = Vec::with_capacity(place.iter().flatten().count());
        for (r, place) in self.all.iter().zip(place) {
            if let Some(off_path) = place {
                let mut r = r.clone();
                r.pre_compact = self.last_compact_line.is_some_and(|l| r.line < l);
                r.off_path = off_path;
                chain.push(r);
            }
        }
        out.plan = self.plan_along(&chain);
        out.title = self.custom_title.clone().or_else(|| {
            chain
                .iter()
                .find(|r| r.kind == RecKind::UserPrompt)
                .map(|r| prompt_title(&r.text))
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

    /// Parses a subagent's transcript (`<session>/subagents/agent-<id>.jsonl`),
    /// whose records are all `isSidechain`.
    pub fn parse_subagent_str(raw: &str) -> Self {
        let mut st = LineState {
            sidechain: true,
            ..LineState::default()
        };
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
        // From the turn's start: a passage off the path is no resume point
        // itself, and may come after the turn's last one.
        let start = self.chain[..=i]
            .iter()
            .rposition(|r| r.is_turn_boundary())
            .unwrap_or(0);
        self.chain[start..end]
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
                        detail: r.detail.clone(),
                        files: r.touch.as_ref().map_or_else(Vec::new, |t| t.files.clone()),
                        line: r.touch.as_ref().and_then(|t| t.line),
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
                        line: r.changed_line,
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
            if matches!(kind, MessageKind::Text) && r.text.trim().is_empty() && r.images.is_empty()
            {
                continue;
            }
            let unanchorable = match unanchorable {
                None if r.pre_compact => Some(Unanchorable::PreCompact),
                other => other,
            };
            // A prompt of only images: they show as themselves, not as
            // the "[image]" its text (and title) has.
            let only_images = r.kind == RecKind::UserPrompt
                && !r.images.is_empty()
                && r.text == classify_user_text("", r.images.len() as u32).1;
            out.push(Message {
                uuid: r.uuid.clone(),
                role,
                kind,
                markdown: if only_images {
                    String::new()
                } else {
                    r.text.clone()
                },
                turn: t,
                api_id: r.api_id.clone(),
                block_index: r.block_index,
                unanchorable,
                timestamp: r.timestamp,
                is_fork_prompt: false,
                note: None,
                html: None,
                images: r
                    .images
                    .iter()
                    .map(|t| burrow_protocol::ImageRef {
                        media_type: t.clone(),
                    })
                    .collect(),
                questions: r.questions.clone(),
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
    fn context_is_the_active_conversations_last_call() {
        let rec = |uuid: &str, parent: Option<&str>, rest: &str| {
            let parent = parent.map_or("null".to_string(), |p| format!("\"{p}\""));
            format!(
                r#"{{"parentUuid":{parent},"isSidechain":false,"sessionId":"s","cwd":"/w","uuid":"{uuid}","timestamp":"2026-12-22T09:00:00.000Z",{rest}}}"#
            )
        };
        let reply = |id: &str, usage: &str| {
            format!(
                r#""type":"assistant","message":{{"id":"{id}","model":"claude-opus-5-5[1m]","role":"assistant","content":[{{"type":"text","text":"ok"}}]{usage}}}"#
            )
        };
        let prompt = r#""type":"user","message":{"role":"user","content":"go"}"#;
        let usage = |n: u64| {
            format!(
                r#","usage":{{"input_tokens":2,"cache_read_input_tokens":{n},"cache_creation_input_tokens":100,"output_tokens":8}}"#
            )
        };
        let raw = [
            rec("u1", None, prompt),
            rec("a1", Some("u1"), &reply("m1", &usage(1000))),
            // An edited prompt's abandoned turn, bigger.
            rec("u2-old", Some("a1"), prompt),
            rec("a2-old", Some("u2-old"), &reply("m2", &usage(90000))),
            rec("u2", Some("a1"), prompt),
            // A reply without usage (an old CLI) leaves the last call's.
            rec("a2", Some("u2"), &reply("m3", "")),
        ]
        .join("\n");
        assert_eq!(
            ParsedSession::parse_str(&raw).context,
            Some(burrow_protocol::ContextUsage {
                used: 1110,
                window: Some(1_000_000)
            })
        );
        let compacted = [
            raw,
            r#"{"parentUuid":null,"logicalParentUuid":"a2","isSidechain":false,"type":"system","subtype":"compact_boundary","content":"Conversation compacted","compactMetadata":{"trigger":"manual","preTokens":1110,"postTokens":400},"uuid":"cb","timestamp":"2026-12-22T09:01:00.000Z","sessionId":"s"}"#.to_string(),
        ]
        .join("\n");
        assert_eq!(
            ParsedSession::parse_str(&compacted).context,
            Some(burrow_protocol::ContextUsage {
                used: 400,
                window: Some(1_000_000)
            })
        );
        assert_eq!(fixture("simple.jsonl").context.map(|c| c.used), Some(15));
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
    fn a_long_command_is_kept_whole() {
        let cmd = format!("cd /w\necho {}", "x".repeat(5000));
        let line = |uuid: &str, cmd: &str| {
            serde_json::json!({
                "type": "assistant", "uuid": uuid, "parentUuid": null,
                "message": {"id": uuid, "content": [{
                    "type": "tool_use", "id": "t", "name": "Bash",
                    "input": {"command": cmd, "description": "Say x"},
                }]},
            })
            .to_string()
        };
        let call = |cmd: &str| {
            let msgs = ParsedSession::parse_str(&line("a", cmd))
                .messages_after(None)
                .unwrap();
            (msgs[0].markdown.clone(), msgs[0].kind.clone())
        };
        let kind = |detail: Option<&str>| MessageKind::ToolUse {
            tool_use_id: "t".into(),
            name: "Bash".into(),
            detail: detail.map(str::to_string),
            files: Vec::new(),
            line: None,
        };
        assert_eq!(call(&cmd), ("Bash: cd /w".to_string(), kind(Some(&cmd))));
        assert_eq!(call("ls"), ("Bash: ls".to_string(), kind(None)));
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

    /// A subagent's own transcript (`subagents/agent-<id>.jsonl`): every
    /// record is `isSidechain`, and all of them are its trace.
    #[test]
    fn a_subagent_transcript_is_read_whole() {
        let raw = [
            r#"{"type":"user","uuid":"s1","parentUuid":null,"isSidechain":true,"agentId":"a9","message":{"role":"user","content":"Map the storage layer."}}"#,
            r#"{"type":"assistant","uuid":"s2","parentUuid":"s1","isSidechain":true,"agentId":"a9","message":{"id":"m1","role":"assistant","content":[{"type":"thinking","thinking":"Start with store.rs."}]}}"#,
            r#"{"type":"assistant","uuid":"s3","parentUuid":"s2","isSidechain":true,"agentId":"a9","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"It is SQLite."}]}}"#,
        ]
        .join("\n");
        let p = ParsedSession::parse_subagent_str(&raw);
        let msgs = p.messages_after(None).unwrap();
        assert_eq!(msgs.first().unwrap().markdown, "Map the storage layer.");
        assert_eq!(msgs[1].markdown, "Start with store.rs.");
        assert_eq!(msgs.last().unwrap().markdown, "It is SQLite.");
        assert!(ParsedSession::parse_str(&raw).chain.is_empty());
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
    fn parallel_tool_calls_only_ever_extend_the_view() {
        use serde_json::json;
        let rec = |rtype: &str, uuid: &str, parent: &str, message: Value| {
            json!({"type": rtype, "uuid": uuid, "parentUuid": parent, "sessionId": "s", "message": message})
                .to_string()
        };
        let tool_use = |uuid: &str, parent: &str, id: &str| {
            let input = json!({"command": format!("echo {id}")});
            let block = json!({"type": "tool_use", "id": id, "name": "Bash", "input": input});
            rec(
                "assistant",
                uuid,
                parent,
                json!({"id": "m1", "content": [block]}),
            )
        };
        let result = |uuid: &str, parent: &str, id: &str| {
            let block = json!({"type": "tool_result", "tool_use_id": id, "content": "ok"});
            rec("user", uuid, parent, json!({"content": [block]}))
        };
        // As Claude Code writes them: the tool_use blocks of one API message
        // are chained, each result hangs off its own tool_use, and the turn
        // goes on from the last result.
        let records = [
            json!({"type": "user", "uuid": "u1", "parentUuid": null, "message": {"content": "Run them"}}).to_string(),
            rec("assistant", "think", "u1", json!({"id": "m1", "content": [{"type": "thinking", "thinking": "hm"}]})),
            tool_use("t1", "think", "c1"),
            tool_use("t2", "t1", "c2"),
            tool_use("t3", "t2", "c3"),
            result("r1", "t1", "c1"),
            result("r2", "t2", "c2"),
            json!({"type": "last-prompt", "lastPrompt": "Run them"}).to_string(),
            result("r3", "t3", "c3"),
            rec("attachment", "x", "r3", Value::Null),
            rec("assistant", "a", "x", json!({"id": "m2", "content": [{"type": "text", "text": "All done."}]})),
            json!({"type": "user", "uuid": "u2", "parentUuid": "a", "message": {"content": "Thanks"}}).to_string(),
        ];
        // Where a fork from the tip resumes after each record: the newest
        // one, unless it has no uuid or is an attachment.
        let tips = [
            "u1", "think", "t1", "t2", "t3", "r1", "r2", "r2", "r3", "r3", "a", "u2",
        ];
        let mut st = LineState::default();
        let mut prev: Vec<Message> = Vec::new();
        for (i, (line, tip)) in records.iter().zip(tips).enumerate() {
            st.feed(&format!("{line}\n"));
            let p = st.finish();
            let view = p.messages_after(None).unwrap();
            assert!(view.starts_with(&prev), "record {i} changed the view");
            prev = view;
            assert_eq!(p.last_indexable().unwrap().uuid, tip, "record {i}");
        }
        // Once the first result is in, all three calls stay in view.
        let mut st = LineState::default();
        st.feed(&(records[..6].join("\n") + "\n"));
        let p = st.finish();
        assert_eq!(uuids(&p), ["u1", "think", "t1", "t2", "t3", "r1"]);
        assert_eq!(p.fork_point("u1", false), Ok(ForkPoint::At("r1".into())));
        assert_eq!(p.fork_point("u1", true), Ok(ForkPoint::AfterRunningTurn));
        // The finished turn forks at its end, as before.
        let p = ParsedSession::parse_str(&(records.join("\n") + "\n"));
        assert_eq!(
            uuids(&p),
            [
                "u1", "think", "t1", "t2", "t3", "r1", "r2", "r3", "x", "a", "u2"
            ]
        );
        assert_eq!(p.fork_point("u1", false), Ok(ForkPoint::At("a".into())));
        assert_eq!(p.fork_point("a", false), Ok(ForkPoint::At("a".into())));
    }

    #[test]
    fn the_plan_follows_the_task_tools_on_the_chain() {
        // Claude Code 2.1.353's records (trimmed).
        let call = |uuid: &str, parent: &str, id: &str, name: &str, input: &str| {
            format!(
                r#"{{"parentUuid":"{parent}","type":"assistant","uuid":"{uuid}","message":{{"id":"m{uuid}","content":[{{"type":"tool_use","id":"{id}","name":"{name}","input":{input}}}]}}}}"#
            )
        };
        let result = |uuid: &str, parent: &str, id: &str, r: &str| {
            format!(
                r#"{{"parentUuid":"{parent}","type":"user","uuid":"{uuid}","message":{{"role":"user","content":[{{"tool_use_id":"{id}","type":"tool_result","content":"ok"}}]}},"toolUseResult":{r}}}"#
            )
        };
        let records = [
            r#"{"parentUuid":null,"type":"user","uuid":"u1","message":{"content":"Plan it"}}"#
                .to_string(),
            call(
                "a1",
                "u1",
                "c1",
                "TaskCreate",
                r#"{"subject":"Say hello","description":"Say hello"}"#,
            ),
            result(
                "r1",
                "a1",
                "c1",
                r#"{"task":{"id":"1","subject":"Say hello"}}"#,
            ),
            call(
                "a2",
                "r1",
                "c2",
                "TaskCreate",
                r#"{"subject":"Say bye","description":"Say bye"}"#,
            ),
            result(
                "r2",
                "a2",
                "c2",
                r#"{"task":{"id":"2","subject":"Say bye"}}"#,
            ),
            call(
                "a3",
                "r2",
                "c3",
                "TaskUpdate",
                r#"{"taskId":"1","status":"completed"}"#,
            ),
            result("r3", "a3", "c3", r#"{"success":true,"taskId":"1"}"#),
            // A rewound branch that marked the second done too.
            call(
                "x1",
                "r3",
                "c4",
                "TaskUpdate",
                r#"{"taskId":"2","status":"completed"}"#,
            ),
            result("x2", "x1", "c4", r#"{"success":true,"taskId":"2"}"#),
            call(
                "a4",
                "r3",
                "c5",
                "TaskUpdate",
                r#"{"taskId":"2","status":"in_progress"}"#,
            ),
            result("r4", "a4", "c5", r#"{"success":true,"taskId":"2"}"#),
        ];
        let p = ParsedSession::parse_str(&(records.join("\n") + "\n"));
        let plan = p.plan.unwrap();
        let got: Vec<_> = plan.iter().map(|s| (s.text.as_str(), s.status)).collect();
        use burrow_protocol::PlanStatus::*;
        assert_eq!(got, [("Say hello", Completed), ("Say bye", InProgress)]);
        // No to-do tool: no plan.
        assert_eq!(
            ParsedSession::parse_str(&(records[0].clone() + "\n")).plan,
            None
        );
    }

    #[test]
    fn blocks_pulled_in_by_message_never_move_a_fork_point() {
        let tool_use = |uuid: &str, parent: &str, id: &str| {
            format!(
                r#"{{"parentUuid":"{parent}","type":"assistant","uuid":"{uuid}","message":{{"id":"m1","content":[{{"type":"tool_use","id":"{id}","name":"Bash","input":{{"command":"ls"}}}}]}}}}"#
            )
        };
        let result = |uuid: &str, parent: &str, id: &str| {
            format!(
                r#"{{"parentUuid":"{parent}","type":"user","uuid":"{uuid}","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}","content":"ok"}}]}}}}"#
            )
        };
        let prompt = |uuid: &str, parent: Option<&str>, text: &str| {
            let parent = parent.map_or("null".to_string(), |p| format!("\"{p}\""));
            format!(
                r#"{{"parentUuid":{parent},"type":"user","uuid":"{uuid}","message":{{"content":"{text}"}}}}"#
            )
        };
        let reply = |uuid: &str, parent: &str, api: &str| {
            format!(
                r#"{{"parentUuid":"{parent}","type":"assistant","uuid":"{uuid}","message":{{"id":"{api}","content":[{{"type":"text","text":"reply"}}]}}}}"#
            )
        };
        // Parallel tools whose results came back out of order, the turn
        // going on from the first block's result; then a verbatim copy of
        // the second block written in the next turn, and a prompt that
        // shares its uuid with that block.
        let records = [
            prompt("u1", None, "Start"),
            tool_use("t1", "u1", "c1"),
            tool_use("t2", "t1", "c2"),
            result("r2", "t2", "c2"),
            result("r1", "t1", "c1"),
            reply("a1", "r1", "m2"),
            prompt("p2", Some("a1"), "Second"),
            reply("a2", "p2", "m3"),
            tool_use("t2", "t1", "c2"),
            prompt("t2", Some("ghost"), "Not on the chain"),
            prompt("p3", Some("a2"), "Third"),
        ];
        let p = ParsedSession::parse_str(&(records.join("\n") + "\n"));
        // The other block and its result are shown, once.
        assert_eq!(
            uuids(&p),
            ["u1", "t1", "t2", "r2", "r1", "a1", "p2", "a2", "p3"]
        );
        // Resume points stay on the path back from the tip.
        assert_eq!(p.fork_point("p2", false), Ok(ForkPoint::At("a2".into())));
        assert_eq!(p.fork_point("u1", false), Ok(ForkPoint::At("a1".into())));
        assert_eq!(p.prompt_count(), 3);
        assert_eq!(p.title.as_deref(), Some("Start"));
        // While the results come in, the newest record stays the tip even
        // when it isn't the last block's result.
        let p = ParsedSession::parse_str(&(records[..5].join("\n") + "\n"));
        assert_eq!(uuids(&p), ["u1", "t1", "t2", "r2", "r1"]);
        assert_eq!(p.last_indexable().unwrap().uuid, "r1");
        assert_eq!(p.fork_point("u1", false), Ok(ForkPoint::At("r1".into())));
        // A text block off the path, after the turn's last resume point,
        // forks at that resume point.
        let p = ParsedSession::parse_str(
            &([
                prompt("u1", None, "Start"),
                tool_use("t1", "u1", "c1"),
                result("r1", "t1", "c1"),
                reply("x", "t1", "m1"),
                r#"{"parentUuid":"r1","type":"attachment","uuid":"h","attachment":{"type":"hook"}}"#
                    .into(),
            ]
            .join("\n")
                + "\n"),
        );
        assert_eq!(uuids(&p), ["u1", "t1", "r1", "x", "h"]);
        assert_eq!(p.fork_point("x", false), Ok(ForkPoint::At("r1".into())));
        assert_eq!(p.last_indexable().unwrap().uuid, "r1");
    }

    #[test]
    fn records_without_uuid_count_only_for_time_and_title() {
        let p = ParsedSession::parse_str(concat!(
            r#"{"type":"user","uuid":"u1","parentUuid":null,"timestamp":"2026-11-30T10:00:00Z","message":{"content":"Hi"}}"#,
            "\n",
            r#"{"type":"api-request","sessionId":"s","timestamp":"2026-11-30T12:00:00+01:00","body":{"messages":[]}}"#,
            "\n",
            r#"{"type":"custom-title","customTitle":"Named","sessionId":"s"}"#,
            "\n",
            // Written type-first but with a uuid: still a record.
            r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"id":"m","content":[{"type":"text","text":"Yo"}]}}"#,
            "\n",
            // Escaped key spelling: a uuid all the same.
            r#"{"type":"assistant","uuid":"a2","parentUuid":"a1","message":{"id":"m2","content":[{"type":"text","text":"Again"}]}}"#,
            "\n",
            // Invalid, so its timestamp doesn't count.
            r#"{"type":"api-request","timestamp":"2027-01-01T00:00:00Z","x":"\udfed"}"#,
            "\n",
        ));
        assert_eq!(uuids(&p), ["u1", "a1", "a2"]);
        assert_eq!(p.title.as_deref(), Some("Named"));
        // 2026-11-30T11:00:00Z, from the API request log.
        assert_eq!(p.updated_at, 1796036400000);
    }

    #[test]
    fn tolerates_garbage_and_torn_lines() {
        let p = ParsedSession::parse_str(
            "not json\n{\"type\":\"user\",\"uuid\":\"x\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n{\"type\":\"assis",
        );
        assert_eq!(uuids(&p), vec!["x"]);
    }
}
