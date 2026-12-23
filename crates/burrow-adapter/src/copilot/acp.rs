//! One `copilot --acp` child process driving one session over the Agent
//! Client Protocol (JSON-RPC 2.0, one message per line on stdio).
//!
//! * [`launch`] starts the process, initializes, opens the session
//!   (`session/new`, or `session/load` for a resume or a fork written by
//!   [`super::fork`]) and applies the thread's options, before it returns.
//! * The reader task turns `session/update` notifications into
//!   [`AgentEvent`]s, answers or forwards the agent's requests
//!   (`session/request_permission`, and `elicitation/create` for the
//!   `ask_user` tool's forms, [`crate::acp_form`]), and routes responses.
//! * [`AcpControl`] is the [`SessionControl`]: a prompt is a
//!   `session/prompt` request whose response ends the turn.
//!
//! Verified against Copilot CLI 1.0.109. `session/load` replays the whole
//! conversation as `session/update` notifications before it answers; those
//! are skipped. Text chunks carry the `messageId` of the `assistant.message`
//! event that the CLI writes for them, which keys the live blocks.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::events::{TEXT_BLOCK, THINKING_BLOCK, task_complete_summary};
use crate::acp_form;
use crate::{AgentEvent, BlockKind, LiveSession, PermissionAnswer, Prompt, SessionControl};
use burrow_protocol::{PermissionContext, PermissionReview};

const STDERR_TAIL_LINES: usize = 30;
/// Ids of live option changes (models, effort), as for the Claude adapter.
pub const OPTION_REQUEST_PREFIX: &str = "burrow-opt-";
/// How long the handshake (initialize, open, options) may take per call.
const CALL_TIMEOUT: Duration = Duration::from_secs(90);
/// How long `_session/steering` may take to answer (it answers at once).
const STEER_TIMEOUT: Duration = Duration::from_secs(10);
/// ACP's session mode URLs, as Copilot names them.
pub const MODE_AGENT: &str = "https://agentclientprotocol.com/protocol/session-modes#agent";
pub const MODE_PLAN: &str = "https://agentclientprotocol.com/protocol/session-modes#plan";
pub const MODE_AUTOPILOT: &str = "https://agentclientprotocol.com/protocol/session-modes#autopilot";
/// The runtime events Copilot sends besides ACP's own updates: a written
/// `assistant.message` lets the daemon read the session file at once, and
/// `permission.requested` (sent just before ACP's permission request)
/// carries what ACP leaves out: the whole command, its intention and the
/// Assisted review's verdict.
///
/// A subagent's `subagent.started`, `tool.execution_start`,
/// `assistant.message` and `subagent.completed`/`failed` (they carry its
/// `agentId`) list it among the thread's background tasks.
const COPILOT_EVENTS: &[&str] = &[
    "assistant.message",
    "permission.requested",
    "subagent.started",
    "subagent.completed",
    "subagent.failed",
    "tool.execution_start",
];
/// The fewest non-blank characters a streamed block and a subagent's saved
/// message must share for the block to count as the subagent's.
const MATCH_MIN: usize = 16;

/// How the session is opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Open {
    New,
    /// A saved session: a resume, or a fork written to disk first.
    Load(String),
}

/// Session options applied after it opens.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionOptions {
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Copilot's `allow_all`: `off` (Manual: ask), `auto` (Assisted: an
    /// LLM review approves what it judges safe) or `on` (Allow all);
    /// `None` leaves it as the session or Copilot's settings have it.
    pub allow_all: Option<&'static str>,
    /// The session mode ([`MODE_AGENT`], [`MODE_PLAN`], [`MODE_AUTOPILOT`]);
    /// `None` leaves it.
    pub mode: Option<String>,
    /// Burrow approves file edits without asking.
    pub accept_edits: bool,
}

pub struct LaunchPlan {
    pub cmd: tokio::process::Command,
    pub cwd: PathBuf,
    pub open: Open,
    /// ACP `McpServer` objects.
    pub mcp_servers: Vec<Value>,
    pub options: SessionOptions,
    /// Delete this folder when the process has exited (a throwaway fork).
    pub delete_on_exit: Option<PathBuf>,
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
    /// Awaited by the handshake.
    Call(oneshot::Sender<Result<Value, RpcError>>),
    /// A `session/prompt`: its response ends the turn.
    Prompt,
    /// A live option change, reported as [`AgentEvent::OptionAnswered`].
    Option(String),
}

/// A permission request or question form the agent waits on.
enum Permission {
    Tool { rpc_id: Value, options: Vec<Value> },
    Form(acp_form::Form),
}

/// The stream's open block, to close it when the next one starts.
#[derive(Default)]
struct Stream {
    open: Option<(String, u32)>,
    /// Numbers blocks whose chunks carry no `messageId`.
    synthetic: u64,
    /// `task_complete` calls: shown as the turn's reply (read from the
    /// session file), not as a running tool.
    task_completes: HashSet<String>,
    /// The text each block streamed this turn, whitespace left out: a
    /// subagent's saved message is matched against it (see
    /// [`Shared::hide_subagent_blocks`]).
    streamed: HashMap<(String, u32), String>,
    /// Message ids found to be a subagent's: their chunks are not shown.
    subagent_ids: HashSet<String>,
    /// Running subagents by `agentId`: tool calls so far and latest reply
    /// (see [`Shared::subagent_task`]).
    subagents: HashMap<String, Subagent>,
}

#[derive(Default)]
struct Subagent {
    tool_uses: u64,
    reply: Option<String>,
}

struct Shared {
    stdin_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
    ev_tx: mpsc::UnboundedSender<AgentEvent>,
    session_id: Mutex<String>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<String, Pending>>,
    permissions: Mutex<HashMap<String, Permission>>,
    /// The tool name and input of each running call, by `toolCallId`: a
    /// permission request names only what it asks about (a path, a URL).
    calls: Mutex<HashMap<String, (String, Value)>>,
    /// The latest `permission.requested` event's data, by `toolCallId`.
    asked: Mutex<HashMap<String, Value>>,
    /// The id of a `session/load` whose replayed updates are skipped.
    replaying: Mutex<Option<String>>,
    stream: Mutex<Stream>,
    accept_edits: AtomicBool,
    /// The agent takes image content blocks in a prompt
    /// (`agentCapabilities.promptCapabilities.image`).
    images: AtomicBool,
    /// The agent takes `_session/steering` (`_meta.steering.supported`
    /// in its `initialize` answer).
    steering: AtomicBool,
}

/// The map key of a JSON-RPC id.
fn key(id: &Value) -> String {
    id.to_string()
}

impl Shared {
    fn write(&self, v: Value) -> anyhow::Result<()> {
        let guard = self.stdin_tx.lock().unwrap();
        let tx = guard
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the Copilot process is shut down"))?;
        tx.send(v.to_string())
            .map_err(|_| anyhow::anyhow!("the Copilot process has exited"))
    }

    fn emit(&self, ev: AgentEvent) {
        let _ = self.ev_tx.send(ev);
    }

    fn sid(&self) -> String {
        self.session_id.lock().unwrap().clone()
    }

    /// Sends a request; its response goes to `pending`.
    fn request(
        &self,
        id: Value,
        method: &str,
        params: Value,
        pending: Pending,
    ) -> anyhow::Result<()> {
        self.pending.lock().unwrap().insert(key(&id), pending);
        let r = self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        if r.is_err() {
            self.pending.lock().unwrap().remove(&key(&id));
        }
        r
    }

