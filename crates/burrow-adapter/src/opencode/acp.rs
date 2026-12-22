//! One `opencode acp` child process driving one session over the Agent
//! Client Protocol (JSON-RPC 2.0, one message per line on stdio).
//!
//! * [`launch`] starts the process, initializes, opens the session
//!   (`session/new`, `session/load` for a resume, `session/fork` for a
//!   branch) and applies the thread's options, before it returns.
//! * The reader task turns `session/update` notifications into
//!   [`AgentEvent`]s, forwards `session/request_permission` and
//!   `elicitation/create` (the `question` tool's forms,
//!   [`crate::acp_form`]), and routes responses.
//! * [`AcpControl`] is the [`SessionControl`]: a prompt is a
//!   `session/prompt` request whose response ends the turn.
//!
//! Checked against OpenCode 2.5.1: the model and the primary agent
//! (`build`, `plan`) are config options (`model`, `mode`), there are no ACP
//! session modes and no reasoning option; a call's `tool_call` names the
//! tool and its `rawInput` arrives with the first `tool_call_update`;
//! `session/load` replays the history before it answers (skipped here);
//! `session/fork` copies the whole session.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::tools::normalize;
use crate::acp_form;
use crate::subagents::Children;
use crate::tool_summary::summarize_tool_input;
use crate::{AgentEvent, BlockKind, LiveSession, PermissionAnswer, Prompt, SessionControl};
use burrow_protocol::{AgentModel, PermissionContext};

const STDERR_TAIL_LINES: usize = 30;
/// A subagent's news, when `initialize` asks for them apart.
const CHILD_UPDATE: &str = "opencode/session/child_update";
/// Ids of live option changes (models, effort), as for the other adapters.
pub const OPTION_REQUEST_PREFIX: &str = "burrow-opt-";
/// How long each handshake call (initialize, open, options) may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(90);
/// How long `_session/steering` may take to answer (it answers at once).
const STEER_TIMEOUT: Duration = Duration::from_secs(10);
/// Block indexes of the live stream: thinking, then text.
pub const THINKING_BLOCK: u32 = 0;
pub const TEXT_BLOCK: u32 = 1;
/// Config options that may hold a reasoning level, in the order tried.
/// OpenCode 2.6 has `effort` (category `thought_level`) while the model has
/// variants, its values the variant ids plus [`EFFORT_DEFAULT`]; 2.5 has
/// none.
pub const EFFORT_OPTIONS: &[&str] = &["thought_level", "effort", "reasoning_effort", "variant"];
/// The effort option's value for "the model's own default".
pub const EFFORT_DEFAULT: &str = "default";
/// The config option holding the primary agent (`build`, `plan`).
pub const MODE_OPTION: &str = "mode";

/// Called with the models a session's `model` option lists.
pub type OnModels = Arc<dyn Fn(Vec<AgentModel>) + Send + Sync>;

/// How the conversation is opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Open {
    New,
    /// A saved conversation.
    Load(String),
    /// A new conversation copying this one's history (`session/fork`).
    Fork(String),
}

/// Options applied once the conversation is open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionOptions {
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The primary agent (`build`, `plan`); `None` leaves it as
    /// OpenCode's config or the session have it.
    pub mode: Option<String>,
    /// A throwaway session that lists each model's reasoning levels (see
    /// [`probe_efforts`]).
    pub probe_efforts: bool,
}

