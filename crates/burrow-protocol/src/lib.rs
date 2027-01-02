//! Wire protocol between `burrowd` and its clients (SPEC §8).
//!
//! Transport: WebSocket, one JSON object per text frame.
//! * `GET /ws?token=…` opens it. Optional query parameters: `html=1` does what
//!   `Hello { html: true }` does, from the first frame on (so the Snapshot
//!   isn't sent twice); `z=1` lets the daemon send any message whose JSON is
//!   [`COMPRESS_MIN_BYTES`] or more as a *binary* frame holding that JSON
//!   compressed with raw DEFLATE (RFC 1951, `DecompressionStream("deflate-raw")`
//!   in a browser). Text frames stay plain JSON.
//! * Client → daemon: [`ClientMsg`], optionally tagged with a `req` id that the
//!   daemon echoes in [`ServerEvent::Ack`] / [`ServerEvent::Error`].
//! * Daemon → client: [`ServerMsg`] = `{ "seq": n, ...ServerEvent }`. `seq` is
//!   strictly increasing per connection, starting at 1 with the Snapshot. On
//!   (re)connect the daemon always starts with a fresh [`ServerEvent::Snapshot`];
//!   there is no replay log. Events a request causes are delivered before its
//!   `Ack`.
//! * A connection that reads too slowly to keep up with the daemon's events
//!   is resynced instead of closed: it gets a fresh Snapshot mid-connection,
//!   then the answers to the request being handled (if any), then a fresh
//!   `Transcript` of every thread it has open, which stay open. Each thread
//!   gets one: an `OpenThread` being answered gets that fresh copy as its
//!   answer, and a `Hello` or `ListTrees` the fresh Snapshot. Of the
//!   events it missed, only those no Snapshot holds follow (`TurnComplete`,
//!   `Error`); thread and settings updates and the
//!   streaming of blocks (`Delta`, `MessageComplete`, `ToolEvent`) from
//!   before it are left out, as for a new connection: a block still
//!   streaming in a thread it has open comes whole with that thread's fresh
//!   copy ([`ServerEvent::Streaming`]) and goes on from the next `Delta`.
//!   Clients take that Snapshot as they take the first one.
//!
//! This crate is dependency-light (serde only) so it compiles for wasm.

pub mod file_link;
pub mod navigator;
pub mod palette;
pub mod remote;
pub mod tasks;

pub use tasks::{AgentState, BackgroundTask, TaskAgent, TaskKind, TaskPhase, TaskStatus};

use serde::{Deserialize, Serialize};

/// Bumped on any breaking change to these types. Sent in `Snapshot`.
/// 2: [`ServerEvent::TranscriptTail`]; transcript events only reach the
/// connections that opened the thread; `Thread` and `Message` leave out
/// empty optional fields.
pub const PROTOCOL_VERSION: u32 = 2;

/// With `z=1` on `/ws`, messages whose JSON is at least this long are sent
/// compressed (see the module docs). Smaller ones would barely shrink.
pub const COMPRESS_MIN_BYTES: usize = 8 * 1024;

pub type ThreadId = String;
pub type SessionId = String;
/// uuid of a JSONL record in the backend's session store.
pub type RecordUuid = String;

// ---------------------------------------------------------------- threads

/// Where a thread's [`Thread::title`] comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleSource {
    /// Taken from its first message (a branch: from its quote), or from the
    /// backend's own store. Lists name a branch by its quote instead.
    #[default]
    Derived,
    /// Named by the thread's agent's small model after its first turn, or
    /// when the user asked for a new name.
    Generated,
    /// Typed by the user.
    User,
}

impl TitleSource {
    pub fn is_derived(&self) -> bool {
        *self == Self::Derived
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Derived => "derived",
            Self::Generated => "generated",
            Self::User => "user",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "generated" => Self::Generated,
            "user" => Self::User,
            _ => Self::Derived,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadState {
    /// No turn running. The backing process may or may not be alive.
    Idle,
    /// A turn is running, or a fork is waiting for its parent's turn to end.
    Running,
    /// Waiting on the user: a permission request or a question.
    NeedsInput,
    /// The last turn failed (process crash, API error, bad fork point...).
    Error,
}

impl ThreadState {
    pub fn as_str(self) -> &'static str {
        match self {
            ThreadState::Idle => "idle",
            ThreadState::Running => "running",
            ThreadState::NeedsInput => "needs_input",
            ThreadState::Error => "error",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "idle" => ThreadState::Idle,
            "running" => ThreadState::Running,
            "needs_input" => ThreadState::NeedsInput,
            "error" => ThreadState::Error,
            _ => return None,
        })
    }
    /// Running or needs input: something is in flight.
    pub fn is_busy(self) -> bool {
        matches!(self, ThreadState::Running | ThreadState::NeedsInput)
    }
}

/// The highlight in a parent message that spawned a child thread (SPEC §4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    pub parent_id: ThreadId,
    /// Record holding the highlighted passage. Offsets index into that
    /// record's `Message::markdown` exactly as the daemon sent it.
    pub message_uuid: RecordUuid,
    /// Record the fork resumes at (last indexable record of that turn).
    /// `None` while the fork waits for the parent's turn to finish.
    pub fork_at_uuid: Option<RecordUuid>,
    /// Byte offsets, `[start, end)`, into the message's markdown source.
    pub start: usize,
    pub end: usize,
    pub quote: String,
    pub prefix: String,
    pub suffix: String,
    /// A checkpoint branch: forked at the end of a turn without a passage
    /// (`start == end == 0`, empty `quote`). `message_uuid` is a text record
    /// of that turn; it is empty while a checkpoint at the end of a turn
    /// that is still running (`ClientMsg::Checkpoint` with no `at`) waits
    /// for it to end, and is set with `fork_at_uuid` then. Several
    /// checkpoints may share one fork point, and they never overlap
    /// passages.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checkpoint: bool,
    /// With `checkpoint`: the session continued on another agent
    /// ([`ClientMsg::ContinueOn`]). Not a fork: a session of its own whose
    /// first message ([`handover_prompt`]) tells the agent where things
    /// stand; `message_uuid` and `fork_at_uuid` are the parent's latest
    /// reply then (empty when it had none).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handover: bool,
}

impl Anchor {
    pub fn overlaps(&self, message_uuid: &str, start: usize, end: usize) -> bool {
        !self.checkpoint
            && self.message_uuid == message_uuid
            && start < self.end
            && self.start < end
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Thread {
    pub id: ThreadId,
    /// Which agent runs it: one of [`backends::ALL`].
    pub backend: String,
    /// Backend session id. Empty until the backend has assigned one.
    pub session_id: SessionId,
    pub cwd: String,
    /// Id of the root thread of this tree (equal to `id` for roots).
    pub tree_id: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "TitleSource::is_derived")]
    pub title_source: TitleSource,
    /// Palette key (see [`palette`]); `None` until the thread first finishes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub state: ThreadState,
    /// Finished (or failed) since the user last opened it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// Opened from an existing Claude Code session rather than started here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub imported: bool,
    /// Unix milliseconds.
    pub created_at: i64,
    pub updated_at: i64,
    /// Set for every non-root thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Anchor>,
    /// For forks: the user's question (first prompt minus the quote).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// First line of the latest assistant text, for right-bar cards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_answer_line: Option<String>,
    /// Outstanding permission request / question, if `state == NeedsInput`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PermissionRequest>,
    /// Human-readable reason when `state == Error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Ultracode (Claude Code's standing multi-agent workflow mode) for this
    /// thread's turns. Branches started from it inherit it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ultracode: bool,
    /// Hidden from the lists until restored (see [`ClientMsg::SetArchived`]).
    /// An archived root hides its whole tree.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    /// Pinned by the user (see [`ClientMsg::SetTodo`]): badged, listed in the
    /// left bar's Pinned section and sorted first in its project, until the
    /// user unpins it. (Called "to do" at first, and still on the wire.)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub todo: bool,
    /// When the user last opened it or sent something in it, in Unix
    /// milliseconds; 0: never. Unlike `updated_at` it ignores what the agent
    /// does. The left bar's Recent section goes by it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub visited_at: i64,
    /// The topic a root (and so its tree) is filed under; `None`: loose.
    /// Never set on a branch: see [`Topic`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<TopicId>,
    /// The user chose `topic` (or chose none), so nothing else changes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub topic_set: bool,
    /// Messages sent while a turn was running, waiting for it to end, in the
    /// order they will go out (one turn each). Not stored: a daemon restart
    /// drops them. See [`ClientMsg::RemoveQueued`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued: Vec<QueuedMessage>,
    /// The running agent can take a message into its turn (steering): a
    /// queued message's "Send now" ([`ClientMsg::SendQueuedNow`]) adds it to
    /// the turn. Without it, "Stop and send" stops the turn first. Set by
    /// the daemon from the live process; not stored.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub steerable: bool,
    /// Its background tasks (subagents, background commands, workflow
    /// runs; see [`tasks`]), running and lately finished, oldest first.
    /// Not stored: a daemon restart drops them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<BackgroundTask>,
    /// Where the agent is working, for "Open in editor". Not stored: known
    /// once its transcript has been read (opened, or changed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<Workspace>,
    /// The agent's plan for its current work: the to-do list it keeps
    /// (Claude Code's `TodoWrite`, Codex's `turn/plan/updated`, ACP's `plan`
    /// session update), latest version, in order. Not stored: a daemon
    /// restart drops it until the agent sends it again (or its transcript
    /// is read, for agents whose session files keep it).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan: Vec<PlanStep>,
    /// How full the session's context window is, as the agent last
    /// reported it. Not stored, like `plan`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextUsage>,
    /// The reasoning levels the session's model offers, for agents whose
    /// levels depend on the model (OpenCode; see [`backends::efforts`]),
    /// as its live agent last reported them. Not stored, like `plan`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    /// A work session (docs/PROFILES.md): only agents cleared for work see
    /// it through Burrow. Set when it starts, the same for a whole tree.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work: bool,
    /// A branch the user marked for its parent (docs/CONCLUSIONS.md): the
    /// thread above hears about it with each message the user sends there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub marked: bool,
    /// The checkpoint branch the user made this thread's main line
    /// ([`ClientMsg::SetMain`], SPEC §6.2d): opening this thread shows that
    /// branch, with this thread's turns up to the fork above its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_branch: Option<ThreadId>,
    /// The branch's conclusion: a reply of its own (Conclude, or "Use as
    /// conclusion"), for the thread above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<Conclusion>,
    /// The conclusion asked for and still to come, or failed. Not stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concluding: Option<Concluding>,
    /// The record of the conclusion last given to the parent in full, so
    /// it is given once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conclusion_sent: Option<RecordUuid>,
    /// What the thread still waits on the user for, as an agent's small
    /// model reads the user's messages and the last reply (docs/WAITING.md);
    /// `None`: it is done, the user said so ([`ClientMsg::DismissWaiting`]),
    /// or it wasn't judged yet. Not stored on the thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
}

