//! One `codex app-server` child process driving one thread over Codex's
//! app-server protocol (JSON-RPC 2.0 without the `jsonrpc` field, one
//! message per line on stdio).
//!
//! * [`launch`] starts the process, initializes, opens the thread
//!   (`thread/start`, `thread/resume` or `thread/fork`) with the thread's
//!   options, before it returns.
//! * The reader task turns notifications (`item/*`, `turn/*`) into
//!   [`AgentEvent`]s, forwards the approval requests
//!   (`item/commandExecution/requestApproval`, …) and routes responses.
//! * [`AppServerControl`] is the [`SessionControl`]: a prompt is a
//!   `turn/start`; `turn/completed` ends the turn. Model and effort are
//!   `turn/start` overrides, so a live change only applies them to the next
//!   turn. An edit in place is `thread/revert`; steering is `turn/steer`.
//!
//! Verified against Codex CLI 0.172 (steering on 0.179). Agent messages
//! and reasoning stream under their item id, which is also the id of the
//! item the rollout records, so a live block is `<item id>#0`.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::rollout::{ITEM_BLOCK, change_paths, tool_of_item, unwrap_shell};
use crate::subagents::{Children, short_name};
use crate::tool_summary::summarize_tool_input;
use crate::{AgentEvent, BlockKind, LiveSession, PermissionAnswer, Prompt, SessionControl};

const STDERR_TAIL_LINES: usize = 30;
/// Ids of live option changes, as for the other adapters.
pub const OPTION_REQUEST_PREFIX: &str = "burrow-opt-";
/// How long the handshake (initialize, open) may take per call: a thread
/// starts the user's MCP servers first.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// How often an interrupt the running turn hasn't obeyed yet is repeated.
const INTERRUPT_EVERY: Duration = Duration::from_millis(500);
/// How long `turn/steer` may take to answer (it answers at once).
const STEER_TIMEOUT: Duration = Duration::from_secs(10);
/// Notifications Burrow has no use for: suppressed at `initialize`.
const OPT_OUT: &[&str] = &[
    "item/commandExecution/outputDelta",
    "item/commandExecution/terminalInteraction",
    "item/fileChange/outputDelta",
    "item/fileChange/patchUpdated",
    "item/mcpToolCall/progress",
    "item/reasoning/textDelta",
    "item/plan/delta",
    "command/exec/outputDelta",
    "process/outputDelta",
    "turn/diff/updated",
    "account/rateLimits/updated",
    "account/updated",
    "mcpServer/startupStatus/updated",
    "remoteControl/status/changed",
    "rawResponseItem/completed",
    "rawResponse/completed",
    "skills/changed",
    "app/list/updated",
];

/// How the thread is opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Open {
    New,
    Resume(String),
    /// `thread/fork` of `parent` through turn `last_turn` (inclusive; all
    /// of it for `None`). An ephemeral fork writes no rollout.
    Fork {
        parent: String,
        last_turn: Option<String>,
        ephemeral: bool,
    },
}

/// What a thread's permission mode asks of Codex: `None` leaves a setting
/// to the thread or the user's `config.toml`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Permissions {
    /// `approvalPolicy`: `untrusted`, `on-request` or `never`.
    pub approval_policy: Option<&'static str>,
    /// `sandbox`: `read-only`, `workspace-write` or `danger-full-access`.
    pub sandbox: Option<&'static str>,
    /// `approvalsReviewer`: `user` or `auto_review`.
    pub reviewer: Option<&'static str>,
}

/// Thread options: applied when it opens, and to every turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadOptions {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permissions: Permissions,
}

pub struct LaunchPlan {
    pub cmd: tokio::process::Command,
    pub cwd: PathBuf,
    pub open: Open,
    pub options: ThreadOptions,
}

#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

/// What a response we wait for is for.
enum Pending {
    /// Awaited by the handshake or a control call.
    Call(oneshot::Sender<Result<Value, RpcError>>),
    /// A `turn/start`: its response holds the turn id.
    TurnStart,
}

/// What kind of approval a request is: each takes its own answer.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ApprovalKind {
    /// `item/commandExecution/requestApproval`,
    /// `item/fileChange/requestApproval`: `{decision}`.
    Decision,
    /// `item/permissions/requestApproval`: `{permissions, scope}`.
    Permissions,
    /// The v1 `execCommandApproval` / `applyPatchApproval`:
    /// `{decision: ReviewDecision}`.
    Legacy,
    /// `item/tool/requestUserInput` (`request_user_input`, Plan mode):
    /// `{answers: {<id>: {answers: [..]}}}`. Its questions' ids and texts.
    Questions(Vec<(String, String)>),
    /// `mcpServer/elicitation/request` asking to run an MCP tool
    /// (`_meta.codex_approval_kind: "mcp_tool_call"`, empty form):
    /// `{action, content, _meta}`.
    McpTool,
}

/// An approval request the agent waits on.
struct Approval {
    rpc_id: Value,
    kind: ApprovalKind,
    /// What a permissions request asked for (granted as asked).
    asked: Value,
}

/// The stream's open block, to close it when the next one starts.
#[derive(Default)]
struct Stream {
    open: Option<String>,
    /// Reasoning items and the summary part they stream.
    parts: HashMap<String, i64>,
    /// The turn's last agent message: its result.
    last_text: Option<String>,
    /// File change items' paths, for their approval requests.
    changes: HashMap<String, Value>,
}

struct Shared {
    stdin_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
    ev_tx: mpsc::UnboundedSender<AgentEvent>,
    thread_id: Mutex<String>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<String, Pending>>,
    approvals: Mutex<HashMap<String, Approval>>,
    /// The running turn, once `turn/start` answered.
    turn: Mutex<Option<String>>,
    /// The running turn is to stop: the interrupt is sent once its id is
    /// known, and again on its next activity until it ends (Codex lets a
    /// turn run on when the interrupt comes as it starts).
    interrupt_wanted: AtomicBool,
    /// When the last `turn/interrupt` went out.
    interrupt_sent: Mutex<Option<std::time::Instant>>,
    /// A `turn/start` went out and its turn hasn't ended.
    in_turn: AtomicBool,
    stream: Mutex<Stream>,
    /// Options for the next `turn/start`.
    options: Mutex<ThreadOptions>,
    /// Permission overrides for the next `turn/start` (a live change of
    /// permission mode); Codex keeps them for the turns after it.
    permission_overrides: Mutex<serde_json::Map<String, Value>>,
    /// The thread's subagents (child threads, by id), and the turn each
    /// runs now.
    children: Mutex<Children>,
    child_turns: Mutex<HashMap<String, String>>,
}

/// The map key of a JSON-RPC id.
fn key(id: &Value) -> String {
    id.to_string()
}

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

impl Shared {
    fn write(&self, v: Value) -> anyhow::Result<()> {
        let guard = self.stdin_tx.lock().unwrap();
        let tx = guard
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the Codex process is shut down"))?;
        tx.send(v.to_string())
            .map_err(|_| anyhow::anyhow!("the Codex process has exited"))
    }

    fn emit(&self, ev: AgentEvent) {
        let _ = self.ev_tx.send(ev);
    }

    fn tid(&self) -> String {
        self.thread_id.lock().unwrap().clone()
    }