pub struct LaunchPlan {
    pub cmd: tokio::process::Command,
    pub cwd: PathBuf,
    pub open: Open,
    /// ACP `McpServer` objects.
    pub mcp_servers: Vec<Value>,
    /// Folders the agent may use besides `cwd` (ACP `additionalDirectories`).
    pub add_dirs: Vec<PathBuf>,
    pub options: SessionOptions,
    /// Called with the session id once the process has exited: a
    /// throwaway session deletes itself.
    pub on_exit: Option<Box<dyn FnOnce(String) + Send>>,
    /// Told the models the session offers, whenever it lists them.
    pub on_models: Option<OnModels>,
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

enum Pending {
    /// Awaited by the handshake.
    Call(oneshot::Sender<Result<Value, RpcError>>),
    /// A `session/prompt`: its response ends the turn.
    Prompt,
    /// A live option change, reported as [`AgentEvent::OptionAnswered`].
    Option(String),
}

enum Permission {
    Tool { rpc_id: Value, options: Vec<Value> },
    Form(acp_form::Form),
}

/// The stream's open block.
#[derive(Default)]
struct Stream {
    open: Option<(String, u32)>,
    /// Numbers blocks whose chunks carry no `messageId`.
    synthetic: u64,
}

/// A call seen in `tool_call`, completed by its updates.
#[derive(Debug, Clone, Default)]
struct Call {
    /// OpenCode's name of the tool.
    raw: String,
    name: String,
    input: Value,
    /// Its `ToolUse` went out (once its input was known).
    announced: bool,
    /// The plan a `todowrite` call sets, once its input is known: it
    /// counts when the call completes.
    plan: Option<Vec<burrow_protocol::PlanStep>>,
}

struct Shared {
    stdin_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
    ev_tx: mpsc::UnboundedSender<AgentEvent>,
    session_id: Mutex<String>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<String, Pending>>,
    permissions: Mutex<HashMap<String, Permission>>,
    /// Each running call, by `toolCallId`.
    calls: Mutex<HashMap<String, Call>>,
    /// The id of a `session/load` whose replayed updates are skipped.
    replaying: Mutex<Option<String>>,
    stream: Mutex<Stream>,
    /// The agent takes image blocks in a prompt.
    images: AtomicBool,
    /// The agent takes `_session/steering` (`_meta.steering.supported`
    /// in its `initialize` answer).
    steering: AtomicBool,
    /// The session's config option ids (`model`, `mode`).
    config_ids: Mutex<Vec<String>>,
    /// The `mode` option's value as last reported.
    mode: Mutex<Option<String>>,
    /// The reasoning level Burrow wants (`None`: the model's default).
    /// OpenCode resets it to the default on each model change, so it is
    /// set again whenever the model offers it.
    effort: Mutex<Option<String>>,
    /// The levels last reported ([`AgentEvent::EffortsReported`]).
    efforts: Mutex<Option<Vec<String>>>,
    on_models: Option<OnModels>,
    /// Subagents (child sessions, by id), and the agent each `subagent`
    /// call asked for, by the description it gave (a child's title).
    children: Mutex<Children>,
    agents: Mutex<HashMap<String, String>>,
}

fn key(id: &Value) -> String {
    id.to_string()
}

fn str_of(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

/// OpenCode's name of the tool a `tool_call` (or a permission request's
/// `toolCall`) is for: `name` where sent, else ACP's `kind`, else the
/// title.
pub fn raw_tool_name(call: &Value) -> String {
    for p in [
        "/name",
        "/_meta/name",
        "/_meta/opencode/name",
        "/_meta/toolName",
    ] {
        if let Some(n) = call
            .pointer(p)
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
        {
            return n.to_string();
        }
    }
    let title = call
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    match call.get("kind").and_then(Value::as_str) {
        Some("execute") => "shell".into(),
        Some("read") => "read".into(),
        Some("edit") => "edit".into(),
        Some("search") => "grep".into(),
        Some("fetch") => "webfetch".into(),
        _ if !title.is_empty() => title.to_string(),
        _ => "tool".into(),
    }
}

/// Whether a call's input says what it does: more than the folder it
/// runs in (OpenCode's first `tool_call` carries only `cwd`).
fn says_what(input: &Value) -> bool {
    input
        .as_object()
        .is_some_and(|o| o.keys().any(|k| k != "cwd" && k != "workdir"))
}

/// Burrow's name and input for a call of OpenCode tool `raw`.
fn tool_of(raw: &str, call: &Value) -> (String, Value) {
    let (name, mut input) = normalize(raw, call.get("rawInput").unwrap_or(&Value::Null));
    if name == "bash"
        && input.get("command").is_none()
        && let Some(t) = call.get("title").and_then(Value::as_str)
        && t != raw
        && let Some(o) = input.as_object_mut()
    {
        // A running command is titled with its command line.
        o.insert("command".into(), Value::String(t.to_string()));
    }
    (name, input)
}

fn rpc_message(e: &Value) -> String {
    let mut m = e
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("error")
        .to_string();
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

/// The option to answer a permission request with: allow once (or any
/// allow), or reject once (or any reject).
fn pick_option(options: &[Value], allow: bool) -> Option<String> {
    let kind = |o: &Value| str_of(o, "kind");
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
                    Some("The turn hit OpenCode's limit on model requests.".into()),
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

impl Shared {
    fn write(&self, v: Value) -> anyhow::Result<()> {
        let guard = self.stdin_tx.lock().unwrap();
        let tx = guard
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the OpenCode process is shut down"))?;
        tx.send(v.to_string())
            .map_err(|_| anyhow::anyhow!("the OpenCode process has exited"))
    }

    fn emit(&self, ev: AgentEvent) {
        let _ = self.ev_tx.send(ev);
    }

    fn sid(&self) -> String {
        self.session_id.lock().unwrap().clone()
    }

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
            Err(_) => anyhow::bail!("OpenCode did not answer {method} in time"),
            Ok(Err(_)) => anyhow::bail!("the OpenCode process exited during {method}"),
            Ok(Ok(Err(e))) => anyhow::bail!("{e}"),
            Ok(Ok(Ok(v))) => Ok(v),
        }
    }

    fn close_block(&self, st: &mut Stream) {
        if let Some((api_id, index)) = st.open.take() {
            self.emit(AgentEvent::BlockStop { api_id, index });
        }
    }

    fn chunk(&self, api_id: Option<&str>, index: u32, kind: BlockKind, text: String) {
        let mut st = self.stream.lock().unwrap();
        let api_id = match api_id {
            Some(a) => a.to_string(),
            None => match &st.open {
                Some((a, i)) if *i == index => a.clone(),
                _ => {
                    st.synthetic += 1;
                    format!("oc-live-{}", st.synthetic)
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
    }

    fn on_line(&self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            // Not JSON-RPC: a log line on stdout.
            tracing::debug!(target: "opencode::stdout", "{line}");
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
            Pending::Option(request_id) => {
                // A model change answers with the new model's options
                // (OpenCode sends no `config_option_update` for it).
                if let Ok(opts) = result.as_ref().map(|r| r.get("configOptions"))
                    && let Some(opts) = opts
                {
                    self.on_config(opts, true);
                }
                self.emit(AgentEvent::OptionAnswered {
                    request_id,
                    error: result.err().map(|e| e.message),
                })
            }
            Pending::Prompt => {
                self.calls.lock().unwrap().clear();
                self.end_stream();
                // The last messages are in the database by now.
                self.emit(AgentEvent::MessageComplete {
                    uuid: None,
                    role: "assistant".into(),
                });
                self.emit(turn_complete(result));
            }
        }
    }

    fn on_notification(&self, method: &str, params: &Value) {
        if self.replaying.lock().unwrap().is_some() {
            return;
        }
        match method {
            "session/update" => {
                if let Some(u) = params.get("update") {
                    self.on_update(u);
                }
            }
            CHILD_UPDATE => self.on_child(params),
            _ => {}
        }
    }

    /// A subagent's news (`opencode/session/child_update`, sent once
    /// `initialize` asks for them): `{childSessionId, parentSessionId,
    /// depth, title, type}`, `type` being `status` (`status`: created,
    /// running, completed, interrupted, failed with `error`) or `update`
    /// (`update`: the child's own `session/update`, its tool call ids
    /// prefixed with the child's id). They become its task's events (see
    /// [`crate::subagents`]); the conversation doesn't show them.
    fn on_child(&self, p: &Value) {
        let id = str_of(p, "childSessionId");
        if id.is_empty() {
            return;
        }
        let title = str_of(p, "title");
        let mut kids = self.children.lock().unwrap();
        let ev = match (str_of(p, "type").as_str(), str_of(p, "status").as_str()) {
            ("status", "created" | "running") if !kids.knows(&id) => {
                let agent = self.agents.lock().unwrap().get(&title).cloned();
                Some(kids.start(&id, &title, agent.as_deref()))
            }
            ("status", "running") => kids.resume(&id),
            ("status", "completed") => kids.end(&id, "completed", None),
            ("status", "interrupted") => kids.end(&id, "stopped", None),
            ("status", "failed") => {
                let error = p.pointer("/error/message").and_then(Value::as_str);
                kids.end(&id, "failed", error.or(Some("Failed")))
            }
            ("update", _) => {
                let u = p.get("update").unwrap_or(&Value::Null);
                match u.get("sessionUpdate").and_then(Value::as_str) {
                    Some("tool_call") => {
                        let (name, input) = tool_of(&raw_tool_name(u), u);
                        kids.tool(&id, &name, &summarize_tool_input(&name, &input))
                    }
                    Some("tool_call_update") if u.get("rawInput").is_some() => {
                        let (name, input) = tool_of(&raw_tool_name(u), u);
                        says_what(&input)
                            .then(|| kids.doing(&id, &name, &summarize_tool_input(&name, &input)))
                            .flatten()
                    }
                    Some("agent_message_chunk") => {
                        let text = u.pointer("/content/text").and_then(Value::as_str);
                        let msg = u.get("messageId").and_then(Value::as_str);
                        kids.text(&id, msg, text.unwrap_or(""), true);
                        None
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        drop(kids);
        if let Some(v) = ev {
            self.emit(AgentEvent::Task(v));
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
                let raw = raw_tool_name(u);
                let (name, input) = tool_of(&raw, u);
                let call = Call {
                    plan: crate::plan::acp_tool_call(&raw, u),
                    raw,
                    name,
                    input,
                    announced: false,
                };
                let mut st = self.stream.lock().unwrap();
                self.close_block(&mut st);
                drop(st);
                self.calls.lock().unwrap().insert(id.clone(), call);
                self.announce(&id);
            }
            "tool_call_update" => {
                let id = str_of(u, "toolCallId");
                let status = u.get("status").and_then(Value::as_str);
                self.note_subagent_call(u);
                {
                    let mut calls = self.calls.lock().unwrap();
                    let call = calls.entry(id.clone()).or_insert_with(|| Call {
                        raw: raw_tool_name(u),
                        ..Default::default()
                    });
                    if u.get("rawInput").is_some() {
                        if let Some(plan) = crate::plan::acp_tool_call(&call.raw, u) {
                            call.plan = Some(plan);
                        }
                        let (name, input) = tool_of(&call.raw, u);
                        if !call.announced || says_what(&input) {
                            call.name = name;
                            call.input = input;
                        }
                    }
                }
                let done = matches!(status, Some("completed" | "failed"));
                if done {
                    // A call that never said more is shown as it is.
                    self.announce_now(&id);
                    let call = self.calls.lock().unwrap().remove(&id);
                    if status == Some("completed")
                        && let Some(plan) = call.and_then(|c| c.plan)
                    {
                        self.emit(AgentEvent::Plan(plan));
                    }
                    self.emit(AgentEvent::ToolResult {
                        tool_use_id: id,
                        is_error: status == Some("failed"),
                    });
                    self.emit(AgentEvent::MessageComplete {
                        uuid: None,
                        role: "user".into(),
                    });
                } else {
                    self.announce(&id);
                }
            }
            "config_option_update" => {
                if let Some(opts) = u.get("configOptions") {
                    self.on_config(opts, true);
                }
            }
            // ACP session modes, should OpenCode offer them: their ids are
            // Burrow's values.
            "current_mode_update" => {
                if let Some(mode) = u.get("currentModeId").and_then(Value::as_str) {
                    self.emit(AgentEvent::PermissionModeReported {
                        mode: mode.to_string(),
                    });
                }
            }
            "usage_update" => {
                if let Some(c) = crate::context::acp_usage(u) {
                    self.emit(AgentEvent::ContextUsage(c));
                }
            }
            // ACP's plan, should OpenCode send one (2.6.7 doesn't; its
            // `todowrite` calls are read above).
            "plan" => self.emit(AgentEvent::Plan(crate::plan::acp(u))),
            // Our own prompt, commands, titles.
            _ => {}
        }
    }

    /// A `subagent` (or `task`) call names the agent it starts and the
    /// description its child session takes as title.
    fn note_subagent_call(&self, u: &Value) {
        let input = u.get("rawInput").unwrap_or(&Value::Null);
        let field = |k: &str| input.get(k).and_then(Value::as_str);
        if let (Some(d), Some(a)) = (
            field("description"),
            field("agent").or(field("subagent_type")),
        ) {
            self.agents
                .lock()
                .unwrap()
                .insert(d.to_string(), a.to_string());
        }
    }

    /// Emits a call's `ToolUse` once its input says what it does.
    fn announce(&self, id: &str) {
        let ready = self
            .calls
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|c| !c.announced && says_what(&c.input));
        if ready {
            self.announce_now(id);
        }
    }

    /// Emits a call's `ToolUse` if it hasn't gone out yet.
    fn announce_now(&self, id: &str) {
        let call = {
            let mut calls = self.calls.lock().unwrap();
            match calls.get_mut(id) {
                Some(c) if !c.announced => {
                    c.announced = true;
                    Some((c.name.clone(), c.input.clone()))
                }
                _ => None,
            }
        };
        if let Some((name, input)) = call {
            self.emit(AgentEvent::ToolUse {
                id: id.to_string(),
                name,
                input,
            });
            // The message that made the call is in the database.
            self.emit(AgentEvent::MessageComplete {
                uuid: None,
                role: "assistant".into(),
            });
        }
    }

    /// Takes in a `configOptions` list: its ids, the models it lists, the
    /// model's reasoning levels (setting Burrow's again where the model
    /// change dropped it), and (with `report`) a change of primary agent.
    fn on_config(&self, opts: &Value, report: bool) {
        *self.config_ids.lock().unwrap() = config_ids(opts);
        if let Some(f) = &self.on_models {
            let models = models_of(opts);
            if !models.is_empty() {
                f(models);
            }
        }
        self.on_efforts(opts);
        let Some(mode) = config_value(opts, MODE_OPTION) else {
            return;
        };
        let mut last = self.mode.lock().unwrap();
        if last.as_deref() != Some(mode.as_str()) {
            let changed = last.is_some();
            *last = Some(mode.clone());
            drop(last);
            if report && changed {
                self.emit(AgentEvent::PermissionModeReported { mode });
            }
        }
    }

    /// Reports the model's reasoning levels when they change, and sets
    /// Burrow's level where the model offers it but runs on another one
    /// (OpenCode falls back to the default on a model change).
    fn on_efforts(&self, opts: &Value) {
        let (option, levels, current) = match effort_state(opts) {
            Some((o, l, c)) => (Some(o), l, c),
            None => (None, Vec::new(), None),
        };
        {
            let mut last = self.efforts.lock().unwrap();
            if last.as_ref() != Some(&levels) {
                *last = Some(levels.clone());
                drop(last);
                self.emit(AgentEvent::EffortsReported {
                    levels: levels.clone(),
                });
            }
        }
        let want = self.effort.lock().unwrap().clone();
        if let (Some(option), Some(want)) = (option, want)
            && levels.contains(&want)
            && current.as_deref() != Some(want.as_str())
        {
            // Not awaited: its answer comes back through `on_response`
            // without a pending entry and is dropped.
            let id = self.alloc_id();
            let _ = self.write(json!({
                "jsonrpc": "2.0", "id": id, "method": "session/set_config_option",
                "params": {"sessionId": self.sid(), "configId": option, "value": want},
            }));
        }
    }

    /// A `question` form: Burrow's questions card.
    fn on_elicitation(&self, id: Value, params: &Value, line: &str) {
        let Some(form) = acp_form::Form::parse(id.clone(), params, line) else {
            let _ = self.write(acp_form::decline(&id));
            return;
        };
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("oc-perm-{n}");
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
        let tool_use_id = call
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("oc-perm-{n}");
        self.permissions.lock().unwrap().insert(
            request_id.clone(),
            Permission::Tool {
                rpc_id: id,
                options,
            },
        );
        let known = tool_use_id
            .as_ref()
            .and_then(|c| self.calls.lock().unwrap().get(c).cloned());
        let (tool, input) = match known {
            Some(k) if says_what(&k.input) => (k.name, k.input),
            Some(k) => tool_of(&k.raw, call),
            None => tool_of(&raw_tool_name(call), call),
        };
        let context = PermissionContext {
            reason: call
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string),
            ..Default::default()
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
                        message: "the OpenCode process exited".into(),
                    }));
                }
                Pending::Option(request_id) => self.emit(AgentEvent::OptionAnswered {
                    request_id,
                    error: Some("the OpenCode process exited".into()),
                }),
                // The daemon reports the exit of a busy thread itself.
                Pending::Prompt => {}
            }
        }
    }
}

