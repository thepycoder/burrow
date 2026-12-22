//! Codex session store: `<CODEX_HOME>/sessions/YYYY/MM/DD/rollout-*.jsonl`
//! → the same [`ParsedSession`] the Claude parser produces, so the daemon's
//! views, anchors and fork rules work unchanged.
//!
//! Format notes (verified against Codex CLI 0.172 and sessions written by
//! 0.118–0.172 and the Codex desktop app):
//! * One JSON object per line: `{"timestamp", "ordinal"?, "type", "payload"}`.
//!   The first line is `session_meta` (`payload.id`, `cwd`, `source`,
//!   `history_mode`, `history_base`).
//! * A turn starts with `event_msg/task_started` and ends with
//!   `event_msg/task_complete` or `event_msg/turn_aborted`; both carry
//!   `turn_id`.
//! * `history_mode: "paginated"` sessions (the default since 0.16x) record
//!   what the user sees as `event_msg/item_completed` lines: `payload.item`
//!   is a `UserMessage`, `AgentMessage`, `Reasoning`, `CommandExecution`,
//!   `FileChange`, `McpToolCall`, … with an `id` the app-server's items
//!   share, and `payload.turn_id`. Their `response_item` lines are the
//!   model's view (instructions, encrypted reasoning) and are skipped.
//! * Older (`legacy`) sessions have no items: prompts are
//!   `event_msg/user_message`, replies `event_msg/agent_message`, reasoning
//!   `event_msg/agent_reasoning`, and tool calls the `response_item`s
//!   (`function_call`, `custom_tool_call`, `local_shell_call`, …) with
//!   their `*_output`. Their records get ids `<turn id>:<n>`, which a fork
//!   (a copy of the lines) keeps.
//! * A paginated fork, or a thread after `thread/revert`, does not copy its
//!   history: `session_meta.history_base` names the rollout it continues
//!   (`thread_id`: a thread id, or the id of a later generation of one) and
//!   how much of it (`end_byte_offset`). See [`HistoryBase`].
//! * A revert starts a new generation of the thread's rollout,
//!   `rollout-<time>-<thread id>_<generation id>.jsonl`; the newest is the
//!   thread's history. Old sessions may be zstd-compressed (`.jsonl.zst`).

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::claude::incremental::LineFeed;
use crate::claude::transcript::{ChainRecord, ParsedSession, RecKind};
use crate::tool_summary::{full_tool_detail, summarize_tool_input, truncate_chars};
use crate::touch::{Touch, first_changed_line};

/// Separates an item id from the part of it a record shows: a tool call's
/// result is `<item id>:out`.
pub const PART_SEP: char = ':';

/// Block index of every streamed item: an agent message or a reasoning
/// summary is one block of its own item (`<item id>#0` live).
pub const ITEM_BLOCK: u32 = 0;

/// How much tool output a result record keeps.
const RESULT_CHARS: usize = 600;

/// The rollout a paginated session continues (`session_meta.history_base`):
/// its first `end_byte_offset` bytes come before this file's lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryBase {
    /// A thread id (`rollout-…-<id>.jsonl`), or a generation id
    /// (`rollout-…-<thread>_<id>.jsonl`).
    pub rollout_id: String,
    pub end_byte_offset: u64,
}

/// What the first line of a rollout says about the session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionMeta {
    pub id: Option<String>,
    pub cwd: Option<String>,
    pub paginated: bool,
    pub history_base: Option<HistoryBase>,
    pub forked_from: Option<String>,
    /// A subagent's session (`source.subagent`: a guardian review, a
    /// spawned agent): not a conversation of the user's.
    pub subagent: bool,
    pub originator: Option<String>,
    pub cli_version: Option<String>,
}

impl SessionMeta {
    pub fn parse(v: &Value) -> Self {
        let p = v.get("payload").unwrap_or(&Value::Null);
        let s = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_string);
        let history_base = p.get("history_base").and_then(|b| {
            Some(HistoryBase {
                rollout_id: b.get("thread_id")?.as_str()?.to_string(),
                end_byte_offset: b.get("end_byte_offset")?.as_u64()?,
            })
        });
        let subagent = p.pointer("/source/subagent").is_some()
            || matches!(
                p.get("thread_source").and_then(Value::as_str),
                Some("guardian_review" | "subagent")
            );
        Self {
            id: s("id"),
            cwd: s("cwd"),
            paginated: p.get("history_mode").and_then(Value::as_str) == Some("paginated"),
            history_base,
            forked_from: s("forked_from_id"),
            subagent,
            originator: s("originator"),
            cli_version: s("cli_version"),
        }
    }

    /// The `session_meta` at the start of a rollout's text.
    pub fn of_text(raw: &str) -> Option<Self> {
        let first = raw.lines().next()?;
        let v: Value = serde_json::from_str(first).ok()?;
        (v.get("type").and_then(Value::as_str) == Some("session_meta")).then(|| Self::parse(&v))
    }
}

/// An RFC 3339 timestamp as Unix ms.
fn parse_ts_str(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis())
}

/// A session's title made from its first prompt: one line, at most 90
/// chars (as the Claude parser makes them).
pub fn prompt_title(text: &str) -> String {
    truncate_chars(&text.split_whitespace().collect::<Vec<_>>().join(" "), 90)
}

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// The `type` of a line without parsing it, when Codex writes it at the
/// top level before `payload` (it always does); `None` when it can't be
/// told that way.
fn quick_type(line: &str) -> Option<&str> {
    const KEY: &str = "\"type\":\"";
    let at = line.find(KEY)?;
    if line.find("\"payload\":").is_some_and(|p| p < at) {
        return None;
    }
    line[at + KEY.len()..].split('"').next()
}

/// The payload type of an `event_msg` or `response_item` line, read
/// without parsing (`"payload":{"type":"…"`).
fn quick_payload_type(line: &str) -> Option<&str> {
    const KEY: &str = "\"payload\":{\"type\":\"";
    let at = line.find(KEY)? + KEY.len();
    line[at..].split('"').next()
}

fn quick_timestamp(line: &str) -> Option<i64> {
    const KEY: &str = "\"timestamp\":\"";
    let at = line.find(KEY)? + KEY.len();
    parse_ts_str(line[at..].split('"').next()?)
}