/// A branch's conclusion ([`Thread::conclusion`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conclusion {
    /// The reply it is.
    pub message_uuid: RecordUuid,
    pub text: String,
    /// Unix milliseconds.
    pub at: i64,
    /// The branch went on with an ordinary turn after it: outdated.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
}

/// Where a conclusion that was asked for stands ([`Thread::concluding`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Concluding {
    /// Asked while a turn ran: it is written when that turn ends.
    Waiting,
    /// The branch is writing it.
    Writing,
    Failed {
        error: String,
    },
}

impl Thread {
    /// Its conclusion is still to come: a message to the parent waits.
    pub fn conclusion_pending(&self) -> bool {
        self.marked
            && matches!(
                self.concluding,
                Some(Concluding::Waiting | Concluding::Writing)
            )
    }
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

pub type TopicId = String;

/// What sessions are about: trees are grouped by it in the left bar and the
/// overview, whatever folder they run in. A tree has one topic at most.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Topic {
    pub id: TopicId,
    /// Unique, letter case aside.
    pub name: String,
    /// Unix milliseconds.
    pub created_at: i64,
    /// The agent that made up the name, when filing made the topic; `None`:
    /// the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named_by: Option<String>,
    /// Holds work sessions ([`Thread::work`]), and only those: hidden from
    /// agents that aren't cleared for work. Names are unique per side.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work: bool,
}

/// Where a topic stands: a brief of a sentence or a few, by an agent's
/// small model. Written while a client shows the topics
/// ([`ClientMsg::WatchStatuses`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicStatus {
    pub topic: TopicId,
    /// The brief's sentences, in reading order: one when all is done,
    /// a few when work is under way.
    pub lines: Vec<StatusLine>,
    /// The agent that wrote it, from sessions of the topic's own side
    /// ([`Topic::work`]).
    pub by: String,
    /// Unix milliseconds.
    pub written_at: i64,
    /// Recent sessions in the topic that `by` mayn't read, so it says
    /// nothing of them. (None since topics are one side's.)
    #[serde(default)]
    pub left_out: usize,
}

/// A thread at a glance: a few keywords and where it stands, at most eight
/// words, by its own agent's small model (or one cleared to read it).
/// Written while a client shows them ([`ClientMsg::WatchGists`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadGist {
    pub thread: ThreadId,
    /// "keywords · status", e.g. "anchor quotes, tree · waiting: approve layout".
    pub text: String,
    /// Unix milliseconds.
    pub written_at: i64,
}

/// One sentence of a [`TopicStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLine {
    pub text: String,
    /// The session it is about.
    pub thread: ThreadId,
}

/// Where a thread's agent is working, worked out from its tool calls
/// (agents move to other worktrees and repositories than the thread's
/// `cwd`). Absolute paths on the daemon's machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    /// The project it works in now: a git root (of a worktree, when it is
    /// in one), or outside git the project folder.
    pub folder: String,
    /// `folder` is a linked git worktree: the repository's main checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    /// Other projects it worked in, the latest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub others: Vec<String>,
    /// Files it changed lately that are still there, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
}

/// A message waiting in [`Thread::queued`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedMessage {
    /// Unique for the daemon's lifetime.
    pub id: String,
    pub text: String,
    /// The message's files, as sent in [`ClientMsg::SendMessage`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    /// Sent with [`ClientMsg::SendMessage`]'s `refine`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refine: bool,
    /// "Send now" on a message waiting for a marked branch's conclusion:
    /// it goes out without it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_wait: bool,
}

/// One step of [`Thread::plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub text: String,
    pub status: PlanStatus,
    /// What the step reads as while it runs ("Running the tests"), when
    /// the agent says (Claude Code's `activeForm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
}

/// Plan steps done and in total.
pub fn plan_progress(plan: &[PlanStep]) -> (usize, usize) {
    let done = plan
        .iter()
        .filter(|s| s.status == PlanStatus::Completed)
        .count();
    (done, plan.len())
}

/// The step the plan is at: the first one in progress, else the first
/// still pending. None once every step is done.
pub fn plan_current(plan: &[PlanStep]) -> Option<&PlanStep> {
    plan.iter()
        .find(|s| s.status == PlanStatus::InProgress)
        .or_else(|| plan.iter().find(|s| s.status == PlanStatus::Pending))
}

impl PlanStep {
    /// What to show for the step: its running form while it runs.
    pub fn label(&self) -> &str {
        match (&self.active, self.status) {
            (Some(a), PlanStatus::InProgress) if !a.trim().is_empty() => a,
            _ => &self.text,
        }
    }
}

/// [`Thread::context`]: tokens in the context window, as of the last
/// model call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    /// Tokens the last model call took in (prompt, cached parts included)
    /// plus what it wrote: what the next call starts from.
    pub used: u64,
    /// The model's context window in tokens, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<u64>,
}

impl ContextUsage {
    /// `used` as a share of `window`, 0.0 to 1.0 (capped), when known.
    pub fn fraction(&self) -> Option<f64> {
        let w = self.window.filter(|w| *w > 0)?;
        Some((self.used as f64 / w as f64).min(1.0))
    }
}

impl Thread {
    pub fn is_root(&self) -> bool {
        self.parent_id.is_none()
    }
    /// Shown in the left bar's Active section (SPEC §6.5).
    pub fn is_active(&self) -> bool {
        self.state.is_busy() || self.unread
    }
    pub fn is_done_unread(&self) -> bool {
        self.unread && self.state == ThreadState::Idle
    }
    /// A failed thread whose session exists, so a new message resumes it
    /// (a turn cut off by a crash or a daemon restart picks up from where
    /// it stopped). A branch that failed before it started has none.
    pub fn can_continue(&self) -> bool {
        self.state == ThreadState::Error
            && !self.session_id.is_empty()
            && self
                .anchor
                .as_ref()
                .is_none_or(|a| a.fork_at_uuid.is_some())
    }
}

/// What the Continue button of a failed thread sends.
pub const CONTINUE_PROMPT: &str = "Continue.";

// ---------------------------------------------------------------- transcript

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    System,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageKind {
    /// Markdown text: an assistant text block or a user prompt.
    Text,
    Thinking,
    /// `markdown` holds a one-line summary, e.g. "Bash: ls -la".
    ToolUse {
        tool_use_id: String,
        name: String,
        /// The whole command (or path, query, …) when the summary leaves
        /// part of it out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        /// The files it reads or changes, as the agent names them (mostly
        /// absolute; else relative to the thread's folder).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<String>,
        /// The line it reads the (only) file from, 1-based.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<u32>,
    },
    /// `markdown` holds a truncated preview of the output.
    ToolResult {
        tool_use_id: String,
        is_error: bool,
        /// Where the call's file changed, 1-based (its first change).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<u32>,
    },
    /// Compact boundary, interruption, slash-command output, etc.
    Notice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unanchorable {
    /// Before the session's last `/compact`: Claude Code cannot resume there.
    PreCompact,
    /// Delivered mid-turn; not a record the resume loader indexes.
    MidTurn,
    /// Tool plumbing, thinking, notices.
    NotText,
}

/// One displayable unit. Claude Code writes one JSONL record per content
/// block, so an assistant reply with thinking + text + tool call is three
/// `Message`s sharing `api_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub uuid: RecordUuid,
    pub role: Role,
    #[serde(flatten)]
    pub kind: MessageKind,
    /// The text the UI renders. Anchor offsets index into this exact string.
    pub markdown: String,
    /// 0-based index of the user turn this belongs to (within the thread view).
    pub turn: u32,
    /// API message id (`msg_...`) and content-block index, for matching a
    /// streamed live block to its final record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_index: Option<u32>,
    /// `None` means a Branch may start here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unanchorable: Option<Unanchorable>,
    /// Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<i64>,
    /// For a fork's first user message: the anchor quote was stripped from
    /// `markdown` (the UI pins the quote above the conversation instead).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_fork_prompt: bool,
    /// For a user message: the `<burrow>` note Burrow sent in front of it
    /// (marked branches, or a branch's scope), taken out of `markdown`.
    /// Clients fold it into a pill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// `markdown` rendered to HTML, for text messages on connections that
    /// asked for it in [`ClientMsg::Hello`] (the web client); `None`
    /// otherwise. Every text run
    /// carries its source byte offsets (see `burrowd::html`), so a DOM
    /// selection maps back to `markdown` offsets exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    /// Images in this message, in order: a prompt's attached or pasted
    /// images, or a tool result's. The bytes stay in the backend's
    /// transcript; fetch image `i` with [`ClientMsg::GetImage`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageRef>,
    /// Questions the agent asks with this reply and doesn't wait for
    /// (Codex's `request_user_input_async`): the clients show each one's
    /// options under the reply as buttons that send the option.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<ReplyQuestion>,
}

/// A question asked along with a reply ([`Message::questions`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyQuestion {
    pub title: String,
    /// Suggested answers; none for a question answered in words.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

/// One image of a [`Message`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRef {
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub media_type: String,
}

/// Image types a prompt sends to the model as images (Claude's API takes
/// these four). Other image files are converted to PNG or JPEG first.
pub const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// The image media type of a file name, by extension, for the types the
/// daemon can read (`None` for anything else, which is sent as a path).
pub fn image_type_of(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        _ => return None,
    })
}

impl Message {
    pub fn is_anchorable(&self) -> bool {
        self.unanchorable.is_none()
    }
}

/// Identifies a block that is still streaming: `"<api_id>#<block_index>"`.
pub fn live_id(api_id: &str, block_index: u32) -> String {
    format!("{api_id}#{block_index}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaKind {
    Text,
    Thinking,
}

/// A block that is still streaming, with its text so far (see
/// [`ServerEvent::Streaming`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamingBlock {
    /// See [`live_id`].
    pub live_id: String,
    pub kind: DeltaKind,
    pub text: String,
    /// It finished streaming (`MessageComplete`); its record is on the way.
    #[serde(default)]
    pub done: bool,
}

