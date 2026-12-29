//! One `agy acp` child process driving one conversation over the Agent
//! Client Protocol (JSON-RPC 2.0, one message per line on stdio).
//!
//! * [`launch`] starts the process, initializes, opens the conversation
//!   (`session/new`, `session/load` for a resume, `session/fork` for a
//!   branch) and applies the thread's options, before it returns.
//! * The reader task turns `session/update` notifications into
//!   [`AgentEvent`]s, forwards `session/request_permission` and
//!   `elicitation/create` (`ask_question` forms, [`crate::acp_form`]), and
//!   routes responses.
//! * [`AcpControl`] is the [`SessionControl`]: a prompt is a
//!   `session/prompt` request whose response ends the turn.
//!
//! Written from ACP and Antigravity CLI 1.5.x's documented behaviour:
//! `session/load` replays the history before it answers (skipped here),
//! tools are named by `name` (1.5.19+) or in the title ("Run edit_file?",
//! "Running edit_file"), and arguments use the harness's own field names
//! (see [`super::tools`]).

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::subagents;
use super::tools::normalize;
use crate::acp_form;
use crate::subagents::Children;
use crate::{AgentEvent, BlockKind, LiveSession, PermissionAnswer, Prompt, SessionControl};
use burrow_protocol::PermissionContext;

const STDERR_TAIL_LINES: usize = 30;
/// Ids of live option changes (models, effort), as for the other adapters.
pub const OPTION_REQUEST_PREFIX: &str = "burrow-opt-";
/// How long each handshake call (initialize, open, options) may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(90);
/// Block indexes of the live stream: thinking, then text.
pub const THINKING_BLOCK: u32 = 0;
pub const TEXT_BLOCK: u32 = 1;
/// The config option holding the reasoning level.
pub const THOUGHT_LEVEL: &str = "thought_level";

/// How the conversation is opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Open {
    New,
    /// A saved conversation.
    Load(String),
    /// A new conversation copying this one's history (`session/fork`),
    /// optionally branched after the turn containing `at_message_id`
    /// (`_meta.jetbrains.air.fork.messageId`, CLI 1.5.28+).
    Fork {
        parent: String,
        at_message_id: Option<String>,
        earlier_turn: bool,
    },
}

/// Options applied once the conversation is open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionOptions {
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The session mode (`default`, `accept-edits`, `auto`, `plan`);
    /// `None` leaves it as the CLI's settings or the conversation have it.
    pub mode: Option<String>,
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
    /// Called with the conversation id once the process has exited: a
    /// throwaway conversation deletes itself.
    pub on_exit: Option<Box<dyn FnOnce(String) + Send>>,
    /// The CLI's `brain` folder, where subagents are found.
    pub brain: Option<PathBuf>,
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
    /// The text of the turn's latest reply block, while nothing has
    /// followed it: the turn may end on an agy notice ([`agy_notice`]).
    last_text: String,
}

struct Shared {
    stdin_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
    ev_tx: mpsc::UnboundedSender<AgentEvent>,
    session_id: Mutex<String>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<String, Pending>>,
    permissions: Mutex<HashMap<String, Permission>>,
    /// Name and input of each running call, by `toolCallId`.
    calls: Mutex<HashMap<String, (String, Value)>>,
    /// The id of a `session/load` whose replayed updates are skipped.
    replaying: Mutex<Option<String>>,
    stream: Mutex<Stream>,
    /// The agent takes image blocks in a prompt.
    images: AtomicBool,
    /// The conversation's config option ids (`model`, `thought_level`).
    config_ids: Mutex<Vec<String>>,
    /// The CLI's `brain` folder, and the subagents found there.
    brain: Option<PathBuf>,
    children: Mutex<Children>,
}

fn key(id: &Value) -> String {
    id.to_string()
}