/// Lines a parse needs; every other one only counts for its timestamp.
fn interesting(line: &str) -> bool {
    match quick_type(line) {
        Some("session_meta" | "compacted") => true,
        Some("event_msg") => matches!(
            quick_payload_type(line),
            Some(
                "item_completed"
                    | "task_started"
                    | "task_complete"
                    | "turn_aborted"
                    | "error"
                    | "user_message"
                    | "agent_message"
                    | "agent_reasoning"
                    | "token_count"
            ) | None
        ),
        Some("response_item") => matches!(
            quick_payload_type(line),
            Some(
                "function_call"
                    | "function_call_output"
                    | "custom_tool_call"
                    | "custom_tool_call_output"
                    | "local_shell_call"
                    | "local_shell_call_output"
                    | "web_search_call"
            ) | None
        ),
        Some(_) => false,
        None => true,
    }
}

/// The shell command of a Codex command: `["/bin/zsh", "-lc", "ls"]` → `ls`.
pub fn command_text(command: &Value) -> String {
    match command {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let parts: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
            match parts.as_slice() {
                [_, flag, cmd] if flag.starts_with('-') && flag.ends_with('c') => cmd.to_string(),
                _ => parts.join(" "),
            }
        }
        _ => String::new(),
    }
}

/// `/bin/zsh -lc 'ls'` (a command line the app-server reports) → `ls`.
pub fn unwrap_shell(command: &str) -> String {
    for flag in [" -lc ", " -c "] {
        if let Some((sh, rest)) = command.split_once(flag)
            && !sh.contains(' ')
            && sh.rsplit('/').next().is_some_and(|n| n.ends_with("sh"))
        {
            let rest = rest.trim();
            if rest.len() >= 2 && rest.starts_with('\'') && rest.ends_with('\'') {
                return rest[1..rest.len() - 1].replace("'\\''", "'");
            }
            return rest.to_string();
        }
    }
    command.to_string()
}