// ---------------------------------------------------------------- permissions

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    /// Opaque id; echo it in `AnswerPermission`.
    pub id: String,
    pub tool: String,
    /// Tool input as sent by the backend (e.g. `{"command": "ls"}`).
    pub input: serde_json::Value,
    /// Short human summary, e.g. "Bash: ls -la".
    pub summary: String,
    /// The whole of what the summary cuts short (a long or multi-line
    /// command), for the card to unfold. `None` when the summary says it all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// `AskUserQuestion` and friends: the UI should render a question form,
    /// and answer with `updated_input`.
    #[serde(default)]
    pub is_question: bool,
    #[serde(flatten)]
    pub context: PermissionContext,
}

/// What the agent says about a permission request besides the tool call.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PermissionContext {
    /// What the agent says the call is for (Copilot's `intention`, a shell
    /// tool's `description`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intention: Option<String>,
    /// What exactly needs approval, when narrower than the call itself
    /// (Copilot: "Fetch URL: …", "Path permission needed: …").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The agent's own review of the call (Copilot's Assisted mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<PermissionReview>,
}

/// An automatic reviewer's verdict on a tool call, such as Copilot's
/// Assisted approval classifier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionReview {
    /// The reviewer judged the call safe; otherwise it asks the user.
    pub approve: bool,
    /// Its one-line explanation.
    pub rationale: String,
    /// The model that reviewed, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

// ---------------------------------------------------------------- import

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportableSession {
    pub backend: String,
    pub session_id: SessionId,
    pub cwd: String,
    pub title: String,
    /// Unix milliseconds of the newest record.
    pub updated_at: i64,
    pub message_count: u32,
    /// Already a Burrow thread (native or imported)?
    pub thread_id: Option<ThreadId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportableProject {
    pub cwd: String,
    pub updated_at: i64,
    pub sessions: Vec<ImportableSession>,
}

// ---------------------------------------------------------------- agent models

/// The models an agent offers, listed by the agent itself at run time
/// (OpenCode: hundreds, across its providers).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AgentModels {
    pub backend: String,
    pub models: Vec<AgentModel>,
}

/// One model of [`AgentModels`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentModel {
    /// What the agent takes: `provider/model` for OpenCode
    /// (`openrouter/anthropic/claude-opus-5`).
    pub id: String,
    /// Its name as the agent shows it, without the provider
    /// ("Claude Opus 5").
    pub name: String,
    /// The provider's name ("OpenRouter"); empty when there is none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    /// Its reasoning levels (OpenCode: its variants, without "default"),
    /// as the daemon's probe found them; empty when it has none or before
    /// the probe has run. A live session's own report goes first
    /// (`Thread::efforts`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    /// The model a new session starts on when none is asked for.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
}

impl AgentModel {
    /// "OpenRouter / Claude Opus 5".
    pub fn full_name(&self) -> String {
        if self.provider.is_empty() {
            self.name.clone()
        } else {
            format!("{} / {}", self.provider, self.name)
        }
    }
}

// ---------------------------------------------------------------- features

pub mod features {
    //! Optional capabilities the daemon lists in `Snapshot::features`.
    /// Branches are marked for their parent and conclude (docs/CONCLUSIONS.md).
    pub const CONCLUSIONS: &str = "conclusions";
    /// Speech to text is configured: offer a dictation button.
    pub const DICTATION: &str = "dictation";
    /// The daemon accepts `Upload`.
    pub const UPLOAD: &str = "upload";
    /// Claude Code isn't installed where the daemon runs, and another
    /// backend is: don't offer it for new sessions. (A negative, so older
    /// daemons, which don't send it, keep Claude Code offered.)
    pub const NO_CLAUDE: &str = "no_claude";
    /// GitHub Copilot is available as a backend: offer the choice.
    pub const COPILOT: &str = "copilot";
    /// OpenAI Codex is available as a backend: offer the choice.
    pub const CODEX: &str = "codex";
    /// Google Antigravity is available as a backend: offer the choice.
    pub const ANTIGRAVITY: &str = "antigravity";
    /// OpenCode is available as a backend: offer the choice. Its models
    /// come with `ServerEvent::AgentModels`.
    pub const OPENCODE: &str = "opencode";
    /// The daemon takes `SetMain`: a checkpoint branch can be made its
    /// parent's main line (`Thread::main_branch`).
    pub const MAIN_BRANCH: &str = "main_branch";
    /// The daemon groups sessions by topic (`Snapshot::topics`).
    pub const TOPICS: &str = "topics";
    /// The daemon writes the topics' statuses (`ClientMsg::WatchStatuses`).
    pub const TOPIC_STATUS: &str = "topic_status";
    /// The daemon writes threads' gists (`ClientMsg::WatchGists`).
    pub const GISTS: &str = "gists";
    /// The daemon runs navigators (`ClientMsg::Navigator`, docs/NAVIGATOR.md).
    pub const NAVIGATOR: &str = "navigator";
    /// The daemon judges which threads wait on the user
    /// (`Thread::waiting`, `ClientMsg::DismissWaiting`).
    pub const WAITING: &str = "waiting";
    /// The daemon keeps when threads were last opened (`ClientMsg::Visit`).
    pub const VISITS: &str = "visits";
    /// The daemon answers `ReadTrace`: a subagent's trace can be opened
    /// from the background tasks panel.
    pub const TASK_TRACE: &str = "task_trace";
    /// The daemon takes `StopTask` for threads whose agent can stop one of
    /// its subagents (`backends::can_stop_task`).
    pub const STOP_TASK: &str = "stop_task";
    /// The daemon accepts `GetLinkedImage`.
    pub const LINKED_IMAGES: &str = "linked_images";
    /// This connection is a work window (docs/PROFILES.md): it lists work
    /// sessions only, and what it starts is work. Clients tint it.
    pub const WORK_WINDOW: &str = "work_window";
    /// Work and hobby are on (`[work]` in config.toml): sessions and topics
    /// move between them (`SetWork`, `SetTopicWork`), from either window.
    pub const PROFILES: &str = "profiles";
    /// [`crate::ClientMsg::ContinueOn`] is understood.
    pub const CONTINUE_ON: &str = "continue_on";

    /// The feature saying `backend` is cleared for work: work sessions may
    /// continue on it.
    pub fn cleared(backend: &str) -> String {
        format!("cleared:{backend}")
    }
}

pub mod backends {
    //! The agents a thread can run on (`Thread::backend`).
    /// Claude Code (`claude -p` stream-json).
    pub const CLAUDE: &str = "claude";
    /// GitHub Copilot CLI (`copilot --acp`).
    pub const COPILOT: &str = "copilot";
    /// OpenAI Codex CLI (`codex app-server`).
    pub const CODEX: &str = "codex";
    /// Google Antigravity CLI (`agy acp`).
    pub const ANTIGRAVITY: &str = "antigravity";
    /// OpenCode (`opencode acp`), with whichever providers it is set up
    /// for (OpenRouter, OpenAI, Anthropic, ...).
    pub const OPENCODE: &str = "opencode";
    pub const ALL: &[&str] = &[CLAUDE, COPILOT, CODEX, ANTIGRAVITY, OPENCODE];

    /// Whether the agent's models are listed at run time
    /// (`ServerEvent::AgentModels`) rather than known to the clients.
    pub fn lists_models(backend: &str) -> bool {
        backend == OPENCODE
    }

    /// The agents cleared for work unless `config.toml` says otherwise
    /// (`[work] agents`, docs/PROFILES.md).
    pub const WORK: &[&str] = &[COPILOT, CODEX];