    fn alloc_id(&self) -> Value {
        json!(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    async fn call(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        self.call_id(self.alloc_id(), method, params).await
    }

    async fn call_id(&self, id: Value, method: &str, params: Value) -> anyhow::Result<Value> {
        let (tx, rx) = oneshot::channel();
        self.request(id, method, params, Pending::Call(tx))?;
        match tokio::time::timeout(CALL_TIMEOUT, rx).await {
            Err(_) => anyhow::bail!("Copilot did not answer {method} in time"),
            Ok(Err(_)) => anyhow::bail!("the Copilot process exited during {method}"),
            Ok(Ok(Err(e))) => anyhow::bail!("{e}"),
            Ok(Ok(Ok(v))) => Ok(v),
        }
    }

    fn close_block(&self, st: &mut Stream) {
        if let Some((api_id, index)) = st.open.take() {
            self.emit(AgentEvent::BlockStop { api_id, index });
        }
    }

    /// A streamed chunk of block `index` of message `api_id`.
    fn chunk(&self, api_id: Option<&str>, index: u32, kind: BlockKind, text: String) {
        let mut st = self.stream.lock().unwrap();
        if api_id.is_some_and(|a| st.subagent_ids.contains(a)) {
            return;
        }
        let api_id = match api_id {
            Some(a) => a.to_string(),
            None => match &st.open {
                Some((a, i)) if *i == index => a.clone(),
                _ => {
                    st.synthetic += 1;
                    format!("copilot-live-{}", st.synthetic)
                }
            },
        };
        if st.open.as_ref() != Some(&(api_id.clone(), index)) {
            self.close_block(&mut st);
            self.emit(AgentEvent::MessageStart {
                api_id: api_id.clone(),
            });
            self.emit(AgentEvent::BlockStart {
                api_id: api_id.clone(),
                index,
                kind,
            });
            st.open = Some((api_id.clone(), index));
        }
        st.streamed
            .entry((api_id.clone(), index))
            .or_default()
            .extend(text.chars().filter(|c| !c.is_whitespace()));
        drop(st);
        self.emit(match kind {
            BlockKind::Thinking => AgentEvent::ThinkingDelta {
                api_id,
                index,
                text,
            },
            _ => AgentEvent::TextDelta {
                api_id,
                index,
                text,
            },
        });
    }

    fn end_stream(&self) {
        let mut st = self.stream.lock().unwrap();
        self.close_block(&mut st);
        st.streamed.clear();
    }

    /// A subagent's event as the `system` task event Claude Code would send
    /// for it (see [`crate::claude::tasks`]), so it is listed the same way.
    fn subagent_task(&self, agent: &str, ty: &str, data: &Value) -> Option<Value> {
        let text = |k: &str| {
            data.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        };
        let mut st = self.stream.lock().unwrap();
        Some(match ty {
            "subagent.started" => {
                st.subagents.insert(agent.to_string(), Subagent::default());
                json!({
                    "subtype": "task_started",
                    "task_id": agent,
                    "task_type": "local_agent",
                    "description": text("agentDescription").or(text("agentDisplayName")).unwrap_or("Subagent"),
                    "subagent_type": text("agentDisplayName").or(text("agentName")),
                    "is_backgrounded": text("executionMode") == Some("background"),
                })
            }
            "tool.execution_start" => {
                let a = st.subagents.get_mut(agent)?;
                a.tool_uses += 1;
                let tool = text("toolName").unwrap_or("tool");
                let doing = data
                    .pointer("/arguments/description")
                    .and_then(Value::as_str)
                    .or(text("toolTitle"))
                    .unwrap_or(tool);
                json!({
                    "subtype": "task_progress",
                    "task_id": agent,
                    "description": doing,
                    "last_tool_name": tool,
                    "usage": {"tool_uses": a.tool_uses},
                })
            }
            "assistant.message" => {
                let a = st.subagents.get_mut(agent)?;
                if let Some(c) = text("content") {
                    a.reply = Some(c.to_string());
                }
                return None;
            }
            "subagent.completed" | "subagent.failed" => {
                let a = st.subagents.remove(agent).unwrap_or_default();
                let failed = ty == "subagent.failed";
                let summary = if failed {
                    text("error").map(str::to_string).or(a.reply)
                } else {
                    a.reply
                };
                let tool_uses = data
                    .get("totalToolCalls")
                    .and_then(Value::as_u64)
                    .unwrap_or(a.tool_uses);
                json!({
                    "subtype": "task_notification",
                    "task_id": agent,
                    "status": if failed { "failed" } else { "completed" },
                    "summary": summary,
                    "usage": {"tool_uses": tool_uses},
                })
            }
            _ => return None,
        })
    }

    /// A subagent wrote a message (`data` of its `assistant.message`).
    /// ACP streams subagents' text and reasoning like the main agent's,
    /// under ids their saved messages don't carry, and the transcript hides
    /// them: the blocks that streamed this message's text are withdrawn,
    /// and later chunks under their ids (a subagent keeps its ids across
    /// its messages) are not shown.
    fn hide_subagent_blocks(&self, data: &Value) {
        let squeeze = |k: &str| -> String {
            data.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect()
        };
        let saved = [squeeze("reasoningText"), squeeze("content")];
        let mut st = self.stream.lock().unwrap();
        let theirs: Vec<(String, u32)> = st
            .streamed
            .iter()
            .filter(|(_, s)| {
                saved.iter().any(|t| {
                    // Not on a few characters that any text could hold.
                    let (s, t) = (s.as_str(), t.as_str());
                    (t.len() >= MATCH_MIN && s.contains(t))
                        || (s.len() >= MATCH_MIN && t.contains(s))
                })
            })
            .map(|(k, _)| k.clone())
            .collect();
        for (api_id, index) in theirs {
            st.streamed.remove(&(api_id.clone(), index));
            if st.open.as_ref() == Some(&(api_id.clone(), index)) {
                st.open = None;
            }
            st.subagent_ids.insert(api_id.clone());
            self.emit(AgentEvent::BlockWithdrawn { api_id, index });
        }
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
        match (method, v.get("id")) {
            (Some("elicitation/create"), Some(id)) => {
                self.on_elicitation(id.clone(), v.get("params").unwrap_or(&Value::Null), line)
            }
            (Some(m), Some(id)) => self.on_request(m, id.clone(), v.get("params")),
            (Some(m), None) => self.on_notification(m, v.get("params").unwrap_or(&Value::Null)),
            (None, Some(id)) => self.on_response(id, &v),
            (None, None) => {}
        }
    }

    fn on_response(&self, id: &Value, v: &Value) {
        let k = key(id);
        {
            let mut replaying = self.replaying.lock().unwrap();
            if replaying.as_deref() == Some(k.as_str()) {
                *replaying = None;
            }
        }
        let Some(p) = self.pending.lock().unwrap().remove(&k) else {
            return;
        };
        let result = match v.get("error") {
            Some(e) => Err(RpcError {
                code: e.get("code").and_then(Value::as_i64).unwrap_or(0),
                message: rpc_message(e),
            }),
            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
        };
        match p {
            Pending::Call(tx) => {
                let _ = tx.send(result);
            }
            Pending::Option(request_id) => self.emit(AgentEvent::OptionAnswered {
                request_id,
                error: result.err().map(|e| e.message),
            }),
            Pending::Prompt => {
                self.calls.lock().unwrap().clear();
                self.asked.lock().unwrap().clear();
                self.end_stream();
                self.emit(turn_complete(result));
            }
        }
    }

    fn on_notification(&self, method: &str, params: &Value) {
        match method {
            "session/update" => {
                if self.replaying.lock().unwrap().is_some() {
                    return;
                }
                if let Some(u) = params.get("update") {
                    self.on_update(u);
                }
            }
            "github.com/copilot/sessionEvent" => {
                let sub = params.get("agentId").is_some_and(|a| !a.is_null());
                let ty = params.get("type").and_then(Value::as_str);
                if ty == Some("permission.requested") {
                    let data = params.get("data").cloned().unwrap_or(Value::Null);
                    let call = ["/permissionRequest/toolCallId", "/promptRequest/toolCallId"]
                        .iter()
                        .find_map(|p| data.pointer(p).and_then(Value::as_str))
                        .map(str::to_string);
                    if let Some(call) = call {
                        self.asked.lock().unwrap().insert(call, data);
                    }
                    return;
                }
                if sub && ty == Some("assistant.message") {
                    self.hide_subagent_blocks(params.get("data").unwrap_or(&Value::Null));
                }
                if let (Some(agent), Some(ty)) = (params.get("agentId").and_then(Value::as_str), ty)
                    && self.replaying.lock().unwrap().is_none()
                    && let Some(task) =
                        self.subagent_task(agent, ty, params.get("data").unwrap_or(&Value::Null))
                {
                    self.emit(AgentEvent::Task(task));
                }
                if !sub && ty == Some("assistant.message") {
                    // Written to events.jsonl: the daemon can read it.
                    self.emit(AgentEvent::MessageComplete {
                        uuid: None,
                        role: "assistant".into(),
                    });
                }
            }
            _ => {}
        }
    }

    fn on_update(&self, u: &Value) {
        let kind = u.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
        let text = || {
            u.pointer("/content/text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let message_id = u.get("messageId").and_then(Value::as_str);
        match kind {
            "agent_message_chunk" => {
                let t = text();
                if !t.is_empty() {
                    self.chunk(message_id, TEXT_BLOCK, BlockKind::Text, t);
                }
            }
            "agent_thought_chunk" => {
                let t = text();
                if !t.is_empty() {
                    self.chunk(message_id, THINKING_BLOCK, BlockKind::Thinking, t);
                }
            }
            "tool_call" => {
                let id = str_of(u, "toolCallId");
                let input = u.get("rawInput").cloned().unwrap_or(Value::Null);
                self.calls
                    .lock()
                    .unwrap()
                    .insert(id.clone(), (tool_name(u), input.clone()));
                let mut st = self.stream.lock().unwrap();
                self.close_block(&mut st);
                if is_task_complete(u, &input) {
                    st.task_completes.insert(id);
                } else {
                    drop(st);
                    self.emit(AgentEvent::ToolUse {
                        id,
                        name: tool_name(u),
                        input,
                    });
                }
                // The call's assistant.message is on disk by now.
                self.emit(AgentEvent::MessageComplete {
                    uuid: None,
                    role: "assistant".into(),
                });
            }
            "tool_call_update" => {
                let status = u.get("status").and_then(Value::as_str);
                if matches!(status, Some("completed" | "failed")) {
                    let tool_use_id = str_of(u, "toolCallId");
                    self.calls.lock().unwrap().remove(&tool_use_id);
                    self.asked.lock().unwrap().remove(&tool_use_id);
                    let reply = self
                        .stream
                        .lock()
                        .unwrap()
                        .task_completes
                        .remove(&tool_use_id);
                    if !reply {
                        self.emit(AgentEvent::ToolResult {
                            tool_use_id,
                            is_error: status == Some("failed"),
                        });
                    }
                    self.emit(AgentEvent::MessageComplete {
                        uuid: None,
                        role: "user".into(),
                    });
                }
            }
            // Copilot 1.0.118 sends one before each model call (its
            // `session.usage_info`: what the call will take in).
            "usage_update" => {
                if let Some(c) = crate::context::acp_usage(u) {
                    self.emit(AgentEvent::ContextUsage(c));
                }
            }
            // ACP's plan, should Copilot send one. Its own to-do list is
            // the `todos` table of `session.db`, read with the transcript.
            "plan" => self.emit(AgentEvent::Plan(crate::plan::acp(u))),
            // user_message_chunk (our own prompt), modes, commands,
            // config options, title: nothing to show live.
            _ => {}
        }
    }

    /// An `ask_user` form: Burrow's questions card.
    fn on_elicitation(&self, id: Value, params: &Value, line: &str) {
        let Some(form) = acp_form::Form::parse(id.clone(), params, line) else {
            let _ = self.write(acp_form::decline(&id));
            return;
        };
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("copilot-perm-{n}");
        let ev = form.request(request_id.clone());
        self.permissions
            .lock()
            .unwrap()
            .insert(request_id, Permission::Form(form));
        self.emit(ev);
    }

    fn on_request(&self, method: &str, id: Value, params: Option<&Value>) {
        let null = Value::Null;
        let params = params.unwrap_or(&null);
        if method != "session/request_permission" {
            // We offer no file system or terminal: refuse the rest.
            let _ = self.write(json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("burrow does not handle {method}")},
            }));
            return;
        }
        let call = params.get("toolCall").unwrap_or(&null);
        let options: Vec<Value> = params
            .get("options")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let tool_kind = call.get("kind").and_then(Value::as_str);
        if self.accept_edits.load(Ordering::Relaxed) && tool_kind == Some("edit") {
            let _ = self.write(permission_reply(&id, pick_option(&options, true)));
            return;
        }
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("copilot-perm-{n}");
        self.permissions.lock().unwrap().insert(
            request_id.clone(),
            Permission::Tool {
                rpc_id: id,
                options,
            },
        );
        let tool_use_id = call
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let asked = tool_use_id
            .as_ref()
            .and_then(|c| self.asked.lock().unwrap().remove(c));
        let known = tool_use_id
            .as_ref()
            .and_then(|c| self.calls.lock().unwrap().get(c).cloned());
        let mut context = asked.as_ref().map(permission_context).unwrap_or_default();
        // The request's own tool is what it asks about (a shell command's
        // path asks as `read`): show the call itself, and that as the reason.
        let (tool, input) = match known.filter(|(_, i)| i.is_object()) {
            Some((tool, input)) => {
                if context.reason.is_none() && tool != tool_name(call) {
                    context.reason = call
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                (tool, input)
            }
            None => {
                let full = asked
                    .as_ref()
                    .and_then(|a| a.pointer("/permissionRequest/fullCommandText"))
                    .and_then(Value::as_str);
                match full {
                    Some(c) => ("bash".to_string(), json!({ "command": c })),
                    None => {
                        let mut input = call.get("rawInput").cloned().unwrap_or(Value::Null);
                        if !input.is_object() {
                            input = json!({ "title": call.get("title").cloned().unwrap_or(Value::Null) });
                        }
                        (tool_name(call), input)
                    }
                }
            }
        };
        self.emit(AgentEvent::PermissionRequest {
            request_id,
            tool,
            input,
            tool_use_id,
            context,
        });
    }

    /// Answers every waiting permission request and form with "cancelled"
    /// (ACP requires it after `session/cancel`), withdrawing them from the
    /// UI.
    fn cancel_permissions(&self) {
        let waiting: Vec<(String, Permission)> = self.permissions.lock().unwrap().drain().collect();
        for (request_id, p) in waiting {
            let _ = self.write(match p {
                Permission::Tool { rpc_id, .. } => permission_reply(&rpc_id, None),
                Permission::Form(f) => f.cancel(),
            });
            self.emit(AgentEvent::PermissionCancelled { request_id });
        }
    }

    /// Ends what the process still owed when it exited.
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
                        message: "the Copilot process exited".into(),
                    }));
                }
                Pending::Option(request_id) => self.emit(AgentEvent::OptionAnswered {
                    request_id,
                    error: Some("the Copilot process exited".into()),
                }),
                // The daemon reports the exit of a busy thread itself.
                Pending::Prompt => {}
            }
        }
    }
}