/// The reasoning option of a `configOptions` list: its id, its levels
/// (without [`EFFORT_DEFAULT`]) and its current value. `None`: the model
/// has no levels.
fn effort_state(opts: &Value) -> Option<(String, Vec<String>, Option<String>)> {
    let o = opts.as_array()?.iter().find(|o| {
        o.get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| EFFORT_OPTIONS.contains(&id))
            || o.get("category").and_then(Value::as_str) == Some("thought_level")
    })?;
    let id = o.get("id")?.as_str()?.to_string();
    let levels = o
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.get("value").and_then(Value::as_str))
        .filter(|v| *v != EFFORT_DEFAULT)
        .map(str::to_string)
        .collect();
    let current = o
        .get("currentValue")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some((id, levels, current))
}

/// The current value of config option `id` in a `configOptions` list.
fn config_value(opts: &Value, id: &str) -> Option<String> {
    opts.as_array()?
        .iter()
        .find(|o| o.get("id").and_then(Value::as_str) == Some(id))?
        .get("currentValue")?
        .as_str()
        .map(str::to_string)
}

/// The models the `model` option of a `configOptions` list offers. Its
/// values are `provider/model` and its names "Provider / Model"; grouped
/// options (ACP allows `{group, name, options}`) are flattened.
pub fn models_of(opts: &Value) -> Vec<AgentModel> {
    fn walk(options: &[Value], out: &mut Vec<AgentModel>) {
        for o in options {
            if let Some(inner) = o.get("options").and_then(Value::as_array) {
                walk(inner, out);
                continue;
            }
            let Some(id) = o.get("value").and_then(Value::as_str) else {
                continue;
            };
            let full = o.get("name").and_then(Value::as_str).unwrap_or(id);
            out.push(agent_model(id, full));
        }
    }
    let mut out = Vec::new();
    if let Some(model) = opts.as_array().and_then(|a| {
        a.iter()
            .find(|o| o.get("id").and_then(Value::as_str) == Some("model"))
    }) && let Some(options) = model.get("options").and_then(Value::as_array)
    {
        walk(options, &mut out);
    }
    out
}

