//! Read-only MCP server over stdio (SPEC §6.9): `burrowd mcp --thread <id>`.
//!
//! Every Burrow-launched agent (`claude` via `--mcp-config`, `copilot` via
//! `--additional-mcp-config`, `codex` as a `-c mcp_servers.burrow`
//! override, `agy` as an ACP `mcpServers` entry) gets it, in addition to
//! the user's own servers. Tools:
//! * `burrow_topics()` — the user's topics, latest first, with their briefs.
//! * `burrow_topic(topic?)` — a topic's sessions and their branches (this
//!   thread's topic by default).
//! * `burrow_tree(id?)` — a thread's tree (this one's by default): ids,
//!   parent, quote, title, state, colour.
//! * `burrow_read_thread(id, max_chars?)` — a thread's transcript as text.
//!
//! Work (Copilot, Codex) stays out of the personal agents' view, as
//! everywhere in Burrow ([`backends::may_read`]).
//!
//! JSON-RPC 2.0, one message per line. Reads burrow.db read-only and the
//! session JSONL; never writes.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use burrow_adapter::AgentAdapter;
use burrow_adapter::antigravity::{AntigravityAdapter, AntigravityConfig};
use burrow_adapter::claude::{ClaudeAdapter, ClaudeConfig};
use burrow_adapter::codex::{CodexAdapter, CodexConfig};
use burrow_adapter::copilot::{CopilotAdapter, CopilotConfig};
use burrow_adapter::opencode::{OpencodeAdapter, OpencodeConfig};
use std::collections::HashMap;

use burrow_protocol::{MessageKind, Role, Thread, Topic, TopicStatus, backends};
use chrono::{Local, TimeZone};
use serde_json::{Value, json};

use crate::core::thread_view;
use crate::store::Store;

pub struct McpServer {
    thread_id: String,
    db_path: PathBuf,
    adapter: ClaudeAdapter,
    copilot: CopilotAdapter,
    codex: CodexAdapter,
    antigravity: AntigravityAdapter,
    opencode: OpencodeAdapter,
}

const DEFAULT_MAX_CHARS: usize = 20_000;

impl McpServer {
    pub fn new(
        thread_id: String,
        data_dir: &Path,
        claude_config_dir: Option<PathBuf>,
        copilot_home: Option<PathBuf>,
        codex_home: Option<PathBuf>,
        gemini_home: Option<PathBuf>,
        opencode_data_dir: Option<PathBuf>,
    ) -> Self {
        let cfg = ClaudeConfig {
            config_dir: claude_config_dir,
            ..ClaudeConfig::default()
        };
        Self {
            thread_id,
            db_path: data_dir.join("burrow.db"),
            adapter: ClaudeAdapter::new(cfg),
            copilot: CopilotAdapter::new(CopilotConfig {
                home: copilot_home,
                ..CopilotConfig::default()
            }),
            codex: CodexAdapter::new(CodexConfig {
                home: codex_home,
                ..CodexConfig::default()
            }),
            antigravity: AntigravityAdapter::new(AntigravityConfig {
                home: gemini_home,
                ..AntigravityConfig::default()
            }),
            opencode: OpencodeAdapter::new(OpencodeConfig {
                data_dir: opencode_data_dir,
                ..OpencodeConfig::default()
            }),
        }
    }

    /// The threads this thread's agent may see, and that agent.
    fn threads(&self) -> Result<(Vec<Thread>, String)> {
        let (seen, me, _) = self.load()?;
        Ok((seen, me))
    }

    /// [`Self::threads`], and the topics that hold sessions, none of which
    /// that agent may see.
    fn load(&self) -> Result<(Vec<Thread>, String, std::collections::HashSet<String>)> {
        let all = Store::open_readonly(&self.db_path)?.load_threads()?;
        let me = all
            .iter()
            .find(|t| t.id == self.thread_id)
            .context("this thread is not in burrow.db")?
            .backend
            .clone();
        let (seen, unseen): (Vec<Thread>, Vec<Thread>) = all
            .into_iter()
            .partition(|t| backends::may_read(&me, &t.backend));
        let shown: std::collections::HashSet<&str> =
            seen.iter().filter_map(|t| t.topic.as_deref()).collect();
        let only_unseen = unseen
            .iter()
            .filter_map(|t| t.topic.as_deref())
            .filter(|t| !shown.contains(t))
            .map(str::to_string)
            .collect();
        Ok((seen, me, only_unseen))
    }