/// What a `permission.requested` event says about the call: its
/// intention, what exactly is asked, and the Assisted review's verdict.
fn permission_context(data: &Value) -> PermissionContext {
    let text = |p: &str| {
        data.pointer(p)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let review = (text("/assistedApprovalAssessment/status").as_deref() == Some("completed"))
        .then(|| {
            let rationale = text("/assistedApprovalAssessment/rationale")
                .or_else(|| text("/promptRequest/assistedApproval/reason"))?;
            Some(PermissionReview {
                approve: text("/assistedApprovalAssessment/recommendation").as_deref()
                    == Some("approve"),
                rationale,
                model: text("/promptRequest/assistedApproval/model"),
            })
        })
        .flatten();
    PermissionContext {
        intention: text("/permissionRequest/intention")
            .or_else(|| text("/promptRequest/intention")),
        reason: text("/promptRequest/_permissionPromptNotification/message"),
        review,
    }
}

fn str_of(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

fn rpc_message(e: &Value) -> String {
    let mut m = e
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("error")
        .to_string();
    // Copilot puts the useful part in `data` (a string or {message}).
    let detail = match e.get("data") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(d) => d.get("message").and_then(Value::as_str).map(str::to_string),
        None => None,
    };
    if let Some(d) = detail.filter(|d| !d.is_empty() && !m.contains(d.as_str())) {
        m = format!("{m}: {d}");
    }
    m
}

/// The tool a `tool_call` (or a permission request's `toolCall`) is for,
/// named like Copilot's own tools where ACP's `kind` says which: the
/// transcript shows the same names.
/// Whether a `tool_call` update is Copilot's `task_complete` with a reply
/// (see [`super::events::TASK_COMPLETE`]). ACP names a call by its title
/// ("Task complete"); the raw tool name is accepted too.
fn is_task_complete(call: &Value, input: &Value) -> bool {
    let title = call
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .replace('_', " ");
    title == "task complete" && task_complete_summary(input).is_some()
}

pub fn tool_name(call: &Value) -> String {
    let title = call.get("title").and_then(Value::as_str);
    match call.get("kind").and_then(Value::as_str) {
        Some("execute") => "bash".into(),
        Some("read") => "view".into(),
        Some("edit") => "edit".into(),
        Some("search") => "grep".into(),
        Some("fetch") => "web_fetch".into(),
        Some(k @ ("delete" | "move" | "think")) => k.into(),
        _ => title.unwrap_or("tool").to_string(),
    }
}

/// The option to answer a permission request with: allow once (or any
/// allow), or reject once (or any reject).
fn pick_option(options: &[Value], allow: bool) -> Option<String> {
    let kind = |o: &Value| {
        o.get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let (exact, prefix) = if allow {
        ("allow_once", "allow")
    } else {
        ("reject_once", "reject")
    };
    options
        .iter()
        .find(|o| kind(o) == exact)
        .or_else(|| options.iter().find(|o| kind(o).starts_with(prefix)))
        .and_then(|o| o.get("optionId").and_then(Value::as_str))
        .map(str::to_string)
}

fn permission_reply(id: &Value, option: Option<String>) -> Value {
    let outcome = match option {
        Some(o) => json!({"outcome": "selected", "optionId": o}),
        None => json!({"outcome": "cancelled"}),
    };
    json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": outcome}})
}

/// The event a `session/prompt` response becomes.
fn turn_complete(result: Result<Value, RpcError>) -> AgentEvent {
    match result {
        Ok(r) => {
            let reason = r
                .get("stopReason")
                .and_then(Value::as_str)
                .unwrap_or("end_turn")
                .to_string();
            let (is_error, result) = match reason.as_str() {
                "end_turn" | "cancelled" => (false, None),
                "max_tokens" => (true, Some("The reply hit the model's output limit.".into())),
                "max_turn_requests" => (
                    true,
                    Some("The turn hit Copilot's limit on model requests.".into()),
                ),
                "refusal" => (true, Some("The model refused to continue.".into())),
                other => (true, Some(format!("The turn stopped: {other}."))),
            };
            AgentEvent::TurnComplete {
                is_error,
                subtype: reason,
                result,
                cost_usd: None,
            }
        }
        Err(e) => AgentEvent::TurnComplete {
            is_error: true,
            subtype: "error".into(),
            result: Some(e.message),
            cost_usd: None,
        },
    }
}

pub struct AcpControl {
    shared: Arc<Shared>,
}

impl AcpControl {
    fn option_id(&self) -> String {
        let n = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        format!("{OPTION_REQUEST_PREFIX}{n}")
    }

    fn set_option(&self, config_id: &str, value: &str) -> anyhow::Result<String> {
        let id = self.option_id();
        let params = json!({"sessionId": self.shared.sid(), "configId": config_id, "value": value});
        self.shared.request(
            json!(id),
            "session/set_config_option",
            params,
            Pending::Option(id.clone()),
        )?;
        Ok(id)
    }
}

impl AcpControl {
    fn prompt(&self, blocks: Vec<Value>) -> anyhow::Result<()> {
        let id = self.shared.alloc_id();
        let params = json!({"sessionId": self.shared.sid(), "prompt": blocks});
        self.shared
            .request(id, "session/prompt", params, Pending::Prompt)
    }
}

/// A prompt's ACP content blocks: images as image blocks when the agent
/// takes them (`images`), else their paths after the text.
fn prompt_blocks(prompt: &Prompt, images: bool) -> Vec<Value> {
    if prompt.images.is_empty() || !images {
        return vec![json!({"type": "text", "text": prompt.text_with_image_paths()})];
    }
    let mut blocks: Vec<Value> = prompt
        .images
        .iter()
        .map(|i| json!({"type": "image", "mimeType": i.media_type, "data": i.data}))
        .collect();
    blocks.push(json!({"type": "text", "text": prompt.text}));
    blocks
}

/// Whether an `initialize` answer offers `_session/steering`.
fn steering_supported(init: &Value) -> bool {
    init.pointer("/_meta/steering/supported")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// `_session/steering`'s answer: `{"outcome": "injected"}` when the
/// message went into the turn.
fn steering_outcome(r: &Value) -> anyhow::Result<()> {
    match r.get("outcome").and_then(Value::as_str) {
        Some("injected") => Ok(()),
        Some(o) => anyhow::bail!("not taken into the turn ({o})"),
        None => anyhow::bail!("not taken into the turn"),
    }
}

impl SessionControl for AcpControl {
    fn send_user(&self, text: &str) -> anyhow::Result<()> {
        self.prompt(vec![json!({"type": "text", "text": text})])
    }

    /// ACP image blocks when the agent said it takes them, else the paths.
    fn send_prompt(&self, prompt: &Prompt) -> anyhow::Result<()> {
        self.prompt(prompt_blocks(
            prompt,
            self.shared.images.load(Ordering::Relaxed),
        ))
    }

    fn can_steer(&self) -> bool {
        self.shared.steering.load(Ordering::Relaxed)
    }

    /// `_session/steering` (verified on Copilot 1.0.125 (not on 1.0.118, which has no steering over ACP)): the message
    /// joins the running turn at its next step, and the turn's
    /// `session/prompt` answers as usual. `outcome` is `injected` then; a
    /// session with no turn running answers otherwise and takes nothing.
    fn steer<'a>(&'a self, prompt: &'a Prompt) -> crate::Steering<'a> {
        Box::pin(async move {
            if !self.can_steer() {
                anyhow::bail!("this Copilot can't take a message during a turn");
            }
            let blocks = prompt_blocks(prompt, self.shared.images.load(Ordering::Relaxed));
            let params = json!({"sessionId": self.shared.sid(), "prompt": blocks});
            let r =
                tokio::time::timeout(STEER_TIMEOUT, self.shared.call("_session/steering", params))
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!("Copilot did not answer _session/steering in time")
                    })??;
            steering_outcome(&r)
        })
    }

    fn interrupt(&self) -> anyhow::Result<()> {
        self.shared.write(json!({
            "jsonrpc": "2.0", "method": "session/cancel",
            "params": {"sessionId": self.shared.sid()},
        }))?;
        self.shared.cancel_permissions();
        Ok(())
    }

    fn answer_permission(&self, request_id: &str, answer: PermissionAnswer) -> anyhow::Result<()> {
        let p = self
            .shared
            .permissions
            .lock()
            .unwrap()
            .remove(request_id)
            .ok_or_else(|| anyhow::anyhow!("no permission request {request_id}"))?;
        self.shared.write(match p {
            // ACP answers with an option only: a deny message or edited
            // input can't be passed on.
            Permission::Tool { rpc_id, options } => {
                let allow = matches!(answer, PermissionAnswer::Allow { .. });
                permission_reply(&rpc_id, pick_option(&options, allow))
            }
            Permission::Form(f) => f.answer(&answer),
        })
    }

    fn set_model(&self, model: &str) -> anyhow::Result<String> {
        self.set_option("model", model)
    }

    /// The agent mode, then `allow_all` (switching to Autopilot turns
    /// `allow_all` on, and back to Agent off, as at launch).
    fn set_permission_mode(&self, mode: &str) -> anyhow::Result<Vec<String>> {
        let p = super::permissions(Some(mode));
        self.shared
            .accept_edits
            .store(p.accept_edits, Ordering::Relaxed);
        let mut ids = Vec::new();
        if let Some(m) = p.mode {
            ids.push(self.set_option("mode", m)?);
        }
        if let Some(a) = p.allow_all {
            ids.push(self.set_option("allow_all", a)?);
        }
        Ok(ids)
    }

    fn apply_settings(&self, settings: Value) -> anyhow::Result<String> {
        if let Some(effort) = settings.get("effortLevel") {
            // No live way back to "the model's default": Copilot's is medium.
            let e = effort.as_str().unwrap_or("medium");
            return self.set_option("reasoning_effort", e);
        }
        // Nothing to send: answer at once (the daemon records the id before
        // it reads this answer).
        let id = self.option_id();
        let error = match settings.get("ultracode") {
            Some(Value::Bool(true)) => {
                Some("GitHub Copilot has no ultracode mode (it is a Claude Code feature)".into())
            }
            _ => None,
        };
        self.shared.emit(AgentEvent::OptionAnswered {
            request_id: id.clone(),
            error,
        });
        Ok(id)
    }

    fn shutdown(&self) {
        // Closing stdin ends `copilot --acp`; kill it if it lingers.
        self.shared.stdin_tx.lock().unwrap().take();
        if let Some(k) = self.shared.kill_tx.lock().unwrap().take() {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let _ = k.send(());
            });
        }
    }
}