    fn alloc_id(&self) -> Value {
        json!(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Sends a request; its response goes to `pending`.
    fn request(&self, method: &str, params: Value, pending: Pending) -> anyhow::Result<()> {
        let id = self.alloc_id();
        self.pending.lock().unwrap().insert(key(&id), pending);
        let r = self.write(json!({"id": id, "method": method, "params": params}));
        if r.is_err() {
            self.pending.lock().unwrap().remove(&key(&id));
        }
        r
    }

    async fn call(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let (tx, rx) = oneshot::channel();
        self.request(method, params, Pending::Call(tx))?;
        match tokio::time::timeout(CALL_TIMEOUT, rx).await {
            Err(_) => anyhow::bail!("Codex did not answer {method} in time"),
            Ok(Err(_)) => anyhow::bail!("the Codex process exited during {method}"),
            Ok(Ok(Err(e))) => anyhow::bail!("{e}"),
            Ok(Ok(Ok(v))) => Ok(v),
        }
    }

    fn close_block(&self, st: &mut Stream) {
        if let Some(api_id) = st.open.take() {
            self.emit(AgentEvent::BlockStop {
                api_id,
                index: ITEM_BLOCK,
            });
        }
    }

    /// A streamed chunk of item `item`.
    fn chunk(&self, item: &str, kind: BlockKind, text: String) {
        let mut st = self.stream.lock().unwrap();
        if st.open.as_deref() != Some(item) {
            self.close_block(&mut st);
            self.emit(AgentEvent::MessageStart {
                api_id: item.to_string(),
            });
            self.emit(AgentEvent::BlockStart {
                api_id: item.to_string(),
                index: ITEM_BLOCK,
                kind,
            });
            st.open = Some(item.to_string());
        }
        drop(st);
        let api_id = item.to_string();
        self.emit(match kind {
            BlockKind::Thinking => AgentEvent::ThinkingDelta {
                api_id,
                index: ITEM_BLOCK,
                text,
            },
            _ => AgentEvent::TextDelta {
                api_id,
                index: ITEM_BLOCK,
                text,
            },
        });
    }

    fn on_line(&self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            self.emit(AgentEvent::Error {
                message: line.chars().take(500).collect(),
            });
            return;
        };
        let method = v.get("method").and_then(Value::as_str);
        let null = Value::Null;
        let params = v.get("params").unwrap_or(&null);
        match (method, v.get("id")) {
            (Some(m), Some(id)) => self.on_request(m, id.clone(), params),
            (Some(m), None) => self.on_notification(m, params),
            (None, Some(id)) => self.on_response(id, &v),
            (None, None) => {}
        }
    }

    fn on_response(&self, id: &Value, v: &Value) {
        let Some(p) = self.pending.lock().unwrap().remove(&key(id)) else {
            return;
        };
        let result = match v.get("error") {
            Some(e) => Err(RpcError {
                code: e.get("code").and_then(Value::as_i64).unwrap_or(0),
                message: str_of(e, "message").unwrap_or("error").to_string(),
            }),
            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
        };
        match p {
            Pending::Call(tx) => {
                let _ = tx.send(result);
            }
            Pending::TurnStart => match result {
                Ok(r) => {
                    if let Some(t) = r.pointer("/turn/id").and_then(Value::as_str) {
                        self.turn_started(t);
                    }
                }
                Err(e) => {
                    self.in_turn.store(false, Ordering::Relaxed);
                    self.interrupt_wanted.store(false, Ordering::Relaxed);
                    self.emit(AgentEvent::TurnComplete {
                        is_error: true,
                        subtype: "error".into(),
                        result: Some(e.message),
                        cost_usd: None,
                    });
                }
            },
        }
    }

    /// The running turn's id is known (from `turn/start`'s answer or
    /// `turn/started`): an interrupt that waited for it goes out now.
    fn turn_started(&self, turn: &str) {
        let mut cur = self.turn.lock().unwrap();
        if cur.as_deref() != Some(turn) {
            *cur = Some(turn.to_string());
        }
        drop(cur);
        self.press_interrupt();
    }

    /// Sends `turn/interrupt` for the running turn when one is wanted, at
    /// most every [`INTERRUPT_EVERY`].
    fn press_interrupt(&self) {
        if !self.interrupt_wanted.load(Ordering::Relaxed) {
            return;
        }
        let Some(turn) = self.turn.lock().unwrap().clone() else {
            return;
        };
        {
            let mut sent = self.interrupt_sent.lock().unwrap();
            if sent.is_some_and(|t| t.elapsed() < INTERRUPT_EVERY) {
                return;
            }
            *sent = Some(std::time::Instant::now());
        }
        let _ = self.send_interrupt(&turn);
    }

    fn send_interrupt(&self, turn: &str) -> anyhow::Result<()> {
        self.request(
            "turn/interrupt",
            json!({"threadId": self.tid(), "turnId": turn}),
            Pending::Call(oneshot::channel().0),
        )
    }

    fn on_notification(&self, method: &str, params: &Value) {
        // Only this process's thread (a fork's parent may report too), and
        // its subagents' threads.
        if let Some(t) = str_of(params, "threadId")
            && t != self.tid()
        {
            self.on_child(t, method, params);
            return;
        }
        if method.starts_with("item/") {
            // The turn goes on: an interrupt it may have missed again.
            self.press_interrupt();
        }
        match method {
            "turn/started" => {
                if let Some(t) = params.pointer("/turn/id").and_then(Value::as_str) {
                    self.turn_started(t);
                }
            }
            "item/started" => {
                let Some(item) = params.get("item") else {
                    return;
                };
                let id = str_of(item, "id").unwrap_or("").to_string();
                if str_of(item, "type") == Some("fileChange")
                    && let Some(c) = item.get("changes")
                {
                    self.stream
                        .lock()
                        .unwrap()
                        .changes
                        .insert(id.clone(), c.clone());
                }
                if let Some((name, input)) = tool_of_item(item) {
                    let mut st = self.stream.lock().unwrap();
                    self.close_block(&mut st);
                    drop(st);
                    self.emit(AgentEvent::ToolUse { id, name, input });
                }
            }
            "item/agentMessage/delta" => {
                let (Some(item), Some(delta)) = (str_of(params, "itemId"), str_of(params, "delta"))
                else {
                    return;
                };
                if !delta.is_empty() {
                    self.chunk(item, BlockKind::Text, delta.to_string());
                }
            }
            "item/reasoning/summaryTextDelta" => {
                let (Some(item), Some(delta)) = (str_of(params, "itemId"), str_of(params, "delta"))
                else {
                    return;
                };
                let part = params
                    .get("summaryIndex")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                // The record joins a summary's parts with a blank line.
                let mut text = String::new();
                {
                    let mut st = self.stream.lock().unwrap();
                    let last = st.parts.insert(item.to_string(), part);
                    if last.is_some_and(|l| l != part) {
                        text.push_str("\n\n");
                    }
                }
                text.push_str(delta);
                if !text.is_empty() {
                    self.chunk(item, BlockKind::Thinking, text);
                }
            }
            "item/completed" => {
                let Some(item) = params.get("item") else {
                    return;
                };
                self.on_agent_item(item);
                let id = str_of(item, "id").unwrap_or("").to_string();
                let ty = str_of(item, "type").unwrap_or("");
                let mut st = self.stream.lock().unwrap();
                if st.open.as_deref() == Some(id.as_str()) {
                    self.close_block(&mut st);
                }
                st.parts.remove(&id);
                st.changes.remove(&id);
                if ty == "agentMessage"
                    && let Some(t) = str_of(item, "text").filter(|t| !t.trim().is_empty())
                {
                    st.last_text = Some(t.to_string());
                }
                drop(st);
                let role = if tool_of_item(item).is_some() {
                    let status = str_of(item, "status").unwrap_or("completed");
                    let exit = item.get("exitCode").and_then(Value::as_i64);
                    self.emit(AgentEvent::ToolResult {
                        tool_use_id: id,
                        is_error: matches!(status, "failed" | "declined")
                            || exit.is_some_and(|c| c != 0),
                    });
                    "user"
                } else if ty == "userMessage" {
                    "user"
                } else {
                    "assistant"
                };
                // Written to the rollout: the daemon can read it.
                self.emit(AgentEvent::MessageComplete {
                    uuid: None,
                    role: role.into(),
                });
            }
            "turn/completed" => {
                let turn = params.get("turn").unwrap_or(&Value::Null);
                self.turn_ended(turn);
            }
            "serverRequest/resolved" => {
                // Answered without us (the turn ended, a reviewer decided).
                let Some(rpc) = params.get("requestId") else {
                    return;
                };
                let gone: Vec<String> = {
                    let mut a = self.approvals.lock().unwrap();
                    let ids: Vec<String> = a
                        .iter()
                        .filter(|(_, p)| key(&p.rpc_id) == key(rpc))
                        .map(|(k, _)| k.clone())
                        .collect();
                    for k in &ids {
                        a.remove(k);
                    }
                    ids
                };
                for request_id in gone {
                    self.emit(AgentEvent::PermissionCancelled { request_id });
                }
            }
            "error" => {
                if params.get("willRetry").and_then(Value::as_bool) == Some(true) {
                    tracing::debug!("codex will retry: {params}");
                }
            }
            // After each model call: the last call's tokens (cached input
            // included) and the model's window (0.179).
            "thread/tokenUsage/updated" => {
                let u = params.get("tokenUsage").unwrap_or(&Value::Null);
                if let Some(used) = u
                    .pointer("/last/totalTokens")
                    .and_then(Value::as_u64)
                    .filter(|n| *n > 0)
                {
                    let window = u
                        .get("modelContextWindow")
                        .and_then(Value::as_u64)
                        .filter(|n| *n > 0);
                    self.emit(AgentEvent::ContextUsage(burrow_protocol::ContextUsage {
                        used,
                        window,
                    }));
                }
            }
            // The whole plan, each time `update_plan` is called.
            "turn/plan/updated" => self.emit(AgentEvent::Plan(crate::plan::codex(params))),
            "thread/compacted" => self.emit(AgentEvent::MessageComplete {
                uuid: None,
                role: "system".into(),
            }),
            _ => {}
        }
    }

    /// Emits subagent task events (see [`crate::subagents`]).
    fn emit_tasks(&self, evs: impl IntoIterator<Item = Value>) {
        for v in evs {
            self.emit(AgentEvent::Task(v));
        }
    }

    /// A finished item about subagents, of this thread or of a subagent's:
    /// `subAgentActivity` (Codex 0.173+: `agentThreadId`, `agentPath`,
    /// `kind` started / interacted / interrupted / completed) and
    /// `collabAgentToolCall` (`tool` spawnAgent with `receiverThreadIds`,
    /// and `agentsStates` by thread). A subagent's id is its thread's.
    fn on_agent_item(&self, item: &Value) {
        let me = self.tid();
        let mut kids = self.children.lock().unwrap();
        let mut out = Vec::new();
        match str_of(item, "type").unwrap_or("") {
            "subAgentActivity" => {
                let Some(id) = str_of(item, "agentThreadId").filter(|t| *t != me) else {
                    return;
                };
                match str_of(item, "kind").unwrap_or("") {
                    "started" if kids.knows(id) => out.extend(kids.resume(id)),
                    "started" => {
                        let name = short_name(str_of(item, "agentPath").unwrap_or(id));
                        out.push(kids.start(id, &name, None));
                    }
                    "interrupted" => out.extend(kids.end(id, "stopped", None)),
                    "completed" => out.extend(kids.end(id, "completed", None)),
                    _ => {}
                }
            }
            "collabAgentToolCall" => {
                let spawned = str_of(item, "tool") == Some("spawnAgent");
                let ids = item.get("receiverThreadIds").and_then(Value::as_array);
                for id in ids.into_iter().flatten().filter_map(Value::as_str) {
                    if spawned && !kids.knows(id) && id != me {
                        let name = short_name(str_of(item, "prompt").unwrap_or("Subagent"));
                        out.push(kids.start(id, &name, str_of(item, "model")));
                    }
                }
                let states = item.get("agentsStates").and_then(Value::as_object);
                for (id, st) in states.into_iter().flatten() {
                    let status = match str_of(st, "status").unwrap_or("") {
                        "completed" => "completed",
                        "errored" => "failed",
                        "interrupted" | "shutdown" | "notFound" => "stopped",
                        _ => continue,
                    };
                    out.extend(kids.end(id, status, str_of(st, "message")));
                }
            }
            _ => {}
        }
        drop(kids);
        self.emit_tasks(out);
    }

    /// A notification of another thread: when it is a subagent's, what it
    /// does (its tool calls, its reply, its turns) as its task's events.
    fn on_child(&self, thread: &str, method: &str, params: &Value) {
        if !self.children.lock().unwrap().knows(thread) {
            return;
        }
        let mut out = Vec::new();
        match method {
            "turn/started" => {
                if let Some(t) = params.pointer("/turn/id").and_then(Value::as_str) {
                    self.child_turns
                        .lock()
                        .unwrap()
                        .insert(thread.to_string(), t.to_string());
                }
                out.extend(self.children.lock().unwrap().resume(thread));
            }
            "item/started" => {
                let item = params.get("item").unwrap_or(&Value::Null);
                let agents = matches!(
                    str_of(item, "type"),
                    Some("subAgentActivity" | "collabAgentToolCall")
                );
                if let Some((name, input)) = tool_of_item(item).filter(|_| !agents) {
                    let doing = summarize_tool_input(&name, &input);
                    out.extend(self.children.lock().unwrap().tool(thread, &name, &doing));
                }
            }
            "item/completed" => {
                let item = params.get("item").unwrap_or(&Value::Null);
                if str_of(item, "type") == Some("agentMessage")
                    && let Some(t) = str_of(item, "text").filter(|t| !t.trim().is_empty())
                {
                    self.children.lock().unwrap().text(thread, None, t, false);
                }
                // Its own subagents.
                self.on_agent_item(item);
            }
            "turn/completed" => {
                self.child_turns.lock().unwrap().remove(thread);
                let turn = params.get("turn").unwrap_or(&Value::Null);
                let error = turn.pointer("/error/message").and_then(Value::as_str);
                let mut kids = self.children.lock().unwrap();
                match str_of(turn, "status") {
                    Some("failed") => out.extend(kids.end(thread, "failed", error)),
                    Some("interrupted") => out.extend(kids.end(thread, "stopped", None)),
                    _ => {}
                }
            }
            _ => {}
        }
        self.emit_tasks(out);
    }

    /// `turn/completed`: the turn's end, with its status.
    fn turn_ended(&self, turn: &Value) {
        let last_text = {
            let mut st = self.stream.lock().unwrap();
            self.close_block(&mut st);
            st.parts.clear();
            st.changes.clear();
            st.last_text.take()
        };
        *self.turn.lock().unwrap() = None;
        self.interrupt_wanted.store(false, Ordering::Relaxed);
        *self.interrupt_sent.lock().unwrap() = None;
        self.in_turn.store(false, Ordering::Relaxed);
        self.withdraw_approvals();
        let status = str_of(turn, "status").unwrap_or("completed");
        let error = turn
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_string);
        let (is_error, result) = match status {
            "failed" => (
                true,
                Some(error.unwrap_or_else(|| "The turn failed.".into())),
            ),
            "interrupted" => (false, None),
            _ => (false, last_text),
        };
        self.emit(AgentEvent::TurnComplete {
            is_error,
            subtype: status.to_string(),
            result,
            cost_usd: None,
        });
    }

