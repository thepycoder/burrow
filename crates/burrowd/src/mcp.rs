//! Read-only MCP server over stdio (SPEC §6.9): `burrowd mcp --thread <id>`.
//!
//! Every Burrow-launched agent (`claude` via `--mcp-config`, `copilot` via
//! `--additional-mcp-config`, `codex` as a `-c mcp_servers.burrow`
//! override, `agy` as an ACP `mcpServers` entry) gets it, in addition to
//! the user's own servers. Tools:
//! * `burrow_tree()` — this thread's tree: ids, parent, quote, title, state, colour.
//! * `burrow_read_thread(id, max_chars?)` — a thread's transcript as text.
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
use burrow_protocol::{MessageKind, Role, Thread};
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
        }
    }

    fn threads(&self) -> Result<Vec<Thread>> {
        Store::open_readonly(&self.db_path)?.load_threads()
    }

    fn tree_of(&self, threads: &[Thread]) -> Result<(String, Vec<Thread>)> {
        let me = threads
            .iter()
            .find(|t| t.id == self.thread_id)
            .context("this thread is not in burrow.db")?;
        let tree = me.tree_id.clone();
        Ok((
            tree.clone(),
            threads
                .iter()
                .filter(|t| t.tree_id == tree)
                .cloned()
                .collect(),
        ))
    }

    pub fn tool_tree(&self) -> Result<String> {
        let threads = self.threads()?;
        let (_, tree) = self.tree_of(&threads)?;
        let mut out = String::from(
            "Burrow thread tree (you are marked with *). Each branch was forked from a quoted passage of its parent.\n\n",
        );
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
        let threads = self.threads()?;
        let (_, tree) = self.tree_of(&threads)?;
        let t = tree
            .iter()
            .find(|t| t.id == id)
            .context("no thread with that id in this tree")?;
        if t.session_id.is_empty() {
            return Ok("(this thread has not started yet)".into());
        }
        let agent: &dyn AgentAdapter = match t.backend.as_str() {
            burrow_protocol::backends::COPILOT => &self.copilot,
            burrow_protocol::backends::CODEX => &self.codex,
            burrow_protocol::backends::ANTIGRAVITY => &self.antigravity,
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
                    "instructions": "Read-only access to the Burrow branch tree this conversation belongs to."
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": [
                {
                    "name": "burrow_tree",
                    "description": "List the Burrow branch tree this conversation belongs to: every thread's id, parent, the quoted passage it branched from, state and colour.",
                    "inputSchema": { "type": "object", "properties": {} },
                    "annotations": { "readOnlyHint": true }
                },
                {
                    "name": "burrow_read_thread",
                    "description": "Read another thread (branch) of this Burrow tree as text: user and assistant messages, tool calls summarised.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string", "description": "Thread id from burrow_tree" },
                            "max_chars": { "type": "integer", "description": "Truncate to this many characters (keeps the end). Default 20000." }
                        },
                        "required": ["id"]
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
                    "burrow_tree" => self.tool_tree(),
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

fn excerpt(s: &str, max: usize) -> String {
    burrow_adapter::tool_summary::truncate_chars(
        &s.split_whitespace().collect::<Vec<_>>().join(" "),
        max,
    )
}