    /// The agent's name, for the UI.
    pub fn label(backend: &str) -> &'static str {
        match backend {
            COPILOT => "GitHub Copilot",
            CODEX => "Codex",
            ANTIGRAVITY => "Google Antigravity",
            OPENCODE => "OpenCode",
            _ => "Claude Code",
        }
    }

    /// The agent's short name, for pills and prompts ("What should Codex
    /// work on?").
    pub fn short_label(backend: &str) -> &'static str {
        match backend {
            COPILOT => "Copilot",
            CODEX => "Codex",
            ANTIGRAVITY => "Antigravity",
            OPENCODE => "OpenCode",
            _ => "Claude",
        }
    }

    /// The command that continues a session in a terminal.
    pub fn resume_command(backend: &str, session_id: &str) -> String {
        match backend {
            COPILOT => format!("copilot --resume {session_id}"),
            CODEX => format!("codex resume {session_id}"),
            ANTIGRAVITY => format!("agy --resume {session_id}"),
            OPENCODE => format!("opencode --session {session_id}"),
            _ => format!("claude --resume {session_id}"),
        }
    }

    /// Whether the agent can rewind a conversation in its session, so a
    /// sent prompt can be edited in place (`ClientMsg::EditMessage`).
    pub fn can_rewind(backend: &str) -> bool {
        matches!(backend, CLAUDE | CODEX)
    }

    /// Whether the agent can stop one of its running subagents or
    /// background tasks (`ClientMsg::StopTask`): Claude Code's `stop_task`,
    /// Codex's `turn/interrupt` on the subagent's thread.
    pub fn can_stop_task(backend: &str) -> bool {
        matches!(backend, CLAUDE | CODEX)
    }

    /// Whether the agent picks a new session's id itself (it reaches the
    /// daemon once the session is open); Claude Code takes one from Burrow.
    pub fn assigns_session_ids(backend: &str) -> bool {
        matches!(backend, COPILOT | CODEX | ANTIGRAVITY | OPENCODE)
    }

    /// The reasoning efforts a session on `backend` takes, as (value,
    /// label). Codex adds `ultra` to Claude Code's five; Antigravity's
    /// `thought_level` has four. OpenCode's depend on the model (its
    /// variants), so they come from the session: see [`thread_efforts`].
    pub fn efforts(backend: &str) -> &'static [(&'static str, &'static str)] {
        const CLAUDE_EFFORTS: &[(&str, &str)] = &[
            ("low", "Low"),
            ("medium", "Medium"),
            ("high", "High"),
            ("xhigh", "Extra high"),
            ("max", "Max"),
        ];
        const CODEX_EFFORTS: &[(&str, &str)] = &[
            ("low", "Low"),
            ("medium", "Medium"),
            ("high", "High"),
            ("xhigh", "Extra high"),
            ("max", "Max"),
            ("ultra", "Ultra"),
        ];
        const ANTIGRAVITY_EFFORTS: &[(&str, &str)] = &[
            ("low", "Low"),
            ("medium", "Medium"),
            ("high", "High"),
            ("xhigh", "Extra high"),
        ];
        match backend {
            CODEX => CODEX_EFFORTS,
            ANTIGRAVITY => ANTIGRAVITY_EFFORTS,
            OPENCODE => &[],
            _ => CLAUDE_EFFORTS,
        }
    }

    /// Whether a session's reasoning levels depend on its model, so its
    /// live agent reports them (`Thread::efforts`): OpenCode's variants
    /// (`low`..`max`, some models `none`, `minimal`, `persistent`; some
    /// none at all).
    pub fn efforts_per_model(backend: &str) -> bool {
        backend == OPENCODE
    }

    /// The reasoning levels a session on `backend` offers now, as (value,
    /// label): the agent's own ([`efforts`]), or those its model reported
    /// (`reported`, `Thread::efforts`) where they depend on the model.
    pub fn thread_efforts(backend: &str, reported: &[String]) -> Vec<(String, String)> {
        if efforts_per_model(backend) {
            reported
                .iter()
                .map(|v| (v.clone(), effort_name(v)))
                .collect()
        } else {
            efforts(backend)
                .iter()
                .map(|(v, l)| (v.to_string(), l.to_string()))
                .collect()
        }
    }

    /// A reasoning level's label: Burrow's own for the usual ones, else the
    /// value capitalised (`minimal` → "Minimal", `x_high` → "X high").
    pub fn effort_name(value: &str) -> String {
        if let Some((_, l)) = efforts(CODEX).iter().find(|(v, _)| *v == value) {
            return l.to_string();
        }
        let words = value.replace(['_', '-'], " ");
        let mut c = words.chars();
        match c.next() {
            Some(f) => f.to_uppercase().chain(c).collect(),
            None => String::new(),
        }
    }

    /// The permission modes a session on `backend` can run in, as (value,
    /// label): each agent has its own. `inherit` leaves it to the agent's
    /// own settings. A Claude thread's `Thread::permission_mode` is one of
    /// these; a Copilot thread's also holds its agent mode (see
    /// [`copilot_mode`]).
    pub fn permission_modes(backend: &str) -> &'static [(&'static str, &'static str)] {
        match backend {
            // Copilot's own three (`allow_all` off, auto, on).
            COPILOT => &[
                ("inherit", "Copilot's default"),
                ("manual", "Ask"),
                ("assisted", "Assisted"),
                ("allow-all", "Allow all"),
            ],
            // Codex's sandbox and approval policy presets, plus its
            // auto-review (a reviewer model answers the requests).
            CODEX => &[
                ("inherit", "Codex's default"),
                ("read-only", "Read only"),
                ("ask", "Ask"),
                ("auto", "Workspace"),
                ("auto-review", "Auto-review"),
                ("full-access", "Full access"),
            ],
            // Antigravity CLI's session modes (`session/set_mode`).
            ANTIGRAVITY => &[
                ("inherit", "Antigravity's default"),
                ("default", "Ask"),
                ("accept-edits", "Accept edits"),
                ("auto", "Auto"),
                ("plan", "Plan"),
            ],
            // OpenCode's primary agents (its `mode` option). What each may
            // do without asking is in OpenCode's own `permission` config.
            OPENCODE => &[
                ("inherit", "OpenCode's default"),
                ("build", "Build"),
                ("plan", "Plan"),
            ],
            _ => &[
                ("inherit", "Claude's default"),
                ("default", "Ask"),
                ("acceptEdits", "Accept edits"),
                ("auto", "Auto"),
                ("plan", "Plan"),
            ],
        }
    }

    /// Copilot's agent modes, as (value, label): how it works, apart from
    /// what it may do without asking (its permissions).
    pub const COPILOT_AGENT_MODES: &[(&str, &str)] = &[
        ("agent", "Interactive"),
        ("plan", "Plan"),
        ("autopilot", "Autopilot"),
    ];

    /// A Copilot thread's `permission_mode`: its agent mode and permissions
    /// in one value, `<agent mode>+<permissions>`, or the permissions alone
    /// for the interactive agent.
    pub fn copilot_mode(agent_mode: &str, permissions: &str) -> String {
        let permissions = if permissions.is_empty() {
            "inherit"
        } else {
            permissions
        };
        match agent_mode {
            "" | "agent" => permissions.to_string(),
            m => format!("{m}+{permissions}"),
        }
    }

    /// The agent mode and permissions of a Copilot thread's
    /// `permission_mode` ([`copilot_mode`]). Older single values: `plan` is
    /// Plan and Ask, `autopilot` Autopilot and Allow all, anything else the
    /// interactive agent with those permissions.
    pub fn split_copilot_mode(value: &str) -> (&str, &str) {
        match value {
            "" => ("agent", "inherit"),
            "plan" => ("plan", "manual"),
            "autopilot" => ("autopilot", "allow-all"),
            v => match v.split_once('+') {
                Some((m, p)) => (m, p),
                None => ("agent", v),
            },
        }
    }

    /// Whether `value` is a permission mode a `backend` thread can run in:
    /// one of [`permission_modes`], or for Copilot an agent mode and one of
    /// those ([`copilot_mode`]). `inherit` is; an empty value isn't.
    pub fn is_permission_mode(backend: &str, value: &str) -> bool {
        let known = |v: &str| permission_modes(backend).iter().any(|(m, _)| *m == v);
        if backend != COPILOT {
            return known(value);
        }
        if value.is_empty() {
            return false;
        }
        let (agent_mode, perms) = split_copilot_mode(value);
        COPILOT_AGENT_MODES.iter().any(|(m, _)| *m == agent_mode) && known(perms)
    }

    /// A thread's permission mode as the composer's pill shows it, e.g.
    /// "Plan" or (Copilot) "Autopilot · Assisted"; `None` for the agent's
    /// own default.
    pub fn permission_label(backend: &str, value: Option<&str>) -> Option<String> {
        let value = value.unwrap_or("");
        let label = |v: &str| {
            permission_modes(backend)
                .iter()
                .find(|(m, _)| *m == v && v != "inherit")
                .map(|(_, l)| *l)
        };
        if backend != COPILOT {
            return label(value).map(str::to_string);
        }
        let (agent_mode, perms) = split_copilot_mode(value);
        let agent = COPILOT_AGENT_MODES
            .iter()
            .find(|(m, _)| *m == agent_mode && agent_mode != "agent")
            .map(|(_, l)| *l);
        match (agent, label(perms)) {
            (Some(a), Some(p)) => Some(format!("{a} \u{00b7} {p}")),
            (a, p) => a.or(p).map(str::to_string),
        }
    }

    /// The setting holding `backend`'s default model for new sessions.
    pub fn model_setting(backend: &str) -> &'static str {
        match backend {
            COPILOT => super::settings::COPILOT_DEFAULT_MODEL,
            CODEX => super::settings::CODEX_DEFAULT_MODEL,
            ANTIGRAVITY => super::settings::ANTIGRAVITY_DEFAULT_MODEL,
            OPENCODE => super::settings::OPENCODE_DEFAULT_MODEL,
            _ => super::settings::DEFAULT_MODEL,
        }
    }

    /// The setting holding `backend`'s permission mode for new sessions.
    pub fn permission_setting(backend: &str) -> &'static str {
        match backend {
            COPILOT => super::settings::COPILOT_PERMISSION_MODE,
            CODEX => super::settings::CODEX_PERMISSION_MODE,
            ANTIGRAVITY => super::settings::ANTIGRAVITY_PERMISSION_MODE,
            OPENCODE => super::settings::OPENCODE_PERMISSION_MODE,
            _ => super::settings::DEFAULT_PERMISSION_MODE,
        }
    }
}

// ---------------------------------------------------------------- settings

pub mod settings {
    //! Setting keys (SPEC §7). Values are strings on the wire.
    pub const RETURN_TO_PARENT: &str = "return_to_parent"; // "true" | "false"
    pub const CHILD_LAYOUT: &str = "child_layout"; // "split" | "full"
    pub const SOUND: &str = "sound"; // "true" | "false"
    pub const DEFAULT_PERMISSION_MODE: &str = "default_permission_mode"; // "inherit" | mode
    pub const IDLE_TIMEOUT_SECS: &str = "idle_timeout_secs"; // integer
    pub const THEME: &str = "theme"; // "dark" | "light" | "system"
    pub const DEFAULT_MODEL: &str = "default_model"; // "" = claude's default
    /// The agent new sessions run on.
    pub const DEFAULT_BACKEND: &str = "default_backend"; // "claude" | "copilot" | "codex" | "antigravity" | "opencode"
    /// `default_model` for new Copilot sessions.
    pub const COPILOT_DEFAULT_MODEL: &str = "copilot_default_model"; // "" = Copilot's default
    /// `default_permission_mode` for new Copilot sessions: one of
    /// `backends::permission_modes("copilot")`.
    pub const COPILOT_PERMISSION_MODE: &str = "copilot_permission_mode"; // "inherit" | mode
    /// Copilot's agent mode for new sessions: one of
    /// `backends::COPILOT_AGENT_MODES` ("" until chosen: see [`normalize`]).
    pub const COPILOT_AGENT_MODE: &str = "copilot_agent_mode";
    /// `default_model` for new Codex sessions.
    pub const CODEX_DEFAULT_MODEL: &str = "codex_default_model"; // "" = Codex's default
    /// `default_permission_mode` for new Codex sessions: one of
    /// `backends::permission_modes("codex")`.
    pub const CODEX_PERMISSION_MODE: &str = "codex_permission_mode"; // "inherit" | mode
    /// `default_model` for new Antigravity sessions.
    pub const ANTIGRAVITY_DEFAULT_MODEL: &str = "antigravity_default_model"; // "" = Antigravity's default
    /// `default_permission_mode` for new Antigravity sessions: one of
    /// `backends::permission_modes("antigravity")`.
    pub const ANTIGRAVITY_PERMISSION_MODE: &str = "antigravity_permission_mode"; // "inherit" | mode
    /// `default_model` for new OpenCode sessions: `provider/model`.
    pub const OPENCODE_DEFAULT_MODEL: &str = "opencode_default_model"; // "" = OpenCode's default
    /// `default_permission_mode` for new OpenCode sessions: one of
    /// `backends::permission_modes("opencode")`.
    pub const OPENCODE_PERMISSION_MODE: &str = "opencode_permission_mode"; // "inherit" | mode
    pub const DEFAULT_EFFORT: &str = "default_effort"; // "" = claude's default
    /// Font for Claude's replies in the UI.
    pub const REPLY_FONT: &str = "reply_font"; // "sans" | "serif"
    /// Interface font.
    pub const UI_FONT: &str = "ui_font"; // "noto" | "inter"
    /// Show every Claude Code session as a tree and keep them in sync.
    pub const MIRROR_SESSIONS: &str = "mirror_sessions"; // "true" | "false"
    /// Language spoken when dictating: an ISO-639-1 code, "" = detect.
    pub const DICTATION_LANGUAGE: &str = "dictation_language";
    /// Where new sessions start unless another folder is picked. Clients
    /// always see a path: unset, it is ~/Projects, or else the home folder.
    pub const DEFAULT_FOLDER: &str = "default_folder";