    fn on_request(&self, method: &str, id: Value, params: &Value) {
        let kind = match method {
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                ApprovalKind::Decision
            }
            "item/permissions/requestApproval" => ApprovalKind::Permissions,
            "execCommandApproval" | "applyPatchApproval" => ApprovalKind::Legacy,
            "item/tool/requestUserInput" => {
                self.on_questions(id, params);
                return;
            }
            "mcpServer/elicitation/request" if is_mcp_tool_approval(params) => {
                ApprovalKind::McpTool
            }
            "mcpServer/elicitation/request" => {
                // Another server's form: none to show, decline, and the
                // agent goes on.
                let _ = self.write(json!({
                    "id": id,
                    "result": {"action": "decline", "content": null, "_meta": null},
                }));
                return;
            }
            _ => {
                // Dynamic tools, token refreshes: not offered.
                let _ = self.write(json!({
                    "id": id,
                    "error": {"code": -32601, "message": format!("burrow does not handle {method}")},
                }));
                return;
            }
        };
        let item_id = str_of(params, "itemId")
            .or_else(|| str_of(params, "callId"))
            .map(str::to_string);
        let reason = params.get("reason").cloned().unwrap_or(Value::Null);
        let (tool, input) = match method {
            "item/commandExecution/requestApproval" | "execCommandApproval" => {
                let cmd = match params.get("command") {
                    Some(Value::String(s)) => unwrap_shell(s),
                    Some(c) => super::rollout::command_text(c),
                    None => String::new(),
                };
                (
                    "shell",
                    json!({"command": cmd, "cwd": params.get("cwd"), "reason": reason}),
                )
            }
            "item/fileChange/requestApproval" | "applyPatchApproval" => {
                let changes = item_id
                    .as_ref()
                    .and_then(|i| self.stream.lock().unwrap().changes.get(i).cloned())
                    .or_else(|| params.get("fileChanges").cloned())
                    .unwrap_or(Value::Null);
                let paths = change_paths(&changes);
                (
                    "apply_patch",
                    json!({"path": paths.join(", "), "files": paths, "reason": reason, "grant_root": params.get("grantRoot")}),
                )
            }
            "mcpServer/elicitation/request" => {
                // Named as the tool call itself is (`rollout::tool_of`).
                let meta = params.get("_meta").unwrap_or(&Value::Null);
                let tool = format!(
                    "mcp__{}__{}",
                    str_of(params, "serverName").unwrap_or("mcp"),
                    str_of(meta, "tool_name").unwrap_or("tool")
                );
                let input = meta.get("tool_params").cloned().unwrap_or(json!({}));
                let message = str_of(params, "message").filter(|m| !m.is_empty());
                let n = self.next_id.fetch_add(1, Ordering::Relaxed);
                let request_id = format!("codex-perm-{n}");
                self.approvals.lock().unwrap().insert(
                    request_id.clone(),
                    Approval {
                        rpc_id: id,
                        kind,
                        asked: Value::Null,
                    },
                );
                self.emit(AgentEvent::PermissionRequest {
                    request_id,
                    tool,
                    input,
                    tool_use_id: None,
                    context: burrow_protocol::PermissionContext {
                        intention: message.map(str::to_string),
                        ..Default::default()
                    },
                });
                return;
            }
            _ => (
                "permissions",
                json!({"reason": reason, "permissions": params.get("permissions")}),
            ),
        };
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("codex-perm-{n}");
        self.approvals.lock().unwrap().insert(
            request_id.clone(),
            Approval {
                rpc_id: id,
                kind,
                asked: params.get("permissions").cloned().unwrap_or(json!({})),
            },
        );
        self.emit(AgentEvent::PermissionRequest {
            request_id,
            tool: tool.into(),
            input,
            tool_use_id: item_id,
            context: burrow_protocol::PermissionContext {
                intention: reason
                    .as_str()
                    .filter(|r| !r.is_empty())
                    .map(str::to_string),
                ..Default::default()
            },
        });
    }

    /// `request_user_input`'s questions → Burrow's questions card (as
    /// `AskUserQuestion`, one choice each, "Other" always offered).
    fn on_questions(&self, id: Value, params: &Value) {
        let asked: Vec<&Value> = params
            .get("questions")
            .and_then(Value::as_array)
            .map(|q| q.iter().collect())
            .unwrap_or_default();
        let mut ids = Vec::new();
        let mut questions = Vec::new();
        for q in asked {
            let (Some(qid), Some(text)) = (str_of(q, "id"), str_of(q, "question")) else {
                continue;
            };
            let options: Vec<Value> = q
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|o| {
                    json!({
                        "label": str_of(o, "label").unwrap_or(""),
                        "description": str_of(o, "description").unwrap_or(""),
                    })
                })
                .collect();
            let mut card = json!({"question": text, "options": options, "multiSelect": false});
            if let Some(h) = str_of(q, "header").filter(|h| !h.is_empty()) {
                card["header"] = json!(h);
            }
            ids.push((qid.to_string(), text.to_string()));
            questions.push(card);
        }
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("codex-perm-{n}");
        let approval = Approval {
            rpc_id: id,
            kind: ApprovalKind::Questions(ids),
            asked: Value::Null,
        };
        if questions.is_empty() {
            let _ = self.answer(&approval, Answer::Deny);
            return;
        }
        self.approvals
            .lock()
            .unwrap()
            .insert(request_id.clone(), approval);
        self.emit(AgentEvent::PermissionRequest {
            request_id,
            tool: "AskUserQuestion".into(),
            input: json!({ "questions": questions }),
            tool_use_id: str_of(params, "itemId").map(str::to_string),
            context: Default::default(),
        });
    }

    /// Answers approval request `a`: allow, deny, or cancel (deny and stop
    /// the turn).
    fn answer(&self, a: &Approval, answer: Answer) -> anyhow::Result<()> {
        let result = match a.kind {
            ApprovalKind::Decision => json!({"decision": match answer {
                Answer::Allow => "accept",
                Answer::Deny => "decline",
                Answer::Cancel => "cancel",
            }}),
            ApprovalKind::Permissions => match answer {
                Answer::Allow => json!({"permissions": a.asked, "scope": "turn"}),
                _ => json!({"permissions": {}, "scope": "turn"}),
            },
            ApprovalKind::Legacy => json!({"decision": match answer {
                Answer::Allow => "approved",
                Answer::Deny => "denied",
                Answer::Cancel => "abort",
            }}),
            // Skipped or cancelled: no answers.
            ApprovalKind::Questions(_) => json!({"answers": {}}),
            // Decline: "user rejected", the turn goes on. Cancel: abort.
            ApprovalKind::McpTool => match answer {
                Answer::Allow => json!({"action": "accept", "content": null, "_meta": null}),
                Answer::Deny => json!({"action": "decline", "content": null, "_meta": null}),
                Answer::Cancel => json!({
                    "action": "cancel",
                    "content": null,
                    "_meta": {"codex_approval_cancellation_reason": "interrupted"},
                }),
            },
        };
        self.write(json!({"id": a.rpc_id, "result": result}))
    }

    /// Withdraws every waiting approval from the UI (the turn is over).
    fn withdraw_approvals(&self) {
        let waiting: Vec<String> = self
            .approvals
            .lock()
            .unwrap()
            .drain()
            .map(|(k, _)| k)
            .collect();
        for request_id in waiting {
            self.emit(AgentEvent::PermissionCancelled { request_id });
        }
    }

    /// Fails every outstanding call when the process is gone.
    fn fail_pending(&self) {
        let pending: Vec<Pending> = self
            .pending
            .lock()
            .unwrap()
            .drain()
            .map(|(_, p)| p)
            .collect();
        for p in pending {
            match p {
                Pending::Call(tx) => {
                    let _ = tx.send(Err(RpcError {
                        code: -1,
                        message: "the Codex process exited".into(),
                    }));
                }
                Pending::TurnStart => {}
            }
        }
    }
}