/// A model from its id (`openrouter/anthropic/claude-opus-5`) and the name
/// OpenCode gives it ("OpenRouter / Claude Opus 5").
pub fn agent_model(id: &str, full: &str) -> AgentModel {
    let (provider, name) = match full.split_once(" / ") {
        Some((p, n)) => (p.trim().to_string(), n.trim().to_string()),
        None => (String::new(), full.trim().to_string()),
    };
    let provider = if provider.is_empty() {
        id.split_once('/')
            .map(|(p, _)| p.to_string())
            .unwrap_or_default()
    } else {
        provider
    };
    AgentModel {
        id: id.to_string(),
        name: if name.is_empty() {
            id.to_string()
        } else {
            name
        },
        provider,
        efforts: Vec::new(),
        default: false,
    }
}

/// The ids of a `configOptions` list.
fn config_ids(opts: &Value) -> Vec<String> {
    opts.as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o.get("id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

pub struct AcpControl {
    shared: Arc<Shared>,
}

impl AcpControl {
    fn option_id(&self) -> String {
        let n = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        format!("{OPTION_REQUEST_PREFIX}{n}")
    }

    /// Answers an option change at once (nothing to send, or refused).
    fn answer_now(&self, error: Option<String>) -> String {
        let id = self.option_id();
        self.shared.emit(AgentEvent::OptionAnswered {
            request_id: id.clone(),
            error,
        });
        id
    }

    fn send_option(&self, method: &str, params: Value) -> anyhow::Result<String> {
        let id = self.option_id();
        self.shared
            .request(json!(id), method, params, Pending::Option(id.clone()))?;
        Ok(id)
    }

    fn prompt(&self, blocks: Vec<Value>) -> anyhow::Result<()> {
        let id = self.shared.alloc_id();
        let params = json!({"sessionId": self.shared.sid(), "prompt": blocks});
        self.shared
            .request(id, "session/prompt", params, Pending::Prompt)
    }
}

/// The request that sets the model: the `model` config option where the
/// conversation has one, else ACP's `session/set_model`.
fn model_request(sid: &str, config_ids: &[String], model: &str) -> (&'static str, Value) {
    if config_ids.iter().any(|c| c == "model") {
        (
            "session/set_config_option",
            json!({"sessionId": sid, "configId": "model", "value": model}),
        )
    } else {
        (
            "session/set_model",
            json!({"sessionId": sid, "modelId": model}),
        )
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

    fn send_prompt(&self, prompt: &Prompt) -> anyhow::Result<()> {
        self.prompt(prompt_blocks(
            prompt,
            self.shared.images.load(Ordering::Relaxed),
        ))
    }

    fn can_steer(&self) -> bool {
        self.shared.steering.load(Ordering::Relaxed)
    }

    /// `_session/steering` (verified on OpenCode 2.6.7): the message
    /// joins the running turn at its next step, and the turn's
    /// `session/prompt` answers as usual. `outcome` is `injected` then; a
    /// session with no turn running answers otherwise and takes nothing.
    fn steer<'a>(&'a self, prompt: &'a Prompt) -> crate::Steering<'a> {
        Box::pin(async move {
            if !self.can_steer() {
                anyhow::bail!("this OpenCode can't take a message during a turn");
            }
            let blocks = prompt_blocks(prompt, self.shared.images.load(Ordering::Relaxed));
            let params = json!({"sessionId": self.shared.sid(), "prompt": blocks});
            let r =
                tokio::time::timeout(STEER_TIMEOUT, self.shared.call("_session/steering", params))
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!("OpenCode did not answer _session/steering in time")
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
        let ids = self.shared.config_ids.lock().unwrap().clone();
        let (method, params) = model_request(&self.shared.sid(), &ids, model);
        self.send_option(method, params)
    }

    /// The `mode` config option (the primary agent), else ACP's
    /// `session/set_mode`.
    fn set_permission_mode(&self, mode: &str) -> anyhow::Result<Vec<String>> {
        let Some(mode) = super::session_mode(Some(mode)) else {
            anyhow::bail!("no OpenCode agent for {mode}");
        };
        let ids = self.shared.config_ids.lock().unwrap().clone();
        let (method, params) = mode_request(&self.shared.sid(), &ids, mode);
        Ok(vec![self.send_option(method, params)?])
    }

    fn apply_settings(&self, settings: Value) -> anyhow::Result<String> {
        if let Some(effort) = settings.get("effortLevel") {
            let want = effort.as_str().map(str::to_string);
            *self.shared.effort.lock().unwrap() = want.clone();
            let ids = self.shared.config_ids.lock().unwrap().clone();
            let offered = self
                .shared
                .efforts
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_default();
            let value = want.unwrap_or_else(|| EFFORT_DEFAULT.to_string());
            match effort_option(&ids) {
                // Kept for a model that offers it (see `on_efforts`).
                Some(option) if value == EFFORT_DEFAULT || offered.contains(&value) => {
                    let params =
                        json!({"sessionId": self.shared.sid(), "configId": option, "value": value});
                    return self.send_option("session/set_config_option", params);
                }
                // This model has no such level (or none at all, or this is
                // OpenCode 2.5): it is set once the model offers it.
                _ => return Ok(self.answer_now(None)),
            }
        }
        let error = match settings.get("ultracode") {
            Some(Value::Bool(true)) => {
                Some("OpenCode has no ultracode mode (it is a Claude Code feature)".into())
            }
            _ => None,
        };
        Ok(self.answer_now(error))
    }

    fn shutdown(&self) {
        // Closing stdin ends `opencode acp`; kill it if it lingers.
        self.shared.stdin_tx.lock().unwrap().take();
        if let Some(k) = self.shared.kill_tx.lock().unwrap().take() {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let _ = k.send(());
            });
        }
    }
}

/// Starts `opencode acp`, opens the session and applies its options.
pub async fn launch(plan: LaunchPlan) -> anyhow::Result<LiveSession> {
    let LaunchPlan {
        mut cmd,
        cwd,
        open,
        mcp_servers,
        add_dirs,
        options,
        on_exit,
        on_models,
    } = plan;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(&cwd)
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to start opencode: {e}"))?;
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
            tracing::debug!(target: "opencode::stderr", "{l}");
            let mut t = tail_w.lock().unwrap();
            if t.len() == STDERR_TAIL_LINES {
                t.pop_front();
            }
            t.push_back(l);
        }
    });

    let shared = Arc::new(Shared::new(
        stdin_tx,
        Some(kill_tx),
        ev_tx.clone(),
        on_models,
    ));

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
        if let Some(f) = on_exit {
            let sid = sup_shared.sid();
            if !sid.is_empty() {
                let _ = tokio::task::spawn_blocking(move || f(sid)).await;
            }
        }
        let _ = ev_tx.send(AgentEvent::Exited {
            code: status.and_then(|s| s.code()),
            stderr_tail,
        });
    });

    let control = Arc::new(AcpControl {
        shared: shared.clone(),
    });
    match handshake(&shared, &cwd, open, mcp_servers, &add_dirs, &options).await {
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

impl Shared {
    fn new(
        stdin_tx: mpsc::UnboundedSender<String>,
        kill_tx: Option<oneshot::Sender<()>>,
        ev_tx: mpsc::UnboundedSender<AgentEvent>,
        on_models: Option<OnModels>,
    ) -> Self {
        Self {
            stdin_tx: Mutex::new(Some(stdin_tx)),
            kill_tx: Mutex::new(kill_tx),
            ev_tx,
            session_id: Mutex::new(String::new()),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            permissions: Mutex::new(HashMap::new()),
            calls: Mutex::new(HashMap::new()),
            replaying: Mutex::new(None),
            stream: Mutex::new(Stream::default()),
            images: AtomicBool::new(false),
            steering: AtomicBool::new(false),
            config_ids: Mutex::new(Vec::new()),
            mode: Mutex::new(None),
            effort: Mutex::new(None),
            efforts: Mutex::new(None),
            on_models,
            children: Mutex::default(),
            agents: Mutex::default(),
        }
    }
}

/// The config option holding a reasoning level, among `ids`.
fn effort_option(ids: &[String]) -> Option<&'static str> {
    EFFORT_OPTIONS
        .iter()
        .copied()
        .find(|o| ids.iter().any(|i| i == o))
}

