//! OpenCode's sessions, read from its database
//! (`~/.local/share/opencode/opencode.db`, SQLite in WAL mode) and parsed
//! into the same [`ParsedSession`] as Claude Code's transcripts.
//!
//! OpenCode 2.x keeps them in `session_v2` (one row per session: folder,
//! title, parent for subagents, fork origin), `session_message` (one row per
//! message, in `seq` order, typed `user`, `assistant`, `synthetic`,
//! `system`, `compaction`, `idle`, `model-switched`, `agent-switched`) and
//! `session_part`. An assistant message's parts (reasoning, text, tool
//! calls with their results) are inline in its `content`, or, as newer
//! versions write them, rows of `session_part` with the message's `content`
//! left empty: both are read.
//!
//! An assistant message's `tokens` (`input`, `output`, `reasoning`,
//! `cache.read`, `cache.write`; OpenCode 2.6.7) say how full the context
//! was after it: their sum, as its `usage_update` counts it live.
//!
//! Records are keyed by message: a prompt is `<message id>`, an assistant
//! part `<message id>:<n>`, a tool call's result `<message id>:<n>:out`.
//! The database is only ever opened read-only.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::Value;

use super::tools::normalize;
use crate::claude::transcript::{ChainRecord, ParsedSession, RecKind};
use crate::tool_summary::{full_tool_detail, summarize_tool_input, truncate_chars};
use crate::touch::Touch;

/// Between a record's message and its part.
pub const PART_SEP: char = ':';
/// How much of a tool's output a result record keeps.
const RESULT_CHARS: usize = 600;

/// A row of `session_v2`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionRow {
    pub id: String,
    pub directory: String,
    pub title: Option<String>,
    /// The session this one is a subagent of.
    pub parent_id: Option<String>,
    pub time_updated: i64,
    pub archived: bool,
    /// Prompts in it (user messages).
    pub prompts: u32,
}

/// Opens the database read-only; a writer holding it briefly is waited for.
pub fn open(db: &Path) -> anyhow::Result<Connection> {
    let c = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(Duration::from_secs(2))?;
    Ok(c)
}

fn row_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: r.get(0)?,
        directory: r.get(1)?,
        title: r
            .get::<_, Option<String>>(2)?
            .filter(|t| !t.trim().is_empty()),
        parent_id: r.get(3)?,
        time_updated: r.get(4)?,
        archived: r.get::<_, Option<i64>>(5)?.is_some(),
        prompts: r.get::<_, i64>(6)? as u32,
    })
}

const SESSION_COLUMNS: &str = "s.id, s.directory, s.title, s.parent_id, s.time_updated, s.time_archived, \
     (SELECT count(*) FROM session_message m WHERE m.session_id = s.id AND m.type = 'user')";

/// Every top-level session (not a subagent's, not archived), newest first.
pub fn list(c: &Connection) -> anyhow::Result<Vec<SessionRow>> {
    let sql = format!(
        "SELECT {SESSION_COLUMNS} FROM session_v2 s \
         WHERE s.parent_id IS NULL AND s.time_archived IS NULL \
         ORDER BY s.time_updated DESC"
    );
    let mut st = c.prepare(&sql)?;
    let rows = st.query_map([], row_of)?;
    Ok(rows.filter_map(Result::ok).collect())
}

/// One session's row.
pub fn session(c: &Connection, id: &str) -> anyhow::Result<Option<SessionRow>> {
    let sql = format!("SELECT {SESSION_COLUMNS} FROM session_v2 s WHERE s.id = ?1");
    Ok(c.query_row(&sql, params![id], row_of).optional()?)
}

/// Sessions changed after `since` (Unix ms), with their change time.
pub fn changed_since(c: &Connection, since: i64) -> anyhow::Result<Vec<(String, i64)>> {
    let mut st = c.prepare("SELECT id, time_updated FROM session_v2 WHERE time_updated > ?1")?;
    let rows = st.query_map(params![since], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.filter_map(Result::ok).collect())
}

/// A message as stored.
#[derive(Debug, Clone)]
pub struct MessageRow {
    pub id: String,
    pub mtype: String,
    pub time_created: i64,
    pub data: Value,
}

/// Parts of assistant messages, by message id.
pub type Parts = HashMap<String, Vec<Value>>;