/// Whether an `mcpServer/elicitation/request` is Codex asking to run an MCP
/// tool: an empty form marked `codex_approval_kind: "mcp_tool_call"`.
fn is_mcp_tool_approval(params: &Value) -> bool {
    params
        .pointer("/_meta/codex_approval_kind")
        .and_then(Value::as_str)
        == Some("mcp_tool_call")
        && params.get("mode").and_then(Value::as_str) == Some("form")
        && params
            .pointer("/requestedSchema/properties")
            .and_then(Value::as_object)
            .is_none_or(|p| p.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Allow,
    Deny,
    Cancel,
}

/// `turn/start`'s input: the text, and images as local files.
pub fn turn_input(prompt: &Prompt) -> Vec<Value> {
    let mut input = vec![json!({"type": "text", "text": prompt.text, "text_elements": []})];
    for i in &prompt.images {
        input.push(json!({"type": "localImage", "path": i.path}));
    }
    input
}

/// `turn/steer`'s parameters: `turn` must still be the running turn.
pub fn steer_params(thread: &str, turn: &str, prompt: &Prompt) -> Value {
    json!({"threadId": thread, "expectedTurnId": turn, "input": turn_input(prompt)})
}

/// The `turn/start` overrides that take a thread from permissions `from`
/// to `to`: `approvalPolicy`, `approvalsReviewer` and `sandboxPolicy` (a
/// policy object there, where opening a thread takes the mode's name).
pub fn permission_overrides(
    from: &Permissions,
    to: &Permissions,
) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    if let Some(a) = to
        .approval_policy
        .filter(|_| to.approval_policy != from.approval_policy)
    {
        m.insert("approvalPolicy".into(), json!(a));
    }
    if let Some(r) = to.reviewer.filter(|_| to.reviewer != from.reviewer) {
        m.insert("approvalsReviewer".into(), json!(r));
    }
    if let Some(s) = to.sandbox.filter(|_| to.sandbox != from.sandbox) {
        let kind = match s {
            "read-only" => "readOnly",
            "danger-full-access" => "dangerFullAccess",
            _ => "workspaceWrite",
        };
        m.insert("sandboxPolicy".into(), json!({ "type": kind }));
    }
    m
}

/// The thread-opening parameters every way of opening shares.
fn open_params(cwd: &str, options: &ThreadOptions) -> serde_json::Map<String, Value> {
    let mut p = serde_json::Map::new();
    p.insert("cwd".into(), json!(cwd));
    if let Some(m) = &options.model {
        p.insert("model".into(), json!(m));
    }
    let perms = &options.permissions;
    if let Some(a) = perms.approval_policy {
        p.insert("approvalPolicy".into(), json!(a));
    }
    if let Some(s) = perms.sandbox {
        p.insert("sandbox".into(), json!(s));
    }
    if let Some(r) = perms.reviewer {
        p.insert("approvalsReviewer".into(), json!(r));
    }
    // Codex 0.179 offers `update_plan` only when asked: the plan it keeps
    // with it is the plan panel's (`turn/plan/updated`).
    let mut config = serde_json::Map::new();
    config.insert("tools.update_plan.enabled".into(), json!(true));
    if let Some(e) = &options.effort {
        config.insert("model_reasoning_effort".into(), json!(e));
    }
    p.insert("config".into(), Value::Object(config));
    p
}

pub struct AppServerControl {
    shared: Arc<Shared>,
}

impl AppServerControl {
    fn option_id(&self) -> String {
        let n = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        format!("{OPTION_REQUEST_PREFIX}{n}")
    }

    /// Answers a live option change at once: Codex takes model and effort
    /// with the next `turn/start`.
    fn answered(&self, error: Option<String>) -> String {
        let id = self.option_id();
        self.shared.emit(AgentEvent::OptionAnswered {
            request_id: id.clone(),
            error,
        });
        id
    }
}

impl SessionControl for AppServerControl {
    fn send_user(&self, text: &str) -> anyhow::Result<()> {
        self.send_prompt(&Prompt::text(text))
    }

    fn send_prompt(&self, prompt: &Prompt) -> anyhow::Result<()> {
        let opts = self.shared.options.lock().unwrap().clone();
        let mut params = json!({
            "threadId": self.shared.tid(),
            "input": turn_input(prompt),
        });
        if let Some(m) = &opts.model {
            params["model"] = json!(m);
        }
        if let Some(e) = &opts.effort {
            params["effort"] = json!(e);
        }
        let overrides = std::mem::take(&mut *self.shared.permission_overrides.lock().unwrap());
        for (k, v) in overrides {
            params[k] = v;
        }
        self.shared.stream.lock().unwrap().last_text = None;
        self.shared.in_turn.store(true, Ordering::Relaxed);
        let r = self
            .shared
            .request("turn/start", params, Pending::TurnStart);
        if r.is_err() {
            self.shared.in_turn.store(false, Ordering::Relaxed);
        }
        r
    }

    fn can_steer(&self) -> bool {
        true
    }

    /// `turn/steer` into the running turn (verified on 0.179): the input
    /// becomes a `userMessage` item of that turn, which the model reads at
    /// its next step. It fails ("no active turn to steer") once the turn
    /// has ended, and for a turn that takes none (a review, a compaction).
    fn steer<'a>(&'a self, prompt: &'a Prompt) -> crate::Steering<'a> {
        Box::pin(async move {
            let turn = self.shared.turn.lock().unwrap().clone();
            let Some(turn) = turn else {
                anyhow::bail!("no Codex turn to steer");
            };
            let params = steer_params(&self.shared.tid(), &turn, prompt);
            tokio::time::timeout(STEER_TIMEOUT, self.shared.call("turn/steer", params))
                .await
                .map_err(|_| anyhow::anyhow!("Codex did not answer turn/steer in time"))??;
            Ok(())
        })
    }