/// The request that sets the primary agent: the `mode` config option where
/// the session has one, else ACP's `session/set_mode`.
fn mode_request(sid: &str, config_ids: &[String], mode: &str) -> (&'static str, Value) {
    if config_ids.iter().any(|c| c == MODE_OPTION) {
        (
            "session/set_config_option",
            json!({"sessionId": sid, "configId": MODE_OPTION, "value": mode}),
        )
    } else {
        (
            "session/set_mode",
            json!({"sessionId": sid, "modeId": mode}),
        )
    }
}

/// The mode ids a `session/new` (or load, fork) answer offers.
fn mode_ids(opened: &Value) -> Vec<String> {
    opened
        .pointer("/modes/availableModes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

async fn handshake(
    shared: &Arc<Shared>,
    cwd: &std::path::Path,
    open: Open,
    mcp_servers: Vec<Value>,
    add_dirs: &[PathBuf],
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
                    "elicitation": acp_form::capability(),
                    // Subagents' updates come apart, as CHILD_UPDATE.
                    "_meta": {"opencode/child-session-updates": true},
                },
                "clientInfo": {"name": "burrow", "version": env!("CARGO_PKG_VERSION")},
            }),
        )
        .await
        .map_err(|e| anyhow::anyhow!("opencode acp did not start: {e}"))?;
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
    let can_fork = init
        .pointer("/agentCapabilities/sessionCapabilities/fork")
        .is_some_and(|f| !f.is_null() && f != &Value::Bool(false));
    let cwd = cwd.to_string_lossy().into_owned();
    let dirs: Vec<String> = add_dirs
        .iter()
        .map(|d| d.to_string_lossy().into_owned())
        .collect();
    let mut params = json!({"cwd": cwd, "mcpServers": mcp_servers});
    if !dirs.is_empty() {
        params["additionalDirectories"] = json!(dirs);
    }
    let new_id = |r: &Value, method: &str| -> anyhow::Result<String> {
        Ok(r.get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("{method} returned no sessionId"))?
            .to_string())
    };
    let (session_id, opened) = match open {
        Open::New => {
            let r = shared
                .call("session/new", params)
                .await
                .map_err(|e| anyhow::anyhow!("OpenCode could not start a session: {e}"))?;
            (new_id(&r, "session/new")?, r)
        }
        Open::Fork(parent) => {
            if !can_fork {
                anyhow::bail!(
                    "this OpenCode can't branch a session (it offers no ACP session/fork)"
                );
            }
            params["sessionId"] = json!(parent);
            let r = shared
                .call("session/fork", params)
                .await
                .map_err(|e| anyhow::anyhow!("OpenCode could not fork session {parent}: {e}"))?;
            (new_id(&r, "session/fork")?, r)
        }
        Open::Load(id) => {
            if !can_load {
                anyhow::bail!("this OpenCode cannot load saved sessions over ACP");
            }
            *shared.session_id.lock().unwrap() = id.clone();
            params["sessionId"] = json!(id);
            // Updates before the load's answer replay the history.
            let load_id = shared.alloc_id();
            *shared.replaying.lock().unwrap() = Some(key(&load_id));
            let r = shared.call_id(load_id, "session/load", params).await;
            *shared.replaying.lock().unwrap() = None;
            let r = r.map_err(|e| anyhow::anyhow!("OpenCode could not open session {id}: {e}"))?;
            (id, r)
        }
    };
    *shared.session_id.lock().unwrap() = session_id.clone();
    // Set on each model that offers it, starting with this one.
    *shared.effort.lock().unwrap() = options.effort.clone();
    if let Some(opts) = opened.get("configOptions") {
        shared.on_config(opts, false);
    }
    // The `model` option's value (`provider/model`), which is what Burrow
    // sets.
    let current_model = opened
        .get("configOptions")
        .and_then(Value::as_array)
        .and_then(|o| {
            o.iter()
                .find(|c| c.get("id").and_then(Value::as_str) == Some("model"))
        })
        .and_then(|c| c.get("currentValue"))
        .or_else(|| opened.pointer("/models/currentModelId"))
        .and_then(Value::as_str)
        .map(str::to_string);
    shared.emit(AgentEvent::SessionIdAssigned {
        session_id: session_id.clone(),
        model: options.model.clone().or(current_model),
        permission_mode: None,
    });
    // Options: each one that fails is reported, and the conversation runs on.
    let mut calls: Vec<(String, &'static str, Value)> = Vec::new();
    if let Some(m) = &options.model {
        let ids = shared.config_ids.lock().unwrap().clone();
        let (method, params) = model_request(&session_id, &ids, m);
        calls.push((format!("the model to {m}"), method, params));
    }
    let ids = shared.config_ids.lock().unwrap().clone();
    if let Some(mode) = &options.mode {
        let offered = mode_ids(&opened);
        if ids.iter().any(|i| i == MODE_OPTION) || offered.is_empty() || offered.contains(mode) {
            let (method, params) = mode_request(&session_id, &ids, mode);
            calls.push((format!("the agent to {mode}"), method, params));
        } else {
            shared.emit(AgentEvent::Error {
                message: format!(
                    "OpenCode has no {mode} agent here (it offers {}); the session runs on its default agent",
                    offered.join(", ")
                ),
            });
        }
    }
    for (what, method, params) in calls {
        match shared.call(method, params).await {
            // The model's options (and its levels) come with the answer.
            Ok(r) => {
                if let Some(opts) = r.get("configOptions") {
                    shared.on_config(opts, false);
                }
            }
            Err(e) => {
                tracing::warn!("opencode: could not set {what}: {e:#}");
                shared.emit(AgentEvent::Error {
                    message: format!("OpenCode could not set {what}: {e:#}"),
                });
            }
        }
    }
    if options.probe_efforts
        && let Some(opts) = opened.get("configOptions")
    {
        probe_efforts(shared, &session_id, opts).await;
    }
    Ok(())
}