    pub fn defaults() -> Vec<(&'static str, &'static str)> {
        vec![
            (RETURN_TO_PARENT, "true"),
            (CHILD_LAYOUT, "split"),
            (SOUND, "true"),
            (DEFAULT_PERMISSION_MODE, "inherit"),
            (IDLE_TIMEOUT_SECS, "300"),
            (THEME, "dark"),
            (DEFAULT_MODEL, ""),
            (DEFAULT_EFFORT, ""),
            (DEFAULT_BACKEND, "claude"),
            (COPILOT_DEFAULT_MODEL, ""),
            (COPILOT_PERMISSION_MODE, "inherit"),
            (COPILOT_AGENT_MODE, ""),
            (CODEX_DEFAULT_MODEL, ""),
            (CODEX_PERMISSION_MODE, "inherit"),
            (ANTIGRAVITY_DEFAULT_MODEL, ""),
            (ANTIGRAVITY_PERMISSION_MODE, "inherit"),
            (OPENCODE_DEFAULT_MODEL, ""),
            (OPENCODE_PERMISSION_MODE, "inherit"),
            (MIRROR_SESSIONS, "true"),
            (REPLY_FONT, "sans"),
            (UI_FONT, "noto"),
            (DICTATION_LANGUAGE, ""),
            (DEFAULT_FOLDER, ""),
        ]
    }

    /// Settings as the clients see them, from defaults overlaid with
    /// stored values. `copilot_permission_mode` once also held Copilot's
    /// agent modes (`plan`, `autopilot`) and Burrow's `accept-edits`: such
    /// a value becomes the pair it meant, unless an agent mode was chosen
    /// since (accept-edits, Burrow's stand-in, becomes Copilot's Assisted).
    pub fn normalize(settings: &mut [(String, String)]) {
        let get = |s: &[(String, String)], k: &str| {
            s.iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        let perms = get(settings, COPILOT_PERMISSION_MODE);
        let chosen = get(settings, COPILOT_AGENT_MODE);
        let (mode, perms) = super::backends::split_copilot_mode(&perms);
        let perms = match perms {
            "accept-edits" | "acceptEdits" => "assisted",
            p => p,
        };
        let mode = if chosen.is_empty() { mode } else { &chosen };
        let (mode, perms) = (mode.to_string(), perms.to_string());
        for (k, v) in settings.iter_mut() {
            if k == COPILOT_PERMISSION_MODE {
                *v = perms.clone();
            } else if k == COPILOT_AGENT_MODE {
                *v = mode.clone();
            }
        }
    }
}

/// The "Explain this" button's fixed question (SPEC §5.4).
pub const EXPLAIN_THIS: &str =
    "Explain this passage in more depth, in the context of the conversation so far.";

/// Formats a fork's first message: the quote as a Markdown blockquote, then
/// the question (SPEC §5.4).
pub fn fork_prompt(quote: &str, question: &str) -> String {
    let quoted: Vec<String> = quote
        .lines()
        .map(|l| {
            if l.is_empty() {
                ">".to_string()
            } else {
                format!("> {l}")
            }
        })
        .collect();
    format!("{}\n\n{}", quoted.join("\n"), question)
}

/// Starts the first message of a session continued on another agent.
pub const HANDOVER_HEAD: &str = "[Burrow: you are taking over a session]";
/// Between what Burrow tells the new agent and what the user asks.
pub const HANDOVER_ASK: &str = "The user's message now:";

/// The first message of a session continued on another agent: `context`
/// (where things stand) and then the user's `question`.
pub fn handover_prompt(context: &str, question: &str) -> String {
    format!("{HANDOVER_HEAD}\n{context}\n\n{HANDOVER_ASK}\n{question}")
}

/// Inverse of [`handover_prompt`]: the user's part.
pub fn strip_handover(text: &str) -> Option<&str> {
    let rest = text.strip_prefix(HANDOVER_HEAD)?;
    let at = rest.rfind(HANDOVER_ASK)?;
    Some(rest[at + HANDOVER_ASK.len()..].trim_start_matches('\n'))
}

/// Inverse of [`fork_prompt`]: if `text` starts with exactly the blockquote
/// of `quote`, returns the question part.
pub fn strip_fork_prompt<'a>(text: &'a str, quote: &str) -> Option<&'a str> {
    let head = fork_prompt(quote, "");
    text.strip_prefix(head.as_str())
}

const NOTE_OPEN: &str = "<burrow>\n";
const NOTE_CLOSE: &str = "\n</burrow>\n\n";

/// `text` with Burrow's `note` in front ([`Message::note`]).
pub fn with_note(note: &str, text: &str) -> String {
    format!("{NOTE_OPEN}{}{NOTE_CLOSE}{text}", note.trim())
}

/// Inverse of [`with_note`]: the note and the rest, or `None` when `text`
/// has no note.
pub fn split_note(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix(NOTE_OPEN)?;
    let end = rest.find(NOTE_CLOSE)?;
    Some((&rest[..end], &rest[end + NOTE_CLOSE.len()..]))
}

/// What Conclude asks a branch (docs/CONCLUSIONS.md).
pub const CONCLUDE_PROMPT: &str = "Write the conclusion of this branch for the thread above it: \
what was found or decided, what the thread above should do with it, and anything left open. \
Leave out how you got there. A few sentences or a short list.";