/// A session's messages in order, and its parts by message.
pub fn messages(c: &Connection, id: &str) -> anyhow::Result<(Vec<MessageRow>, Parts)> {
    let mut st = c.prepare(
        "SELECT id, type, time_created, data FROM session_message \
         WHERE session_id = ?1 ORDER BY seq",
    )?;
    let msgs = st
        .query_map(params![id], |r| {
            let data: String = r.get(3)?;
            Ok(MessageRow {
                id: r.get(0)?,
                mtype: r.get(1)?,
                time_created: r.get(2)?,
                data: serde_json::from_str(&data).unwrap_or(Value::Null),
            })
        })?
        .filter_map(Result::ok)
        .collect();
    let mut st = c.prepare(
        "SELECT message_id, data FROM session_part WHERE session_id = ?1 \
         ORDER BY message_id, ordinal",
    )?;
    let mut parts: Parts = HashMap::new();
    for (m, d) in st
        .query_map(params![id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .filter_map(Result::ok)
    {
        if let Ok(v) = serde_json::from_str::<Value>(&d) {
            parts.entry(m).or_default().push(v);
        }
    }
    Ok((msgs, parts))
}

/// A session title from a prompt: one line, at most 90 chars.
pub fn prompt_title(text: &str) -> String {
    truncate_chars(&text.split_whitespace().collect::<Vec<_>>().join(" "), 90)
}

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// The text of a tool's output: its `content` blocks' text, else its
/// error.
fn output_text(state: &Value) -> String {
    let mut out: Vec<&str> = state
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|b| str_of(b, "text"))
        .collect();
    if out.is_empty()
        && let Some(o) = str_of(state, "output")
    {
        out.push(o);
    }
    if out.is_empty() {
        let e = state.get("error");
        if let Some(m) = e.and_then(|e| e.as_str().or_else(|| str_of(e, "message"))) {
            return m.trim().to_string();
        }
    }
    out.join("\n").trim().to_string()
}

/// An error object's message: `{"type": ..., "message": ...}` or a string.
fn error_message(e: &Value) -> String {
    e.as_str()
        .or_else(|| str_of(e, "message"))
        .or_else(|| e.pointer("/data/message").and_then(Value::as_str))
        .unwrap_or("Error")
        .trim()
        .to_string()
}

/// The sum of an assistant message's `tokens`; None when empty.
fn tokens_used(t: &Value) -> Option<u64> {
    let n = |p: &str| t.pointer(p).and_then(Value::as_u64).unwrap_or(0);
    let used = n("/input") + n("/output") + n("/reasoning") + n("/cache/read") + n("/cache/write");
    (used > 0).then_some(used)
}

/// Parses a session's messages (see [`messages`]).
pub fn parse(msgs: &[MessageRow], parts: &Parts) -> ParsedSession {
    let mut out = ParsedSession::default();
    let mut line = 0usize;
    for m in msgs {
        let timestamp = m
            .data
            .pointer("/time/completed")
            .or_else(|| m.data.pointer("/time/created"))
            .and_then(Value::as_i64)
            .or(Some(m.time_created));
        if let Some(t) = timestamp {
            out.updated_at = out.updated_at.max(t);
        }
        let mut push =
            |out: &mut ParsedSession, uuid: String, rtype: &str, kind: RecKind, text: String| {
                out.chain.push(ChainRecord {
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
                });
                line += 1;
            };
        match m.mtype.as_str() {
            "user" => {
                let text = str_of(&m.data, "text").unwrap_or("").trim().to_string();
                if text.is_empty() {
                    continue;
                }
                if out.title.is_none() {
                    out.title = Some(prompt_title(&text));
                }
                push(&mut out, m.id.clone(), "user", RecKind::UserPrompt, text);
            }
            "assistant" => {
                if let Some(used) = m.data.get("tokens").and_then(tokens_used) {
                    out.context = Some(burrow_protocol::ContextUsage { used, window: None });
                }
                let inline = m.data.get("content").and_then(Value::as_array);
                let content: Vec<Value> = match inline {
                    Some(c) if !c.is_empty() => c.clone(),
                    _ => parts.get(&m.id).cloned().unwrap_or_default(),
                };
                let mut reasoning = 0;
                let mut texts = 0;
                for (n, p) in content.iter().enumerate() {
                    let uuid = format!("{}{PART_SEP}{n}", m.id);
                    match str_of(p, "type").unwrap_or("") {
                        "reasoning" => {
                            let t = str_of(p, "text").unwrap_or("");
                            if !t.trim().is_empty() {
                                push(
                                    &mut out,
                                    uuid,
                                    "assistant",
                                    RecKind::Thinking,
                                    t.to_string(),
                                );
                                // As the live stream names it.
                                let r = out.chain.last_mut().unwrap();
                                r.api_id = Some(format!("{}:reasoning:{reasoning}", m.id));
                                r.block_index = Some(super::acp::THINKING_BLOCK);
                            }
                            reasoning += 1;
                        }
                        "text" => {
                            let t = str_of(p, "text").unwrap_or("");
                            if !t.trim().is_empty() {
                                push(
                                    &mut out,
                                    uuid,
                                    "assistant",
                                    RecKind::AssistantText,
                                    t.to_string(),
                                );
                                if texts == 0 {
                                    let r = out.chain.last_mut().unwrap();
                                    r.api_id = Some(m.id.clone());
                                    r.block_index = Some(super::acp::TEXT_BLOCK);
                                }
                                texts += 1;
                            }
                        }
                        "tool" => {
                            let raw = str_of(p, "name").unwrap_or("tool");
                            let call_id = str_of(p, "id")
                                .map(str::to_string)
                                .unwrap_or_else(|| uuid.clone());
                            let state = p.get("state").unwrap_or(&Value::Null);
                            let (name, input) =
                                normalize(raw, state.get("input").unwrap_or(&Value::Null));
                            push(
                                &mut out,
                                uuid.clone(),
                                "assistant",
                                RecKind::ToolUse {
                                    tool_use_id: call_id.clone(),
                                    name: name.clone(),
                                },
                                summarize_tool_input(&name, &input),
                            );
                            let r = out.chain.last_mut().unwrap();
                            r.detail = full_tool_detail(&name, &input);
                            r.touch = Touch::of(&name, &input);
                            let status = str_of(state, "status").unwrap_or("");
                            // The plan: the last completed `todowrite`'s, as
                            // OpenCode's own sidebar shows it.
                            if status == "completed"
                                && let Some(plan) = crate::plan::from_tool(
                                    raw,
                                    state.get("input").unwrap_or(&Value::Null),
                                )
                            {
                                out.plan = Some(plan);
                            }
                            if matches!(status, "completed" | "error") {
                                push(
                                    &mut out,
                                    format!("{uuid}{PART_SEP}out"),
                                    "user",
                                    RecKind::ToolResult {
                                        tool_use_id: call_id,
                                        is_error: status == "error",
                                    },
                                    truncate_chars(&output_text(state), RESULT_CHARS),
                                );
                            }
                        }
                        // step markers, snapshots, files, ...
                        _ => {}
                    }
                }
                if let Some(e) = m.data.get("error") {
                    let uuid = format!("{}{PART_SEP}error", m.id);
                    if str_of(e, "type") == Some("aborted") {
                        push(
                            &mut out,
                            uuid,
                            "system",
                            RecKind::Interrupted,
                            String::new(),
                        );
                    } else {
                        push(
                            &mut out,
                            uuid,
                            "system",
                            RecKind::ApiError,
                            error_message(e),
                        );
                    }
                }
            }
            "idle" => match str_of(&m.data, "outcome") {
                Some("failed") => {
                    let text = m
                        .data
                        .get("error")
                        .map(error_message)
                        .unwrap_or_else(|| "The turn failed".into());
                    push(&mut out, m.id.clone(), "system", RecKind::ApiError, text);
                }
                Some("interrupted") => {
                    push(
                        &mut out,
                        m.id.clone(),
                        "system",
                        RecKind::Interrupted,
                        String::new(),
                    );
                }
                _ => {}
            },
            "compaction" => {
                push(
                    &mut out,
                    m.id.clone(),
                    "system",
                    RecKind::CompactBoundary,
                    "Conversation compacted".into(),
                );
            }
            // Injected context, tool changes, model and agent switches.
            _ => {}
        }
    }
    out
}

/// Reads one session: its row and its parsed messages. `None` when the
/// database has no such session.
pub fn read(db: &Path, id: &str) -> anyhow::Result<Option<(SessionRow, ParsedSession)>> {
    let c = open(db)?;
    let Some(row) = session(&c, id)? else {
        return Ok(None);
    };
    let (msgs, parts) = messages(&c, id)?;
    let mut parsed = parse(&msgs, &parts);
    parsed.session_id = Some(id.to_string());
    parsed.cwd = Some(row.directory.clone());
    if let Some(t) = &row.title {
        parsed.title = Some(t.clone());
    }
    parsed.updated_at = parsed.updated_at.max(row.time_updated);
    Ok(Some((row, parsed)))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// A database with OpenCode 2.5's tables (the columns Burrow reads).
    pub fn fixture(path: &Path) -> Connection {
        let c = Connection::open(path).unwrap();
        c.execute_batch(
            "CREATE TABLE session_v2 (id text PRIMARY KEY, project_id text NOT NULL, parent_id text,
               fork_session_id text, directory text NOT NULL, title text, time_created integer NOT NULL,
               time_updated integer NOT NULL, time_archived integer);
             CREATE TABLE session_message (id text PRIMARY KEY, session_id text NOT NULL, type text NOT NULL,
               seq integer NOT NULL, time_created integer NOT NULL, time_updated integer NOT NULL, data text NOT NULL);
             CREATE TABLE session_part (message_id text NOT NULL, session_id text NOT NULL, ordinal integer NOT NULL,
               type text NOT NULL, call_id text, time_created integer NOT NULL, time_updated integer NOT NULL,
               data text NOT NULL, PRIMARY KEY(message_id, ordinal));",
        )
        .unwrap();
        c
    }

    pub fn add_session(c: &Connection, id: &str, dir: &str, title: Option<&str>, updated: i64) {
        c.execute(
            "INSERT INTO session_v2 (id, project_id, directory, title, time_created, time_updated) VALUES (?1, 'p', ?2, ?3, ?4, ?4)",
            params![id, dir, title, updated],
        )
        .unwrap();
    }

    pub fn add_message(c: &Connection, sid: &str, id: &str, seq: i64, mtype: &str, data: Value) {
        c.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            params![id, sid, mtype, seq, 1_000 + seq, data.to_string()],
        )
        .unwrap();
    }

    pub fn add_part(c: &Connection, sid: &str, msg: &str, ordinal: i64, data: Value) {
        c.execute(
            "INSERT INTO session_part (message_id, session_id, ordinal, type, time_created, time_updated, data) VALUES (?1, ?2, ?3, ?4, 0, 0, ?5)",
            params![msg, sid, ordinal, data["type"].as_str().unwrap_or(""), data.to_string()],
        )
        .unwrap();
    }

    #[test]
    fn the_last_completed_todowrite_is_the_plan() {
        let row = |id: &str, mtype: &str, data: Value| MessageRow {
            id: id.into(),
            mtype: mtype.into(),
            time_created: 1,
            data,
        };
        let todo = |id: &str, status: &str, todos: Value| json!({"type": "tool", "id": id, "name": "todowrite", "state": {"status": status, "input": {"todos": todos}}});
        let msgs = [
            row("m1", "user", json!({"text": "Go"})),
            row(
                "m2",
                "assistant",
                json!({"content": [
                    todo("c1", "completed", json!([{"content": "Read", "status": "in_progress", "priority": "high"}, {"content": "Fix", "status": "pending", "priority": "high"}])),
                    todo("c2", "completed", json!([{"content": "Read", "status": "completed", "priority": "high"}, {"content": "Fix", "status": "in_progress", "priority": "high"}])),
                    todo("c3", "error", json!([])),
                ]}),
            ),
        ];
        let p = parse(&msgs, &Parts::new());
        let plan = p.plan.unwrap();
        let got: Vec<_> = plan.iter().map(|s| (s.text.as_str(), s.status)).collect();
        use burrow_protocol::PlanStatus::*;
        assert_eq!(got, [("Read", Completed), ("Fix", InProgress)]);
        assert_eq!(parse(&msgs[..1], &Parts::new()).plan, None);
    }

    #[test]
    fn messages_and_parts_become_records() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("opencode.db");
        let c = fixture(&db);
        add_session(&c, "ses_1", "/p", None, 5_000);
        add_message(
            &c,
            "ses_1",
            "m0",
            1,
            "model-switched",
            json!({"model": {"id": "x"}}),
        );
        add_message(
            &c,
            "ses_1",
            "m1",
            2,
            "user",
            json!({"text": "What is in   notes.txt?", "files": []}),
        );
        // Inline content (older writes).
        add_message(
            &c,
            "ses_1",
            "m2",
            3,
            "assistant",
            json!({"content": [
                {"type": "reasoning", "text": "I should read it."},
                {"type": "tool", "id": "call_1", "name": "read", "state": {"status": "completed", "input": {"filePath": "/p/notes.txt"}, "content": [{"type": "text", "text": "hello"}]}},
                {"type": "tool", "id": "call_2", "name": "shell", "state": {"status": "error", "input": {"command": "wc -l x"}, "error": {"message": "no such file"}}},
            ]}),
        );
        // Parts in session_part, content left empty (newer writes).
        add_message(&c, "ses_1", "m3", 4, "assistant", json!({"content": []}));
        add_part(
            &c,
            "ses_1",
            "m3",
            0,
            json!({"type": "text", "text": "It says hello."}),
        );
        add_message(
            &c,
            "ses_1",
            "m4",
            5,
            "idle",
            json!({"outcome": "succeeded"}),
        );
        add_message(
            &c,
            "ses_1",
            "m5",
            6,
            "synthetic",
            json!({"text": "Called the Read tool"}),
        );
        add_message(&c, "ses_1", "m6", 7, "user", json!({"text": "Thanks"}));
        add_message(
            &c,
            "ses_1",
            "m7",
            8,
            "assistant",
            json!({"content": [
            {"type": "tool", "id": "call_3", "name": "shell", "state": {"status": "running", "input": {"command": "sleep 60"}}}
        ], "error": {"type": "aborted", "message": "Aborted"}}),
        );
        add_message(
            &c,
            "ses_1",
            "m8",
            9,
            "idle",
            json!({"outcome": "failed", "error": {"type": "provider.quota", "message": "quota exceeded"}}),
        );

        let (row, p) = read(&db, "ses_1").unwrap().unwrap();
        assert_eq!(row.prompts, 2);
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
                ("m1", &RecKind::UserPrompt, "What is in   notes.txt?"),
                ("m2:0", &RecKind::Thinking, "I should read it."),
                ("m2:1", &tool("call_1", "view"), "view: /p/notes.txt"),
                ("m2:1:out", &result("call_1", false), "hello"),
                ("m2:2", &tool("call_2", "bash"), "bash: wc -l x"),
                ("m2:2:out", &result("call_2", true), "no such file"),
                ("m3:0", &RecKind::AssistantText, "It says hello."),
                ("m6", &RecKind::UserPrompt, "Thanks"),
                ("m7:0", &tool("call_3", "bash"), "bash: sleep 60"),
                ("m7:error", &RecKind::Interrupted, ""),
                ("m8", &RecKind::ApiError, "quota exceeded"),
            ]
        );
        assert_eq!(p.title.as_deref(), Some("What is in notes.txt?"));
        assert_eq!(p.cwd.as_deref(), Some("/p"));
        // Live blocks find their records.
        assert_eq!(p.chain[1].api_id.as_deref(), Some("m2:reasoning:0"));
        assert_eq!(p.chain[6].api_id.as_deref(), Some("m3"));
        assert!(read(&db, "ses_none").unwrap().is_none());
    }

    #[test]
    fn listing_leaves_out_subagents_and_archived() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("opencode.db");
        let c = fixture(&db);
        add_session(&c, "a", "/p", Some("Older"), 1_000);
        add_session(&c, "b", "/q", None, 3_000);
        add_session(&c, "child", "/p", None, 4_000);
        c.execute(
            "UPDATE session_v2 SET parent_id = 'a' WHERE id = 'child'",
            [],
        )
        .unwrap();
        add_session(&c, "old", "/p", None, 5_000);
        c.execute(
            "UPDATE session_v2 SET time_archived = 1 WHERE id = 'old'",
            [],
        )
        .unwrap();
        add_message(&c, "b", "m1", 1, "user", json!({"text": "hi"}));
        let c = open(&db).unwrap();
        let l = list(&c).unwrap();
        let ids: Vec<&str> = l.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["b", "a"]);
        assert_eq!((l[0].prompts, l[1].title.as_deref()), (1, Some("Older")));
        let changed: Vec<String> = changed_since(&c, 2_000)
            .unwrap()
            .into_iter()
            .map(|(i, _)| i)
            .collect();
        assert_eq!(changed.len(), 3);
    }

    #[test]
    fn assistant_tokens_say_how_full_the_context_is() {
        // Two turns on OpenCode 2.6.7 (fields cut).
        let row = |id: &str, mtype: &str, data: Value| MessageRow {
            id: id.into(),
            mtype: mtype.into(),
            time_created: 1,
            data,
        };
        let msgs = [
            row("m1", "user", json!({"text": "Say hi"})),
            row(
                "m2",
                "assistant",
                json!({"content": [], "tokens": {"input": 14657, "output": 4, "reasoning": 0, "cache": {"read": 0, "write": 0}}}),
            ),
            row("m3", "user", json!({"text": "Say bye"})),
            row(
                "m4",
                "assistant",
                json!({"content": [], "tokens": {"input": 14415, "output": 5, "reasoning": 0, "cache": {"read": 256, "write": 0}}}),
            ),
            row("m5", "idle", json!({"outcome": "succeeded"})),
        ];
        let p = parse(&msgs, &Parts::new());
        assert_eq!(
            p.context,
            Some(burrow_protocol::ContextUsage {
                used: 14676,
                window: None
            })
        );
        assert_eq!(parse(&msgs[..1], &Parts::new()).context, None);
    }
}