/// Lists every model with its reasoning levels (OpenCode only names a
/// model's levels while the session runs on it) and which one new sessions
/// start on, by switching this throwaway session through them all (some
/// 80 models in half a second). Ends on the model it started on: OpenCode
/// opens new sessions on the model a session last used, so leaving it on
/// the last one listed would change the user's default.
async fn probe_efforts(shared: &Arc<Shared>, sid: &str, opts: &Value) {
    let mut models = models_of(opts);
    let Some(start) = config_value(opts, "model") else {
        return;
    };
    if models.is_empty() {
        return;
    }
    let set = |model: &str| json!({"sessionId": sid, "configId": "model", "value": model});
    let levels = |opts: Option<&Value>| {
        opts.and_then(effort_state)
            .map(|(_, levels, _)| levels)
            .unwrap_or_default()
    };
    let mut moved = false;
    for m in &mut models {
        if m.id == start {
            m.default = true;
            m.efforts = levels(Some(opts));
            continue;
        }
        moved = true;
        match shared.call("session/set_config_option", set(&m.id)).await {
            Ok(r) => m.efforts = levels(r.get("configOptions")),
            Err(e) => tracing::debug!("opencode: no levels for {}: {e:#}", m.id),
        }
    }
    if moved && let Err(e) = shared.call("session/set_config_option", set(&start)).await {
        tracing::warn!("opencode: could not set the probe back to {start}: {e:#}");
    }
    if let Some(f) = &shared.on_models {
        f(models);
    }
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
        let s = Arc::new(Shared::new(in_tx, None, ev_tx, None));
        *s.session_id.lock().unwrap() = "S".into();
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

    /// A subagent as OpenCode 2.6.7 reports it with child-session updates
    /// asked for (captured): the parent's `subagent` call, then the child's
    /// `opencode/session/child_update` status and updates. It is a task;
    /// its calls and text stay out of the conversation.
    #[test]
    fn subagents_become_tasks() {
        let (s, mut ev, _) = shared();
        let child = |rest: Value| {
            let mut p = json!({"rootSessionId": "S", "childSessionId": "ses_c1", "parentSessionId": "S", "depth": 1, "title": "Run echo hello-from-sub"});
            p.as_object_mut()
                .unwrap()
                .extend(rest.as_object().unwrap().clone());
            json!({"jsonrpc": "2.0", "method": "opencode/session/child_update", "params": p})
                .to_string()
        };
        let meta = json!({"opencode/child-session": {"id": "ses_c1", "parentID": "S", "depth": 1, "title": "Run echo hello-from-sub"}});
        for l in [
            update(
                json!({"sessionUpdate": "tool_call", "toolCallId": "call-e7", "name": "subagent", "title": "subagent", "kind": "think", "status": "pending", "rawInput": {}}),
            ),
            update(
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "call-e7", "status": "in_progress", "kind": "think", "title": "subagent", "rawInput": {"agent": "general", "description": "Run echo hello-from-sub", "prompt": "Run the shell command echo hello-from-sub and reply with its output only."}}),
            ),
            child(json!({"type": "status", "status": "created"})),
            child(json!({"type": "status", "status": "running"})),
            child(
                json!({"type": "update", "update": {"sessionUpdate": "tool_call", "toolCallId": "ses_c1:call-5d", "name": "shell", "title": "Run echo hello-from-sub: shell", "kind": "execute", "status": "pending", "rawInput": {"cwd": "/w"}, "_meta": meta}}),
            ),
            child(
                json!({"type": "update", "update": {"sessionUpdate": "tool_call_update", "toolCallId": "ses_c1:call-5d", "status": "in_progress", "kind": "execute", "title": "Run echo hello-from-sub: echo hello-from-sub", "rawInput": {"command": "echo hello-from-sub", "cwd": "/w"}, "_meta": meta}}),
            ),
            child(
                json!({"type": "update", "update": {"sessionUpdate": "tool_call_update", "toolCallId": "ses_c1:call-5d", "status": "completed", "content": [{"type": "content", "content": {"type": "text", "text": "hello-from-sub\n"}}], "_meta": meta}}),
            ),
            child(
                json!({"type": "update", "update": {"sessionUpdate": "agent_message_chunk", "messageId": "msg_29", "content": {"type": "text", "text": "hello"}, "_meta": meta}}),
            ),
            child(
                json!({"type": "update", "update": {"sessionUpdate": "agent_message_chunk", "messageId": "msg_29", "content": {"type": "text", "text": "-from-sub"}, "_meta": meta}}),
            ),
            child(json!({"type": "status", "status": "completed"})),
        ] {
            s.on_line(&l);
        }
        let evs = drain(&mut ev);
        let mut book = crate::claude::tasks::TaskBook::default();
        let mut doing = Vec::new();
        for e in &evs {
            match e {
                AgentEvent::Task(v) => {
                    book.apply(v, 1_000);
                    if let Some(d) = v.get("description").and_then(Value::as_str) {
                        doing.push(d.to_string());
                    }
                }
                AgentEvent::ToolUse { name, .. } => assert_eq!(name, "task"),
                AgentEvent::TextDelta { .. } => {
                    panic!("the subagent's text is not the conversation's")
                }
                _ => {}
            }
        }
        let t = &book.list()[0];
        assert_eq!(
            (t.id.as_str(), t.name.as_str()),
            ("ses_c1", "Run echo hello-from-sub")
        );
        assert_eq!(t.agent_type.as_deref(), Some("general"));
        assert_eq!(t.status, burrow_protocol::TaskStatus::Completed);
        assert_eq!(t.summary.as_deref(), Some("hello-from-sub"));
        assert_eq!(t.tool_uses, 1);
        assert!(
            doing.iter().any(|d| d.contains("echo hello-from-sub")),
            "{doing:?}"
        );
    }

    /// The `configOptions` OpenCode 2.5.1 answers `session/new` with (two
    /// of its models).
    fn options(model: &str, mode: &str) -> Value {
        json!([
            {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": model,
             "options": [
                {"value": "github-copilot/claude-opus-5.5", "name": "GitHub Copilot / Claude Opus 5.5"},
                {"value": "openrouter/anthropic/claude-opus-5", "name": "OpenRouter / Anthropic: Claude Opus 5"},
                {"group": "x", "name": "Grouped", "options": [{"value": "local/m", "name": "m"}]},
             ]},
            {"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": mode,
             "options": [{"value": "build", "name": "build"}, {"value": "plan", "name": "plan"}]},
        ])
    }

    #[test]
    fn a_completed_todowrite_sets_the_plan() {
        let (s, mut ev, _input) = shared();
        // Announced empty, as OpenCode 2.6.7 announces calls; the input
        // comes with an update.
        s.on_line(&update(json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "name": "todowrite", "title": "todowrite", "kind": "other", "status": "pending", "locations": [], "rawInput": {}})));
        s.on_line(&update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "in_progress", "kind": "other", "title": "todowrite", "rawInput": {"todos": [{"content": "Say hello", "status": "completed", "priority": "high"}, {"content": "Wave", "status": "in_progress", "priority": "low"}]}})));
        let early = drain(&mut ev);
        assert!(
            !early.iter().any(|e| matches!(e, AgentEvent::Plan(_))),
            "{early:?}"
        );
        s.on_line(&update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed", "content": []})));
        s.on_line(&update(json!({"sessionUpdate": "plan", "entries": []})));
        let plans: Vec<_> = drain(&mut ev)
            .into_iter()
            .filter_map(|e| match e {
                AgentEvent::Plan(p) => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0][1].text, "Wave");
        assert_eq!(plans[0][1].status, burrow_protocol::PlanStatus::InProgress);
        assert!(plans[1].is_empty());
    }

    #[test]
    fn a_call_is_announced_once_its_input_arrives() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        c.send_user("hi").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(sent["method"], "session/prompt");
        // As OpenCode 2.5.1 sends a shell call.
        s.on_line(&update(json!({"sessionUpdate": "agent_thought_chunk", "messageId": "m1:reasoning:0", "content": {"type": "text", "text": "hm"}})));
        s.on_line(&update(json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "name": "shell", "title": "shell", "kind": "execute", "status": "pending", "rawInput": {"cwd": "/p"}})));
        let mut evs = drain(&mut ev);
        assert!(!evs.iter().any(|e| matches!(e, AgentEvent::ToolUse { .. })));
        for _ in 0..2 {
            s.on_line(&update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "in_progress", "kind": "execute", "title": "echo hi && ls", "rawInput": {"command": "echo hi && ls", "cwd": "/p"}})));
        }
        s.on_line(&update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed", "content": [{"type": "content", "content": {"type": "text", "text": "f.txt\n"}}]})));
        s.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "messageId": "m2", "content": {"type": "text", "text": "done"}})));
        s.on_line(&json!({"jsonrpc": "2.0", "id": sent["id"], "result": {"stopReason": "end_turn", "usage": {}}}).to_string());
        evs.extend(drain(&mut ev));
        let tools: Vec<(String, Value)> = evs
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ToolUse { name, input, .. } => {
                    Some((name.clone(), input["command"].clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(tools, vec![("bash".to_string(), json!("echo hi && ls"))]);
        assert!(evs.iter().any(|e| matches!(e, AgentEvent::ToolResult { tool_use_id, is_error: false } if tool_use_id == "c1")));
        let starts: Vec<&str> = evs
            .iter()
            .filter_map(|e| match e {
                AgentEvent::BlockStart { api_id, .. } => Some(api_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(starts, ["m1:reasoning:0", "m2"]);
        assert!(matches!(
            evs.last(),
            Some(AgentEvent::TurnComplete {
                is_error: false,
                ..
            })
        ));
    }

    #[test]
    fn a_failed_prompt_ends_the_turn_as_an_error() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        c.send_user("hi").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        s.on_line(&json!({"jsonrpc": "2.0", "id": sent["id"], "error": {"code": -32603, "message": "Provider request failed with HTTP 429: quota exceeded"}}).to_string());
        let end = drain(&mut ev).pop().unwrap();
        assert!(
            matches!(end, AgentEvent::TurnComplete { is_error: true, result: Some(r), .. } if r.contains("429"))
        );
    }

    #[test]
    fn models_and_the_agent_come_from_config_options() {
        let models = models_of(&options("x", "build"));
        let got: Vec<(&str, &str, &str)> = models
            .iter()
            .map(|m| (m.id.as_str(), m.provider.as_str(), m.name.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (
                    "github-copilot/claude-opus-5.5",
                    "GitHub Copilot",
                    "Claude Opus 5.5"
                ),
                (
                    "openrouter/anthropic/claude-opus-5",
                    "OpenRouter",
                    "Anthropic: Claude Opus 5"
                ),
                ("local/m", "local", "m"),
            ]
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let (ev_tx, mut ev) = mpsc::unbounded_channel();
        let (in_tx, mut input) = mpsc::unbounded_channel();
        let on: OnModels = Arc::new(move |m: Vec<AgentModel>| seen2.lock().unwrap().push(m.len()));
        let s = Arc::new(Shared::new(in_tx, None, ev_tx, Some(on)));
        *s.session_id.lock().unwrap() = "S".into();
        s.on_config(
            &options("openrouter/anthropic/claude-opus-5", "build"),
            false,
        );
        let c = AcpControl { shared: s.clone() };
        c.set_model("github-copilot/claude-opus-5.5").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(
            (sent["method"].as_str(), sent["params"]["configId"].as_str()),
            (Some("session/set_config_option"), Some("model"))
        );
        let ids = c.set_permission_mode("plan").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(sent["params"]["configId"], MODE_OPTION);
        assert_eq!(sent["params"]["value"], "plan");
        s.on_line(&json!({"jsonrpc": "2.0", "id": ids[0], "result": {}}).to_string());
        // OpenCode reports the switch; the same mode again is no news.
        s.on_line(&update(
            json!({"sessionUpdate": "config_option_update", "configOptions": options("x", "plan")}),
        ));
        s.on_line(&update(
            json!({"sessionUpdate": "config_option_update", "configOptions": options("x", "plan")}),
        ));
        assert_eq!(
            drain(&mut ev),
            vec![
                // The first options: this model has no levels.
                AgentEvent::EffortsReported { levels: vec![] },
                AgentEvent::OptionAnswered {
                    request_id: ids[0].clone(),
                    error: None
                },
                AgentEvent::PermissionModeReported {
                    mode: "plan".into()
                },
            ]
        );
        assert_eq!(*seen.lock().unwrap(), [3, 3, 3]);
        // No reasoning option: effort changes are answered at once.
        let id = c.apply_settings(json!({"effortLevel": "high"})).unwrap();
        assert!(drain(&mut input).is_empty());
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::OptionAnswered {
                request_id: id,
                error: None
            }]
        );
    }

    /// `options` with OpenCode 2.6.7's `effort` option, as it lists it
    /// for a model with variants (`current`: its value).
    fn options_with_effort(model: &str, levels: &[&str], current: &str) -> Value {
        let mut o = options(model, "build");
        if !levels.is_empty() {
            let values: Vec<Value> = levels
                .iter()
                .chain([&EFFORT_DEFAULT])
                .map(|v| json!({"value": v, "name": v}))
                .collect();
            o.as_array_mut().unwrap().insert(
                1,
                json!({"id": "effort", "name": "Effort", "category": "thought_level", "type": "select",
                       "currentValue": current, "options": values}),
            );
        }
        o
    }

    #[test]
    fn effort_follows_the_models_variants() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        let opus = "github-copilot/claude-opus-5.5";
        s.on_config(&options_with_effort("local/m", &[], ""), false);
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::EffortsReported { levels: vec![] }]
        );
        // A level this model lacks is kept for later, not sent.
        let id = c.apply_settings(json!({"effortLevel": "high"})).unwrap();
        assert!(drain(&mut input).is_empty());
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::OptionAnswered {
                request_id: id,
                error: None
            }]
        );
        // A model with variants: its levels are reported and Burrow's is
        // set (OpenCode answers a model change with the new options).
        let id = c.set_model(opus).unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        let levels = ["low", "medium", "high", "xhigh", "max"];
        s.on_line(&json!({"jsonrpc": "2.0", "id": sent["id"], "result": {"configOptions": options_with_effort(opus, &levels, "default")}}).to_string());
        assert_eq!(
            drain(&mut ev),
            vec![
                AgentEvent::EffortsReported {
                    levels: levels.iter().map(|l| l.to_string()).collect()
                },
                AgentEvent::OptionAnswered {
                    request_id: id,
                    error: None
                },
            ]
        );
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(sent["method"], "session/set_config_option");
        assert_eq!(sent["params"]["configId"], "effort");
        assert_eq!(sent["params"]["value"], "high");
        // Its answer is dropped, and with the level on, nothing more goes.
        s.on_line(&json!({"jsonrpc": "2.0", "id": sent["id"], "result": {"configOptions": options_with_effort(opus, &levels, "high")}}).to_string());
        assert!(drain(&mut ev).is_empty());
        assert!(drain(&mut input).is_empty());
        // Back to the model's default: sent as OpenCode's "default".
        let id = c.apply_settings(json!({"effortLevel": null})).unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(sent["params"]["value"], EFFORT_DEFAULT);
        s.on_line(&json!({"jsonrpc": "2.0", "id": sent["id"], "result": {"configOptions": options_with_effort(opus, &levels, "default")}}).to_string());
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::OptionAnswered {
                request_id: id,
                error: None
            }]
        );
        assert!(drain(&mut input).is_empty());
    }

    #[test]
    fn permissions_round_trip() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        s.on_line(&update(json!({"sessionUpdate": "tool_call", "toolCallId": "c9", "name": "edit", "title": "edit", "kind": "edit", "rawInput": {"filePath": "/p/a.rs", "oldString": "a", "newString": "b"}})));
        drain(&mut ev);
        s.on_line(&json!({"jsonrpc": "2.0", "id": 70, "method": "session/request_permission", "params": {
            "sessionId": "S",
            "options": [{"optionId": "once", "name": "Allow once", "kind": "allow_once"}, {"optionId": "always", "name": "Always allow", "kind": "allow_always"}, {"optionId": "reject", "name": "Reject", "kind": "reject_once"}],
            "toolCall": {"toolCallId": "c9", "title": "edit"}}}).to_string());
        let evs = drain(&mut ev);
        let AgentEvent::PermissionRequest {
            request_id,
            tool,
            input: inp,
            ..
        } = &evs[0]
        else {
            panic!("{evs:?}")
        };
        assert_eq!(
            (tool.as_str(), inp["path"].as_str()),
            ("edit", Some("/p/a.rs"))
        );
        c.answer_permission(
            request_id,
            PermissionAnswer::Deny {
                message: String::new(),
            },
        )
        .unwrap();
        let reply: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(
            (
                reply["id"].clone(),
                reply["result"]["outcome"]["optionId"].clone()
            ),
            (json!(70), json!("reject"))
        );
    }

    #[test]
    fn load_replay_is_skipped() {
        let (s, mut ev, _input) = shared();
        *s.replaying.lock().unwrap() = Some(key(&json!(5)));
        s.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "old"}})));
        s.on_line(&json!({"jsonrpc": "2.0", "id": 5, "result": {}}).to_string());
        s.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "new"}})));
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
    fn question_forms_are_question_cards() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        // As 2.6.7 sends it (captured).
        let ask = |id: u32| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"elicitation/create","params":{{"mode":"form","sessionId":"S","toolCallId":"call-01","message":"Questions","requestedSchema":{{"type":"object","properties":{{"q0":{{"type":"string","title":"Colour","description":"Which colour do you like?","oneOf":[{{"const":"Red","title":"Red","description":"The colour red"}},{{"const":"Green","title":"Green","description":"The colour green"}}]}},"q0_custom":{{"type":"string","title":"Colour (other)","description":"Type your own answer"}}}},"required":[]}}}}}}"#
            )
        };
        s.on_line(&ask(0));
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
        assert_eq!(tool_use_id.as_deref(), Some("call-01"));
        assert_eq!(context.intention, None);
        assert_eq!(
            (&q["questions"][0]["header"], &q["questions"][0]["question"]),
            (&json!("Colour"), &json!("Which colour do you like?"))
        );
        let mut answered = q.clone();
        answered["answers"] = json!({"Which colour do you like?": "Green"});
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
            json!({"jsonrpc": "2.0", "id": 0, "result": {"action": "accept", "content": {"q0": "Green"}}})
        );
        s.on_line(&ask(1));
        drain(&mut ev);
        c.interrupt().unwrap();
        let sent: Vec<Value> = drain(&mut input)
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            sent[1],
            json!({"jsonrpc": "2.0", "id": 1, "result": {"action": "cancel"}})
        );
    }

    #[test]
    fn usage_updates_report_the_context() {
        let (s, mut ev, _input) = shared();
        // As OpenCode 2.6.7 sends it.
        s.on_line(&update(json!({"sessionUpdate": "usage_update", "used": 14676, "size": 1048576, "cost": {"amount": 0.0097, "currency": "USD"}})));
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::ContextUsage(burrow_protocol::ContextUsage {
                used: 14676,
                window: Some(1048576)
            })]
        );
    }

    /// The probe switches through every model, notes each one's levels and
    /// which one it started on, and ends on that one again.
    #[tokio::test]
    async fn the_probe_lists_each_models_levels_and_sets_the_default_back() {
        let (ev_tx, _ev) = mpsc::unbounded_channel();
        let (in_tx, mut input) = mpsc::unbounded_channel();
        let got: Arc<Mutex<Vec<Vec<AgentModel>>>> = Arc::default();
        let got2 = got.clone();
        let on: OnModels = Arc::new(move |m| got2.lock().unwrap().push(m));
        let s = Arc::new(Shared::new(in_tx, None, ev_tx, Some(on)));
        *s.session_id.lock().unwrap() = "S".into();
        let opus = "github-copilot/claude-opus-5.5";
        let start = options_with_effort("local/m", &["low", "high", "max"], "default");
        let fake = async {
            let mut set = Vec::new();
            // Two other models, then back to the one it started on.
            for _ in 0..3 {
                let sent: Value = serde_json::from_str(&input.recv().await.unwrap()).unwrap();
                let model = sent["params"]["value"].as_str().unwrap().to_string();
                let opts = match model.as_str() {
                    m if m == opus => {
                        options_with_effort(opus, &["low", "xhigh", "max"], "default")
                    }
                    "local/m" => start.clone(),
                    other => options(other, "build"),
                };
                s.on_line(
                    &json!({"jsonrpc": "2.0", "id": sent["id"], "result": {"configOptions": opts}})
                        .to_string(),
                );
                set.push(model);
            }
            set
        };
        let ((), set) = tokio::join!(probe_efforts(&s, "S", &start), fake);
        assert_eq!(set, [opus, "openrouter/anthropic/claude-opus-5", "local/m"]);
        let lists = got.lock().unwrap().clone();
        let probed = lists.last().unwrap();
        let summary: Vec<(&str, Vec<&str>, bool)> = probed
            .iter()
            .map(|m| {
                (
                    m.id.as_str(),
                    m.efforts.iter().map(String::as_str).collect(),
                    m.default,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (opus, vec!["low", "xhigh", "max"], false),
                ("openrouter/anthropic/claude-opus-5", vec![], false),
                ("local/m", vec!["low", "high", "max"], true),
            ]
        );
    }

    /// `initialize`'s `_meta.steering` decides whether `_session/steering`
    /// is offered; its `outcome` whether the message went in (shapes from
    /// OpenCode 2.6.7).
    #[tokio::test]
    async fn steering_goes_through_session_steering() {
        let (s, _ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        let p = Prompt::text("also this");
        // Before 2.2.7 there was no `_meta.steering`.
        assert!(!steering_supported(
            &json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true, "_meta": {"opencode/child-session-updates": true}}})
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