fn str_of(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

/// The harness's name of the tool a `tool_call` (or a permission request's
/// `toolCall`) is for: `name` where sent, else read from the title
/// ("Run edit_file?", "Running edit_file"), else ACP's `kind`.
pub fn raw_tool_name(call: &Value) -> String {
    for p in [
        "/name",
        "/_meta/name",
        "/_meta/antigravity/name",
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
    for prefix in ["Running ", "Run "] {
        if let Some(rest) = title.strip_prefix(prefix) {
            let word = rest.trim_end_matches('?').trim();
            if !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            {
                return word.to_string();
            }
        }
    }
    match call.get("kind").and_then(Value::as_str) {
        Some("execute") => "run_command".into(),
        Some("read") => "view_file".into(),
        Some("edit") => "edit_file".into(),
        Some("search") => "grep_search".into(),
        Some("fetch") => "read_url_content".into(),
        Some(k @ ("delete" | "move" | "think")) => k.into(),
        _ if !title.is_empty() => title.to_string(),
        _ => "tool".into(),
    }
}

/// Burrow's name and input for a call.
fn tool_of(call: &Value) -> (String, Value) {
    let (name, mut input) = normalize(
        &raw_tool_name(call),
        call.get("rawInput").unwrap_or(&Value::Null),
    );
    if name == "bash"
        && input.get("command").is_none()
        && let Some(t) = call.get("title").and_then(Value::as_str)
        && let Some(o) = input.as_object_mut()
    {
        // Older servers title a command with its command line.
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

/// The notice agy streams as reply text when a turn fails on its side
/// (1.5.25: a used-up quota, HTTP 429), then ending the turn with
/// `end_turn`: `"\n⚠ Individual quota reached. ... Resets in 2h38m28s.\n"`.
/// The log doesn't keep it.
fn agy_notice(text: &str) -> Option<String> {
    let notice = text.strip_prefix('\n')?.strip_prefix('⚠')?.trim();
    (!notice.is_empty()).then(|| notice.to_string())
}

/// The event a `session/prompt` response becomes; `last_text` is the
/// turn's last reply block, if nothing followed it.
fn turn_complete(result: Result<Value, RpcError>, last_text: &str) -> AgentEvent {
    match result {
        Ok(r) => {
            let reason = r
                .get("stopReason")
                .and_then(Value::as_str)
                .unwrap_or("end_turn")
                .to_string();
            let notice = agy_notice(last_text);
            let (is_error, result) = match reason.as_str() {
                "end_turn" if notice.is_some() => (true, notice),
                "end_turn" | "cancelled" => (false, None),
                "max_tokens" => (true, Some("The reply hit the model's output limit.".into())),
                "max_turn_requests" => (
                    true,
                    Some("The turn hit Antigravity's limit on model requests.".into()),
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
            .ok_or_else(|| anyhow::anyhow!("the Antigravity process is shut down"))?;
        tx.send(v.to_string())
            .map_err(|_| anyhow::anyhow!("the Antigravity process has exited"))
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
            Err(_) => anyhow::bail!("Antigravity did not answer {method} in time"),
            Ok(Err(_)) => anyhow::bail!("the Antigravity process exited during {method}"),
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
                    format!("agy-live-{}", st.synthetic)
                }
            },
        };
        if st.open.as_ref() != Some(&(api_id.clone(), index)) {
            self.close_block(&mut st);
            st.last_text.clear();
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
        if index == TEXT_BLOCK {
            st.last_text.push_str(&text);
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
            tracing::debug!(target: "antigravity::stdout", "{line}");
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
            // A prompt answered while another is out was steered into:
            // Antigravity answers it at once, and the later prompt's
            // answer ends the turn.
            Pending::Prompt if self.prompt_out() => {}
            Pending::Prompt => {
                self.calls.lock().unwrap().clear();
                self.check_subagents(true);
                self.end_stream();
                let last_text = std::mem::take(&mut self.stream.lock().unwrap().last_text);
                // The last steps are on disk by now.
                self.emit(AgentEvent::MessageComplete {
                    uuid: None,
                    role: "assistant".into(),
                });
                self.emit(turn_complete(result, &last_text));
            }
        }
    }

    fn on_notification(&self, method: &str, params: &Value) {
        if method != "session/update" || self.replaying.lock().unwrap().is_some() {
            return;
        }
        if let Some(u) = params.get("update") {
            self.on_update(u);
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
                // `update_steps` sets the plan as it is called.
                if let Some(plan) = crate::plan::acp_tool_call(&raw_tool_name(u), u) {
                    self.emit(AgentEvent::Plan(plan));
                }
                let (name, input) = tool_of(u);
                self.calls
                    .lock()
                    .unwrap()
                    .insert(id.clone(), (name.clone(), input.clone()));
                let mut st = self.stream.lock().unwrap();
                self.close_block(&mut st);
                st.last_text.clear();
                drop(st);
                self.emit(AgentEvent::ToolUse { id, name, input });
                // The planner step that made the call is on disk.
                self.emit(AgentEvent::MessageComplete {
                    uuid: None,
                    role: "assistant".into(),
                });
            }
            "tool_call_update" => {
                let status = u.get("status").and_then(Value::as_str);
                if matches!(status, Some("completed" | "failed")) {
                    let tool_use_id = str_of(u, "toolCallId");
                    let call = self.calls.lock().unwrap().remove(&tool_use_id);
                    if call.is_some_and(|(name, _)| name == "task") {
                        self.check_subagents(false);
                    }
                    self.emit(AgentEvent::ToolResult {
                        tool_use_id,
                        is_error: status == Some("failed"),
                    });
                    self.emit(AgentEvent::MessageComplete {
                        uuid: None,
                        role: "user".into(),
                    });
                }
            }
            "config_option_update" => {
                if let Some(opts) = u.get("configOptions") {
                    *self.config_ids.lock().unwrap() = config_ids(opts);
                }
            }
            // The session mode changed (also on our `session/set_mode`):
            // its ids are Burrow's values.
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
            // ACP's own plan (agy 1.6.1 sends none; `update_steps` is its).
            "plan" => self.emit(AgentEvent::Plan(crate::plan::acp(u))),
            // Our own prompt, commands, titles.
            _ => {}
        }
    }

    /// An `ask_question` form: Burrow's questions card.
    fn on_elicitation(&self, id: Value, params: &Value, line: &str) {
        let Some(form) = acp_form::Form::parse(id.clone(), params, line) else {
            let _ = self.write(acp_form::decline(&id));
            return;
        };
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("agy-perm-{n}");
        let ev = form.request(request_id.clone());
        self.permissions
            .lock()
            .unwrap()
            .insert(request_id, Permission::Form(form));
        self.emit(ev);
    }

    /// Lists the subagents the conversation started that aren't yet
    /// (after an `invoke_subagent` call), and at the end of a turn
    /// (`turn_over`) ends those whose report has reached the parent (see
    /// [`subagents`]). Subagents report nothing live over ACP.
    fn check_subagents(&self, turn_over: bool) {
        let Some(brain) = &self.brain else {
            return;
        };
        let sid = self.sid();
        if sid.is_empty() {
            return;
        }
        let mut out = Vec::new();
        let mut kids = self.children.lock().unwrap();
        for s in subagents::spawned(brain, &sid) {
            if !kids.knows(&s.id) {
                out.push(kids.start(&s.id, &s.role, s.type_name.as_deref()));
            }
        }
        let log = brain
            .join(&sid)
            .join(".system_generated/logs/transcript_full.jsonl");
        if turn_over && kids.any_running() {
            let text = std::fs::read_to_string(log).unwrap_or_default();
            for (id, report) in subagents::reports(&text) {
                out.extend(kids.end(&id, "completed", Some(&report)));
            }
        }
        drop(kids);
        for v in out {
            self.emit(AgentEvent::Task(v));
        }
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
        // Before 1.6, a question with fixed answers came as a permission
        // request whose options are the answers: declined, so the agent
        // asks in its reply instead. Now questions come as forms.
        if tool_use_id
            .as_deref()
            .is_some_and(|c| c.starts_with("interaction_"))
        {
            let _ = self.write(permission_reply(&id, None));
            return;
        }
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("agy-perm-{n}");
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
        let (tool, input) =
            match known.filter(|(_, i)| i.as_object().is_some_and(|o| !o.is_empty())) {
                Some(k) => k,
                None => tool_of(call),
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

    /// Whether a `session/prompt` waits for its answer: a turn runs.
    fn prompt_out(&self) -> bool {
        self.pending
            .lock()
            .unwrap()
            .values()
            .any(|p| matches!(p, Pending::Prompt))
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
                        message: "the Antigravity process exited".into(),
                    }));
                }
                Pending::Option(request_id) => self.emit(AgentEvent::OptionAnswered {
                    request_id,
                    error: Some("the Antigravity process exited".into()),
                }),
                // The daemon reports the exit of a busy thread itself.
                Pending::Prompt => {}
            }
        }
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
        self.shared.stream.lock().unwrap().last_text.clear();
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
        true
    }

    /// A second `session/prompt` while one runs (verified on 1.6.1): the
    /// running turn takes the message in at its next step, and Antigravity
    /// answers the first prompt at once (`end_turn`), the second when the
    /// turn ends. Refused when no prompt is out: the turn has just ended.
    fn steer<'a>(&'a self, prompt: &'a Prompt) -> crate::Steering<'a> {
        Box::pin(async move {
            let id = self.shared.alloc_id();
            {
                // Checked and added at once: a turn ending meanwhile either
                // sees this prompt (and lets it end the turn) or comes first.
                let mut pending = self.shared.pending.lock().unwrap();
                if !pending.values().any(|p| matches!(p, Pending::Prompt)) {
                    anyhow::bail!("no Antigravity turn to steer");
                }
                pending.insert(key(&id), Pending::Prompt);
            }
            let blocks = prompt_blocks(prompt, self.shared.images.load(Ordering::Relaxed));
            let params = json!({"sessionId": self.shared.sid(), "prompt": blocks});
            let r = self.shared.write(
                json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": params}),
            );
            if r.is_err() {
                self.shared.pending.lock().unwrap().remove(&key(&id));
            }
            r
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

    /// `session/set_mode` (verified live on 1.5.25: the next turn asks, or
    /// doesn't, as the new mode has it).
    fn set_permission_mode(&self, mode: &str) -> anyhow::Result<Vec<String>> {
        let Some(mode) = super::session_mode(Some(mode)) else {
            anyhow::bail!("no Antigravity session mode for {mode}");
        };
        let params = json!({"sessionId": self.shared.sid(), "modeId": mode});
        Ok(vec![self.send_option("session/set_mode", params)?])
    }

    fn apply_settings(&self, settings: Value) -> anyhow::Result<String> {
        if let Some(effort) = settings.get("effortLevel") {
            let Some(e) = effort.as_str() else {
                // No live way back to "the model's default".
                return Ok(self.answer_now(None));
            };
            let params =
                json!({"sessionId": self.shared.sid(), "configId": THOUGHT_LEVEL, "value": e});
            return self.send_option("session/set_config_option", params);
        }
        let error = match settings.get("ultracode") {
            Some(Value::Bool(true)) => {
                Some("Antigravity has no ultracode mode (it is a Claude Code feature)".into())
            }
            _ => None,
        };
        Ok(self.answer_now(error))
    }

    fn shutdown(&self) {
        // Closing stdin ends `agy acp`; kill it if it lingers.
        self.shared.stdin_tx.lock().unwrap().take();
        if let Some(k) = self.shared.kill_tx.lock().unwrap().take() {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let _ = k.send(());
            });
        }
    }
}

/// Starts `agy acp`, opens the conversation and applies its options.
pub async fn launch(plan: LaunchPlan) -> anyhow::Result<LiveSession> {
    let LaunchPlan {
        mut cmd,
        cwd,
        open,
        mcp_servers,
        add_dirs,
        options,
        on_exit,
        brain,
    } = plan;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(&cwd)
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to start agy: {e}"))?;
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
            tracing::debug!(target: "antigravity::stderr", "{l}");
            let mut t = tail_w.lock().unwrap();
            if t.len() == STDERR_TAIL_LINES {
                t.pop_front();
            }
            t.push_back(l);
        }
    });

    let mut shared = Shared::new(stdin_tx, Some(kill_tx), ev_tx.clone());
    shared.brain = brain;
    let shared = Arc::new(shared);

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
            config_ids: Mutex::new(Vec::new()),
            brain: None,
            children: Mutex::default(),
        }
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