    /// This thread's topic: its tree's (only roots are filed).
    fn my_topic(&self, threads: &[Thread]) -> Result<Option<String>> {
        let me = threads
            .iter()
            .find(|t| t.id == self.thread_id)
            .context("this thread is not in burrow.db")?;
        let root = threads.iter().find(|t| t.id == me.tree_id).unwrap_or(me);
        Ok(root.topic.clone())
    }

    /// The threads `me` may see, the topics it may be told of and their
    /// briefs. Left out: topics that only hold sessions it mayn't see, or
    /// that an agent it mayn't read named, and briefs such an agent wrote.
    #[allow(clippy::type_complexity)]
    fn view(
        &self,
    ) -> Result<(
        Vec<Thread>,
        String,
        Vec<Topic>,
        HashMap<String, TopicStatus>,
    )> {
        let (threads, me, hidden) = self.load()?;
        let store = Store::open_readonly(&self.db_path)?;
        let topics = store
            .topics()?
            .into_iter()
            .filter(|t| !hidden.contains(&t.id))
            .filter(|t| {
                t.named_by
                    .as_deref()
                    .is_none_or(|b| backends::may_read(&me, b))
            })
            .collect();
        let statuses = store
            .statuses()?
            .into_iter()
            .map(|(s, _)| s)
            .filter(|s| backends::may_read(&me, &s.by))
            .map(|s| (s.topic.clone(), s))
            .collect();
        Ok((threads, me, topics, statuses))
    }