    fn interrupt(&self) -> anyhow::Result<()> {
        let turn = self.shared.turn.lock().unwrap().clone();
        let waiting: Vec<(String, Approval)> =
            self.shared.approvals.lock().unwrap().drain().collect();
        for (request_id, a) in waiting {
            let _ = self.shared.answer(&a, Answer::Cancel);
            self.shared
                .emit(AgentEvent::PermissionCancelled { request_id });
        }
        if turn.is_none() && !self.shared.in_turn.load(Ordering::Relaxed) {
            return Ok(()); // nothing runs
        }
        // Without the turn's id (`turn/start` hasn't answered) it goes out
        // once known.
        self.shared.interrupt_wanted.store(true, Ordering::Relaxed);
        *self.shared.interrupt_sent.lock().unwrap() = None;
        self.shared.press_interrupt();
        Ok(())
    }

    /// A subagent's running turn is interrupted (`turn/interrupt` on its
    /// thread); Codex then reports it `interrupted`.
    fn stop_task(&self, task: &str) -> anyhow::Result<()> {
        let turn = self.shared.child_turns.lock().unwrap().get(task).cloned();
        let Some(turn) = turn else {
            anyhow::bail!("this subagent isn't running a turn");
        };
        self.shared.request(
            "turn/interrupt",
            json!({"threadId": task, "turnId": turn}),
            Pending::Call(oneshot::channel().0),
        )
    }

    fn answer_permission(&self, request_id: &str, answer: PermissionAnswer) -> anyhow::Result<()> {
        let a = self
            .shared
            .approvals
            .lock()
            .unwrap()
            .remove(request_id)
            .ok_or_else(|| anyhow::anyhow!("no permission request {request_id}"))?;
        if let (ApprovalKind::Questions(ids), PermissionAnswer::Allow { updated_input }) =
            (&a.kind, &answer)
        {
            let given = updated_input.get("answers").and_then(Value::as_object);
            let answers: serde_json::Map<String, Value> = ids
                .iter()
                .filter_map(|(id, question)| {
                    let a = given?.get(question)?.as_str()?.trim();
                    (!a.is_empty()).then(|| (id.clone(), json!({"answers": [a]})))
                })
                .collect();
            return self
                .shared
                .write(json!({"id": a.rpc_id, "result": {"answers": answers}}));
        }
        // A decision only: a deny message or edited input can't be passed on.
        let answer = match answer {
            PermissionAnswer::Allow { .. } => Answer::Allow,
            PermissionAnswer::Deny { .. } => Answer::Deny,
        };
        self.shared.answer(&a, answer)
    }

    fn set_model(&self, model: &str) -> anyhow::Result<String> {
        self.shared.options.lock().unwrap().model = Some(model.to_string());
        Ok(self.answered(None))
    }

    fn apply_settings(&self, settings: Value) -> anyhow::Result<String> {
        if let Some(effort) = settings.get("effortLevel") {
            // No effort is "as it was": a running thread keeps the last one.
            self.shared.options.lock().unwrap().effort = effort.as_str().map(str::to_string);
            return Ok(self.answered(None));
        }
        let error = match settings.get("ultracode") {
            Some(Value::Bool(true)) => {
                Some("Codex has no ultracode mode (it is a Claude Code feature)".into())
            }
            _ => None,
        };
        Ok(self.answered(error))
    }

    /// Codex takes a permission mode with the next `turn/start`, as model
    /// and effort: only what differs from what the thread runs with, so an
    /// unchanged sandbox keeps the extras `config.toml` gives it (network
    /// access, writable roots).
    fn set_permission_mode(&self, mode: &str) -> anyhow::Result<Vec<String>> {
        let want = super::permissions(Some(mode));
        let mut opts = self.shared.options.lock().unwrap();
        let mut overrides = self.shared.permission_overrides.lock().unwrap();
        overrides.extend(permission_overrides(&opts.permissions, &want));
        opts.permissions = want;
        Ok(vec![self.answered(None)])
    }

    /// `thread/revert` to just before the turn of user message `target`.
    fn rewind(&self, target: &str, last_seen: Option<&str>) -> anyhow::Result<String> {
        let id = self.option_id();
        let shared = self.shared.clone();
        let (target, last_seen) = (target.to_string(), last_seen.map(str::to_string));
        let request_id = id.clone();
        tokio::spawn(async move {
            let error = rewind(&shared, &target, last_seen.as_deref())
                .await
                .err()
                .map(|e| format!("{e:#}"));
            shared.emit(AgentEvent::RewindAnswered { request_id, error });
        });
        Ok(id)
    }

    fn shutdown(&self) {
        // Closing stdin ends `codex app-server`; kill it if it lingers.
        self.shared.stdin_tx.lock().unwrap().take();
        if let Some(k) = self.shared.kill_tx.lock().unwrap().take() {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let _ = k.send(());
            });
        }
    }
}

/// The turns of the thread, oldest first, with their items.
async fn turns(shared: &Shared) -> anyhow::Result<Vec<Value>> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..100 {
        let mut params = json!({"threadId": shared.tid(), "sortDirection": "asc", "itemsView": "full", "limit": 100});
        if let Some(c) = &cursor {
            params["cursor"] = json!(c);
        }
        let r = shared.call("thread/turns/list", params).await?;
        out.extend(
            r.get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        );
        match r.get("nextCursor").and_then(Value::as_str) {
            Some(c) if !c.is_empty() => cursor = Some(c.to_string()),
            _ => break,
        }
    }
    Ok(out)
}

/// The id of the turn holding user message `uuid`: an item of the
/// app-server's, or a legacy record's `<turn id>:<n>`.
fn turn_holding(turns: &[Value], uuid: &str) -> Option<String> {
    let holds = |t: &Value| {
        t.get("items")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(|i| str_of(i, "id") == Some(uuid)))
    };
    if let Some(t) = turns.iter().find(|t| holds(t)) {
        return str_of(t, "id").map(str::to_string);
    }
    let (turn, _) = uuid.rsplit_once(super::rollout::PART_SEP)?;
    turns
        .iter()
        .any(|t| str_of(t, "id") == Some(turn))
        .then(|| turn.to_string())
}

async fn rewind(shared: &Shared, target: &str, last_seen: Option<&str>) -> anyhow::Result<()> {
    if shared.turn.lock().unwrap().is_some() {
        anyhow::bail!("a turn is running");
    }
    let turns = turns(shared).await?;
    let turn = turn_holding(&turns, target)
        .ok_or_else(|| anyhow::anyhow!("Codex has no turn with message {target}"))?;
    // Refuse when the thread went on beyond what the user has seen (a
    // prompt from another client).
    if let Some(seen) = last_seen
        && let Some(seen_turn) = turn_holding(&turns, seen)
    {
        let last = turns.last().and_then(|t| str_of(t, "id"));
        if last != Some(seen_turn.as_str()) {
            anyhow::bail!("the conversation went on since it was shown here");
        }
    }
    shared
        .call(
            "thread/revert",
            json!({"threadId": shared.tid(), "beforeTurnId": turn}),
        )
        .await?;
    Ok(())
}

/// Starts `codex app-server`, opens the thread and applies its options.
pub async fn launch(plan: LaunchPlan) -> anyhow::Result<LiveSession> {
    let LaunchPlan {
        mut cmd,
        cwd,
        open,
        options,
    } = plan;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(&cwd)
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to start codex: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
    let (kill_tx, kill_rx) = oneshot::channel::<()>();

    tokio::spawn(async move {
        while let Some(mut line) = stdin_rx.recv().await {
            line.push('\n');
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
    });

    let tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let tail_w = tail.clone();
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            tracing::debug!(target: "codex::stderr", "{l}");
            let mut t = tail_w.lock().unwrap();
            if t.len() == STDERR_TAIL_LINES {
                t.pop_front();
            }
            t.push_back(l);
        }
    });

    let shared = Arc::new(Shared {
        stdin_tx: Mutex::new(Some(stdin_tx)),
        kill_tx: Mutex::new(Some(kill_tx)),
        ev_tx: ev_tx.clone(),
        thread_id: Mutex::new(String::new()),
        next_id: AtomicU64::new(1),
        pending: Mutex::new(HashMap::new()),
        approvals: Mutex::new(HashMap::new()),
        turn: Mutex::new(None),
        interrupt_wanted: AtomicBool::new(false),
        interrupt_sent: Mutex::new(None),
        in_turn: AtomicBool::new(false),
        stream: Mutex::new(Stream::default()),
        options: Mutex::new(options.clone()),
        permission_overrides: Mutex::default(),
        children: Mutex::default(),
        child_turns: Mutex::default(),
    });

    let reader_shared = shared.clone();
    let reader = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            reader_shared.on_line(&l);
        }
        reader_shared.fail_pending();
    });

    let sup_shared = shared.clone();
    tokio::spawn(async move {
        let status = tokio::select! {
            s = child.wait() => s.ok(),
            _ = kill_rx => {
                let _ = child.start_kill();
                child.wait().await.ok()
            }
        };
        let _ = reader.await;
        let _ = tokio::time::timeout(Duration::from_millis(500), stderr_task).await;
        sup_shared.stdin_tx.lock().unwrap().take();
        let stderr_tail = tail
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        let _ = ev_tx.send(AgentEvent::Exited {
            code: status.and_then(|s| s.code()),
            stderr_tail,
        });
    });

    let control = Arc::new(AppServerControl {
        shared: shared.clone(),
    });
    match handshake(&shared, &cwd, open, &options).await {
        Ok(()) => Ok(LiveSession {
            session_id: shared.tid(),
            control,
            events: ev_rx,
        }),
        Err(e) => {
            control.shutdown();
            Err(e)
        }
    }
}