/// Builds `session/fork` params, attaching `_meta.jetbrains.air.fork` when
/// the CLI supports per-turn forking (1.5.28+), or refusing earlier-turn
/// forks on older CLIs that fork whole conversations only.
fn fork_params(
    mut base: Value,
    parent: &str,
    at_message_id: Option<&str>,
    earlier_turn: bool,
    can_fork: bool,
    agent_version: Option<(u32, u32, u32)>,
) -> anyhow::Result<Value> {
    if !can_fork {
        anyhow::bail!(
            "this Antigravity CLI can't branch a conversation: branching needs agy 1.5.23 or later (its ACP session/fork)"
        );
    }
    let per_turn_ok = agent_version.is_none_or(|v| v >= super::PER_TURN_FORK_VERSION);
    if earlier_turn && !per_turn_ok {
        anyhow::bail!(
            "this Antigravity CLI can only branch from its conversation's last turn: branching from an earlier turn needs agy 1.5.28 or later (run `agy update`)"
        );
    }
    base["sessionId"] = json!(parent);
    if per_turn_ok && let Some(mid) = at_message_id {
        base["_meta"] = json!({"jetbrains": {"air": {"fork": {"messageId": mid}}}});
    }
    Ok(base)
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
                },
                "clientInfo": {"name": "burrow", "version": env!("CARGO_PKG_VERSION")},
            }),
        )
        .await
        .map_err(|e| anyhow::anyhow!("agy acp did not start: {e}"))?;
    let images = init
        .pointer("/agentCapabilities/promptCapabilities/image")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    shared.images.store(images, Ordering::Relaxed);
    let can_load = init
        .pointer("/agentCapabilities/loadSession")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let can_fork = init
        .pointer("/agentCapabilities/sessionCapabilities/fork")
        .is_some_and(|f| !f.is_null() && f != &Value::Bool(false));
    let agent_version = init
        .pointer("/agentInfo/version")
        .and_then(Value::as_str)
        .and_then(super::parse_version);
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
                .map_err(|e| anyhow::anyhow!("Antigravity could not start a conversation: {e}"))?;
            (new_id(&r, "session/new")?, r)
        }
        Open::Fork {
            parent,
            at_message_id,
            earlier_turn,
        } => {
            let params = fork_params(
                params,
                &parent,
                at_message_id.as_deref(),
                earlier_turn,
                can_fork,
                agent_version,
            )?;
            let r = shared.call("session/fork", params).await.map_err(|e| {
                anyhow::anyhow!("Antigravity could not fork conversation {parent}: {e}")
            })?;
            (new_id(&r, "session/fork")?, r)
        }
        Open::Load(id) => {
            if !can_load {
                anyhow::bail!("this Antigravity CLI cannot load saved conversations over ACP");
            }
            *shared.session_id.lock().unwrap() = id.clone();
            params["sessionId"] = json!(id);
            // Updates before the load's answer replay the history.
            let load_id = shared.alloc_id();
            *shared.replaying.lock().unwrap() = Some(key(&load_id));
            let r = shared.call_id(load_id, "session/load", params).await;
            *shared.replaying.lock().unwrap() = None;
            let r = r.map_err(|e| {
                anyhow::anyhow!("Antigravity could not open conversation {id}: {e}")
            })?;
            (id, r)
        }
    };
    *shared.session_id.lock().unwrap() = session_id.clone();
    if let Some(opts) = opened.get("configOptions") {
        *shared.config_ids.lock().unwrap() = config_ids(opts);
    }
    let models = crate::models::acp_models(&opened);
    if !models.is_empty() {
        shared.emit(AgentEvent::ModelsListed { models });
    }
    // The `model` option's value (`gemini-4-neon`), which is what Burrow
    // sets; `models.currentModelId` adds the level (`gemini-4-neon-high`).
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
    if let Some(e) = &options.effort {
        calls.push((
            format!("the thought level to {e}"),
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": THOUGHT_LEVEL, "value": e}),
        ));
    }
    if let Some(mode) = &options.mode {
        let offered = mode_ids(&opened);
        if offered.is_empty() || offered.contains(mode) {
            calls.push((
                format!("the mode to {mode}"),
                "session/set_mode",
                json!({"sessionId": session_id, "modeId": mode}),
            ));
        } else {
            shared.emit(AgentEvent::Error {
                message: format!(
                    "Antigravity has no {mode} mode here (it offers {}); the conversation runs in its default mode",
                    offered.join(", ")
                ),
            });
        }
    }
    for (what, method, params) in calls {
        if let Err(e) = shared.call(method, params).await {
            tracing::warn!("antigravity: could not set {what}: {e:#}");
            shared.emit(AgentEvent::Error {
                message: format!("Antigravity could not set {what}: {e:#}"),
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
        let s = Arc::new(Shared::new(in_tx, None, ev_tx));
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

    #[test]
    fn tool_names_come_from_name_title_or_kind() {
        assert_eq!(
            raw_tool_name(&json!({"name": "write_file", "title": "x"})),
            "write_file"
        );
        assert_eq!(
            raw_tool_name(&json!({"title": "Run edit_file?"})),
            "edit_file"
        );
        assert_eq!(
            raw_tool_name(&json!({"title": "Running view_file"})),
            "view_file"
        );
        assert_eq!(
            raw_tool_name(&json!({"title": "Run git status", "kind": "execute"})),
            "run_command"
        );
        let (n, i) = tool_of(&json!({"title": "cargo test", "kind": "execute", "rawInput": {}}));
        assert_eq!(
            (n.as_str(), i["command"].as_str()),
            ("bash", Some("cargo test"))
        );
    }

    /// A subagent as Antigravity 1.6.1 runs it (captured): only its
    /// `invoke_subagent` call goes over ACP; it is found in the parent's
    /// `subagents/` folder, and its report in the parent's log.
    #[test]
    fn subagents_become_tasks() {
        let (ev_tx, mut ev) = mpsc::unbounded_channel();
        let (in_tx, mut input) = mpsc::unbounded_channel();
        let brain = tempfile::tempdir().unwrap();
        let mut sh = Shared::new(in_tx, None, ev_tx);
        sh.brain = Some(brain.path().to_path_buf());
        let s = Arc::new(sh);
        *s.session_id.lock().unwrap() = "S".into();
        let c = AcpControl { shared: s.clone() };
        c.send_user("hi").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": "call_151", "name": "invoke_subagent", "args": {"Prompt": "Run echo hello-from-sub.", "Role": "Echoer", "TypeName": "research"}, "status": "in_progress", "kind": "other", "title": "Run invoke_subagent", "rawInput": {"Prompt": "Run echo hello-from-sub.", "Role": "Echoer", "TypeName": "research"}});
        s.on_line(&update(call.clone()));
        let dir = super::subagents::dir(brain.path(), "S");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("c1.json"),
            r#"{"conversationId":"c1","subagentDescriptor":{"typeName":"research","role":"Echoer"},"state":"SUBAGENT_STATE_ALIVE","spawnStepIndex":2}"#,
        )
        .unwrap();
        let mut done = call;
        done["sessionUpdate"] = json!("tool_call_update");
        done["status"] = json!("completed");
        s.on_line(&update(done));
        let logs = brain.path().join("S/.system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(
            logs.join("transcript_full.jsonl"),
            r#"{"step_index":4,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-22T09:09:47Z sender=c1 priority=MESSAGE_PRIORITY_HIGH content=hello-from-sub\n</SYSTEM_MESSAGE>"}"#,
        )
        .unwrap();
        let mut book = crate::claude::tasks::TaskBook::default();
        let feed = |book: &mut crate::claude::tasks::TaskBook, evs: Vec<AgentEvent>| {
            for e in evs {
                if let AgentEvent::Task(v) = e {
                    book.apply(&v, 1_000);
                }
            }
        };
        feed(&mut book, drain(&mut ev));
        assert!(book.any_running());
        s.on_line(
            &json!({"jsonrpc": "2.0", "id": sent["id"], "result": {"stopReason": "end_turn"}})
                .to_string(),
        );
        feed(&mut book, drain(&mut ev));
        let t = &book.list()[0];
        assert_eq!((t.id.as_str(), t.name.as_str()), ("c1", "Echoer"));
        assert_eq!(t.agent_type.as_deref(), Some("research"));
        assert_eq!(t.status, burrow_protocol::TaskStatus::Completed);
        assert_eq!(t.summary.as_deref(), Some("hello-from-sub"));
    }

    #[test]
    fn update_steps_and_acp_plans_set_the_plan() {
        let (s, mut ev, _input) = shared();
        // agy 1.6.1's call, as sent.
        s.on_line(&update(json!({"sessionUpdate": "tool_call", "toolCallId": "call_1", "name": "update_steps", "args": {"steps": [{"status": "done", "title": "Say hello"}, {"status": "in_progress", "title": "Say bye"}]}, "status": "in_progress", "kind": "other", "title": "Run update_steps", "rawInput": {"steps": [{"status": "done", "title": "Say hello"}, {"status": "in_progress", "title": "Say bye"}]}})));
        s.on_line(&update(json!({"sessionUpdate": "plan", "entries": [{"content": "One", "priority": "high", "status": "pending"}]})));
        let plans: Vec<_> = drain(&mut ev)
            .into_iter()
            .filter_map(|e| match e {
                AgentEvent::Plan(p) => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0][0].status, burrow_protocol::PlanStatus::Completed);
        assert_eq!(plans[0][1].text, "Say bye");
        assert_eq!(plans[1][0].text, "One");
    }

    #[test]
    fn a_turn_streams_blocks_and_tools_and_ends_on_the_response() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        c.send_user("hi").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(sent["method"], "session/prompt");
        let pid = sent["id"].clone();
        s.on_line(&update(json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hm"}})));
        s.on_line(&update(json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "title": "Running run_command", "kind": "execute", "status": "pending", "rawInput": {"command_line": "ls"}})));
        s.on_line(&update(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed"}),
        ));
        s.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Done"}})));
        s.on_line(
            &json!({"jsonrpc": "2.0", "id": pid, "result": {"stopReason": "end_turn"}}).to_string(),
        );
        let evs = drain(&mut ev);
        let tool = evs
            .iter()
            .find_map(|e| match e {
                AgentEvent::ToolUse { name, input, .. } => {
                    Some((name.clone(), input["command"].clone()))
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(tool, ("bash".to_string(), json!("ls")));
        let blocks: Vec<&AgentEvent> = evs
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    AgentEvent::BlockStart { .. } | AgentEvent::BlockStop { .. }
                )
            })
            .collect();
        assert_eq!(
            blocks,
            vec![
                &AgentEvent::BlockStart {
                    api_id: "agy-live-1".into(),
                    index: THINKING_BLOCK,
                    kind: BlockKind::Thinking
                },
                &AgentEvent::BlockStop {
                    api_id: "agy-live-1".into(),
                    index: THINKING_BLOCK
                },
                &AgentEvent::BlockStart {
                    api_id: "agy-live-2".into(),
                    index: TEXT_BLOCK,
                    kind: BlockKind::Text
                },
                &AgentEvent::BlockStop {
                    api_id: "agy-live-2".into(),
                    index: TEXT_BLOCK
                },
            ]
        );
        assert!(matches!(
            evs.last(),
            Some(AgentEvent::TurnComplete {
                is_error: false,
                ..
            })
        ));
    }

    #[test]
    fn a_quota_notice_ends_the_turn_as_an_error() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        // As agy 1.5.25 sends it: one reply chunk, then `end_turn`.
        let notice = "\n⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h38m28s.\n";
        for reply in ["Let me check.", notice] {
            c.send_user("status?").unwrap();
            let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
            s.on_line(&update(json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "title": "Running view_file", "status": "pending", "rawInput": {}})));
            s.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": reply}})));
            s.on_line(
                &json!({"jsonrpc": "2.0", "id": sent["id"], "result": {"stopReason": "end_turn"}})
                    .to_string(),
            );
        }
        let ends: Vec<_> = drain(&mut ev)
            .into_iter()
            .filter_map(|e| match e {
                AgentEvent::TurnComplete {
                    is_error, result, ..
                } => Some((is_error, result)),
                _ => None,
            })
            .collect();
        assert_eq!(
            ends,
            vec![
                (false, None),
                (
                    true,
                    Some("Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h38m28s.".into())
                ),
            ]
        );
        // A reply of the model's own that starts with ⚠ is not the notice.
        assert_eq!(agy_notice("⚠ careful"), None);
        assert!(matches!(
            turn_complete(Ok(json!({"stopReason": "end_turn"})), "Fine."),
            AgentEvent::TurnComplete {
                is_error: false,
                ..
            }
        ));
    }

    #[test]
    fn permissions_round_trip_questions_are_declined() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        let options = json!([
            {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
            {"optionId": "no", "name": "Deny", "kind": "reject_once"},
        ]);
        s.on_line(&update(json!({"sessionUpdate": "tool_call", "toolCallId": "c9", "title": "Run run_command?", "kind": "execute", "rawInput": {"CommandLine": "rm -rf build"}})));
        drain(&mut ev);
        s.on_line(
            &json!({"jsonrpc": "2.0", "id": 70, "method": "session/request_permission", "params": {
            "sessionId": "S", "options": options,
            "toolCall": {"toolCallId": "c9", "title": "Run run_command?"}}})
            .to_string(),
        );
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
            (tool.as_str(), inp["command"].as_str()),
            ("bash", Some("rm -rf build"))
        );
        c.answer_permission(
            request_id,
            PermissionAnswer::Allow {
                updated_input: Value::Null,
            },
        )
        .unwrap();
        let reply: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(reply["id"], 70);
        assert_eq!(reply["result"]["outcome"]["optionId"], "yes");
        // A pre-1.6 question: declined without a card.
        s.on_line(
            &json!({"jsonrpc": "2.0", "id": 71, "method": "session/request_permission", "params": {
            "sessionId": "S", "options": [{"optionId": "a", "name": "Blue", "kind": "allow_once"}],
            "toolCall": {"toolCallId": "interaction_1", "title": "Which colour?"}}})
            .to_string(),
        );
        assert!(drain(&mut ev).is_empty());
        let reply: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(reply["result"]["outcome"]["outcome"], "cancelled");
    }

    #[test]
    fn ask_question_forms_are_question_cards() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        // As 1.6.1 sends it (captured).
        let ask = |id: u32| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"elicitation/create","params":{{"sessionId":"S","toolCallId":"call_1","mode":"form","message":"The agent has 1 question.","requestedSchema":{{"type":"object","properties":{{"q1":{{"type":"string","title":"Do you want tea?","oneOf":[{{"const":"1","title":"Yes"}},{{"const":"2","title":"No"}}]}},"q1_other":{{"type":"string","title":"Other","description":"Optional free-form answer to: Do you want tea?"}}}}}}}}}}"#
            )
        };
        s.on_line(&ask(80));
        let evs = drain(&mut ev);
        let AgentEvent::PermissionRequest {
            request_id,
            tool,
            input: q,
            tool_use_id,
            ..
        } = &evs[0]
        else {
            panic!("{evs:?}")
        };
        assert_eq!(tool, "AskUserQuestion");
        assert_eq!(tool_use_id.as_deref(), Some("call_1"));
        assert_eq!(q["questions"][0]["question"], "Do you want tea?");
        let mut answered = q.clone();
        answered["answers"] = json!({"Do you want tea?": "No"});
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
            json!({"jsonrpc": "2.0", "id": 80, "result": {"action": "accept", "content": {"q1": "2"}}})
        );
        // An interrupt cancels a waiting form.
        s.on_line(&ask(81));
        let AgentEvent::PermissionRequest { request_id, .. } = &drain(&mut ev)[0] else {
            panic!()
        };
        c.interrupt().unwrap();
        let sent: Vec<Value> = drain(&mut input)
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(sent[0]["method"], "session/cancel");
        assert_eq!(
            sent[1],
            json!({"jsonrpc": "2.0", "id": 81, "result": {"action": "cancel"}})
        );
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::PermissionCancelled {
                request_id: request_id.clone()
            }]
        );
        // Anything else is declined without a card.
        s.on_line(r#"{"jsonrpc":"2.0","id":82,"method":"elicitation/create","params":{"sessionId":"S","mode":"url","url":"https://example.com"}}"#);
        assert!(drain(&mut ev).is_empty());
        let reply: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(reply["result"], json!({"action": "decline"}));
    }

    #[test]
    fn a_permission_mode_is_a_session_mode() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        let ids = c.set_permission_mode("plan").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(sent["method"], "session/set_mode");
        assert_eq!(sent["params"]["modeId"], "plan");
        assert_eq!(sent["id"], json!(ids[0]));
        s.on_line(&json!({"jsonrpc": "2.0", "id": sent["id"], "result": {}}).to_string());
        // The agent reports the switch (ours, or its own).
        s.on_line(&update(
            json!({"sessionUpdate": "current_mode_update", "currentModeId": "plan"}),
        ));
        assert_eq!(
            drain(&mut ev),
            vec![
                AgentEvent::OptionAnswered {
                    request_id: ids[0].clone(),
                    error: None
                },
                AgentEvent::PermissionModeReported {
                    mode: "plan".into()
                }
            ]
        );
    }

    #[test]
    fn model_and_thought_level_requests() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        c.set_model("gemini-4-argon-high").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(sent["method"], "session/set_model");
        assert_eq!(sent["params"]["modelId"], "gemini-4-argon-high");
        *s.config_ids.lock().unwrap() = vec!["model".into(), THOUGHT_LEVEL.into()];
        c.set_model("gemini-3.1-pro-low").unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(sent["method"], "session/set_config_option");
        assert_eq!(sent["params"]["configId"], "model");
        let id = c.apply_settings(json!({"effortLevel": "high"})).unwrap();
        let sent: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(sent["params"]["configId"], THOUGHT_LEVEL);
        s.on_line(&json!({"jsonrpc": "2.0", "id": sent["id"], "result": {}}).to_string());
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::OptionAnswered {
                request_id: id,
                error: None
            }]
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
    fn usage_updates_report_the_context() {
        let (s, mut ev, _input) = shared();
        // As Antigravity CLI 1.6.1 sends it.
        s.on_line(&update(json!({"sessionUpdate": "usage_update", "used": 15389, "size": 1048576, "_meta": {"antigravity": {"turnUsage": {"inputTokens": 2303, "outputTokens": 28, "cachedReadTokens": 13058, "totalTokens": 15389}}}})));
        assert_eq!(
            drain(&mut ev),
            vec![AgentEvent::ContextUsage(burrow_protocol::ContextUsage {
                used: 15389,
                window: Some(1048576)
            })]
        );
    }

    /// Antigravity 1.6.1 steers with a second `session/prompt`: it answers
    /// the first at once, and the second when the turn ends. Only the
    /// second ends the turn.
    #[tokio::test]
    async fn a_second_prompt_steers_the_running_turn() {
        let (s, mut ev, mut input) = shared();
        let c = AcpControl { shared: s.clone() };
        let p = Prompt::text("also this");
        assert!(c.can_steer());
        // No turn running: refused.
        assert!(c.steer(&p).await.is_err());
        assert!(drain(&mut input).is_empty());
        c.send_user("hi").unwrap();
        let first: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        c.steer(&p).await.unwrap();
        let second: Value = serde_json::from_str(&drain(&mut input)[0]).unwrap();
        assert_eq!(second["method"], "session/prompt");
        assert_eq!(
            second["params"]["prompt"],
            json!([{"type": "text", "text": "also this"}])
        );
        s.on_line(
            &json!({"jsonrpc": "2.0", "id": first["id"], "result": {"stopReason": "end_turn"}})
                .to_string(),
        );
        let ended = |evs: &[AgentEvent]| {
            evs.iter()
                .any(|e| matches!(e, AgentEvent::TurnComplete { .. }))
        };
        assert!(!ended(&drain(&mut ev)), "the first answer ended the turn");
        s.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Done PINEAPPLE"}})));
        s.on_line(
            &json!({"jsonrpc": "2.0", "id": second["id"], "result": {"stopReason": "end_turn"}})
                .to_string(),
        );
        assert!(ended(&drain(&mut ev)));
        // The turn is over: nothing to steer.
        assert!(c.steer(&p).await.is_err());
    }

    #[test]
    fn fork_params_attach_per_turn_meta_when_supported() {
        let base = || json!({"cwd": "/w", "mcpServers": []});

        // Earlier turn on 1.5.28+ attaches _meta.jetbrains.air.fork.messageId.
        let p = fork_params(base(), "p1", Some("step-3"), true, true, Some((1, 6, 1))).unwrap();
        assert_eq!(p["sessionId"], "p1");
        assert_eq!(
            p["_meta"],
            json!({"jetbrains": {"air": {"fork": {"messageId": "step-3"}}}})
        );

        // Last turn on 1.5.28+ also pins the step.
        let p = fork_params(base(), "p1", Some("step-7"), false, true, Some((1, 5, 28))).unwrap();
        assert_eq!(
            p["_meta"],
            json!({"jetbrains": {"air": {"fork": {"messageId": "step-7"}}}})
        );

        // Last turn on 1.5.25 omits _meta (whole-conversation fork).
        let p = fork_params(base(), "p1", Some("step-7"), false, true, Some((1, 5, 25))).unwrap();
        assert!(p.get("_meta").is_none());

        // Earlier turn on 1.5.25 is refused with a 1.5.28 message.
        let err = fork_params(base(), "p1", Some("step-3"), true, true, Some((1, 5, 25)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("1.5.28"), "{err}");

        // Without sessionCapabilities.fork, refused with a 1.5.23 message.
        let err = fork_params(base(), "p1", Some("step-7"), false, false, Some((1, 5, 21)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("1.5.23"), "{err}");
    }
}