    /// The sessions (trees) of `topic` (`None`: those without one), latest
    /// first, each with its threads and when it was last active.
    fn sessions<'a>(threads: &'a [Thread], topic: Option<&str>) -> Vec<(i64, Vec<&'a Thread>)> {
        let mut trees: HashMap<&str, Vec<&Thread>> = HashMap::new();
        for t in threads.iter().filter(|t| t.is_root() && !t.archived) {
            if t.topic.as_deref() == topic {
                trees.insert(t.tree_id.as_str(), Vec::new());
            }
        }
        for t in threads.iter().filter(|t| !t.archived) {
            if let Some(tree) = trees.get_mut(t.tree_id.as_str()) {
                tree.push(t);
            }
        }
        let mut out: Vec<(i64, Vec<&Thread>)> = trees
            .into_values()
            .map(|tree| (tree.iter().map(|t| t.updated_at).max().unwrap_or(0), tree))
            .collect();
        out.sort_by_key(|(at, tree)| std::cmp::Reverse((*at, tree[0].tree_id.clone())));
        out
    }

    pub fn tool_topics(&self) -> Result<String> {
        let (threads, _, topics, statuses) = self.view()?;
        let mine = self.my_topic(&threads)?;
        let mut rows: Vec<(i64, String)> = Vec::new();
        for t in &topics {
            let sessions = Self::sessions(&threads, Some(&t.id));
            let latest = sessions.first().map_or(t.created_at, |s| s.0);
            let marker = if mine.as_deref() == Some(t.id.as_str()) {
                "*"
            } else {
                "-"
            };
            let mut row = format!(
                "{marker} topic={} name={:?} sessions={} last_active={}\n",
                t.id,
                t.name,
                sessions.len(),
                when(latest)
            );
            if let Some(st) = statuses.get(&t.id).filter(|s| !s.lines.is_empty()) {
                let brief: Vec<&str> = st.lines.iter().map(|l| l.text.as_str()).collect();
                row.push_str(&format!("  brief: {}\n", brief.join(" ")));
            }
            rows.push((latest, row));
        }
        rows.sort_by_key(|r| std::cmp::Reverse(r.0));
        let mut out = String::from(
            "The user's topics in Burrow: each groups the sessions about one subject, the most recently active first. The topic of this conversation is marked with *. A brief is a short status written from the topic's latest sessions.\n\n",
        );
        for (_, row) in rows {
            out.push_str(&row);
        }
        let loose = Self::sessions(&threads, None).len();
        if loose > 0 {
            out.push_str(&format!(
                "\n{loose} sessions have no topic: burrow_topic(\"none\") lists them.\n"
            ));
        }
        out.push_str("\nUse burrow_topic(topic) to list a topic's sessions.\n");
        Ok(out)
    }

    /// `topic`: an id or a name; empty, this thread's; "none", sessions
    /// without one.
    pub fn tool_topic(&self, topic: &str) -> Result<String> {
        /// Branches listed under a session before "and N more".
        const BRANCHES: usize = 12;
        let (threads, _, topics, statuses) = self.view()?;
        let topic = topic.trim();
        let found = if topic.is_empty() {
            match &self.my_topic(&threads)? {
                Some(id) => Some(
                    topics
                        .iter()
                        .find(|t| &t.id == id)
                        .context("this conversation's topic can't be listed")?,
                ),
                None => None,
            }
        } else if topic.eq_ignore_ascii_case("none") {
            None
        } else {
            let lower = topic.to_lowercase();
            Some(
                topics
                    .iter()
                    .find(|t| t.id == topic)
                    .or_else(|| topics.iter().find(|t| t.name.to_lowercase() == lower))
                    .or_else(|| {
                        topics
                            .iter()
                            .find(|t| t.name.to_lowercase().contains(&lower))
                    })
                    .context("no topic with that id or name; burrow_topics() lists them")?,
            )
        };
        let mut out = match found {
            Some(t) => format!("Topic {:?} (topic={})\n", t.name, t.id),
            None => "Sessions without a topic\n".to_string(),
        };
        if let Some(st) = found.and_then(|t| statuses.get(&t.id)) {
            for l in &st.lines {
                out.push_str(&format!("brief: {} (from {})\n", l.text, l.thread));
            }
        }
        out.push_str(
            "\nIts sessions, the most recently active first (this conversation is marked with *). Each is a tree: a main thread and the branches forked from passages of it.\n\n",
        );
        let sessions = Self::sessions(&threads, found.map(|t| t.id.as_str()));
        if sessions.is_empty() {
            out.push_str("(none)\n");
        }
        for (latest, tree) in &sessions {
            let Some(root) = tree.iter().find(|t| t.is_root()) else {
                continue;
            };
            let marker = if tree.iter().any(|t| t.id == self.thread_id) {
                "*"
            } else {
                "-"
            };
            out.push_str(&format!(
                "{marker} id={} title={:?} agent={} state={} last_active={} branches={}\n",
                root.id,
                root.title.as_deref().unwrap_or("Untitled"),
                root.backend,
                root.state.as_str(),
                when(*latest),
                tree.len() - 1,
            ));
            if let Some(l) = &root.last_answer_line {
                out.push_str(&format!("    last answer: {:?}\n", excerpt(l, 160)));
            }
            let mut branches: Vec<&&Thread> = tree.iter().filter(|t| !t.is_root()).collect();
            branches.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
            for b in branches.iter().take(BRANCHES) {
                let about = b
                    .title
                    .as_deref()
                    .or(b.question.as_deref())
                    .or(b.anchor.as_ref().map(|a| a.quote.as_str()))
                    .unwrap_or("untitled");
                out.push_str(&format!(
                    "    branch id={} state={} {:?}\n",
                    b.id,
                    b.state.as_str(),
                    excerpt(about, 120)
                ));
            }
            if branches.len() > BRANCHES {
                out.push_str(&format!(
                    "    and {} more: burrow_tree({}) shows them all\n",
                    branches.len() - BRANCHES,
                    root.id
                ));
            }
        }
        out.push_str(
            "\nUse burrow_tree(id) for a session's whole tree, burrow_read_thread(id) to read a thread.\n",
        );
        Ok(out)
    }

    /// The tree `id` is in (this thread's when empty).
    pub fn tool_tree(&self, id: &str) -> Result<String> {
        let (threads, _) = self.threads()?;
        let id = if id.is_empty() { &self.thread_id } else { id };
        let tree_id = threads
            .iter()
            .find(|t| t.id == id)
            .context("no thread with that id (burrow_topic lists sessions)")?
            .tree_id
            .clone();
        let tree: Vec<Thread> = threads
            .into_iter()
            .filter(|t| t.tree_id == tree_id)
            .collect();
        let mut out = String::from(
            "Burrow thread tree (you are marked with *). Each branch was forked from a quoted passage of its parent.\n\n",
        );
        if let Some(root) = tree.iter().find(|t| t.is_root()) {
            out.insert_str(
                0,
                &format!(
                    "Session {:?}\n",
                    root.title.as_deref().unwrap_or("Untitled")
                ),
            );
        }
        fn walk(out: &mut String, all: &[Thread], parent: Option<&str>, depth: usize, me: &str) {
            for t in all.iter().filter(|t| t.parent_id.as_deref() == parent) {
                let marker = if t.id == me { "*" } else { "-" };
                out.push_str(&format!(
                    "{}{} id={} state={} color={}\n",
                    "  ".repeat(depth),
                    marker,
                    t.id,
                    t.state.as_str(),
                    t.color.as_deref().unwrap_or("none")
                ));
                let pad = "  ".repeat(depth + 1);
                if let Some(a) = t.anchor.as_ref().filter(|a| a.checkpoint) {
                    let q = t.question.as_deref().unwrap_or("");
                    // Empty while it waits for the running turn to end.
                    let after = match a.message_uuid.as_str() {
                        "" => "the running turn".to_string(),
                        m => format!("turn of {m}"),
                    };
                    out.push_str(&format!(
                        "{pad}checkpoint branch (after {after}), question: {:?}\n",
                        excerpt(q, 200)
                    ));
                } else if let Some(a) = &t.anchor {
                    out.push_str(&format!("{pad}quote: {:?}\n", excerpt(&a.quote, 200)));
                } else if let Some(title) = &t.title {
                    out.push_str(&format!("{pad}title: {title:?}\n"));
                }
                walk(out, all, Some(&t.id), depth + 1, me);
            }
        }
        walk(&mut out, &tree, None, 0, &self.thread_id);
        out.push_str("\nUse burrow_read_thread(id) to read a branch.\n");
        Ok(out)
    }

    pub async fn tool_read(&self, id: &str, max_chars: usize) -> Result<String> {
        let (threads, _) = self.threads()?;
        let t = threads
            .iter()
            .find(|t| t.id == id)
            .context("no thread with that id (burrow_tree and burrow_topic list them)")?;
        if t.session_id.is_empty() {
            return Ok("(this thread has not started yet)".into());
        }
        let agent: &dyn AgentAdapter = match t.backend.as_str() {
            burrow_protocol::backends::COPILOT => &self.copilot,
            burrow_protocol::backends::CODEX => &self.codex,
            burrow_protocol::backends::ANTIGRAVITY => &self.antigravity,
            burrow_protocol::backends::OPENCODE => &self.opencode,
            _ => &self.adapter,
        };
        let parsed = agent
            .read_session(&t.session_id, Some(Path::new(&t.cwd)))
            .await?;
        let mut out = String::new();
        match &t.anchor {
            Some(a) if a.checkpoint => out.push_str(&format!(
                "[Checkpoint branch of {}, forked at the end of a turn]\n\n",
                a.parent_id
            )),
            Some(a) => out.push_str(&format!(
                "[Branch of {} from the passage: {:?}]\n\n",
                a.parent_id, a.quote
            )),
            None => {}
        }
        for m in thread_view(t, &parsed) {
            let line = match (&m.role, &m.kind) {
                (Role::User, MessageKind::Text) => format!("User: {}\n\n", m.markdown),
                (Role::Assistant, MessageKind::Text) => format!("Assistant: {}\n\n", m.markdown),
                (_, MessageKind::ToolUse { .. }) => format!("[tool] {}\n", m.markdown),
                (_, MessageKind::ToolResult { is_error, .. }) => {
                    format!(
                        "[tool result{}] {}\n",
                        if *is_error { ", error" } else { "" },
                        excerpt(&m.markdown, 200)
                    )
                }
                (_, MessageKind::Notice) => format!("[{}]\n", excerpt(&m.markdown, 200)),
                _ => continue,
            };
            out.push_str(&line);
        }
        if out.chars().count() > max_chars {
            // Keep the end: the latest findings matter most.
            let skip = out.chars().count() - max_chars;
            out = format!(
                "[… {skip} earlier characters omitted …]\n{}",
                out.chars().skip(skip).collect::<String>()
            );
        }
        Ok(out)
    }

    async fn handle(&self, req: &Value) -> Option<Value> {
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let result: Result<Value, (i64, String)> = match method {
            "initialize" => {
                let pv = req
                    .pointer("/params/protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("2025-06-18");
                Ok(json!({
                    "protocolVersion": pv,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "burrow", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "Read-only access to the user's Burrow sessions: the branch tree this conversation belongs to, and the topics that group sessions by subject. To pick up a subject, list its sessions with burrow_topic and read the relevant threads."
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": [
                {
                    "name": "burrow_tree",
                    "description": "List a Burrow branch tree: every thread's id, parent, the quoted passage it branched from, state and colour. Without an id, the tree this conversation belongs to.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string", "description": "Any thread id of the tree (from burrow_topic). Default: this conversation." }
                        }
                    },
                    "annotations": { "readOnlyHint": true }
                },
                {
                    "name": "burrow_read_thread",
                    "description": "Read a Burrow thread (a session or a branch of one) as text: user and assistant messages, tool calls summarised.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string", "description": "Thread id from burrow_tree or burrow_topic" },
                            "max_chars": { "type": "integer", "description": "Truncate to this many characters (keeps the end). Default 20000." }
                        },
                        "required": ["id"]
                    },
                    "annotations": { "readOnlyHint": true }
                },
                {
                    "name": "burrow_topics",
                    "description": "List the user's topics: each groups their sessions about one subject (a project, a purchase, a repair). Gives each topic's id, name, number of sessions, when it was last active and a short status brief; marks this conversation's topic.",
                    "inputSchema": { "type": "object", "properties": {} },
                    "annotations": { "readOnlyHint": true }
                },
                {
                    "name": "burrow_topic",
                    "description": "List the sessions of one topic, the most recently active first: each session's id, title, agent, state, last answer and its branches, plus the topic's status brief. Use it to gather what was done on a subject before reading threads.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "topic": { "type": "string", "description": "Topic id or name (from burrow_topics); \"none\" for sessions without a topic. Default: this conversation's topic." }
                        }
                    },
                    "annotations": { "readOnlyHint": true }
                }
            ]})),
            "tools/call" => {
                let name = req
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let args = req
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or(json!({}));
                let out = match name {
                    "burrow_tree" => {
                        self.tool_tree(args.get("id").and_then(Value::as_str).unwrap_or(""))
                    }
                    "burrow_topics" => self.tool_topics(),
                    "burrow_topic" => {
                        self.tool_topic(args.get("topic").and_then(Value::as_str).unwrap_or(""))
                    }
                    "burrow_read_thread" => {
                        let tid = args.get("id").and_then(Value::as_str).unwrap_or("");
                        let max = args
                            .get("max_chars")
                            .and_then(Value::as_u64)
                            .map(|n| n as usize)
                            .unwrap_or(DEFAULT_MAX_CHARS);
                        self.tool_read(tid, max).await
                    }
                    other => Err(anyhow::anyhow!("unknown tool {other}")),
                };
                Ok(match out {
                    Ok(text) => {
                        json!({ "content": [{ "type": "text", "text": text }], "isError": false })
                    }
                    Err(e) => {
                        json!({ "content": [{ "type": "text", "text": format!("{e:#}") }], "isError": true })
                    }
                })
            }
            m if m.starts_with("notifications/") => return None,
            other => Err((-32601, format!("method not found: {other}"))),
        };
        let id = id?; // notifications get no response
        Some(match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err((code, message)) => {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
            }
        })
    }

    /// Serves until stdin closes.
    pub async fn run_stdio(&self) -> Result<()> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(l) = line else { break };
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        while let Some(line) = rx.recv().await {
            if line.trim().is_empty() {
                continue;
            }
            let resp = match serde_json::from_str::<Value>(&line) {
                Ok(req) => self.handle(&req).await,
                Err(e) => Some(
                    json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": e.to_string() } }),
                ),
            };
            if let Some(r) = resp {
                let mut so = std::io::stdout().lock();
                writeln!(so, "{r}")?;
                so.flush()?;
            }
        }
        Ok(())
    }
}