/// The paths of a file change: `{path: change}` (rollout) or
/// `[{path, kind, diff}]` (app-server).
pub fn change_paths(changes: &Value) -> Vec<String> {
    match changes {
        Value::Object(m) => m.keys().cloned().collect(),
        Value::Array(a) => a
            .iter()
            .filter_map(|c| str_of(c, "path").map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// The name and input a Burrow tool step shows for a Codex item (rollout
/// or app-server spelling of its type), or `None` for items that aren't
/// tool calls. MCP tools get Claude Code's `mcp__server__tool` names.
pub fn tool_of_item(item: &Value) -> Option<(String, Value)> {
    let ty = str_of(item, "type")?;
    let get = |k: &str| item.get(k).cloned().unwrap_or(Value::Null);
    let out = match ty {
        "CommandExecution" | "commandExecution" => {
            let cmd = match item.get("command") {
                Some(Value::String(s)) => unwrap_shell(s),
                Some(c) => command_text(c),
                None => String::new(),
            };
            (
                "shell".to_string(),
                serde_json::json!({"command": cmd, "cwd": get("cwd")}),
            )
        }
        "FileChange" | "fileChange" => {
            let paths = change_paths(item.get("changes").unwrap_or(&Value::Null));
            (
                "apply_patch".to_string(),
                serde_json::json!({"path": paths.join(", "), "files": paths}),
            )
        }
        "McpToolCall" | "mcpToolCall" => (
            format!(
                "mcp__{}__{}",
                str_of(item, "server").unwrap_or("mcp"),
                str_of(item, "tool").unwrap_or("tool")
            ),
            get("arguments"),
        ),
        "DynamicToolCall" | "dynamicToolCall" => (
            str_of(item, "tool").unwrap_or("tool").to_string(),
            get("arguments"),
        ),
        "WebSearch" | "webSearch" => (
            "web_search".to_string(),
            serde_json::json!({"query": get("query")}),
        ),
        "ImageView" | "imageView" => (
            "view_image".to_string(),
            serde_json::json!({"path": str_of(item, "path").map(|p| p.trim_start_matches("file://"))}),
        ),
        "ImageGeneration" | "imageGeneration" => (
            "image_generation".to_string(),
            serde_json::json!({"prompt": get("prompt")}),
        ),
        "SubAgentActivity" | "subAgentActivity" | "CollabAgentToolCall" | "collabAgentToolCall" => {
            let what = str_of(item, "agent_path")
                .or_else(|| str_of(item, "agentPath"))
                .or_else(|| str_of(item, "prompt"))
                .unwrap_or("");
            ("agent".to_string(), serde_json::json!({"agent": what}))
        }
        "Extension" => (
            str_of(item, "kind").unwrap_or("extension").to_string(),
            serde_json::json!({}),
        ),
        "Sleep" | "sleep" => ("sleep".to_string(), serde_json::json!({})),
        _ => return None,
    };
    Some(out)
}

/// A tool item's output and whether it failed (rollout spelling).
fn item_result(item: &Value) -> (String, bool) {
    let status = str_of(item, "status").unwrap_or("completed");
    let failed = matches!(status, "failed" | "declined" | "rejected" | "error");
    let text = match str_of(item, "type").unwrap_or("") {
        "CommandExecution" => {
            let code = item.get("exit_code").and_then(Value::as_i64);
            let out = str_of(item, "aggregated_output").unwrap_or("").to_string();
            return (out, failed || code.is_some_and(|c| c != 0));
        }
        "FileChange" => {
            let out = str_of(item, "stdout").unwrap_or("");
            let err = str_of(item, "stderr").unwrap_or("");
            if err.trim().is_empty() { out } else { err }.to_string()
        }
        "McpToolCall" => {
            if let Some(e) = item.get("error").filter(|e| !e.is_null()) {
                return (
                    str_of(e, "message").map_or_else(|| e.to_string(), str::to_string),
                    true,
                );
            }
            let content = item.pointer("/result/content").and_then(Value::as_array);
            content
                .into_iter()
                .flatten()
                .filter_map(|c| str_of(c, "text"))
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => String::new(),
    };
    (text, failed)
}

/// Where a `FileChange` of one file changed it.
fn changed_line(item: &Value) -> Option<u32> {
    let changes = item.get("changes")?.as_object()?;
    let diff = changes.values().next().filter(|_| changes.len() == 1)?;
    first_changed_line(str_of(diff, "unified_diff")?)
}

/// The text of a `UserMessage` item's content (or a legacy message's),
/// and how many images it holds.
fn user_content(content: &Value) -> (String, Vec<String>) {
    let mut text = Vec::new();
    let mut images = Vec::new();
    for c in content.as_array().into_iter().flatten() {
        match str_of(c, "type").unwrap_or("") {
            "text" | "Text" | "input_text" => {
                if let Some(t) = str_of(c, "text") {
                    text.push(t.to_string());
                }
            }
            "image" | "Image" | "input_image" => {
                let url = str_of(c, "image_url")
                    .or_else(|| str_of(c, "url"))
                    .unwrap_or("");
                images.push(data_url_type(url).unwrap_or("image/png").to_string());
            }
            "local_image" | "localImage" | "LocalImage" => {
                let path = str_of(c, "path").unwrap_or("");
                images.push(
                    burrow_protocol::image_type_of(path)
                        .unwrap_or("image/png")
                        .to_string(),
                );
            }
            _ => {}
        }
    }
    (text.join("\n"), images)
}

/// `data:image/png;base64,…` → `image/png`.
fn data_url_type(url: &str) -> Option<&str> {
    url.strip_prefix("data:")?.split(';').next()
}

/// The images of a `UserMessage` item, as (media type, base64 data):
/// data URLs as they are, local files read. See
/// [`crate::AgentAdapter::record_images`].
pub fn item_images(content: &Value) -> Vec<(String, String)> {
    use base64::Engine as _;
    let mut out = Vec::new();
    for c in content.as_array().into_iter().flatten() {
        match str_of(c, "type").unwrap_or("") {
            "image" | "Image" | "input_image" => {
                let url = str_of(c, "image_url")
                    .or_else(|| str_of(c, "url"))
                    .unwrap_or("");
                if let Some((head, data)) =
                    url.strip_prefix("data:").and_then(|u| u.split_once(','))
                {
                    let t = head.split(';').next().unwrap_or("image/png");
                    out.push((t.to_string(), data.to_string()));
                }
            }
            "local_image" | "localImage" | "LocalImage" => {
                let path = str_of(c, "path").unwrap_or("");
                if let Ok(bytes) = std::fs::read(path) {
                    let t = burrow_protocol::image_type_of(path).unwrap_or("image/png");
                    out.push((
                        t.to_string(),
                        base64::engine::general_purpose::STANDARD.encode(bytes),
                    ));
                }
            }
            _ => {}
        }
    }
    out
}

/// A tool call's output in a legacy `*_output` line: a string, a
/// `{content}` object, or content items.
fn legacy_output(p: &Value) -> String {
    match p.get("output") {
        Some(Value::String(s)) => {
            // `function_call_output` of shell tools: JSON with `output`.
            serde_json::from_str::<Value>(s)
                .ok()
                .and_then(|v| v.get("output").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| s.clone())
        }
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|c| str_of(c, "text"))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(o)) => o
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

/// Parse state of one rollout file, fed lines as they are appended.
#[derive(Debug, Clone, Default)]
pub struct RolloutLines {
    chain: Vec<ChainRecord>,
    /// Record uuid → index in `chain`: an item written twice replaces its
    /// record.
    index: HashMap<String, usize>,
    meta: Option<SessionMeta>,
    updated_at: i64,
    lines: usize,
    /// The turn being read and how many records it has (legacy ids).
    turn: Option<String>,
    turn_records: u32,
    /// The current turn already has its prompt: another one is mid-turn.
    turn_prompted: bool,
    /// Record uuid → its turn (for forks and edits).
    turns: HashMap<String, String>,
    /// Legacy tool calls by call id, for their outputs.
    legacy_calls: HashSet<String>,
    /// The last `token_count`'s context use.
    context: Option<burrow_protocol::ContextUsage>,
    /// The last plan an `update_plan` call set (see [`crate::plan`]).
    plan: Option<Vec<burrow_protocol::PlanStep>>,
}

impl RolloutLines {
    pub fn feed(&mut self, chunk: &str) {
        for line in chunk.lines() {
            let line_no = self.lines;
            self.lines += 1;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if !interesting(line) {
                if let Some(ts) = quick_timestamp(line) {
                    self.updated_at = self.updated_at.max(ts);
                }
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue; // torn last line of a session being written
            };
            self.line(&v, line_no);
        }
    }

    pub fn meta(&self) -> Option<&SessionMeta> {
        self.meta.as_ref()
    }

    fn paginated(&self) -> bool {
        self.meta.as_ref().is_some_and(|m| m.paginated)
    }

    /// The turn of record `uuid`.
    pub fn turn_of(&self, uuid: &str) -> Option<&str> {
        self.turns.get(uuid).map(String::as_str)
    }

    fn push(&mut self, mut r: ChainRecord) {
        if let Some(t) = &self.turn {
            self.turns.insert(r.uuid.clone(), t.clone());
        }
        if let Some(&i) = self.index.get(&r.uuid) {
            r.parent = self.chain[i].parent.clone();
            self.chain[i] = r;
            return;
        }
        r.parent = self.chain.last().map(|p| p.uuid.clone());
        self.index.insert(r.uuid.clone(), self.chain.len());
        self.chain.push(r);
        self.turn_records += 1;
    }

    /// An id for a record of a legacy line: `<turn>:<n>`, which a fork (a
    /// copy of the lines) keeps; `l<line>` outside a turn.
    fn legacy_id(&self, line: usize) -> String {
        match &self.turn {
            Some(t) => format!("{t}{PART_SEP}{}", self.turn_records),
            None => format!("l{line}"),
        }
    }

    fn start_turn(&mut self, turn_id: Option<&str>) {
        let Some(t) = turn_id else { return };
        if self.turn.as_deref() != Some(t) {
            self.turn = Some(t.to_string());
            self.turn_records = 0;
            self.turn_prompted = false;
        }
    }

    fn line(&mut self, v: &Value, line: usize) {
        let timestamp = str_of(v, "timestamp").and_then(parse_ts_str);
        if let Some(ts) = timestamp {
            self.updated_at = self.updated_at.max(ts);
        }
        let null = Value::Null;
        let p = v.get("payload").unwrap_or(&null);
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
        let ptype = str_of(p, "type").unwrap_or("");
        match (str_of(v, "type").unwrap_or(""), ptype) {
            ("session_meta", _) => {
                // A legacy fork copies its parent's lines, `session_meta`
                // too: the first one is this session's.
                if self.meta.is_none() {
                    self.meta = Some(SessionMeta::parse(v));
                }
            }
            ("event_msg", "task_started") => {
                self.start_turn(str_of(p, "turn_id"));
            }
            ("event_msg", "task_complete") => {}
            ("event_msg", "token_count") => {
                if let Some(c) = p.get("info").and_then(token_count_context) {
                    self.context = Some(c);
                }
            }
            ("event_msg", "turn_aborted") => {
                self.start_turn(str_of(p, "turn_id"));
                let reason = str_of(p, "reason").unwrap_or("interrupted");
                let id = match &self.turn {
                    Some(t) => format!("{t}{PART_SEP}aborted"),
                    None => format!("l{line}"),
                };
                let text = if reason == "interrupted" {
                    "Interrupted".to_string()
                } else {
                    format!("Turn ended: {reason}")
                };
                self.push(rec(id, "system", RecKind::Interrupted, text));
            }
            ("event_msg", "error") => {
                let text = str_of(p, "message").unwrap_or("Error").to_string();
                let id = format!("{}{PART_SEP}error", self.legacy_id(line));
                self.push(rec(id, "system", RecKind::ApiError, text));
            }
            ("compacted", _) => {
                let id = format!("l{line}");
                self.push(rec(
                    id,
                    "system",
                    RecKind::CompactBoundary,
                    "Conversation compacted".into(),
                ));
            }
            ("event_msg", "item_completed") => {
                self.start_turn(str_of(p, "turn_id"));
                if let Some(item) = p.get("item") {
                    self.item(item, &rec);
                }
            }
            ("event_msg", "user_message") if !self.paginated() => {
                let text = str_of(p, "message").unwrap_or("").trim().to_string();
                let images = p
                    .get("images")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len)
                    + p.get("local_images")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                if text.is_empty() && images == 0 {
                    return;
                }
                let text = if text.is_empty() {
                    if images == 1 {
                        "[image]".into()
                    } else {
                        format!("[{images} images]")
                    }
                } else {
                    text
                };
                let kind = if self.turn_prompted {
                    RecKind::MidTurnPrompt
                } else {
                    RecKind::UserPrompt
                };
                self.turn_prompted = true;
                let id = self.legacy_id(line);
                self.push(rec(id, "user", kind, text));
            }
            ("event_msg", "agent_message") if !self.paginated() => {
                let text = str_of(p, "message").unwrap_or("");
                if text.trim().is_empty() {
                    return;
                }
                let id = self.legacy_id(line);
                let text = super::directives::render(text);
                let mut r = rec(id.clone(), "assistant", RecKind::AssistantText, text);
                r.api_id = Some(id);
                r.block_index = Some(ITEM_BLOCK);
                self.push(r);
            }
            ("event_msg", "agent_reasoning") if !self.paginated() => {
                let text = str_of(p, "text").unwrap_or("");
                if text.trim().is_empty() {
                    return;
                }
                let id = self.legacy_id(line);
                self.push(rec(id, "assistant", RecKind::Thinking, text.into()));
            }
            ("response_item", t) if !self.paginated() => self.legacy_item(t, p, line, &rec),
            _ => {}
        }
    }

    /// A paginated session's `item_completed`.
    fn item(&mut self, item: &Value, rec: &dyn Fn(String, &str, RecKind, String) -> ChainRecord) {
        let Some(id) = str_of(item, "id").map(str::to_string) else {
            return;
        };
        match str_of(item, "type").unwrap_or("") {
            "UserMessage" => {
                let (text, images) = user_content(item.get("content").unwrap_or(&Value::Null));
                let text = text.trim().to_string();
                if text.is_empty() && images.is_empty() {
                    return;
                }
                let text = if text.is_empty() {
                    if images.len() == 1 {
                        "[image]".into()
                    } else {
                        format!("[{} images]", images.len())
                    }
                } else {
                    text
                };
                let kind = if self.turn_prompted {
                    RecKind::MidTurnPrompt
                } else {
                    RecKind::UserPrompt
                };
                self.turn_prompted = true;
                let mut r = rec(id, "user", kind, text);
                r.images = images;
                self.push(r);
            }
            "AgentMessage" => {
                let (text, _) = user_content(item.get("content").unwrap_or(&Value::Null));
                if text.trim().is_empty() {
                    return;
                }
                let text = super::directives::render(&text);
                let mut r = rec(id.clone(), "assistant", RecKind::AssistantText, text);
                r.api_id = Some(id);
                r.block_index = Some(ITEM_BLOCK);
                r.questions = reply_questions(item);
                self.push(r);
            }
            "Plan" => {
                let text = str_of(item, "text").unwrap_or("").to_string();
                if text.trim().is_empty() {
                    return;
                }
                self.push(rec(id, "assistant", RecKind::AssistantText, text));
            }
            "Reasoning" => {
                let parts: Vec<&str> = ["summary_text", "raw_content"]
                    .iter()
                    .find_map(|k| {
                        let a = item.get(*k)?.as_array()?;
                        let v: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
                        (!v.is_empty()).then_some(v)
                    })
                    .unwrap_or_default();
                let text = parts.join("\n\n");
                if text.trim().is_empty() {
                    return;
                }
                let mut r = rec(id.clone(), "assistant", RecKind::Thinking, text);
                r.api_id = Some(id);
                r.block_index = Some(ITEM_BLOCK);
                self.push(r);
            }
            "ContextCompaction" => {
                self.push(rec(
                    id,
                    "system",
                    RecKind::CompactBoundary,
                    "Conversation compacted".into(),
                ));
            }
            "HookPrompt" | "EnteredReviewMode" | "ExitedReviewMode" => {}
            _ => {
                let Some((name, input)) = tool_of_item(item) else {
                    return;
                };
                let (output, is_error) = item_result(item);
                let summary = summarize_tool_input(&name, &input);
                let detail = full_tool_detail(&name, &input);
                let touch = Touch::of(&name, &input);
                let mut r = rec(
                    id.clone(),
                    "assistant",
                    RecKind::ToolUse {
                        tool_use_id: id.clone(),
                        name,
                    },
                    summary,
                );
                r.detail = detail;
                r.touch = touch;
                self.push(r);
                let mut r = rec(
                    format!("{id}{PART_SEP}out"),
                    "user",
                    RecKind::ToolResult {
                        tool_use_id: id,
                        is_error,
                    },
                    truncate_chars(&output, RESULT_CHARS),
                );
                r.changed_line = changed_line(item);
                self.push(r);
            }
        }
    }

    /// A legacy session's tool calls and their outputs.
    fn legacy_item(
        &mut self,
        t: &str,
        p: &Value,
        line: usize,
        rec: &dyn Fn(String, &str, RecKind, String) -> ChainRecord,
    ) {
        let call_id = str_of(p, "call_id")
            .or_else(|| str_of(p, "id"))
            .map(str::to_string);
        match t {
            "function_call" | "custom_tool_call" | "local_shell_call" | "web_search_call" => {
                let (name, input) = match t {
                    "function_call" => (
                        str_of(p, "name").unwrap_or("tool").to_string(),
                        str_of(p, "arguments")
                            .and_then(|a| serde_json::from_str(a).ok())
                            .unwrap_or(Value::Null),
                    ),
                    "custom_tool_call" => (
                        str_of(p, "name").unwrap_or("tool").to_string(),
                        serde_json::json!({"input": str_of(p, "input").unwrap_or("")}),
                    ),
                    "local_shell_call" => (
                        "shell".to_string(),
                        serde_json::json!({
                            "command": command_text(p.pointer("/action/command").unwrap_or(&Value::Null))
                        }),
                    ),
                    _ => (
                        "web_search".to_string(),
                        serde_json::json!({"query": p.pointer("/action/query").cloned().unwrap_or(Value::Null)}),
                    ),
                };
                // The plan: an `update_plan` call, or one inside code mode's
                // `exec` (the rollout keeps no event for it).
                match (t, name.as_str()) {
                    ("function_call", "update_plan") => {
                        self.plan = Some(crate::plan::codex(&input))
                    }
                    ("custom_tool_call", _) => {
                        if let Some(p) = input
                            .get("input")
                            .and_then(Value::as_str)
                            .and_then(crate::plan::codex_exec)
                        {
                            self.plan = Some(p);
                        }
                    }
                    _ => {}
                }
                // Codex's shell tools take the command as an argv.
                let input = match input.get("command") {
                    Some(c @ Value::Array(_)) => {
                        let mut i = input.clone();
                        i["command"] = Value::String(command_text(c));
                        i
                    }
                    _ => input,
                };
                let tool_use_id = call_id.unwrap_or_else(|| self.legacy_id(line));
                let summary = summarize_tool_input(&name, &input);
                let detail = full_tool_detail(&name, &input);
                let touch = Touch::of(&name, &input);
                let id = self.legacy_id(line);
                if t != "web_search_call" {
                    self.legacy_calls.insert(tool_use_id.clone());
                }
                let mut r = rec(
                    id,
                    "assistant",
                    RecKind::ToolUse { tool_use_id, name },
                    summary,
                );
                r.detail = detail;
                r.touch = touch;
                self.push(r);
            }
            "function_call_output" | "custom_tool_call_output" | "local_shell_call_output" => {
                let Some(call_id) = call_id.filter(|c| self.legacy_calls.remove(c)) else {
                    return;
                };
                let id = self.legacy_id(line);
                let output = legacy_output(p);
                self.push(rec(
                    id,
                    "user",
                    RecKind::ToolResult {
                        tool_use_id: call_id,
                        is_error: false,
                    },
                    truncate_chars(&output, RESULT_CHARS),
                ));
            }
            _ => {}
        }
    }

    pub fn finish(&self) -> ParsedSession {
        let meta = self.meta.clone().unwrap_or_default();
        ParsedSession {
            session_id: meta.id,
            cwd: meta.cwd,
            title: self
                .chain
                .iter()
                .find(|r| r.kind == RecKind::UserPrompt)
                .map(|r| prompt_title(&r.text)),
            updated_at: self.updated_at,
            chain: self.chain.clone(),
            context: self.context,
            plan: self.plan.clone(),
        }
    }
}

/// A `token_count` event's `info`: the last call's tokens (cached input
/// included, as Codex counts input) and the model's window.
fn token_count_context(info: &Value) -> Option<burrow_protocol::ContextUsage> {
    let used = info
        .pointer("/last_token_usage/total_tokens")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)?;
    Some(burrow_protocol::ContextUsage {
        used,
        window: info
            .get("model_context_window")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0),
    })
}

impl LineFeed for RolloutLines {
    fn feed(&mut self, chunk: &str) {
        RolloutLines::feed(self, chunk)
    }
    fn finish(&self) -> ParsedSession {
        RolloutLines::finish(self)
    }
}

/// The questions an `AgentMessage` asks without waiting (`delivery:
/// "async"`, from `request_user_input_async`): `questions: [{title,
/// options}]`; its text lists them too.
fn reply_questions(item: &Value) -> Vec<burrow_protocol::ReplyQuestion> {
    item.get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|q| {
            let title = str_of(q, "title")?.trim();
            (!title.is_empty()).then(|| burrow_protocol::ReplyQuestion {
                title: title.to_string(),
                options: q
                    .get("options")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
            })
        })
        .collect()
}