// ---------------------------------------------------------------- client → daemon

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientEnvelope {
    /// Optional request id, echoed in `Ack` / `Error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub req: Option<u64>,
    #[serde(flatten)]
    pub msg: ClientMsg,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// Optional first message. `last_seq` is informational in v1. The
    /// daemon answers with a fresh Snapshot, except when `html` asks for
    /// what the connection already has (`html=1` on `/ws`, or an earlier
    /// Hello): then with an `Ack` only, as its Snapshot is already out.
    /// Clients that pass `html=1` may still send Hello, for older daemons.
    Hello {
        last_seq: Option<u64>,
        /// Send [`Message::html`] with every text message on this connection.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        html: bool,
    },
    /// Re-send the Snapshot.
    ListTrees,
    /// Subscribe to a thread's transcript; answered with `Transcript`. Until
    /// the connection closes it (or disconnects), it also gets the thread's
    /// `MessagesAppended` and `TranscriptTail`.
    OpenThread {
        thread: ThreadId,
    },
    /// Stop sending this connection the thread's transcript updates. Send it
    /// when the thread leaves the screen: the daemon drops its copy of the
    /// transcript once no connection has the thread open. Closing a thread
    /// that isn't open is harmless.
    CloseThread {
        thread: ThreadId,
    },
    /// The trace of a thread's subagent (a [`BackgroundTask`] of kind
    /// `Agent`): its prompt, thinking, tool calls and reply, from message
    /// `from` on. Answered, to this connection only, with `Trace`. Nothing
    /// follows by itself: ask again (from what you hold) as the task's
    /// progress changes. Needs [`features::TASK_TRACE`].
    ReadTrace {
        thread: ThreadId,
        task: String,
        #[serde(default)]
        from: u32,
    },
    /// Stops one running [`BackgroundTask`] of the thread (a subagent, a
    /// background command, a workflow), leaving the turn and the other
    /// tasks running. The task reports how it ended as usual. Needs
    /// [`features::STOP_TASK`] and an agent that can
    /// (`backends::can_stop_task`).
    StopTask {
        thread: ThreadId,
        task: String,
    },
    /// Start a new root session in `cwd` and send `text` as its first message.
    NewSession {
        cwd: String,
        text: String,
        /// Missing: the `default_model` setting; empty: Claude Code's own
        /// default, whatever the setting says.
        #[serde(default)]
        model: Option<String>,
        /// Like `model`, with the `default_effort` setting.
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        permission_mode: Option<String>,
        /// Run the session in ultracode (see [`ClientMsg::SetUltracode`]).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ultracode: bool,
        /// File the session under this topic.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        topic: Option<TopicId>,
        /// One of [`backends::ALL`]; missing: the
        /// `default_backend` setting.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend: Option<String>,
        /// Files to send with the message: absolute paths on the daemon's
        /// machine (local files, or [`ClientMsg::Upload`]ed ones). Images
        /// (see [`image_type_of`]) go to the model as images; other files are
        /// listed after the text for the agent to read with its tools.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
    },
    /// Sent at once when the thread is idle; while a turn is running (or a
    /// fork or option change holds it), added to [`Thread::queued`] instead
    /// and sent when that turn ends.
    SendMessage {
        thread: ThreadId,
        text: String,
        /// Files to send with the message: absolute paths on the daemon's
        /// machine (local files, or [`ClientMsg::Upload`]ed ones). Images
        /// (see [`image_type_of`]) go to the model as images; other files are
        /// listed after the text for the agent to read with its tools.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
        /// The reply refines the branch's conclusion: it becomes the new one.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        refine: bool,
    },
    /// Stops the running turn. Messages queued behind it are dropped (the
    /// client that asked may put them back in its composer).
    Interrupt {
        thread: ThreadId,
    },
    /// Takes a message out of [`Thread::queued`] before it is sent, to cancel
    /// it or to edit it in the composer. `NotFound` once it has gone out.
    RemoveQueued {
        thread: ThreadId,
        id: String,
    },
    /// Sends queued message `id` now. When the thread is
    /// [`Thread::steerable`], it leaves [`Thread::queued`] and goes into the
    /// running turn, which goes on (the agent takes it in at its next step).
    /// Otherwise, or when the agent refuses it, it moves to the front of the
    /// queue and the running turn is stopped, so it goes out next (the rest
    /// stay queued behind it). `NotFound` once it has gone out.
    SendQueuedNow {
        thread: ThreadId,
        id: String,
    },
    /// Branch from a passage (SPEC §6.2). `start`/`end` are byte offsets into
    /// the `markdown` of message `message_uuid` in `parent`'s transcript.
    /// The daemon recomputes `quote`/`prefix`/`suffix` from its own copy and
    /// rejects the fork if `quote` does not match.
    Fork {
        parent: ThreadId,
        message_uuid: RecordUuid,
        start: usize,
        end: usize,
        quote: String,
        #[serde(default)]
        prefix: String,
        #[serde(default)]
        suffix: String,
        /// The question. Use [`EXPLAIN_THIS`] for "Explain this".
        text: String,
        /// Files to send with the message: absolute paths on the daemon's
        /// machine (local files, or [`ClientMsg::Upload`]ed ones). Images
        /// (see [`image_type_of`]) go to the model as images; other files are
        /// listed after the text for the agent to read with its tools.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
        /// Run the branch on another agent instead of the parent's, starting
        /// it with a handover of the conversation up to the branch point.
        /// Work sessions require an agent cleared for work.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend: Option<String>,
        /// Model for a branch started with `backend` (same semantics as
        /// [`ClientMsg::NewSession::model`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Effort for a branch started with `backend`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        /// Permission mode for a branch started with `backend`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
        /// Ultracode for a branch started with `backend` (Claude Code only).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ultracode: bool,
    },
    /// Checkpoint branch: fork `parent` at the end of a turn without
    /// highlighting anything, leaving the parent as it is. `at` is any text
    /// message of that turn; `None` means the latest turn. A turn running
    /// or about to run (a message was just sent, even if `claude` hasn't
    /// recorded it yet) is the latest: the fork starts when it ends, from
    /// its end. `text` is the first message.
    Checkpoint {
        parent: ThreadId,
        #[serde(default)]
        at: Option<RecordUuid>,
        text: String,
        /// Files to send with the message: absolute paths on the daemon's
        /// machine (local files, or [`ClientMsg::Upload`]ed ones). Images
        /// (see [`image_type_of`]) go to the model as images; other files are
        /// listed after the text for the agent to read with its tools.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
        /// Run the checkpoint branch on another agent instead of the parent's,
        /// using a handover of the conversation up to that turn while leaving
        /// the parent untouched. Work sessions require a cleared agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend: Option<String>,
        /// Model for a branch started with `backend`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Effort for a branch started with `backend`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        /// Permission mode for a branch started with `backend`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
        /// Ultracode for a branch started with `backend` (Claude Code only).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ultracode: bool,
    },
    /// Carry `thread` on with another agent (`backend`), e.g. when its own
    /// is out of credits: a new session in the same folder, a branch after
    /// its latest reply, told where things stand ([`handover_prompt`]) and
    /// sent `text`. Answered with an `Ack` naming it. Refused while a turn
    /// runs, and for a work session ([`Thread::work`]) on an agent that
    /// isn't cleared for work (`features::cleared`).
    /// `features::CONTINUE_ON`.
    ContinueOn {
        thread: ThreadId,
        backend: String,
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
        /// Missing: the agent's default model setting; empty: the agent's own
        /// default, whatever the setting says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Like `model`, with the `default_effort` setting.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
        /// Run the new session in ultracode (Claude Code only).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ultracode: bool,
    },
    /// Edit a sent prompt in place: `thread` is rewound to just before user
    /// message `message` and `text` is sent in its place, in the same
    /// session. What followed it is dropped from the thread. Refused
    /// (`Busy`) while a turn runs, and (`Unanchorable`) when a branch starts
    /// in the part it would replace. Claude Code and Codex threads only
    /// (`backends::can_rewind`). The clients no longer send it: an edit is
    /// a new branch (SPEC §6.2c), which can be made the main line.
    EditMessage {
        thread: ThreadId,
        message: RecordUuid,
        text: String,
    },
    AnswerPermission {
        thread: ThreadId,
        req_id: String,
        allow: bool,
        /// Optional replacement input (e.g. answers for AskUserQuestion).
        #[serde(default)]
        updated_input: Option<serde_json::Value>,
        /// Shown to the model on deny.
        #[serde(default)]
        message: Option<String>,
    },
    MarkRead {
        thread: ThreadId,
    },
    RerollColor {
        thread: ThreadId,
    },
    /// Marks a branch for its parent, or unmarks it (docs/CONCLUSIONS.md).
    /// Marking one without a conclusion asks for it.
    SetMarked {
        thread: ThreadId,
        on: bool,
    },
    /// Makes checkpoint branch `thread` its parent's main line (SPEC §6.2d),
    /// in place of the parent's own continuation or another branch; `on:
    /// false` gives the line back to the parent. `features::MAIN_BRANCH`.
    SetMain {
        thread: ThreadId,
        on: bool,
    },
    /// Asks a branch for its conclusion, as a turn of its own (after the
    /// running one).
    Conclude {
        thread: ThreadId,
    },
    /// Makes reply `message` the branch's conclusion.
    SetConclusion {
        thread: ThreadId,
        message: RecordUuid,
    },
    ListImportable,
    Import {
        backend: String,
        session_id: SessionId,
    },
    GetSettings,
    SetSetting {
        key: String,
        value: String,
    },
    /// Rename a thread (sets `title`).
    SetTitle {
        thread: ThreadId,
        title: String,
    },
    /// Have the thread's agent name it again from what it says now (its
    /// title changes when the name arrives; see [`TitleSource::Generated`]).
    RegenerateTitle {
        thread: ThreadId,
    },
    /// Model for the thread's next turns (`None`: Claude Code's default).
    /// Branches started from it later inherit it.
    SetModel {
        thread: ThreadId,
        #[serde(default)]
        model: Option<String>,
    },
    /// Effort for the thread's next turns: `low` | `medium` | `high` |
    /// `xhigh` | `max` (`None`: Claude Code's default).
    SetEffort {
        thread: ThreadId,
        #[serde(default)]
        effort: Option<String>,
    },
    /// Permission mode for the thread's next turns: one of
    /// `backends::permission_modes` for its agent (for Copilot, a
    /// `backends::copilot_mode` value); `None` or `inherit`: the agent's
    /// own default. Branches started from it later inherit it.
    SetPermissionMode {
        thread: ThreadId,
        #[serde(default)]
        mode: Option<String>,
    },
    /// Ultracode on or off for the thread's next turns: Claude Code's
    /// standing multi-agent workflow mode (its `ultracode` settings key).
    /// Branches started from it later inherit it.
    SetUltracode {
        thread: ThreadId,
        on: bool,
    },
    /// Archive (hide from the left bar, Active and the right bar) or restore
    /// a thread. Archiving a root hides its whole tree. Nothing is deleted:
    /// the backend's session stays, and the thread comes back by itself when
    /// it gets a new prompt or branch, or its session moves on elsewhere.
    SetArchived {
        thread: ThreadId,
        archived: bool,
    },
    /// The user opened this thread (see [`Thread::visited_at`]). Sent when it
    /// comes on screen by their doing, not when a reconnect loads it again,
    /// and only when the Snapshot lists [`features::VISITS`].
    Visit {
        thread: ThreadId,
    },
    /// The user says the thread no longer waits on them
    /// ([`Thread::waiting`]): kept with the verdict it overrules, until
    /// the thread goes on.
    DismissWaiting {
        thread: ThreadId,
    },
    /// Pin a thread, or unpin it. Only the user changes it.
    SetTodo {
        thread: ThreadId,
        todo: bool,
    },
    /// Move a thread's whole tree to work or to hobby (docs/PROFILES.md),
    /// from either window, with profiles on ([`features::PROFILES`]). It
    /// leaves its topic and is filed again on its new side.
    SetWork {
        thread: ThreadId,
        work: bool,
    },
    /// Move a topic and all its sessions to work or to hobby. A topic of the
    /// same name on that side takes them instead.
    SetTopicWork {
        topic: TopicId,
        work: bool,
    },
    /// Make a topic and file `threads` under it. A topic already called
    /// `name` (letter case aside) is used instead of a second one.
    CreateTopic {
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        threads: Vec<ThreadId>,
    },
    /// Refused (`BadRequest`) when another topic has that name.
    RenameTopic {
        topic: TopicId,
        name: String,
    },
    /// Its sessions become loose; nothing else happens to them.
    /// This connection shows the topics' statuses, or no longer does. While
    /// one does, the daemon writes those that are out of date.
    WatchStatuses {
        on: bool,
    },
    /// This connection shows threads' gists, or no longer does. Turning
    /// them on answers with all of them (`Gists`); while on, the daemon
    /// writes those that are out of date.
    WatchGists {
        on: bool,
    },
    /// This connection shows the navigator of its side (docs/NAVIGATOR.md),
    /// or no longer does. Turning it on answers with its state (`Navigator`).
    WatchNavigator {
        on: bool,
    },
    /// Asks the navigator of this connection's side something.
    Navigator {
        request: navigator::NavRequest,
    },
    DeleteTopic {
        topic: TopicId,
    },
    /// File a thread's whole tree under `topic`, or under none.
    SetTopic {
        thread: ThreadId,
        #[serde(default)]
        topic: Option<TopicId>,
    },
    /// Speech to text for the composer's dictation button. `audio` is a
    /// recording in standard base64 (WAV, WebM/Opus, Ogg, MP3, M4A, FLAC...),
    /// at most [`MAX_AUDIO_BYTES`] decoded; `mime` is its type when the client
    /// knows it. Answered with [`ServerEvent::Transcription`] (requester only).
    /// Only offered when the Snapshot lists [`features::DICTATION`].
    Transcribe {
        audio: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime: Option<String>,
    },
    /// Uploads a file (from a client that doesn't share the daemon's disk,
    /// e.g. a phone). `data` is the file's bytes in standard base64, at most
    /// [`MAX_UPLOAD_BYTES`] once decoded. The daemon stores it and answers with
    /// [`ServerEvent::Uploaded`]; the client then mentions the returned path in
    /// a message, as the desktop does for local files. Sessions can read
    /// uploads without a permission prompt.
    Upload {
        name: String,
        data: String,
    },
    /// Image `index` of message `message` in `thread`'s transcript (see
    /// [`Message::images`]). `max_px`: scale it down to fit that many pixels
    /// square (a thumbnail); missing: the image as sent. Answered with
    /// [`ServerEvent::Image`] (requester only).
    GetImage {
        thread: ThreadId,
        message: RecordUuid,
        index: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_px: Option<u32>,
    },
    /// The image file a message in `thread` shows with `![alt](src)`: `src`
    /// as written, a path on the daemon's machine (see
    /// [`file_link::is_local_image`]), relative to where the agent works.
    /// `max_px` as in `GetImage`. Read afresh each time: the agent may
    /// have written it again. Answered with [`ServerEvent::LinkedImage`]
    /// (requester only).
    GetLinkedImage {
        thread: ThreadId,
        src: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_px: Option<u32>,
    },
}