/// Starts `copilot --acp`, opens the session and applies its options.
pub async fn launch(plan: LaunchPlan) -> anyhow::Result<LiveSession> {
    let LaunchPlan {
        mut cmd,
        cwd,
        open,
        mcp_servers,
        options,
        delete_on_exit,
    } = plan;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(&cwd)
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to start copilot: {e}"))?;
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
            tracing::debug!(target: "copilot::stderr", "{l}");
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
        session_id: Mutex::new(String::new()),
        next_id: AtomicU64::new(1),
        pending: Mutex::new(HashMap::new()),
        permissions: Mutex::new(HashMap::new()),
        calls: Mutex::new(HashMap::new()),
        asked: Mutex::new(HashMap::new()),
        replaying: Mutex::new(None),
        stream: Mutex::new(Stream::default()),
        accept_edits: AtomicBool::new(options.accept_edits),
        images: AtomicBool::new(false),
        steering: AtomicBool::new(false),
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
        if let Some(dir) = delete_on_exit {
            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
        let _ = ev_tx.send(AgentEvent::Exited {
            code: status.and_then(|s| s.code()),
            stderr_tail,
        });
    });

    let control = Arc::new(AcpControl {
        shared: shared.clone(),
    });
    match handshake(&shared, &cwd, open, mcp_servers, &options).await {
        Ok(()) => Ok(LiveSession {
            session_id: shared.sid(),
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
    mcp_servers: Vec<Value>,
    options: &SessionOptions,
) -> anyhow::Result<()> {
    let init = shared
        .call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false,
                    // Copilot offers `ask_user` only to clients with forms.
                    "elicitation": acp_form::capability(),
                    "_meta": {"github.com/copilot": {"events": COPILOT_EVENTS}},
                },
                "clientInfo": {"name": "burrow", "version": env!("CARGO_PKG_VERSION")},
            }),
        )
        .await
        .map_err(|e| anyhow::anyhow!("copilot --acp did not start: {e}"))?;
    let images = init
        .pointer("/agentCapabilities/promptCapabilities/image")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    shared.images.store(images, Ordering::Relaxed);
    shared
        .steering
        .store(steering_supported(&init), Ordering::Relaxed);
    let can_load = init
        .pointer("/agentCapabilities/loadSession")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cwd = cwd.to_string_lossy().into_owned();
    let (session_id, opened) = match open {
        Open::New => {
            let r = shared
                .call(
                    "session/new",
                    json!({"cwd": cwd, "mcpServers": mcp_servers}),
                )
                .await
                .map_err(|e| anyhow::anyhow!("Copilot could not start a session: {e}"))?;
            let id = r
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("session/new returned no sessionId"))?
                .to_string();
            (id, r)
        }
        Open::Load(id) => {
            if !can_load {
                anyhow::bail!("this Copilot CLI cannot load saved sessions over ACP");
            }
            *shared.session_id.lock().unwrap() = id.clone();
            // Updates before the load's answer replay the history.
            let load_id = shared.alloc_id();
            *shared.replaying.lock().unwrap() = Some(key(&load_id));
            let r = shared
                .call_id(
                    load_id,
                    "session/load",
                    json!({"sessionId": id, "cwd": cwd, "mcpServers": mcp_servers}),
                )
                .await;
            *shared.replaying.lock().unwrap() = None;
            let r = r.map_err(|e| anyhow::anyhow!("Copilot could not open session {id}: {e}"))?;
            (id, r)
        }
    };
    *shared.session_id.lock().unwrap() = session_id.clone();
    let models = crate::models::acp_models(&opened);
    if !models.is_empty() {
        shared.emit(AgentEvent::ModelsListed { models });
    }
    let current_model = opened
        .pointer("/models/currentModelId")
        .and_then(Value::as_str)
        .map(str::to_string);
    shared.emit(AgentEvent::SessionIdAssigned {
        session_id: session_id.clone(),
        model: options.model.clone().or(current_model),
        permission_mode: None,
    });
    // Options: each one that fails is reported, and the session runs on.
    let mut set = Vec::new();
    if let Some(m) = &options.model {
        set.push(("model", m.clone()));
    }
    if let Some(e) = &options.effort {
        set.push(("reasoning_effort", e.clone()));
    }
    // A loaded session keeps its allow-all and mode: a thread's permission
    // mode sets them, and only "Copilot's default" leaves them. The mode
    // first: switching to Autopilot turns allow-all on, and back to Agent
    // off, so an explicit allow-all has to come after it.
    if let Some(mode) = &options.mode {
        set.push(("mode", mode.clone()));
    }
    if let Some(value) = options.allow_all {
        set.push(("allow_all", value.to_string()));
    }
    for (config_id, value) in set {
        let params = json!({"sessionId": session_id, "configId": config_id, "value": value});
        if let Err(e) = shared.call("session/set_config_option", params).await {
            tracing::warn!("copilot: could not set {config_id} to {value}: {e:#}");
            shared.emit(AgentEvent::Error {
                message: format!("Copilot could not set {config_id} to {value}: {e:#}"),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared() -> (
        Arc<Shared>,
        mpsc::UnboundedReceiver<AgentEvent>,
        mpsc::UnboundedReceiver<String>,
    ) {
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let s = Arc::new(Shared {
            stdin_tx: Mutex::new(Some(in_tx)),
            kill_tx: Mutex::new(None),
            ev_tx,
            session_id: Mutex::new("S".into()),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            permissions: Mutex::new(HashMap::new()),
            calls: Mutex::new(HashMap::new()),
            asked: Mutex::new(HashMap::new()),
            replaying: Mutex::new(None),
            stream: Mutex::new(Stream::default()),
            accept_edits: AtomicBool::new(false),
            images: AtomicBool::new(false),
            steering: AtomicBool::new(false),
        });
        (s, ev_rx, in_rx)
    }

    fn drain<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> Vec<T> {
        let mut v = Vec::new();
        while let Ok(x) = rx.try_recv() {
            v.push(x);
        }
        v
    }

    fn update(u: Value) -> String {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "S", "update": u}}).to_string()
    }

    #[test]
    fn images_go_as_blocks_only_when_the_agent_takes_them() {
        let (s, _ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        let p = Prompt {
            text: "what is it?".into(),
            images: vec![crate::PromptImage {
                media_type: "image/png".into(),
                data: "AAAA".into(),
                path: "/up/a.png".into(),
            }],
        };
        c.send_prompt(&p).unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(
            sent["params"]["prompt"],
            json!([{"type": "text", "text": "what is it?\n\nAttached images (read them with your tools):\n- /up/a.png"}])
        );
        s.images.store(true, Ordering::Relaxed);
        c.send_prompt(&p).unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(
            sent["params"]["prompt"],
            json!([
                {"type": "image", "mimeType": "image/png", "data": "AAAA"},
                {"type": "text", "text": "what is it?"},
            ])
        );
    }

    #[test]
    fn a_turn_streams_blocks_tools_and_ends_on_the_response() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        c.send_user("hi").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(sent["method"], "session/prompt");
        assert_eq!(sent["params"]["prompt"][0]["text"], "hi");
        let pid = sent["id"].clone();
        s.on_line(&update(json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hm"}, "messageId": "M1"})));
        s.on_line(&update(json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "title": "List", "kind": "execute", "status": "pending", "rawInput": {"command": "ls"}})));
        s.on_line(&update(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "content": []}),
        ));
        s.on_line(&update(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed"}),
        ));
        s.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "It "}, "messageId": "M2"})));
        s.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "works"}, "messageId": "M2"})));
        s.on_line(
            &json!({"jsonrpc": "2.0", "id": pid, "result": {"stopReason": "end_turn"}}).to_string(),
        );
        let evs = drain(&mut ev);
        let wanted = vec![
            AgentEvent::MessageStart {
                api_id: "M1".into(),
            },
            AgentEvent::BlockStart {
                api_id: "M1".into(),
                index: THINKING_BLOCK,
                kind: BlockKind::Thinking,
            },
            AgentEvent::ThinkingDelta {
                api_id: "M1".into(),
                index: THINKING_BLOCK,
                text: "hm".into(),
            },
            AgentEvent::BlockStop {
                api_id: "M1".into(),
                index: THINKING_BLOCK,
            },
            AgentEvent::ToolUse {
                id: "c1".into(),
                name: "bash".into(),
                input: json!({"command": "ls"}),
            },
            AgentEvent::MessageComplete {
                uuid: None,
                role: "assistant".into(),
            },
            AgentEvent::ToolResult {
                tool_use_id: "c1".into(),
                is_error: false,
            },
            AgentEvent::MessageComplete {
                uuid: None,
                role: "user".into(),
            },
            AgentEvent::MessageStart {
                api_id: "M2".into(),
            },
            AgentEvent::BlockStart {
                api_id: "M2".into(),
                index: TEXT_BLOCK,
                kind: BlockKind::Text,
            },
            AgentEvent::TextDelta {
                api_id: "M2".into(),
                index: TEXT_BLOCK,
                text: "It ".into(),
            },
            AgentEvent::TextDelta {
                api_id: "M2".into(),
                index: TEXT_BLOCK,
                text: "works".into(),
            },
            AgentEvent::BlockStop {
                api_id: "M2".into(),
                index: TEXT_BLOCK,
            },
            AgentEvent::TurnComplete {
                is_error: false,
                subtype: "end_turn".into(),
                result: None,
                cost_usd: None,
            },
        ];
        assert_eq!(evs, wanted);
    }

    #[test]
    fn task_complete_is_no_running_tool() {
        let (s, mut ev, _input) = shared();
        s.on_line(&update(json!({"sessionUpdate": "tool_call", "toolCallId": "c9", "title": "Task complete", "kind": "other", "status": "pending", "rawInput": {"summary": "All done."}})));
        s.on_line(&update(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c9", "status": "completed"}),
        ));
        // Only refreshes: the reply is read from the session file.
        assert_eq!(
            drain(&mut ev),
            vec![
                AgentEvent::MessageComplete {
                    uuid: None,
                    role: "assistant".into(),
                },
                AgentEvent::MessageComplete {
                    uuid: None,
                    role: "user".into(),
                },
            ]
        );
        // Without a summary it is an ordinary tool.
        s.on_line(&update(json!({"sessionUpdate": "tool_call", "toolCallId": "c8", "title": "task_complete", "rawInput": {}})));
        assert!(matches!(drain(&mut ev)[0], AgentEvent::ToolUse { .. }));
    }

    /// Background subagents' reasoning streams interleaved with the main
    /// agent's, under ids no saved message carries. A subagent's saved
    /// message withdraws the blocks that streamed it, and their later
    /// chunks are not shown; the main agent's stay.
    #[test]
    fn a_subagents_streamed_blocks_are_withdrawn() {
        let (s, mut ev, _input) = shared();
        let thought = |id: &str, text: &str| {
            update(
                json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": text}, "messageId": id}),
            )
        };
        s.on_line(&thought("SUB", "I'm checking whether the PLC "));
        s.on_line(&thought("MAIN", "Waiting for the two subagents to finish."));
        s.on_line(&thought("SUB", "verifies the PC connection."));
        drain(&mut ev);
        s.on_line(&json!({"jsonrpc": "2.0", "method": "github.com/copilot/sessionEvent", "params": {
            "type": "assistant.message", "agentId": "ag1",
            "data": {"messageId": "saved-1", "content": "", "reasoningText": "I'm checking whether the PLC verifies\nthe PC connection."},
        }}).to_string());
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::BlockWithdrawn {
                api_id: "SUB".into(),
                index: THINKING_BLOCK,
            }]
        );
        // The subagent's next message streams under the same id: hidden.
        s.on_line(&thought("SUB", "Next I'll read the telegram handler."));
        assert_eq!(drain(&mut ev), vec![]);
        s.on_line(&thought("MAIN", " Still waiting."));
        assert!(matches!(
            &drain(&mut ev)[..],
            [.., AgentEvent::ThinkingDelta { api_id, .. }] if api_id == "MAIN"
        ));
    }

    /// A subagent's events list it as a background task, as Claude Code's
    /// `system/task_*` events would; the main agent's tool calls don't.
    #[test]
    fn subagents_are_background_tasks() {
        let (s, mut ev, _input) = shared();
        let event = |ty: &str, agent: Option<&str>, data: Value| {
            json!({"jsonrpc": "2.0", "method": "github.com/copilot/sessionEvent", "params": {
                "type": ty, "agentId": agent, "data": data,
            }})
            .to_string()
        };
        let tasks = |ev: &mut mpsc::UnboundedReceiver<AgentEvent>| -> Vec<Value> {
            drain(ev)
                .into_iter()
                .filter_map(|e| match e {
                    AgentEvent::Task(v) => Some(v),
                    _ => None,
                })
                .collect()
        };
        s.on_line(&event("subagent.started", Some("ag1"), json!({"toolCallId": "c1", "agentName": "general-purpose", "agentDisplayName": "mode-learning", "agentDescription": "Document Learning mode", "executionMode": "background"})));
        s.on_line(&event(
            "tool.execution_start",
            None,
            json!({"toolName": "bash", "arguments": {"description": "main"}}),
        ));
        s.on_line(&event("tool.execution_start", Some("ag1"), json!({"toolName": "bash", "arguments": {"command": "cat x", "description": "Read agent brief"}})));
        s.on_line(&event(
            "assistant.message",
            Some("ag1"),
            json!({"messageId": "m", "content": "Wrote learning.md.", "toolRequests": []}),
        ));
        s.on_line(&event(
            "subagent.completed",
            Some("ag1"),
            json!({"toolCallId": "c1", "totalToolCalls": 42}),
        ));
        assert_eq!(
            tasks(&mut ev),
            vec![
                json!({"subtype": "task_started", "task_id": "ag1", "task_type": "local_agent", "description": "Document Learning mode", "subagent_type": "mode-learning", "is_backgrounded": true}),
                json!({"subtype": "task_progress", "task_id": "ag1", "description": "Read agent brief", "last_tool_name": "bash", "usage": {"tool_uses": 1}}),
                json!({"subtype": "task_notification", "task_id": "ag1", "status": "completed", "summary": "Wrote learning.md.", "usage": {"tool_uses": 42}}),
            ]
        );
        // Fed to the task book, it is a finished subagent with its reply.
        let mut book = crate::claude::tasks::TaskBook::default();
        s.on_line(&event(
            "subagent.started",
            Some("ag2"),
            json!({"agentDisplayName": "mode-sync", "agentDescription": "Document Sync"}),
        ));
        s.on_line(&event(
            "subagent.failed",
            Some("ag2"),
            json!({"error": "rate limited"}),
        ));
        for t in tasks(&mut ev) {
            book.apply(&t, 1);
        }
        let list = book.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].kind, burrow_protocol::TaskKind::Agent);
        assert_eq!(list[0].status, burrow_protocol::TaskStatus::Failed);
        assert_eq!(list[0].summary.as_deref(), Some("rate limited"));
    }

    #[test]
    fn errors_end_the_turn_as_failed() {
        let (s, mut ev, mut input) = shared();
        AcpControl { shared: s.clone() }.send_user("x").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        s.on_line(&json!({"jsonrpc": "2.0", "id": sent["id"], "error": {"code": -32000, "message": "Authentication required"}}).to_string());
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::TurnComplete {
                is_error: true,
                subtype: "error".into(),
                result: Some("Authentication required".into()),
                cost_usd: None
            }]
        );
    }

    #[test]
    fn permissions_round_trip_and_cancel() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        let options = json!([
            {"optionId": "yes", "name": "Yes", "kind": "allow_once"},
            {"optionId": "always", "name": "Always", "kind": "allow_always"},
            {"optionId": "no", "name": "No", "kind": "reject_once"},
        ]);
        let req = |id: u64| {
            json!({"jsonrpc": "2.0", "id": id, "method": "session/request_permission", "params": {
                "sessionId": "S", "options": options,
                "toolCall": {"toolCallId": "c9", "title": "Fetch", "kind": "execute", "rawInput": {"command": "git fetch"}},
            }})
            .to_string()
        };
        s.on_line(&req(70));
        let evs = drain(&mut ev);
        let AgentEvent::PermissionRequest {
            request_id,
            tool,
            input: inp,
            tool_use_id,
            ..
        } = &evs[0]
        else {
            panic!("{evs:?}")
        };
        assert_eq!(tool, "bash");
        assert_eq!(inp["command"], "git fetch");
        assert_eq!(tool_use_id.as_deref(), Some("c9"));
        c.answer_permission(
            request_id,
            PermissionAnswer::Deny {
                message: "no".into(),
            },
        )
        .unwrap();
        let reply: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(reply["id"], 70);
        assert_eq!(reply["result"]["outcome"]["optionId"], "no");
        assert!(
            c.answer_permission(
                request_id,
                PermissionAnswer::Deny {
                    message: String::new()
                }
            )
            .is_err()
        );

        // An interrupt cancels a waiting request.
        s.on_line(&req(71));
        let evs = drain(&mut ev);
        let AgentEvent::PermissionRequest { request_id, .. } = &evs[0] else {
            panic!()
        };
        c.interrupt().unwrap();
        let out: Vec<Value> = drain(&mut input)
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(out[0]["method"], "session/cancel");
        assert_eq!(out[1]["id"], 71);
        assert_eq!(out[1]["result"]["outcome"]["outcome"], "cancelled");
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::PermissionCancelled {
                request_id: request_id.clone()
            }]
        );

        // Accepting edits answers edit requests without asking.
        s.accept_edits.store(true, Ordering::Relaxed);
        s.on_line(&json!({"jsonrpc": "2.0", "id": 72, "method": "session/request_permission", "params": {
            "sessionId": "S", "options": options, "toolCall": {"toolCallId": "e", "kind": "edit", "rawInput": {"path": "/a"}}}}).to_string());
        assert!(drain(&mut ev).is_empty());
        let reply: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(reply["result"]["outcome"]["optionId"], "yes");
        // Other agent requests are refused, not left waiting.
        s.on_line(
            &json!({"jsonrpc": "2.0", "id": 73, "method": "fs/read_text_file", "params": {}})
                .to_string(),
        );
        let reply: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(reply["error"]["code"], -32601);
    }

    /// Copilot asks about part of a shell command (a path, as `read`);
    /// the request shows the command itself, with the `permission.requested`
    /// event's intention, reason and Assisted review (shapes from 1.0.118).
    #[test]
    fn permission_requests_carry_the_call_and_its_review() {
        let (s, mut ev, _input) = shared();
        let cmd = "sudo rm -rf /opt/x && echo done";
        s.on_line(&json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "S", "update": {
            "sessionUpdate": "tool_call", "toolCallId": "t1", "title": cmd, "kind": "execute", "status": "pending",
            "rawInput": {"command": cmd, "description": "Remove the test directory"}}}}).to_string());
        s.on_line(&json!({"jsonrpc": "2.0", "method": "github.com/copilot/sessionEvent", "params": {
            "sessionId": "S", "type": "permission.requested", "data": {
                "permissionRequest": {"kind": "shell", "toolCallId": "t1", "fullCommandText": cmd,
                    "intention": "Remove the test directory"},
                "promptRequest": {"kind": "path", "toolCallId": "t1",
                    "assistedApproval": {"recommendation": "requireApproval", "reason": "Recursive deletion.", "model": "gpt-6-luna"},
                    "_permissionPromptNotification": {"message": "Path permission needed: /opt/x"}},
                "assistedApprovalAssessment": {"status": "completed", "recommendation": "requireApproval",
                    "rationale": "Recursive deletion may destroy data."}}}}).to_string());
        drain(&mut ev);
        s.on_line(&json!({"jsonrpc": "2.0", "id": 5, "method": "session/request_permission", "params": {
            "sessionId": "S", "options": [],
            "toolCall": {"toolCallId": "t1", "title": "Access paths outside trusted directories", "kind": "read",
                "rawInput": {"path": "/opt/x"}}}}).to_string());
        let evs = drain(&mut ev);
        let AgentEvent::PermissionRequest {
            tool,
            input,
            context,
            ..
        } = &evs[0]
        else {
            panic!("{evs:?}")
        };
        assert_eq!(tool, "bash");
        assert_eq!(input["command"], cmd);
        assert_eq!(
            context,
            &PermissionContext {
                intention: Some("Remove the test directory".into()),
                reason: Some("Path permission needed: /opt/x".into()),
                review: Some(PermissionReview {
                    approve: false,
                    rationale: "Recursive deletion may destroy data.".into(),
                    model: Some("gpt-6-luna".into()),
                }),
            }
        );

        // Without the event, the ACP title says what is asked.
        s.on_line(
            &json!({"jsonrpc": "2.0", "id": 6, "method": "session/request_permission", "params": {
            "sessionId": "S", "options": [],
            "toolCall": {"toolCallId": "t1", "title": "Fetch URL", "kind": "fetch",
                "rawInput": {"url": "http://x"}}}})
            .to_string(),
        );
        let evs = drain(&mut ev);
        let AgentEvent::PermissionRequest { tool, context, .. } = &evs[0] else {
            panic!("{evs:?}")
        };
        assert_eq!(tool, "bash");
        assert_eq!(context.reason.as_deref(), Some("Fetch URL"));
        assert_eq!(context.review, None);
    }

    #[test]
    fn a_permission_mode_sets_agent_mode_then_allow_all() {
        let (s, _ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        let ids = c.set_permission_mode("autopilot+manual").unwrap();
        assert_eq!(ids.len(), 2);
        let sent: Vec<Value> = drain(&mut input)
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let set: Vec<(&str, &str)> = sent
            .iter()
            .map(|v| {
                assert_eq!(v["method"], "session/set_config_option");
                (
                    v["params"]["configId"].as_str().unwrap(),
                    v["params"]["value"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(set, [("mode", MODE_AUTOPILOT), ("allow_all", "off")]);
        assert_eq!(json!(ids[0]), sent[0]["id"]);
        // An older thread's accept-edits: Burrow approves edits itself.
        c.set_permission_mode("accept-edits").unwrap();
        assert!(s.accept_edits.load(Ordering::Relaxed));
        c.set_permission_mode("assisted").unwrap();
        assert!(!s.accept_edits.load(Ordering::Relaxed));
    }

    #[test]
    fn options_are_answered() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        let id = c.set_model("gpt-6.1-terra").unwrap();
        assert!(id.starts_with(OPTION_REQUEST_PREFIX));
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(sent["params"]["configId"], "model");
        s.on_line(&json!({"jsonrpc": "2.0", "id": sent["id"], "error": {"code": -32602, "message": "unknown model"}}).to_string());
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::OptionAnswered {
                request_id: id,
                error: Some("unknown model".into())
            }]
        );
        let id = c.apply_settings(json!({"effortLevel": "high"})).unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(sent["params"]["configId"], "reasoning_effort");
        assert_eq!(sent["params"]["value"], "high");
        s.on_line(&json!({"jsonrpc": "2.0", "id": sent["id"], "result": {}}).to_string());
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::OptionAnswered {
                request_id: id,
                error: None
            }]
        );
        // Ultracode: refused when turned on, a no-op off.
        let on = c.apply_settings(json!({"ultracode": true})).unwrap();
        let off = c.apply_settings(json!({"ultracode": false})).unwrap();
        let evs = drain(&mut ev);
        assert!(
            matches!(&evs[0], AgentEvent::OptionAnswered { request_id, error: Some(_) } if *request_id == on)
        );
        assert_eq!(
            evs[1],
            AgentEvent::OptionAnswered {
                request_id: off,
                error: None
            }
        );
        assert!(drain(&mut input).is_empty());
    }

    #[test]
    fn load_replay_is_skipped() {
        let (s, mut ev, _input) = shared();
        *s.replaying.lock().unwrap() = Some(key(&json!(5)));
        s.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "old"}, "messageId": "M0"})));
        s.on_line(&json!({"jsonrpc": "2.0", "id": 5, "result": {}}).to_string());
        s.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "new"}, "messageId": "M1"})));
        let texts: Vec<_> = drain(&mut ev)
            .into_iter()
            .filter_map(|e| match e {
                AgentEvent::TextDelta { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["new"]);
    }

    #[test]
    fn ask_user_forms_are_question_cards() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        // The shape `copilot help acp` documents, with a schema from a real
        // `ask_user` call (the model writes it; its keys keep their order).
        let ask = |id: u32| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"elicitation/create","params":{{"sessionId":"S","toolCallId":"toolu_1","mode":"form","message":"Two design questions before I start.","requestedSchema":{{"properties":{{"hmi":{{"type":"string","title":"HMI technology","oneOf":[{{"const":"web","title":"Browser-based HMI - recommended"}},{{"const":"qt","title":"Qt desktop window"}}],"default":"web"}},"cteso":{{"type":"string","title":"Cteso simulation","description":"Anything you know about how Cteso behaves."}}}},"required":["hmi"]}}}}}}"#
            )
        };
        s.on_line(&ask(90));
        let evs = drain(&mut ev);
        let AgentEvent::PermissionRequest {
            request_id,
            tool,
            input: q,
            tool_use_id,
            context,
        } = &evs[0]
        else {
            panic!("{evs:?}")
        };
        assert_eq!(tool, "AskUserQuestion");
        assert_eq!(tool_use_id.as_deref(), Some("toolu_1"));
        assert_eq!(
            context.intention.as_deref(),
            Some("Two design questions before I start.")
        );
        assert_eq!(q["questions"][0]["question"], "HMI technology");
        assert_eq!(
            q["questions"][1]["question"],
            "Anything you know about how Cteso behaves."
        );
        let mut answered = q.clone();
        answered["answers"] = json!({
            "HMI technology": "Qt desktop window",
            "Anything you know about how Cteso behaves.": "Nothing",
        });
        c.answer_permission(
            request_id,
            PermissionAnswer::Allow {
                updated_input: answered,
            },
        )
        .unwrap();
        let reply: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(
            reply,
            json!({"jsonrpc": "2.0", "id": 90, "result": {"action": "accept", "content": {"hmi": "qt", "cteso": "Nothing"}}})
        );
        // Skip declines; an interrupt cancels.
        s.on_line(&ask(91));
        let AgentEvent::PermissionRequest { request_id, .. } = &drain(&mut ev)[0] else {
            panic!()
        };
        c.answer_permission(
            request_id,
            PermissionAnswer::Deny {
                message: "The user chose not to answer.".into(),
            },
        )
        .unwrap();
        let reply: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(reply["result"], json!({"action": "decline"}));
        s.on_line(&ask(92));
        drain(&mut ev);
        c.interrupt().unwrap();
        let sent: Vec<Value> = drain(&mut input)
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            sent[1],
            json!({"jsonrpc": "2.0", "id": 92, "result": {"action": "cancel"}})
        );
    }

    #[test]
    fn usage_updates_report_the_context() {
        let (s, mut ev, _input) = shared();
        // As Copilot 1.0.118 sends it.
        s.on_line(&update(
            json!({"sessionUpdate": "usage_update", "used": 30216, "size": 872000}),
        ));
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::ContextUsage(burrow_protocol::ContextUsage {
                used: 30216,
                window: Some(872000)
            })]
        );
    }

    /// `initialize`'s `_meta.steering` decides whether `_session/steering`
    /// is offered; its `outcome` whether the message went in (shapes from
    /// Copilot 1.0.118, which has none, and OpenCode 2.6.7, which has it as 1.0.125 does).
    #[tokio::test]
    async fn steering_goes_through_session_steering() {
        let (s, _ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        let p = Prompt::text("also this");
        // 1.0.118 answers without `_meta`.
        assert!(!steering_supported(
            &json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true}}, "agentInfo": {"name": "Copilot", "version": "1.0.118"}})
        ));
        assert!(!c.can_steer());
        assert!(c.steer(&p).await.is_err());
        assert!(drain(&mut input).is_empty());
        let init = json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true}, "_meta": {"steering": {"supported": true}}});
        s.steering
            .store(steering_supported(&init), Ordering::Relaxed);
        assert!(c.can_steer());
        for (reply, ok) in [
            (json!({"outcome": "injected"}), true),
            (
                json!({"outcome": "promptRequired", "reason": "noRunningTurn"}),
                false,
            ),
        ] {
            let answer = async {
                let sent: Value = serde_json::from_str(&input.recv().await.unwrap()).unwrap();
                s.on_line(
                    &json!({"jsonrpc": "2.0", "id": sent["id"], "result": reply}).to_string(),
                );
                sent
            };
            let (r, sent) = tokio::join!(c.steer(&p), answer);
            assert_eq!(sent["method"], "_session/steering");
            assert_eq!(
                sent["params"],
                json!({"sessionId": "S", "prompt": [{"type": "text", "text": "also this"}]})
            );
            assert_eq!(r.is_ok(), ok, "{r:?}");
        }
    }
}