/// A time for the agent: the local date and how long ago.
fn when(ms: i64) -> String {
    let Some(at) = Local.timestamp_millis_opt(ms).single() else {
        return "unknown".into();
    };
    let ago = (Local::now() - at).num_minutes().max(0);
    let ago = match ago {
        0..60 => format!("{ago} min ago"),
        60..1440 => format!("{} h ago", ago / 60),
        _ => format!("{} days ago", ago / 1440),
    };
    format!("{} ({ago})", at.format("%a %-d %b %Y %H:%M"))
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
    use burrow_protocol::StatusLine;

    fn thread(id: &str, backend: &str, topic: Option<&str>, at: i64) -> Thread {
        let mut t: Thread = serde_json::from_value(json!({
            "id": id, "backend": backend, "session_id": id, "cwd": "/w", "tree_id": id,
            "title": format!("Title {id}"), "state": "idle",
            "created_at": at, "updated_at": at,
        }))
        .unwrap();
        t.topic = topic.map(Into::into);
        t
    }

    /// Work sessions, and what work agents wrote or named, stay out of
    /// a personal agent's view; a work agent sees all.
    #[test]
    fn personal_agents_dont_see_work() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("burrow.db")).unwrap();
        for t in [
            thread("me", "claude", Some("g"), 3),
            thread("w", "copilot", Some("g"), 2),
            thread("w2", "codex", Some("job"), 1),
        ] {
            store.insert_thread(&t).unwrap();
        }
        let topic = |id: &str, name: &str, by: Option<&str>| Topic {
            id: id.into(),
            name: name.into(),
            created_at: 0,
            named_by: by.map(Into::into),
        };
        store.save_topic(&topic("g", "Garden", None)).unwrap();
        store
            .insert_thread(&thread("w3", "codex", Some("tax"), 1))
            .unwrap();
        store.save_topic(&topic("tax", "Tax return", None)).unwrap();
        store
            .save_topic(&topic("job", "Payroll export", Some("codex")))
            .unwrap();
        let status = |topic: &str, by: &str, text: &str| TopicStatus {
            topic: topic.into(),
            lines: vec![StatusLine {
                text: text.into(),
                thread: "w".into(),
            }],
            by: by.into(),
            written_at: 0,
            left_out: 0,
        };
        store
            .save_status(&status("g", "copilot", "Copilot's brief"), "d")
            .unwrap();
        drop(store);
        let server = |id: &str| McpServer::new(id.into(), dir.path(), None, None, None, None, None);

        let claude = server("me");
        let topics = claude.tool_topics().unwrap();
        assert!(
            topics.contains("* topic=g name=\"Garden\" sessions=1"),
            "{topics}"
        );
        assert!(
            !topics.contains("Payroll") && !topics.contains("Copilot's"),
            "{topics}"
        );
        assert!(!topics.contains("Tax"), "only work in it: {topics}");
        let garden = claude.tool_topic("").unwrap();
        assert!(
            garden.contains("* id=me") && !garden.contains("id=w "),
            "{garden}"
        );
        assert!(claude.tool_tree("w").is_err());
        assert!(claude.tool_topic("payroll").is_err());

        let copilot = server("w");
        let topics = copilot.tool_topics().unwrap();
        assert!(topics.contains("name=\"Garden\" sessions=2"), "{topics}");
        assert!(topics.contains("Payroll export") && topics.contains("brief: Copilot's brief"));
        let job = copilot.tool_topic("payroll").unwrap();
        assert!(job.contains("- id=w2"), "{job}");
    }
}