/// Largest recording [`ClientMsg::Transcribe`] accepts, in bytes (decoded).
pub const MAX_AUDIO_BYTES: usize = 24 * 1024 * 1024;

/// Largest file [`ClientMsg::Upload`] accepts, in bytes (decoded). Clients
/// check it before sending: the daemon answers a slightly larger file with
/// an error, but closes the connection on a WebSocket message much larger
/// than this file's base64.
pub const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;

// ---------------------------------------------------------------- daemon → client

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerMsg {
    pub seq: u64,
    #[serde(flatten)]
    pub event: ServerEvent,
}

// ---------------------------------------------------------------- agent usage

/// How much of an agent's subscription quota is used, as the agent's
/// account reports it (Claude, Codex, Copilot, Antigravity; not OpenCode,
/// whose providers each bill their own way).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AgentUsage {
    pub backend: String,
    /// When the numbers were read, Unix milliseconds.
    pub checked_at: i64,
    pub limits: Vec<UsageLimit>,
    /// Why there are no (fresh) numbers: not signed in, offline, ...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One quota of [`AgentUsage`]: a window ("5h", "week", "month") of a
/// group of models, or of all of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageLimit {
    /// The models it covers ("Gemini"); empty when it covers them all.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
    /// "5h", "week" or "month".
    pub window: String,
    /// Percent used, 0–100 (more when over the limit).
    pub used: f64,
    /// When it is reset, Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // wire type; boxing would leak into every match
