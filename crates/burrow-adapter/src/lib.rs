//! Backend adapters (SPEC §5): [`claude::ClaudeAdapter`] (Claude Code),
//! [`copilot::CopilotAdapter`] (GitHub Copilot CLI over ACP) and
//! [`codex::CodexAdapter`] (Codex CLI's app-server),
//! [`antigravity::AntigravityAdapter`] (Google Antigravity CLI over ACP) and
//! [`opencode::OpencodeAdapter`] (OpenCode over ACP).
//!
//! An adapter knows how to list/read sessions in the backend's own store and
//! how to run a live session (start, resume, fork) as a child process.
//! Transcript content is never copied into Burrow's DB (D6).

pub mod acp_form;
pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod context;
pub mod copilot;
pub mod models;
pub mod opencode;
pub mod plan;
pub mod subagents;
pub mod testing;
pub mod title;
pub mod tool_summary;
pub mod touch;

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio::sync::mpsc;

pub use claude::transcript::{ForkError, ForkPoint, ParsedSession};

/// Whether `bin` names a program that exists: a path to a file, or a bare
/// name found on `PATH`. Cheap (no process), so a daemon can ask it often
/// and notice a CLI installed after it started.
pub fn installed(bin: &Path) -> bool {
    if bin.components().count() > 1 {
        return bin.is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(bin).is_file()))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOpts {
    pub model: Option<String>,
    pub effort: Option<String>,
    /// `--permission-mode`; `None` = the user's default from their settings.
    pub permission_mode: Option<String>,
    /// Extra MCP config file(s) (the Burrow tree server), in addition to the
    /// user's own servers.
    pub mcp_configs: Vec<PathBuf>,
    /// Don't persist the session (bring-back's throwaway fork).
    pub no_persist: bool,
    /// Pre-assign the new session id (`--session-id`) for start/fork.
    pub session_id: Option<String>,
    /// Ultracode (Claude Code's multi-agent workflow mode) for the session.
    pub ultracode: bool,
    /// Directories Claude may read without asking (`--add-dir`), such as the
    /// daemon's uploads folder.
    pub add_dirs: Vec<PathBuf>,
}

/// How to launch a live session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    New,
    Resume {
        session_id: String,
    },
    /// `--resume parent --fork-session --resume-session-at at`.
    Fork {
        parent_session_id: String,
        at_uuid: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    /// First `system/init` of a process: authoritative session id.
    SessionIdAssigned {
        session_id: String,
        model: Option<String>,
        permission_mode: Option<String>,
    },
    /// The models the agent offers, as a session it opened listed them
    /// (ACP agents: [`models::acp_models`]).
    ModelsListed {
        models: Vec<burrow_protocol::AgentModel>,
    },
    /// A later `system/init`: a turn starts. One the agent starts by
    /// itself (a background task ended) arrives while no turn runs.
    TurnStarted,
    /// The permission mode the session runs in now, as the agent reports
    /// it (in Burrow's values: `backends::permission_modes`). It may have
    /// changed it itself, e.g. Claude Code leaves plan mode when its plan
    /// is approved.
    PermissionModeReported {
        mode: String,
    },
    /// The reasoning levels the session's current model offers, for agents
    /// whose levels depend on the model (OpenCode's variants), in the
    /// agent's order and without its "default". Empty: this model has none.
    EffortsReported {
        levels: Vec<String>,
    },
    /// A background task event (`system/task_*`, `background_tasks_changed`;
    /// see [`claude::tasks`]), as sent.
    Task(serde_json::Value),
    /// The agent's plan (to-do list) as it is now, whole: replaces the
    /// last one. Empty: it has none (any more).
    Plan(Vec<burrow_protocol::PlanStep>),
    /// How full the context window is, after a model call.
    ContextUsage(burrow_protocol::ContextUsage),
    MessageStart {
        api_id: String,
    },
    BlockStart {
        api_id: String,
        index: u32,
        kind: BlockKind,
    },
    TextDelta {
        api_id: String,
        index: u32,
        text: String,
    },
    ThinkingDelta {
        api_id: String,
        index: u32,
        text: String,
    },
    BlockStop {
        api_id: String,
        index: u32,
    },
    /// A streamed block is not to be shown after all, and gets no record:
    /// it was a Copilot subagent's.
    BlockWithdrawn {
        api_id: String,
        index: u32,
    },
    /// A completed record was emitted (and written to the session store).
    MessageComplete {
        uuid: Option<String>,
        role: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        tool_use_id: String,
        is_error: bool,
    },
    PermissionRequest {
        request_id: String,
        tool: String,
        input: serde_json::Value,
        tool_use_id: Option<String>,
        context: burrow_protocol::PermissionContext,
    },
    /// The CLI withdrew a permission request (e.g. after an interrupt).
    PermissionCancelled {
        request_id: String,
    },
    TurnComplete {
        is_error: bool,
        subtype: String,
        result: Option<String>,
        cost_usd: Option<f64>,
    },
    /// The process answered a live option change ([`SessionControl::set_model`],
    /// [`SessionControl::apply_settings`] or
    /// [`SessionControl::set_permission_mode`]). With `error` it refused and
    /// still runs with its old options. Answers to other control requests
    /// are not reported.
    OptionAnswered {
        request_id: String,
        error: Option<String>,
    },
    /// The process answered [`SessionControl::rewind`]. With `error` the
    /// conversation is as it was.
    RewindAnswered {
        request_id: String,
        error: Option<String>,
    },
    /// Non-fatal protocol error or a stderr line worth surfacing.
    Error {
        message: String,
    },
    /// The process exited. `stderr_tail` holds its last stderr lines.
    Exited {
        code: Option<i32>,
        stderr_tail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Text,
    Thinking,
    ToolUse,
    Other,
}

/// A user message: text, plus images the model sees as images.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prompt {
    pub text: String,
    pub images: Vec<PromptImage>,
}