async fn handshake(
    shared: &Arc<Shared>,
    cwd: &std::path::Path,
    open: Open,
    options: &ThreadOptions,
) -> anyhow::Result<()> {
    shared
        .call(
            "initialize",
            json!({
                "clientInfo": {"name": "burrow", "title": "Burrow", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {
                    "experimentalApi": false,
                    "requestAttestation": false,
                    "optOutNotificationMethods": OPT_OUT,
                },
            }),
        )
        .await
        .map_err(|e| anyhow::anyhow!("codex app-server did not start: {e}"))?;
    shared.write(json!({"method": "initialized"}))?;
    let cwd = cwd.to_string_lossy().into_owned();
    let mut params = open_params(&cwd, options);
    let (method, what) = match &open {
        Open::New => ("thread/start", "start a thread".to_string()),
        Open::Resume(id) => {
            params.insert("threadId".into(), json!(id));
            params.insert("excludeTurns".into(), json!(true));
            ("thread/resume", format!("open thread {id}"))
        }
        Open::Fork {
            parent,
            last_turn,
            ephemeral,
        } => {
            params.insert("threadId".into(), json!(parent));
            if let Some(t) = last_turn {
                params.insert("lastTurnId".into(), json!(t));
            }
            if *ephemeral {
                params.insert("ephemeral".into(), json!(true));
            }
            params.insert("excludeTurns".into(), json!(true));
            ("thread/fork", format!("fork thread {parent}"))
        }
    };
    let r = shared
        .call(method, Value::Object(params))
        .await
        .map_err(|e| anyhow::anyhow!("Codex could not {what}: {e}"))?;
    let thread_id = r
        .pointer("/thread/id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("{method} returned no thread id"))?
        .to_string();
    *shared.thread_id.lock().unwrap() = thread_id.clone();
    shared.emit(AgentEvent::SessionIdAssigned {
        session_id: thread_id,
        model: str_of(&r, "model").map(str::to_string),
        permission_mode: None,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `Shared` without a process: what it writes goes to `out`.
    fn shared() -> (
        Arc<Shared>,
        mpsc::UnboundedReceiver<AgentEvent>,
        mpsc::UnboundedReceiver<String>,
    ) {
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();
        let s = Arc::new(Shared {
            stdin_tx: Mutex::new(Some(stdin_tx)),
            kill_tx: Mutex::new(None),
            ev_tx,
            thread_id: Mutex::new("T".into()),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            approvals: Mutex::new(HashMap::new()),
            turn: Mutex::new(None),
            interrupt_wanted: AtomicBool::new(false),
            interrupt_sent: Mutex::new(None),
            in_turn: AtomicBool::new(false),
            stream: Mutex::new(Stream::default()),
            options: Mutex::new(ThreadOptions::default()),
            permission_overrides: Mutex::default(),
            children: Mutex::default(),
            child_turns: Mutex::default(),
        });
        (s, ev_rx, stdin_rx)
    }

    fn drain<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> Vec<T> {
        let mut out = Vec::new();
        while let Ok(e) = rx.try_recv() {
            out.push(e);
        }
        out
    }

    /// `turn/steer` as Codex 0.179 answered it: the turn's id, or an error
    /// once the turn has ended.
    #[tokio::test]
    async fn steering_goes_into_the_running_turn() {
        let (s, _ev, mut out) = shared();
        let control = AppServerControl { shared: s.clone() };
        assert!(control.can_steer());
        let p = Prompt::text("also this");
        // No turn known yet: refused without asking.
        assert!(control.steer(&p).await.is_err());
        assert!(drain(&mut out).is_empty());
        s.on_line(
            &json!({"method": "turn/started", "params": {"threadId": "T", "turn": {"id": "turn-1", "status": "inProgress"}}})
                .to_string(),
        );
        for (reply, ok) in [
            (json!({"result": {"turnId": "turn-1"}}), true),
            (
                json!({"error": {"code": -32600, "message": "no active turn to steer"}}),
                false,
            ),
        ] {
            let answer = async {
                let sent: Value = serde_json::from_str(&out.recv().await.unwrap()).unwrap();
                let mut r = reply.clone();
                r["id"] = sent["id"].clone();
                s.on_line(&r.to_string());
                sent
            };
            let (r, sent) = tokio::join!(control.steer(&p), answer);
            assert_eq!(sent["method"], "turn/steer");
            assert_eq!(
                sent["params"],
                json!({"threadId": "T", "expectedTurnId": "turn-1", "input": [{"type": "text", "text": "also this", "text_elements": []}]})
            );
            assert_eq!(r.is_ok(), ok, "{r:?}");
        }
    }

    #[test]
    fn the_plan_comes_with_each_update_and_update_plan_is_offered() {
        let (s, mut ev, _out) = shared();
        // Codex 0.179's notification, as sent.
        s.on_line(&json!({"method": "turn/plan/updated", "params": {"threadId": "T", "turnId": "U", "explanation": null, "plan": [{"step": "Say hello", "status": "completed"}, {"step": "Say bye", "status": "inProgress"}]}}).to_string());
        s.on_line(&json!({"method": "turn/plan/updated", "params": {"threadId": "OTHER", "turnId": "V", "plan": []}}).to_string());
        let plans: Vec<_> = drain(&mut ev)
            .into_iter()
            .filter_map(|e| match e {
                AgentEvent::Plan(p) => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0][1].status, burrow_protocol::PlanStatus::InProgress);
        assert!(!OPT_OUT.contains(&"turn/plan/updated"));
        let p = open_params("/w", &ThreadOptions::default());
        assert_eq!(p["config"]["tools.update_plan.enabled"], true);
    }

    #[tokio::test]
    async fn a_turn_streams_tools_and_text() {
        let (s, mut ev, mut out) = shared();
        let control = AppServerControl { shared: s.clone() };
        control.send_user("hi").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(sent["method"], "turn/start");
        assert_eq!(sent["params"]["input"][0]["text"], "hi");
        let lines = [
            json!({"id": sent["id"], "result": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
            json!({"method": "item/reasoning/summaryTextDelta", "params": {"threadId": "T", "itemId": "rs_1", "delta": "Plan", "summaryIndex": 0}}),
            json!({"method": "item/reasoning/summaryTextDelta", "params": {"threadId": "T", "itemId": "rs_1", "delta": "More", "summaryIndex": 1}}),
            json!({"method": "item/started", "params": {"threadId": "T", "item": {"type": "commandExecution", "id": "exec-1", "command": "/bin/zsh -lc 'ls'", "cwd": "/w", "status": "inProgress"}}}),
            json!({"method": "item/completed", "params": {"threadId": "T", "item": {"type": "commandExecution", "id": "exec-1", "command": "/bin/zsh -lc 'ls'", "status": "completed", "exitCode": 1}}}),
            json!({"method": "item/agentMessage/delta", "params": {"threadId": "T", "itemId": "msg_1", "delta": "Do"}}),
            json!({"method": "item/agentMessage/delta", "params": {"threadId": "OTHER", "itemId": "msg_9", "delta": "x"}}),
            json!({"method": "item/agentMessage/delta", "params": {"threadId": "T", "itemId": "msg_1", "delta": "ne"}}),
            json!({"method": "item/completed", "params": {"threadId": "T", "item": {"type": "agentMessage", "id": "msg_1", "text": "Done"}}}),
            json!({"method": "turn/completed", "params": {"threadId": "T", "turn": {"id": "turn-1", "status": "completed"}}}),
        ];
        for l in lines {
            s.on_line(&l.to_string());
        }
        let evs = drain(&mut ev);
        let thinking: String = evs
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ThinkingDelta { text, api_id, .. } if api_id == "rs_1" => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(thinking, "Plan\n\nMore");
        assert!(evs.contains(&AgentEvent::ToolUse {
            id: "exec-1".into(),
            name: "shell".into(),
            input: json!({"command": "ls", "cwd": "/w"}),
        }));
        assert!(evs.contains(&AgentEvent::ToolResult {
            tool_use_id: "exec-1".into(),
            is_error: true,
        }));
        let text: String = evs
            .iter()
            .filter_map(|e| match e {
                AgentEvent::TextDelta { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Done");
        assert!(evs.contains(&AgentEvent::BlockStart {
            api_id: "msg_1".into(),
            index: ITEM_BLOCK,
            kind: BlockKind::Text,
        }));
        assert_eq!(
            evs.last(),
            Some(&AgentEvent::TurnComplete {
                is_error: false,
                subtype: "completed".into(),
                result: Some("Done".into()),
                cost_usd: None,
            })
        );
        assert_eq!(*s.turn.lock().unwrap(), None);
    }

    /// A subagent as Codex 0.179 reports it (captured): its
    /// `subAgentActivity` items on this thread, its own turn and items on
    /// its thread. It becomes a task; its turn can be stopped.
    #[tokio::test]
    async fn subagents_become_tasks() {
        let (s, mut ev, mut out) = shared();
        let control = AppServerControl { shared: s.clone() };
        let item = |thread: &str, item: Value| json!({"method": "item/completed", "params": {"threadId": thread, "turnId": "turn-1", "item": item}});
        let lines = [
            item(
                "T",
                json!({"type": "subAgentActivity", "model": "gpt-6-luna", "reasoningEffort": "low", "id": "call_e1", "kind": "started", "agentThreadId": "C1", "agentPath": "/root/echo_sub", "startedAtMs": 1, "completedAtMs": 1}),
            ),
            json!({"method": "turn/started", "params": {"threadId": "C1", "turn": {"id": "turn-c1", "rootTurnId": "turn-1", "status": "inProgress"}}}),
            json!({"method": "item/started", "params": {"threadId": "C1", "turnId": "turn-c1", "item": {"type": "commandExecution", "id": "exec-6", "command": "/usr/bin/zsh -lc 'echo hello-from-sub'", "cwd": "/w", "status": "inProgress"}}}),
            // Not a subagent's: ignored.
            json!({"method": "item/started", "params": {"threadId": "OTHER", "item": {"type": "commandExecution", "id": "exec-7", "command": "ls", "status": "inProgress"}}}),
            item(
                "C1",
                json!({"type": "subAgentActivity", "id": "call_39", "kind": "interacted", "agentThreadId": "T", "agentPath": "/root"}),
            ),
            item(
                "C1",
                json!({"type": "agentMessage", "id": "msg_06", "text": "hello-from-sub", "phase": "final_answer"}),
            ),
            json!({"method": "turn/completed", "params": {"threadId": "C1", "turn": {"id": "turn-c1", "status": "completed"}}}),
            item(
                "T",
                json!({"type": "subAgentActivity", "id": "subagent-completed-turn-c1", "kind": "completed", "agentThreadId": "C1", "agentPath": "/root/echo_sub"}),
            ),
        ];
        for l in lines {
            s.on_line(&l.to_string());
        }
        let mut book = crate::claude::tasks::TaskBook::default();
        for e in drain(&mut ev) {
            if let AgentEvent::Task(v) = e {
                book.apply(&v, 1_000);
            }
        }
        let tasks = book.list();
        assert_eq!(tasks.len(), 1);
        let t = &tasks[0];
        assert_eq!((t.id.as_str(), t.name.as_str()), ("C1", "echo_sub"));
        assert_eq!(t.kind, burrow_protocol::TaskKind::Agent);
        assert_eq!(t.status, burrow_protocol::TaskStatus::Completed);
        assert_eq!(t.summary.as_deref(), Some("hello-from-sub"));
        assert_eq!(t.tool_uses, 1);

        // Asked again, it runs another turn: stopping it interrupts that.
        assert!(control.stop_task("C1").is_err(), "no turn runs");
        s.on_line(&item("T", json!({"type": "subAgentActivity", "id": "call_5", "kind": "interacted", "agentThreadId": "C1", "agentPath": "/root/echo_sub"})).to_string());
        s.on_line(&json!({"method": "turn/started", "params": {"threadId": "C1", "turn": {"id": "turn-c2"}}}).to_string());
        drain(&mut out);
        control.stop_task("C1").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(sent["method"], "turn/interrupt");
        assert_eq!(
            sent["params"],
            json!({"threadId": "C1", "turnId": "turn-c2"})
        );
        s.on_line(&json!({"method": "turn/completed", "params": {"threadId": "C1", "turn": {"id": "turn-c2", "status": "interrupted"}}}).to_string());
        for e in drain(&mut ev) {
            if let AgentEvent::Task(v) = e {
                book.apply(&v, 2_000);
            }
        }
        assert_eq!(book.list()[0].status, burrow_protocol::TaskStatus::Stopped);
    }

    #[tokio::test]
    async fn mcp_tool_approvals_are_asked() {
        let (s, mut ev, mut out) = shared();
        let control = AppServerControl { shared: s.clone() };
        let ask = |id: u64| {
            json!({"method": "mcpServer/elicitation/request", "id": id, "params": {
                "threadId": "T", "turnId": "turn-1", "serverName": "leafen",
                "mode": "form", "message": "Allow the leafen MCP server to run tool \"notion-create-pages\"?",
                "requestedSchema": {"type": "object", "properties": {}},
                "_meta": {"codex_approval_kind": "mcp_tool_call", "persist": ["session", "always"],
                          "tool_name": "notion-create-pages", "tool_params": {"title": "Hi"}},
            }})
            .to_string()
        };
        let request = |ev: &mut mpsc::UnboundedReceiver<AgentEvent>| {
            drain(ev)
                .into_iter()
                .find_map(|e| match e {
                    AgentEvent::PermissionRequest {
                        request_id,
                        tool,
                        input,
                        context,
                        ..
                    } => Some((request_id, tool, input, context.intention)),
                    _ => None,
                })
                .unwrap()
        };
        s.on_line(&ask(5));
        let (rid, tool, input, why) = request(&mut ev);
        assert_eq!(tool, "mcp__leafen__notion-create-pages");
        assert_eq!(input, json!({"title": "Hi"}));
        assert!(why.unwrap().contains("notion-create-pages"));
        assert!(drain(&mut out).is_empty(), "waits for the user");
        control
            .answer_permission(
                &rid,
                PermissionAnswer::Allow {
                    updated_input: Value::Null,
                },
            )
            .unwrap();
        let reply: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(
            reply,
            json!({"id": 5, "result": {"action": "accept", "content": null, "_meta": null}})
        );

        s.on_line(&ask(6));
        let (rid, ..) = request(&mut ev);
        control
            .answer_permission(
                &rid,
                PermissionAnswer::Deny {
                    message: String::new(),
                },
            )
            .unwrap();
        let reply: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(reply["result"]["action"], "decline");

        s.on_line(&ask(7));
        request(&mut ev);
        control.interrupt().unwrap();
        let reply: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(reply["result"]["action"], "cancel");

        // A server's own form is still declined without a card.
        s.on_line(
            &json!({"method": "mcpServer/elicitation/request", "id": 8, "params": {
                "threadId": "T", "serverName": "x", "mode": "form", "message": "Name?",
                "requestedSchema": {"type": "object", "properties": {"name": {"type": "string"}}},
            }})
            .to_string(),
        );
        let reply: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(reply["result"]["action"], "decline");
        assert!(
            !drain(&mut ev)
                .iter()
                .any(|e| matches!(e, AgentEvent::PermissionRequest { .. }))
        );
    }

    #[tokio::test]
    async fn approvals_and_interrupts() {
        let (s, mut ev, mut out) = shared();
        let control = AppServerControl { shared: s.clone() };
        s.on_line(
            &json!({"method": "item/started", "params": {"threadId": "T", "item": {"type": "fileChange", "id": "exec-1", "changes": [{"path": "/w/a.txt", "kind": {"type": "add"}, "diff": "hi"}], "status": "inProgress"}}})
                .to_string(),
        );
        s.on_line(
            &json!({"method": "item/fileChange/requestApproval", "id": 0, "params": {"threadId": "T", "turnId": "turn-1", "itemId": "exec-1", "reason": null}})
                .to_string(),
        );
        let req = drain(&mut ev)
            .into_iter()
            .find_map(|e| match e {
                AgentEvent::PermissionRequest {
                    request_id,
                    tool,
                    input,
                    tool_use_id,
                    ..
                } => Some((request_id, tool, input, tool_use_id)),
                _ => None,
            })
            .unwrap();
        assert_eq!(req.1, "apply_patch");
        assert_eq!(req.2["path"], "/w/a.txt");
        assert_eq!(req.3.as_deref(), Some("exec-1"));
        control
            .answer_permission(
                &req.0,
                PermissionAnswer::Allow {
                    updated_input: Value::Null,
                },
            )
            .unwrap();
        let reply: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(reply, json!({"id": 0, "result": {"decision": "accept"}}));

        // With nothing running, an interrupt does nothing (and doesn't stop
        // the next turn).
        control.interrupt().unwrap();
        assert!(!s.interrupt_wanted.load(Ordering::Relaxed));
        // An interrupt before the turn's id is known waits for it.
        s.in_turn.store(true, Ordering::Relaxed);
        s.on_line(
            &json!({"method": "item/commandExecution/requestApproval", "id": 1, "params": {"threadId": "T", "itemId": "exec-2", "command": "/bin/bash -lc 'rm x'"}})
                .to_string(),
        );
        control.interrupt().unwrap();
        let sent: Vec<Value> = drain(&mut out)
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(sent, [json!({"id": 1, "result": {"decision": "cancel"}})]);
        assert!(
            drain(&mut ev)
                .iter()
                .any(|e| matches!(e, AgentEvent::PermissionCancelled { .. }))
        );
        s.on_line(
            &json!({"method": "turn/started", "params": {"threadId": "T", "turn": {"id": "turn-2"}}})
                .to_string(),
        );
        let sent: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(sent["method"], "turn/interrupt");
        assert_eq!(sent["params"], json!({"threadId": "T", "turnId": "turn-2"}));
        // The turn goes on: the interrupt is repeated, not at once.
        let delta = json!({"method": "item/agentMessage/delta", "params": {"threadId": "T", "itemId": "m", "delta": "1"}}).to_string();
        s.on_line(&delta);
        assert!(drain(&mut out).is_empty());
        *s.interrupt_sent.lock().unwrap() = Some(std::time::Instant::now() - INTERRUPT_EVERY);
        s.on_line(&delta);
        let sent: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(sent["method"], "turn/interrupt");
        s.on_line(
            &json!({"method": "turn/completed", "params": {"threadId": "T", "turn": {"id": "turn-2", "status": "interrupted"}}})
                .to_string(),
        );
        assert!(drain(&mut ev).contains(&AgentEvent::TurnComplete {
            is_error: false,
            subtype: "interrupted".into(),
            result: None,
            cost_usd: None,
        }));
    }

    #[tokio::test]
    async fn request_user_input_is_a_questions_card() {
        let (s, mut ev, mut out) = shared();
        let control = AppServerControl { shared: s.clone() };
        // `ToolRequestUserInputParams` (0.179's schema).
        let ask = |id: u32| {
            json!({"method": "item/tool/requestUserInput", "id": id, "params": {
                "threadId": "T", "turnId": "turn-1", "itemId": "call_1", "isBlocking": true,
                "questions": [
                    {"id": "scope", "header": "Scope", "question": "How far should it go?", "isOther": true,
                        "options": [{"label": "Just the parser (Recommended)", "description": "Smallest change"},
                                    {"label": "Parser and UI", "description": "Both clients"}]},
                    {"id": "name", "header": "Name", "question": "What should it be called?", "options": null}]}})
            .to_string()
        };
        s.on_line(&ask(5));
        let (request_id, tool, input, tool_use_id) = drain(&mut ev)
            .into_iter()
            .find_map(|e| match e {
                AgentEvent::PermissionRequest {
                    request_id,
                    tool,
                    input,
                    tool_use_id,
                    ..
                } => Some((request_id, tool, input, tool_use_id)),
                _ => None,
            })
            .unwrap();
        assert_eq!(tool, "AskUserQuestion");
        assert_eq!(tool_use_id.as_deref(), Some("call_1"));
        assert_eq!(
            input["questions"][0],
            json!({"question": "How far should it go?", "header": "Scope", "multiSelect": false, "options": [
                {"label": "Just the parser (Recommended)", "description": "Smallest change"},
                {"label": "Parser and UI", "description": "Both clients"}]})
        );
        assert_eq!(input["questions"][1]["options"], json!([]));
        let mut answered = input.clone();
        answered["answers"] = json!({"How far should it go?": "Parser and UI", "What should it be called?": "questions"});
        control
            .answer_permission(
                &request_id,
                PermissionAnswer::Allow {
                    updated_input: answered,
                },
            )
            .unwrap();
        let reply: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(
            reply,
            json!({"id": 5, "result": {"answers": {
                "scope": {"answers": ["Parser and UI"]}, "name": {"answers": ["questions"]}}}})
        );
        // Skip, and an interrupt, answer nothing.
        s.on_line(&ask(6));
        let request_id = drain(&mut ev)
            .into_iter()
            .find_map(|e| match e {
                AgentEvent::PermissionRequest { request_id, .. } => Some(request_id),
                _ => None,
            })
            .unwrap();
        control
            .answer_permission(
                &request_id,
                PermissionAnswer::Deny {
                    message: "skip".into(),
                },
            )
            .unwrap();
        s.on_line(&ask(7));
        control.interrupt().unwrap();
        let sent: Vec<Value> = drain(&mut out)
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            sent,
            [
                json!({"id": 6, "result": {"answers": {}}}),
                json!({"id": 7, "result": {"answers": {}}})
            ]
        );
    }

    #[tokio::test]
    async fn live_options_go_with_the_next_turn() {
        let (s, mut ev, mut out) = shared();
        let control = AppServerControl { shared: s.clone() };
        let id = control.set_model("gpt-6-luna").unwrap();
        let e = control
            .apply_settings(json!({"effortLevel": "high"}))
            .unwrap();
        let answered: Vec<String> = drain(&mut ev)
            .into_iter()
            .filter_map(|e| match e {
                AgentEvent::OptionAnswered {
                    request_id,
                    error: None,
                } => Some(request_id),
                _ => None,
            })
            .collect();
        assert_eq!(answered, [id, e]);
        assert!(
            control
                .apply_settings(json!({"ultracode": true}))
                .is_ok_and(|_| drain(&mut ev)
                    .iter()
                    .any(|e| matches!(e, AgentEvent::OptionAnswered { error: Some(_), .. })))
        );
        control
            .send_prompt(&Prompt {
                text: "look".into(),
                images: vec![crate::PromptImage {
                    media_type: "image/png".into(),
                    data: String::new(),
                    path: "/up/a.png".into(),
                }],
            })
            .unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(sent["params"]["model"], "gpt-6-luna");
        assert_eq!(sent["params"]["effort"], "high");
        assert_eq!(
            sent["params"]["input"][1],
            json!({"type": "localImage", "path": "/up/a.png"})
        );
    }

    #[tokio::test]
    async fn a_permission_mode_goes_with_the_next_turn_only() {
        let (s, mut ev, mut out) = shared();
        s.options.lock().unwrap().permissions = crate::codex::permissions(Some("ask"));
        let control = AppServerControl { shared: s.clone() };
        // Ask → Workspace keeps the sandbox: only the approval policy.
        let ids = control.set_permission_mode("auto").unwrap();
        assert!(drain(&mut ev).iter().any(|e| matches!(
            e,
            AgentEvent::OptionAnswered { request_id, error: None } if *request_id == ids[0]
        )));
        control.send_user("one").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(sent["params"]["approvalPolicy"], "on-request");
        assert!(sent["params"].get("sandboxPolicy").is_none());
        assert!(sent["params"].get("approvalsReviewer").is_none());
        // Sent once: Codex keeps it for the turns after.
        control.send_user("two").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert!(sent["params"].get("approvalPolicy").is_none());
        // Read only, then full access before the next turn: the last wins.
        control.set_permission_mode("read-only").unwrap();
        control.set_permission_mode("full-access").unwrap();
        control.send_user("three").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(sent["params"]["approvalPolicy"], "never");
        assert_eq!(
            sent["params"]["sandboxPolicy"],
            json!({"type": "dangerFullAccess"})
        );
        control.set_permission_mode("auto-review").unwrap();
        control.send_user("four").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut out)[0]).unwrap();
        assert_eq!(sent["params"]["approvalPolicy"], "on-request");
        assert_eq!(sent["params"]["approvalsReviewer"], "auto_review");
        assert_eq!(
            sent["params"]["sandboxPolicy"],
            json!({"type": "workspaceWrite"})
        );
    }

    #[test]
    fn turn_of_a_message() {
        let turns = vec![
            json!({"id": "t1", "items": [{"type": "userMessage", "id": "u1"}]}),
            json!({"id": "t2", "items": [{"type": "userMessage", "id": "item-3"}]}),
        ];
        assert_eq!(turn_holding(&turns, "u1").as_deref(), Some("t1"));
        // A legacy record's id names its turn.
        assert_eq!(turn_holding(&turns, "t2:0").as_deref(), Some("t2"));
        assert_eq!(turn_holding(&turns, "t9:0"), None);
    }

    #[test]
    fn token_usage_reports_the_context() {
        let (s, mut ev, _out) = shared();
        // As Codex 0.179 sends it.
        s.on_line(&json!({"method": "thread/tokenUsage/updated", "params": {"threadId": "T", "turnId": "turn-1", "tokenUsage": {"total": {"totalTokens": 31428, "inputTokens": 31414, "cachedInputTokens": 6400, "cacheWriteInputTokens": 0, "outputTokens": 14, "reasoningOutputTokens": 0}, "last": {"totalTokens": 15714, "inputTokens": 15707, "cachedInputTokens": 6400, "cacheWriteInputTokens": 0, "outputTokens": 7, "reasoningOutputTokens": 0}, "modelContextWindow": 258400}}}).to_string());
        // Another thread's (a fork's parent) isn't this one's.
        s.on_line(&json!({"method": "thread/tokenUsage/updated", "params": {"threadId": "OTHER", "turnId": "t", "tokenUsage": {"total": {"totalTokens": 9}, "last": {"totalTokens": 9}}}}).to_string());
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::ContextUsage(burrow_protocol::ContextUsage {
                used: 15714,
                window: Some(258400)
            })]
        );
    }
}