/// Parses a whole rollout text.
pub fn parse_str(raw: &str) -> (ParsedSession, RolloutLines) {
    let mut st = RolloutLines::default();
    st.feed(raw);
    (st.finish(), st)
}

/// Joins a session's own records onto those of the rollout it continues
/// (its [`HistoryBase`]): the base's records first, then its own.
pub fn join(base: &ParsedSession, own: ParsedSession) -> ParsedSession {
    let offset = base.chain.last().map_or(0, |r| r.line + 1);
    let mut chain = base.chain.clone();
    let mut prev = chain.last().map(|r| r.uuid.clone());
    for mut r in own.chain {
        r.line += offset;
        if r.parent.is_none() {
            r.parent = prev.clone();
        }
        prev = Some(r.uuid.clone());
        chain.push(r);
    }
    ParsedSession {
        session_id: own.session_id.or_else(|| base.session_id.clone()),
        cwd: own.cwd.or_else(|| base.cwd.clone()),
        title: base.title.clone().or(own.title),
        updated_at: base.updated_at.max(own.updated_at),
        chain,
        context: own.context.or(base.context),
        plan: own.plan.or_else(|| base.plan.clone()),
    }
}

/// A rollout file name, `rollout-<time>-<thread id>[_<generation id>].jsonl`
/// (or `.jsonl.zst`), split into (time, thread id, generation id).
pub fn parse_file_name(name: &str) -> Option<(&str, &str, Option<&str>)> {
    let rest = name.strip_prefix("rollout-")?;
    let rest = rest
        .strip_suffix(".jsonl")
        .or_else(|| rest.strip_suffix(".jsonl.zst"))?;
    // `2026-12-02T21-10-23-<id>`: the time is 19 characters.
    if rest.len() < 21 || rest.as_bytes()[19] != b'-' {
        return None;
    }
    let (time, ids) = (&rest[..19], &rest[20..]);
    let (thread, generation) = match ids.split_once('_') {
        Some((t, g)) => (t, Some(g)),
        None => (ids, None),
    };
    let ok = |id: &str| {
        (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    (ok(thread) && generation.is_none_or(ok)).then_some((time, thread, generation))
}

/// Thread names from `session_index.jsonl` (`{id, thread_name}` per line;
/// the last one of an id wins, an empty name clears it).
pub fn parse_session_index(raw: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(id) = str_of(&v, "id") else { continue };
        match str_of(&v, "thread_name").map(str::trim) {
            Some(n) if !n.is_empty() => {
                out.insert(id.to_string(), n.to_string());
            }
            _ => {
                out.remove(id);
            }
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use burrow_protocol::{MessageKind, Role};
    use serde_json::json;

    /// A line in Codex's own key order (`timestamp`, `ordinal`, `type`,
    /// `payload`, the payload's `type` first), as the quick reads expect.
    fn line(ordinal: usize, ty: &str, payload: Value) -> String {
        let mut p = payload.as_object().cloned().unwrap_or_default();
        let head = match p.remove("type") {
            Some(t) => format!("\"type\":{t}"),
            None => String::new(),
        };
        let rest = Value::Object(p).to_string();
        let body = match (head.is_empty(), rest.as_str()) {
            (true, _) => rest.clone(),
            (false, "{}") => format!("{{{head}}}"),
            (false, r) => format!("{{{head},{}", &r[1..]),
        };
        format!(
            "{{\"timestamp\":\"2026-12-02T20:10:{:02}.000Z\",\"ordinal\":{ordinal},\"type\":\"{ty}\",\"payload\":{body}}}",
            ordinal % 60
        )
    }

    fn item(ordinal: usize, turn: &str, item: Value) -> String {
        line(
            ordinal,
            "event_msg",
            json!({"type": "item_completed", "thread_id": "T", "turn_id": turn, "item": item}),
        )
    }

    pub(crate) const THREAD: &str = "01a23861-31eb-7c83-9073-8d597aa11cd3";

    /// Two turns of a paginated session, as Codex 0.172 writes them.
    pub(crate) fn sample() -> String {
        [
            line(
                0,
                "session_meta",
                json!({"id": THREAD, "cwd": "/w/p", "history_mode": "paginated", "source": "vscode", "originator": "burrow"}),
            ),
            line(
                1,
                "event_msg",
                json!({"type": "task_started", "turn_id": "turn-1"}),
            ),
            line(
                2,
                "response_item",
                json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "instructions"}]}),
            ),
            item(
                3,
                "turn-1",
                json!({"type": "UserMessage", "id": "u1", "content": [{"type": "text", "text": "Create hello.txt"}]}),
            ),
            item(
                4,
                "turn-1",
                json!({"type": "Reasoning", "id": "rs_1", "summary_text": ["**Planning**"], "raw_content": []}),
            ),
            item(
                5,
                "turn-1",
                json!({"type": "FileChange", "id": "exec-1", "changes": {"/w/p/hello.txt": {"type": "add", "content": "hi\n"}}, "status": "completed", "stdout": "Success.", "stderr": ""}),
            ),
            item(
                6,
                "turn-1",
                json!({"type": "CommandExecution", "id": "exec-2", "command": ["/usr/bin/zsh", "-lc", "cat hello.txt"], "cwd": "file:///w/p", "status": "completed", "aggregated_output": "hi\n", "exit_code": 0}),
            ),
            item(
                7,
                "turn-1",
                json!({"type": "AgentMessage", "id": "msg_1", "content": [{"type": "Text", "text": "Created it."}], "phase": "final_answer"}),
            ),
            line(
                8,
                "event_msg",
                json!({"type": "task_complete", "turn_id": "turn-1"}),
            ),
            line(
                9,
                "event_msg",
                json!({"type": "task_started", "turn_id": "turn-2"}),
            ),
            item(
                10,
                "turn-2",
                json!({"type": "UserMessage", "id": "u2", "content": [{"type": "text", "text": "And now?"}]}),
            ),
            item(
                11,
                "turn-2",
                json!({"type": "McpToolCall", "id": "exec-3", "server": "burrow", "tool": "burrow_tree", "arguments": {"q": "x"}, "status": "failed", "error": {"message": "nope"}}),
            ),
            item(
                12,
                "turn-2",
                json!({"type": "AgentMessage", "id": "msg_2", "content": [{"type": "Text", "text": "Done."}], "phase": "final_answer"}),
            ),
            line(
                13,
                "event_msg",
                json!({"type": "task_complete", "turn_id": "turn-2"}),
            ),
        ]
        .join("\n")
            + "\n"
    }

    fn uuids(p: &ParsedSession) -> Vec<&str> {
        p.chain.iter().map(|r| r.uuid.as_str()).collect()
    }

    #[test]
    fn paginated_items() {
        let (p, st) = parse_str(&sample());
        assert_eq!(p.session_id.as_deref(), Some(THREAD));
        assert_eq!(p.cwd.as_deref(), Some("/w/p"));
        assert_eq!(p.title.as_deref(), Some("Create hello.txt"));
        assert_eq!(
            uuids(&p),
            [
                "u1",
                "rs_1",
                "exec-1",
                "exec-1:out",
                "exec-2",
                "exec-2:out",
                "msg_1",
                "u2",
                "exec-3",
                "exec-3:out",
                "msg_2"
            ]
        );
        assert_eq!(st.turn_of("msg_1"), Some("turn-1"));
        assert_eq!(st.turn_of("u2"), Some("turn-2"));
        let msgs = p.messages_after(None).unwrap();
        assert_eq!(msgs[0].role, Role::User);
        assert_eq!(msgs[1].kind, MessageKind::Thinking);
        assert_eq!(msgs[2].markdown, "apply_patch: /w/p/hello.txt");
        assert_eq!(msgs[4].markdown, "shell: cat hello.txt");
        assert_eq!(msgs[5].markdown, "hi\n");
        assert_eq!(msgs[6].markdown, "Created it.");
        assert_eq!(msgs[6].api_id.as_deref(), Some("msg_1"));
        assert_eq!(msgs[6].block_index, Some(ITEM_BLOCK));
        assert_eq!(
            msgs[8].kind,
            MessageKind::ToolUse {
                tool_use_id: "exec-3".into(),
                name: "mcp__burrow__burrow_tree".into(),
                detail: None,
                files: Vec::new(),
                line: None,
            }
        );
        assert_eq!(
            msgs[9].kind,
            MessageKind::ToolResult {
                tool_use_id: "exec-3".into(),
                is_error: true,
                line: None,
            }
        );
        // The end of the first turn is its reply.
        use crate::ForkPoint;
        assert_eq!(
            p.fork_point("msg_1", false),
            Ok(ForkPoint::At("msg_1".into()))
        );
        assert_eq!(p.fork_point("u1", false), Ok(ForkPoint::At("msg_1".into())));
        assert_eq!(p.prompt_count(), 2);
    }

    #[test]
    fn async_questions_stay_on_their_reply() {
        // As 0.179 writes a `request_user_input_async` call (trimmed from a
        // real rollout): the model's call, then the message that shows it.
        let raw = [
            line(0, "session_meta", json!({"id": THREAD, "cwd": "/w", "history_mode": "paginated"})),
            line(1, "event_msg", json!({"type": "task_started", "turn_id": "turn-1"})),
            item(2, "turn-1", json!({"type": "UserMessage", "id": "u1", "content": [{"type": "text", "text": "Design a fume box"}]})),
            line(3, "response_item", json!({"type": "function_call", "status": "completed", "name": "request_user_input_async",
                "arguments": "{\"questions\":[{\"title\":\"Which design first?\",\"options\":[\"Front pad\",\"Both sides\"]}]}",
                "call_id": "call_dd55"})),
            item(4, "turn-1", json!({"type": "AgentMessage", "id": "call_dd55",
                "content": [{"type": "Text", "text": "Which design first?\n- Front pad\n- Both sides\n\nWhat is your bed size?"}],
                "phase": "final_answer", "delivery": "async",
                "questions": [{"title": "Which design first?", "options": ["Front pad", "Both sides"]},
                              {"title": "What is your bed size?", "options": null}]})),
            line(5, "response_item", json!({"type": "function_call_output", "call_id": "call_dd55", "output": "{\"accepted\":true}"})),
            line(6, "event_msg", json!({"type": "task_complete", "turn_id": "turn-1"})),
        ]
        .join("\n");
        let (p, _) = parse_str(&raw);
        let msgs = p.messages_after(None).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(
            msgs[1].questions,
            [
                burrow_protocol::ReplyQuestion {
                    title: "Which design first?".into(),
                    options: vec!["Front pad".into(), "Both sides".into()],
                },
                burrow_protocol::ReplyQuestion {
                    title: "What is your bed size?".into(),
                    options: Vec::new(),
                },
            ]
        );
        assert!(msgs[0].questions.is_empty());
    }

    #[test]
    fn incremental_feed_matches_full_parse() {
        let raw = sample();
        let mut st = RolloutLines::default();
        for l in raw.split_inclusive('\n') {
            st.feed(l);
        }
        assert_eq!(uuids(&st.finish()), uuids(&parse_str(&raw).0));
    }

    #[test]
    fn interrupts_and_mid_turn_prompts() {
        let raw = [
            line(0, "session_meta", json!({"id": THREAD, "cwd": "/w", "history_mode": "paginated"})),
            line(1, "event_msg", json!({"type": "task_started", "turn_id": "t1"})),
            item(2, "t1", json!({"type": "UserMessage", "id": "u1", "content": [{"type": "text", "text": "Count"}]})),
            item(3, "t1", json!({"type": "UserMessage", "id": "u2", "content": [{"type": "text", "text": "faster"}]})),
            line(4, "event_msg", json!({"type": "turn_aborted", "turn_id": "t1", "reason": "interrupted"})),
        ]
        .join("\n");
        let (p, _) = parse_str(&raw);
        assert_eq!(uuids(&p), ["u1", "u2", "t1:aborted"]);
        assert_eq!(p.chain[1].kind, RecKind::MidTurnPrompt);
        assert_eq!(p.chain[2].kind, RecKind::Interrupted);
    }

    /// The plan: the last `update_plan` call, direct or in code mode's
    /// `exec` (as Codex 0.179 writes it).
    #[test]
    fn the_last_update_plan_is_the_plan() {
        let raw = [
            line(
                0,
                "session_meta",
                json!({"id": THREAD, "cwd": "/w", "history_mode": "legacy"}),
            ),
            line(
                1,
                "event_msg",
                json!({"type": "task_started", "turn_id": "t1"}),
            ),
            line(
                2,
                "response_item",
                json!({"type": "function_call", "name": "update_plan", "arguments": "{\"plan\":[{\"step\":\"Read\",\"status\":\"in_progress\"},{\"step\":\"Fix\",\"status\":\"pending\"}]}", "call_id": "c1"}),
            ),
        ];
        let (p, _) = parse_str(&raw.join("\n"));
        let plan = p.plan.unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].status, burrow_protocol::PlanStatus::InProgress);
        let more = line(
            3,
            "response_item",
            json!({"type": "custom_tool_call", "status": "completed", "call_id": "c2", "name": "exec", "input": "const r = await tools.update_plan({plan:[\n  {step:\"Read\",status:\"completed\"},\n  {step:\"Fix\",status:\"completed\"}\n]});\ntext(r);\n"}),
        );
        let (p, _) = parse_str(&[raw.join("\n"), more].join("\n"));
        let plan = p.plan.unwrap();
        assert!(
            plan.iter()
                .all(|s| s.status == burrow_protocol::PlanStatus::Completed)
        );
        assert_eq!(parse_str(&raw[..2].join("\n")).0.plan, None);
    }

    /// A session from before items: events and response items, ids made
    /// from the turn.
    #[test]
    fn legacy_events() {
        let raw = [
            line(0, "session_meta", json!({"id": THREAD, "cwd": "/w", "history_mode": "legacy"})),
            line(1, "event_msg", json!({"type": "task_started", "turn_id": "t1"})),
            line(2, "response_item", json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hello"}]})),
            line(3, "event_msg", json!({"type": "user_message", "message": "Hello", "images": [], "local_images": []})),
            line(4, "event_msg", json!({"type": "agent_reasoning", "text": "**Hmm**"})),
            line(5, "response_item", json!({"type": "function_call", "name": "shell", "arguments": "{\"command\":[\"bash\",\"-lc\",\"ls\"]}", "call_id": "c1"})),
            line(6, "response_item", json!({"type": "function_call_output", "call_id": "c1", "output": "{\"output\":\"a\\nb\",\"metadata\":{}}"})),
            line(7, "response_item", json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Hi!"}]})),
            line(8, "event_msg", json!({"type": "agent_message", "message": "Hi!"})),
            line(9, "event_msg", json!({"type": "task_complete", "turn_id": "t1"})),
        ]
        .join("\n");
        let (p, st) = parse_str(&raw);
        assert_eq!(uuids(&p), ["t1:0", "t1:1", "t1:2", "t1:3", "t1:4"]);
        let texts: Vec<&str> = p.chain.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["Hello", "**Hmm**", "shell: ls", "a\nb", "Hi!"]);
        assert_eq!(st.turn_of("t1:4"), Some("t1"));
        // A fork copies the lines after its own session_meta: same ids.
        let fork = format!(
            "{}\n{raw}",
            line(
                0,
                "session_meta",
                json!({"id": "fork", "cwd": "/w", "history_mode": "legacy", "forked_from_id": THREAD})
            )
        );
        let (f, _) = parse_str(&fork);
        assert_eq!(f.session_id.as_deref(), Some("fork"));
        assert_eq!(uuids(&f), uuids(&p));
    }

    #[test]
    fn history_base_join() {
        let (base, _) = parse_str(&sample());
        let fork = [
            line(
                14,
                "session_meta",
                json!({"id": "fork", "cwd": "/w/p", "history_mode": "paginated", "forked_from_id": THREAD,
                       "history_base": {"thread_id": THREAD, "end_ordinal_exclusive": 14, "end_byte_offset": 1234}}),
            ),
            line(15, "event_msg", json!({"type": "task_started", "turn_id": "turn-3"})),
            item(16, "turn-3", json!({"type": "UserMessage", "id": "u3", "content": [{"type": "text", "text": "Branch"}]})),
        ]
        .join("\n");
        let (own, st) = parse_str(&fork);
        assert_eq!(
            st.meta().unwrap().history_base,
            Some(HistoryBase {
                rollout_id: THREAD.into(),
                end_byte_offset: 1234
            })
        );
        let joined = join(&base, own);
        assert_eq!(joined.session_id.as_deref(), Some("fork"));
        assert_eq!(joined.title.as_deref(), Some("Create hello.txt"));
        assert_eq!(joined.chain.len(), base.chain.len() + 1);
        assert_eq!(
            joined.chain.last().unwrap().parent.as_deref(),
            Some("msg_2")
        );
        assert_eq!(joined.messages_after(Some("msg_2")).unwrap().len(), 1);
    }

    #[test]
    fn file_names_and_index() {
        assert_eq!(
            parse_file_name(
                "rollout-2026-12-02T21-10-23-01a23861-31eb-7c83-9073-8d597aa11cd3.jsonl"
            ),
            Some(("2026-12-02T21-10-23", THREAD, None))
        );
        assert_eq!(
            parse_file_name(
                "rollout-2026-12-02T21-12-54-01a23861-31eb-7c83-9073-8d597aa11cd3_01a23863-7dca-78c3-9ea0-3c2aecb04e37.jsonl.zst"
            ),
            Some((
                "2026-12-02T21-12-54",
                THREAD,
                Some("01a23863-7dca-78c3-9ea0-3c2aecb04e37")
            ))
        );
        assert_eq!(parse_file_name("rollout-x.jsonl"), None);
        assert_eq!(parse_file_name("notes.txt"), None);
        let idx = parse_session_index(
            "{\"id\":\"a\",\"thread_name\":\"First\"}\n{\"id\":\"b\",\"thread_name\":\"B\"}\n{\"id\":\"a\",\"thread_name\":\"Renamed\"}\n",
        );
        assert_eq!(idx.get("a").map(String::as_str), Some("Renamed"));
        assert_eq!(idx.len(), 2);
        assert_eq!(command_text(&json!(["/bin/zsh", "-lc", "ls -a"])), "ls -a");
        assert_eq!(
            unwrap_shell("/usr/bin/zsh -lc 'cat hello.txt'"),
            "cat hello.txt"
        );
        assert_eq!(unwrap_shell("/bin/bash -lc 'echo '\\''x'\\'''"), "echo 'x'");
        assert_eq!(unwrap_shell("ls -la"), "ls -la");
    }

    #[test]
    fn the_last_token_count_is_the_context() {
        // Codex 0.179: `info` is null before the first call.
        let raw = [
            line(
                0,
                "session_meta",
                json!({"id": THREAD, "cwd": "/w/p", "source": "vscode"}),
            ),
            line(
                1,
                "event_msg",
                json!({"type": "token_count", "info": null, "rate_limits": {}}),
            ),
            line(
                2,
                "event_msg",
                json!({"type": "token_count", "info": {"total_token_usage": {"input_tokens": 31414, "cached_input_tokens": 6400, "output_tokens": 14, "total_tokens": 31428}, "last_token_usage": {"input_tokens": 15707, "cached_input_tokens": 6400, "cache_write_input_tokens": 0, "output_tokens": 7, "reasoning_output_tokens": 0, "total_tokens": 15714}, "last_usage_includes_reasoning": true, "model_context_window": 258400}}),
            ),
            line(
                3,
                "event_msg",
                json!({"type": "token_count", "info": null}),
            ),
        ]
        .join("\n");
        let (p, _) = parse_str(&raw);
        assert_eq!(
            p.context,
            Some(burrow_protocol::ContextUsage {
                used: 15714,
                window: Some(258400)
            })
        );
        assert_eq!(parse_str(&sample()).0.context, None);
    }
}