pub enum ServerEvent {
    /// Full state. `threads` holds every thread of every tree, flat; build
    /// trees from `tree_id`/`parent_id`. `active` is ids in display order.
    /// Sent first on every connection, for `ListTrees` and most `Hello`s,
    /// and to resync a connection that fell behind (see the module docs).
    Snapshot {
        protocol: u32,
        threads: Vec<Thread>,
        active: Vec<ThreadId>,
        settings: Vec<(String, String)>,
        /// Optional daemon capabilities, see [`features`].
        #[serde(default)]
        features: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        topics: Vec<Topic>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        statuses: Vec<TopicStatus>,
        /// The models of agents that list theirs at run time
        /// (`backends::lists_models`), as far as known.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        agent_models: Vec<AgentModels>,
        /// The agents' quota use, for those that report it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        usage: Vec<AgentUsage>,
    },
    /// An agent's models changed (`backends::lists_models`): all of them.
    AgentModels {
        #[serde(flatten)]
        list: AgentModels,
    },
    /// The agents' quota use changed: all of it.
    AgentUsage {
        usage: Vec<AgentUsage>,
    },
    /// The topics changed: all of them, oldest first.
    Topics {
        topics: Vec<Topic>,
    },
    /// The topics' statuses: all of them, and the topics whose status is
    /// being written.
    TopicStatuses {
        statuses: Vec<TopicStatus>,
        writing: Vec<TopicId>,
    },
    /// Threads' gists: these were written (or, after `WatchGists`, all).
    Gists {
        gists: Vec<ThreadGist>,
    },
    /// A navigator's state, whole (to connections that `WatchNavigator`).
    Navigator {
        state: navigator::NavigatorState,
    },
    ThreadUpdated {
        thread: Thread,
    },
    /// These threads left this window's side (`SetWork`): drop them. A
    /// `ThreadUpdated` follows for the windows of the side they joined.
    ThreadsRemoved {
        threads: Vec<ThreadId>,
    },
    /// Full transcript of the thread *as shown*: for forks, only what comes
    /// after the fork point.
    Transcript {
        thread: ThreadId,
        messages: Vec<Message>,
    },
    /// Messages appended to an open transcript (e.g. completed blocks).
    MessagesAppended {
        thread: ThreadId,
        messages: Vec<Message>,
    },
    /// The end of an open transcript changed (parallel tool calls settling,
    /// a turn ending, a record rewritten): keep its first `from` messages and
    /// replace the rest with `messages`. A client holding fewer than `from`
    /// messages is out of step and should send `OpenThread` again.
    TranscriptTail {
        thread: ThreadId,
        from: u32,
        messages: Vec<Message>,
    },
    /// The answer to `ReadTrace`: subagent `task`'s messages from `from` on
    /// (keep the first `from` messages held, replace the rest). `from` is 0
    /// when the trace is shorter than asked for: it was read again whole.
    Trace {
        thread: ThreadId,
        task: String,
        from: u32,
        messages: Vec<Message>,
    },
    /// Right after the `Transcript` a connection opens a thread with (its
    /// answer to `OpenThread`, or a resync's fresh copy), when blocks were
    /// streaming as it was read: those blocks with their text so far, which
    /// the `Delta`s after it continue. It replaces the thread's live blocks,
    /// so a reply that streams across a reconnect is whole. Also sent, to
    /// every client, when a block is withdrawn (a Copilot subagent's): then
    /// `blocks` are those left.
    Streaming {
        thread: ThreadId,
        blocks: Vec<StreamingBlock>,
    },
    /// Streaming text for a block that has no record yet.
    Delta {
        thread: ThreadId,
        /// See [`live_id`].
        live_id: String,
        kind: DeltaKind,
        text: String,
    },
    /// Only to connections that asked for HTML (the phone), after a
    /// `Delta` or `Streaming` that finished a paragraph of a streaming text
    /// block: the block's text up to the end of its last finished paragraph
    /// (outside a code fence), rendered. `len` is that prefix's length in
    /// UTF-16 code units, so the client shows `html` for it and plain text
    /// for the rest.
    LiveHtml {
        thread: ThreadId,
        live_id: String,
        len: usize,
        html: String,
    },
    /// A live block finished. Connections that have the thread open get its
    /// record in a transcript event (`MessagesAppended`, `TranscriptTail`,
    /// or `Transcript`), matched by `api_id`/`block_index`; others don't.
    MessageComplete {
        thread: ThreadId,
        live_id: String,
    },
    /// A tool call started or finished (also visible in the transcript).
    ToolEvent {
        thread: ThreadId,
        name: String,
        summary: String,
        done: bool,
    },
    PermissionRequest {
        thread: ThreadId,
        request: PermissionRequest,
    },
    TurnComplete {
        thread: ThreadId,
        is_error: bool,
    },
    Importable {
        projects: Vec<ImportableProject>,
    },
    Settings {
        settings: Vec<(String, String)>,
    },
    /// Answer to [`ClientMsg::Transcribe`]: the words, ready to insert.
    Transcription {
        req: Option<u64>,
        text: String,
    },
    /// Answer to [`ClientMsg::Upload`]: where the daemon stored the file
    /// (an absolute path on the daemon's machine).
    Uploaded {
        req: Option<u64>,
        name: String,
        path: String,
    },
    /// Answer to [`ClientMsg::GetImage`]: the image's bytes in standard
    /// base64, of type `media_type`.
    Image {
        req: Option<u64>,
        thread: ThreadId,
        message: RecordUuid,
        index: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_px: Option<u32>,
        media_type: String,
        data: String,
    },
    /// Answer to [`ClientMsg::GetLinkedImage`]: the image's bytes in
    /// standard base64, of type `media_type`.
    LinkedImage {
        req: Option<u64>,
        media_type: String,
        data: String,
    },
    /// Answer to a request that carried `req`. `thread` is set for requests
    /// that create one (NewSession, Fork, Import).
    Ack {
        req: Option<u64>,
        thread: Option<ThreadId>,
    },
    Error {
        req: Option<u64>,
        code: ErrorCode,
        message: String,
        /// For `Overlap`: the existing child whose highlight should flash.
        thread: Option<ThreadId>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    NotFound,
    /// The selection overlaps an existing highlight (D11).
    Overlap,
    /// The passage cannot be branched from (pre-compact, tool output, ...).
    Unanchorable,
    /// Offsets don't match the quote.
    QuoteMismatch,
    Busy,
    Backend,
    Internal,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_efforts_come_from_its_model() {
        let reported = ["none", "low", "xhigh", "persistent"].map(String::from);
        assert_eq!(
            backends::thread_efforts(backends::OPENCODE, &reported),
            [
                ("none", "None"),
                ("low", "Low"),
                ("xhigh", "Extra high"),
                ("persistent", "Persistent"),
            ]
            .map(|(v, l)| (v.to_string(), l.to_string()))
        );
        assert!(backends::thread_efforts(backends::OPENCODE, &[]).is_empty());
        // The others keep their own, whatever was reported.
        assert_eq!(
            backends::thread_efforts(backends::CLAUDE, &reported).len(),
            backends::efforts(backends::CLAUDE).len()
        );
    }

    #[test]
    fn copilot_mode_pairs() {
        use backends::{copilot_mode, split_copilot_mode};
        for (m, _) in backends::COPILOT_AGENT_MODES {
            for (p, _) in backends::permission_modes(backends::COPILOT) {
                assert_eq!(split_copilot_mode(&copilot_mode(m, p)), (*m, *p));
            }
        }
        // The interactive agent's values are the permissions alone, as
        // before the split.
        assert_eq!(copilot_mode("agent", "allow-all"), "allow-all");
        assert_eq!(copilot_mode("plan", ""), "plan+inherit");
        assert_eq!(split_copilot_mode("autopilot"), ("autopilot", "allow-all"));
        assert_eq!(split_copilot_mode("plan"), ("plan", "manual"));
        assert_eq!(
            split_copilot_mode("accept-edits"),
            ("agent", "accept-edits")
        );

        let norm = |perms: &str, mode: Option<&str>| {
            let mut s: Vec<(String, String)> = settings::defaults()
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            for (k, v) in s.iter_mut() {
                if k == settings::COPILOT_PERMISSION_MODE {
                    *v = perms.into();
                }
                if k == settings::COPILOT_AGENT_MODE
                    && let Some(m) = mode
                {
                    *v = m.into();
                }
            }
            settings::normalize(&mut s);
            let get = |k: &str| s.iter().find(|(x, _)| x == k).unwrap().1.clone();
            (
                get(settings::COPILOT_AGENT_MODE),
                get(settings::COPILOT_PERMISSION_MODE),
            )
        };
        let pair = |m: &str, p: &str| (m.to_string(), p.to_string());
        assert_eq!(norm("inherit", None), pair("agent", "inherit"));
        assert_eq!(norm("autopilot", None), pair("autopilot", "allow-all"));
        assert_eq!(norm("plan", None), pair("plan", "manual"));
        assert_eq!(norm("accept-edits", None), pair("agent", "assisted"));
        // An agent mode chosen since wins over the old value's.
        assert_eq!(norm("autopilot", Some("agent")), pair("agent", "allow-all"));
        assert_eq!(norm("assisted", Some("plan")), pair("plan", "assisted"));
    }

    #[test]
    fn permission_modes_are_checked_and_labelled() {
        use backends::{CLAUDE, CODEX, COPILOT, is_permission_mode, permission_label};
        assert!(is_permission_mode(CLAUDE, "plan"));
        assert!(is_permission_mode(CLAUDE, "inherit"));
        assert!(!is_permission_mode(CLAUDE, "bypassPermissions"));
        assert!(!is_permission_mode(CODEX, "plan"));
        assert!(is_permission_mode(CODEX, "auto-review"));
        assert!(is_permission_mode(COPILOT, "autopilot+assisted"));
        assert!(is_permission_mode(COPILOT, "manual"));
        assert!(!is_permission_mode(COPILOT, "autopilot+full-access"));
        assert!(!is_permission_mode(COPILOT, ""));

        assert_eq!(
            permission_label(CLAUDE, Some("plan")).as_deref(),
            Some("Plan")
        );
        assert_eq!(permission_label(CLAUDE, Some("inherit")), None);
        assert_eq!(permission_label(CLAUDE, None), None);
        assert_eq!(
            permission_label(CODEX, Some("auto")).as_deref(),
            Some("Workspace")
        );
        assert_eq!(
            permission_label(COPILOT, Some("autopilot+assisted")).as_deref(),
            Some("Autopilot \u{00b7} Assisted")
        );
        assert_eq!(
            permission_label(COPILOT, Some("plan+inherit")).as_deref(),
            Some("Plan")
        );
        assert_eq!(
            permission_label(COPILOT, Some("allow-all")).as_deref(),
            Some("Allow all")
        );
        assert_eq!(permission_label(COPILOT, Some("inherit")), None);

        let m: ClientMsg =
            serde_json::from_str(r#"{"type":"set_permission_mode","thread":"t","mode":"plan"}"#)
                .unwrap();
        assert_eq!(
            m,
            ClientMsg::SetPermissionMode {
                thread: "t".into(),
                mode: Some("plan".into())
            }
        );
    }

    #[test]
    fn client_msg_wire_shape() {
        let env = ClientEnvelope {
            req: Some(7),
            msg: ClientMsg::SendMessage {
                attachments: Vec::new(),
                refine: false,
                thread: "t1".into(),
                text: "hi".into(),
            },
        };
        let s = serde_json::to_string(&env).unwrap();
        assert_eq!(
            s,
            r#"{"req":7,"type":"send_message","thread":"t1","text":"hi"}"#
        );
        let back: ClientEnvelope = serde_json::from_str(&s).unwrap();
        assert_eq!(back, env);
        // req is optional
        let e: ClientEnvelope = serde_json::from_str(r#"{"type":"list_trees"}"#).unwrap();
        assert_eq!(e.req, None);
        assert_eq!(e.msg, ClientMsg::ListTrees);
    }

    #[test]
    fn server_msg_wire_shape() {
        let m = ServerMsg {
            seq: 3,
            event: ServerEvent::Delta {
                thread: "t".into(),
                live_id: live_id("msg_1", 0),
                kind: DeltaKind::Text,
                text: "he".into(),
            },
        };
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(
            s,
            r#"{"seq":3,"type":"delta","thread":"t","live_id":"msg_1#0","kind":"text","text":"he"}"#
        );
        assert_eq!(serde_json::from_str::<ServerMsg>(&s).unwrap(), m);
    }

    #[test]
    fn message_kind_flattens() {
        let m = Message {
            questions: Vec::new(),
            images: Vec::new(),
            uuid: "u".into(),
            role: Role::Assistant,
            kind: MessageKind::ToolUse {
                tool_use_id: "x".into(),
                name: "Bash".into(),
                detail: None,
                files: Vec::new(),
                line: None,
            },
            markdown: "Bash: ls".into(),
            turn: 0,
            api_id: None,
            block_index: None,
            unanchorable: Some(Unanchorable::NotText),
            timestamp: None,
            is_fork_prompt: false,
            note: None,
            html: None,
        };
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["kind"], "tool_use");
        assert_eq!(v["name"], "Bash");
        assert!(v.get("is_fork_prompt").is_none());
        assert!(v.get("detail").is_none());
        assert_eq!(serde_json::from_value::<Message>(v).unwrap(), m);
    }

    #[test]
    fn fork_prompt_roundtrip() {
        let p = fork_prompt("line one\n\nline two", "why?");
        assert_eq!(p, "> line one\n>\n> line two\n\nwhy?");
        assert_eq!(strip_fork_prompt(&p, "line one\n\nline two"), Some("why?"));
        assert_eq!(strip_fork_prompt("why?", "x"), None);
    }

    #[test]
    fn anchor_overlap() {
        let a = Anchor {
            parent_id: "p".into(),
            message_uuid: "m".into(),
            fork_at_uuid: None,
            start: 10,
            end: 20,
            quote: String::new(),
            prefix: String::new(),
            suffix: String::new(),
            checkpoint: false,
            handover: false,
        };
        assert!(a.overlaps("m", 15, 25));
        assert!(a.overlaps("m", 0, 11));
        assert!(!a.overlaps("m", 20, 30)); // half-open
        assert!(!a.overlaps("m", 0, 10));
        assert!(!a.overlaps("other", 15, 25));
        let cp = Anchor {
            start: 0,
            end: 0,
            checkpoint: true,
            handover: false,
            ..a.clone()
        };
        assert!(!cp.overlaps("m", 0, 100), "checkpoints have no passage");
        let v = serde_json::to_value(&a).unwrap();
        assert!(v.get("checkpoint").is_none(), "omitted when false");
        assert!(serde_json::from_value::<Anchor>(v).is_ok());
    }

    #[test]
    fn empty_fields_are_left_out() {
        let t = Thread {
            id: "t".into(),
            backend: "claude".into(),
            session_id: "s".into(),
            cwd: "/w".into(),
            tree_id: "t".into(),
            parent_id: None,
            title: None,
            title_source: Default::default(),
            color: None,
            state: ThreadState::Idle,
            unread: false,
            model: None,
            effort: None,
            permission_mode: None,
            imported: false,
            created_at: 1,
            updated_at: 2,
            anchor: None,
            question: None,
            last_answer_line: None,
            pending: None,
            error: None,
            ultracode: false,
            archived: false,
            todo: false,
            visited_at: 0,
            topic: None,
            topic_set: false,
            queued: Vec::new(),
            marked: false,
            main_branch: None,
            conclusion: None,
            concluding: None,
            conclusion_sent: None,
            waiting: None,
            steerable: false,
            tasks: Vec::new(),
            workspace: None,
            plan: Vec::new(),
            context: None,
            efforts: Vec::new(),
            work: false,
        };
        let s = serde_json::to_string(&t).unwrap();
        assert_eq!(
            s,
            r#"{"id":"t","backend":"claude","session_id":"s","cwd":"/w","tree_id":"t","state":"idle","created_at":1,"updated_at":2}"#
        );
        assert_eq!(serde_json::from_str::<Thread>(&s).unwrap(), t);
        // Older daemons send nulls and falses: still accepted.
        let old = r#"{"id":"t","backend":"claude","session_id":"s","cwd":"/w","tree_id":"t","parent_id":null,"title":null,"color":null,"state":"idle","unread":false,"model":null,"effort":null,"permission_mode":null,"imported":false,"created_at":1,"updated_at":2,"anchor":null,"question":null,"last_answer_line":null,"pending":null,"error":null}"#;
        assert_eq!(serde_json::from_str::<Thread>(old).unwrap(), t);

        let m = Message {
            questions: Vec::new(),
            images: Vec::new(),
            uuid: "u".into(),
            role: Role::User,
            kind: MessageKind::Text,
            markdown: "hi".into(),
            turn: 0,
            api_id: None,
            block_index: None,
            unanchorable: None,
            timestamp: None,
            is_fork_prompt: false,
            note: None,
            html: None,
        };
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(
            s,
            r#"{"uuid":"u","role":"user","kind":"text","markdown":"hi","turn":0}"#
        );
        assert_eq!(serde_json::from_str::<Message>(&s).unwrap(), m);
    }

    #[test]
    fn transcript_tail_wire_shape() {
        let m = ServerMsg {
            seq: 9,
            event: ServerEvent::TranscriptTail {
                thread: "t".into(),
                from: 3,
                messages: vec![],
            },
        };
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(
            s,
            r#"{"seq":9,"type":"transcript_tail","thread":"t","from":3,"messages":[]}"#
        );
        assert_eq!(serde_json::from_str::<ServerMsg>(&s).unwrap(), m);
    }

    #[test]
    fn checkpoint_wire_shape() {
        let m: ClientMsg =
            serde_json::from_str(r#"{"type":"checkpoint","parent":"p","text":"next?"}"#).unwrap();
        assert_eq!(
            m,
            ClientMsg::Checkpoint {
                attachments: Vec::new(),
                parent: "p".into(),
                at: None,
                text: "next?".into(),
                backend: None,
                model: None,
                effort: None,
                permission_mode: None,
                ultracode: false,
            }
        );
    }

    #[test]
    fn plan_wire_shape_and_current_step() {
        let plan: Vec<PlanStep> = serde_json::from_str(
            r#"[{"text":"Read","status":"completed"},
                {"text":"Fix","status":"in_progress","active":"Fixing"},
                {"text":"Test","status":"pending"}]"#,
        )
        .unwrap();
        assert_eq!(plan_progress(&plan), (1, 3));
        assert_eq!(plan_current(&plan).map(PlanStep::label), Some("Fixing"));
        let mut rest = plan.clone();
        rest[1].status = PlanStatus::Completed;
        assert_eq!(plan_current(&rest).map(PlanStep::label), Some("Test"));
        rest[2].status = PlanStatus::Completed;
        assert_eq!(plan_current(&rest), None);
    }
}