/// An image of a [`Prompt`], ready to send: one of
/// [`burrow_protocol::IMAGE_TYPES`], within the model's size limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptImage {
    pub media_type: String,
    /// The bytes in standard base64.
    pub data: String,
    /// The file it came from, for backends that can't take images.
    pub path: String,
}

impl Prompt {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
        }
    }

    /// The text with the images' paths listed after it, for a backend
    /// that can't take images: the agent reads them with its tools.
    pub fn text_with_image_paths(&self) -> String {
        if self.images.is_empty() {
            return self.text.clone();
        }
        let mut t = self.text.clone();
        t.push_str("\n\nAttached images (read them with your tools):");
        for i in &self.images {
            t.push_str("\n- ");
            t.push_str(&i.path);
        }
        t
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PermissionAnswer {
    Allow { updated_input: serde_json::Value },
    Deny { message: String },
}

/// The answer to [`SessionControl::steer`].
pub type Steering<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>;

/// Commands to a running session. Implementations write them to the process.
pub trait SessionControl: Send + Sync {
    fn send_user(&self, text: &str) -> anyhow::Result<()>;
    /// Sends a message with images. A backend that can't send images
    /// sends their paths instead ([`Prompt::text_with_image_paths`]).
    fn send_prompt(&self, prompt: &Prompt) -> anyhow::Result<()> {
        self.send_user(&prompt.text_with_image_paths())
    }
    fn interrupt(&self) -> anyhow::Result<()>;
    /// Whether [`Self::steer`] is worth trying: the running agent says it
    /// takes messages during a turn. Clients label a queued reply's button
    /// by it ("Send now" or "Stop and send").
    fn can_steer(&self) -> bool {
        false
    }
    /// Adds `prompt` to the turn that is running, for the agent to take in
    /// at its next step, without stopping it (steering). Resolves once the
    /// agent has taken it, or errs when it can't (then the daemon stops the
    /// turn and sends the prompt after it, as before). Only called while a
    /// turn runs.
    fn steer<'a>(&'a self, prompt: &'a Prompt) -> Steering<'a> {
        let _ = prompt;
        Box::pin(async { anyhow::bail!("this agent can't take a message during a turn") })
    }
    fn answer_permission(&self, request_id: &str, answer: PermissionAnswer) -> anyhow::Result<()>;
    /// Stops running background task `task` (a [`burrow_protocol::BackgroundTask::id`]:
    /// a subagent, a background command, a workflow), leaving the turn
    /// and the other tasks running. Its end is reported as task events.
    /// Agents that can't refuse here.
    fn stop_task(&self, task: &str) -> anyhow::Result<()> {
        let _ = task;
        anyhow::bail!("this agent can't stop one of its tasks")
    }
    /// Switches the running process to `model` without restarting it.
    /// Returns the request's id; the answer arrives later as
    /// [`AgentEvent::OptionAnswered`]. (There is no live way back to "no
    /// `--model`": Claude Code's `set_model(null)` picks the account's
    /// default, ignoring the `model` in its settings.)
    fn set_model(&self, model: &str) -> anyhow::Result<String>;
    /// Merges flag-level settings into the running process, as `--settings`
    /// does at launch (e.g. `{"effortLevel": "high"}`; a null value resets
    /// that setting). Returns the request's id; the answer arrives later as
    /// [`AgentEvent::OptionAnswered`].
    fn apply_settings(&self, settings: serde_json::Value) -> anyhow::Result<String>;
    /// Switches the running session to permission mode `mode`: one of
    /// `backends::permission_modes` for its agent (for Copilot, a
    /// `backends::copilot_mode` value), never `inherit`. Returns the
    /// requests' ids; each answer arrives later as
    /// [`AgentEvent::OptionAnswered`]. Agents that can't switch live refuse
    /// here, and the daemon restarts them with the mode as a flag.
    fn set_permission_mode(&self, mode: &str) -> anyhow::Result<Vec<String>> {
        let _ = mode;
        anyhow::bail!("this agent can't change its permission mode live")
    }
    /// Rewinds the conversation to just before user message `target`, in
    /// the same session, so the next message takes its place (editing a
    /// prompt). `last_seen` is the latest prompt the user has seen: later
    /// turns the user hasn't seen make the agent refuse. Returns the
    /// request's id; the answer arrives later as
    /// [`AgentEvent::RewindAnswered`]. Agents that can't rewind refuse here.
    fn rewind(&self, target: &str, last_seen: Option<&str>) -> anyhow::Result<String> {
        let _ = (target, last_seen);
        anyhow::bail!("this agent can't rewind a conversation")
    }
    /// Close stdin and let the process exit; kill it if it lingers.
    fn shutdown(&self);
}

pub struct LiveSession {
    /// The session id this process writes to (pre-assigned or resumed).
    /// For forks without a pre-assigned id this is empty until
    /// `SessionIdAssigned` arrives.
    pub session_id: String,
    pub control: std::sync::Arc<dyn SessionControl>,
    pub events: mpsc::UnboundedReceiver<AgentEvent>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionSummary {
    pub session_id: String,
    pub cwd: String,
    pub title: String,
    pub updated_at: i64,
    pub message_count: u32,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendStatus {
    pub version: Option<String>,
    pub version_ok: bool,
    pub missing_flags: Vec<String>,
    pub logged_in: Option<bool>,
    pub problems: Vec<String>,
}

impl BackendStatus {
    pub fn is_ok(&self) -> bool {
        self.problems.is_empty()
    }
}

#[async_trait]
pub trait AgentAdapter: Send + Sync {
    fn backend(&self) -> &'static str;
    /// The answer of the backend's own small model to `prompt`, in a one-off
    /// run without tools that keeps no session. `prompt` starts with one of
    /// the markers [`title::is_own`] knows and includes `instructions`,
    /// which are the system prompt where the CLI takes one.
    async fn ask(&self, instructions: &str, prompt: &str) -> anyhow::Result<String> {
        let _ = (instructions, prompt);
        anyhow::bail!("this agent takes no one-off questions")
    }
    /// A title of a few words for a conversation (`digest`: its text, see
    /// [`title::INSTRUCTIONS`]).
    async fn title(&self, digest: &str) -> anyhow::Result<String> {
        self.ask(title::INSTRUCTIONS, &title::prompt(digest)).await
    }
    /// Version, required flags, sign-in.
    async fn check(&self) -> BackendStatus;
    /// For the import browser.
    async fn list_sessions(&self) -> anyhow::Result<Vec<SessionSummary>>;
    /// Path of a session in the backend's store.
    fn locate(&self, session_id: &str, cwd_hint: Option<&Path>) -> Option<PathBuf>;
    async fn read_session(
        &self,
        session_id: &str,
        cwd_hint: Option<&Path>,
    ) -> anyhow::Result<ParsedSession>;
    /// The images of record `uuid` in the session, in order (see
    /// [`burrow_protocol::Message::images`]): media type and base64 data.
    /// `None` when the session has no such record.
    async fn record_images(
        &self,
        session_id: &str,
        cwd_hint: Option<&Path>,
        uuid: &str,
    ) -> anyhow::Result<Option<Vec<(String, String)>>> {
        let _ = (session_id, cwd_hint, uuid);
        anyhow::bail!("this agent's sessions keep no images")
    }
    /// The trace of subagent `agent_id` of the session (its prompt,
    /// thinking, tool calls and reply), which the session's own transcript
    /// hides. The id is the [`burrow_protocol::BackgroundTask::id`] of the
    /// subagent's task.
    async fn read_subagent(
        &self,
        session_id: &str,
        cwd_hint: Option<&Path>,
        agent_id: &str,
    ) -> anyhow::Result<Vec<burrow_protocol::Message>> {
        let _ = (session_id, cwd_hint, agent_id);
        anyhow::bail!("this agent's subagents can't be read")
    }
    async fn launch(
        &self,
        cwd: &Path,
        launch: Launch,
        opts: RunOpts,
    ) -> anyhow::Result<LiveSession>;

    async fn start(&self, cwd: &Path, opts: RunOpts) -> anyhow::Result<LiveSession> {
        self.launch(cwd, Launch::New, opts).await
    }
    async fn resume(
        &self,
        cwd: &Path,
        session_id: &str,
        opts: RunOpts,
    ) -> anyhow::Result<LiveSession> {
        self.launch(
            cwd,
            Launch::Resume {
                session_id: session_id.to_string(),
            },
            opts,
        )
        .await
    }
    async fn fork(
        &self,
        cwd: &Path,
        parent: &str,
        at: &str,
        opts: RunOpts,
    ) -> anyhow::Result<LiveSession> {
        self.launch(
            cwd,
            Launch::Fork {
                parent_session_id: parent.to_string(),
                at_uuid: at.to_string(),
            },
            opts,
        )
        .await
    }
}
