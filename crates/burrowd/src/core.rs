//! The daemon core: owns threads, live agent processes (`claude`, or
//! `copilot` for Copilot threads), the event bus.
//!
//! Locking: `Inner::st` and `Inner::store` are std mutexes and are never held
//! across an `.await`. Transcript refreshes are serialized by an async mutex
//! so incremental diffs reach clients in order.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;
use burrow_adapter::antigravity::{AntigravityAdapter, AntigravityConfig};
use burrow_adapter::claude::tasks::{Change as TaskChange, TaskBook};
use burrow_adapter::claude::{ClaudeAdapter, ClaudeConfig, SUMMARY_FORMAT};
use burrow_adapter::codex::{CodexAdapter, CodexConfig};
use burrow_adapter::copilot::{CopilotAdapter, CopilotConfig};
use burrow_adapter::opencode::{OpencodeAdapter, OpencodeConfig};
use burrow_adapter::{
    AgentAdapter, AgentEvent, ForkError, ForkPoint, Launch, PermissionAnswer, Prompt, PromptImage,
    RunOpts, SessionControl, SessionSummary,
};
use burrow_protocol::{
    self as proto, Anchor, ClientEnvelope, ClientMsg, DeltaKind, ErrorCode, ImportableProject,
    ImportableSession, Message, MessageKind, PermissionRequest, QueuedMessage, Role, ServerEvent,
    ServerMsg, StreamingBlock, Thread, ThreadId, ThreadState, TitleSource, Topic, TopicId,
    TopicStatus, backends, palette, settings,
};
use tokio::sync::{broadcast, mpsc};

use crate::dictation::{self, Dictation};
use crate::filing;
use crate::gist;
use crate::handover;
use crate::images::{self, ImageCache};
use crate::status;
use crate::store::Store;
use crate::uploads::{self, UploadError};
use crate::usage;
use crate::waiting;

/// Characters of context kept on each side of an anchor (text-quote selector).
const CONTEXT_CHARS: usize = 32;

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub data_dir: PathBuf,
    pub claude: ClaudeConfig,
    /// The GitHub Copilot backend; `None` turns it off. `burrowd serve`
    /// turns it on; nothing else does, so tests never touch ~/.copilot.
    pub copilot: Option<CopilotConfig>,
    /// The Codex backend; `None` turns it off. Like Copilot's, only
    /// `burrowd serve` turns it on, so tests never touch ~/.codex.
    pub codex: Option<CodexConfig>,
    /// The Google Antigravity backend; `None` turns it off. Like Copilot's,
    /// only `burrowd serve` turns it on, so tests never touch ~/.gemini.
    pub antigravity: Option<AntigravityConfig>,
    /// The OpenCode backend; `None` turns it off. Like Copilot's, only
    /// `burrowd serve` turns it on, so tests never touch OpenCode's
    /// database.
    pub opencode: Option<OpencodeConfig>,
    /// Executable for the tree MCP server (`<exe> mcp --thread <id> ...`).
    /// `None` disables `--mcp-config`.
    pub mcp_command: Option<PathBuf>,
    /// Watch the Claude projects dir for sessions continued outside Burrow.
    pub watch_sessions: bool,
    /// Mirror Claude Code's sessions: import every session as a tree and keep
    /// titles and recency in sync (also needs the `mirror_sessions` setting).
    pub mirror_sessions: bool,
    /// How often the idle reaper runs.
    pub reap_interval: Duration,
    /// Who may see what, and whether there are work windows
    /// (docs/PROFILES.md). `burrowd serve` reads it from config.toml.
    pub access: crate::access::Access,
    /// Speech-to-text API for `Transcribe`; `None` turns dictation off.
    /// `burrowd serve` fills it from config.toml and the environment
    /// (`dictation::from_env`); nothing else reads the environment, so tests
    /// never pick up a developer's API keys.
    pub dictation: Option<dictation::Provider>,
    /// Reads the agents' quota use from their accounts (see [`usage`]);
    /// only `burrowd serve` turns it on, so tests never use a sign-in.
    pub usage: bool,
    /// How long a thread is left alone after it changed before it is
    /// judged whether it waits on the user (docs/WAITING.md).
    pub waiting_settle: Duration,
    /// Asks Claude Code and Codex for their models now and then (see
    /// [`Daemon::spawn_model_probes`]); only `burrowd serve` turns it on,
    /// so tests never start the real CLIs.
    pub probe_models: bool,
}

impl DaemonConfig {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            claude: ClaudeConfig::default(),
            copilot: None,
            codex: None,
            antigravity: None,
            opencode: None,
            mcp_command: None,
            watch_sessions: true,
            mirror_sessions: true,
            reap_interval: Duration::from_secs(15),
            access: crate::access::Access::default(),
            dictation: None,
            usage: false,
            waiting_settle: Duration::from_millis(waiting::SETTLE_MS as u64),
            probe_models: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    pub thread: Option<ThreadId>,
}

impl ApiError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            thread: None,
        }
    }
    fn not_found(what: &str) -> Self {
        Self::new(ErrorCode::NotFound, format!("{what} not found"))
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self::new(ErrorCode::Internal, format!("{e:#}"))
    }
}

type ApiResult<T> = Result<T, ApiError>;

/// Options of a new session. A missing model or effort falls back to the
/// settings; an empty one is Claude Code's own default.
#[derive(Debug, Clone, Default)]
pub struct NewOptions {
    /// Missing: the `default_backend` setting.
    pub backend: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    pub ultracode: bool,
    pub topic: Option<TopicId>,
    /// The side of the window it was started in (`Some(true)`: work), when
    /// work windows are on (docs/PROFILES.md).
    pub window: Option<bool>,
}

/// Agent and session options chosen when switching agents (continuing on
/// another agent, or branching onto one). Same semantics as [`NewOptions`].
#[derive(Debug, Clone, Default)]
pub struct SwitchOptions {
    pub backend: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    pub ultracode: bool,
}

struct Live {
    generation: u64,
    control: Arc<dyn SessionControl>,
    turn_running: bool,
    last_activity: Instant,
    /// The model, effort and ultracode this process was launched with, then
    /// each live change asked of it.
    options: LiveOptions,
    /// Live option changes `claude` hasn't answered yet, by request id.
    /// Messages wait for them: one may still be refused.
    unanswered: HashMap<String, OptionChange>,
    /// A change can't be made live (or was refused): stop the process once
    /// every answer is in, and resume with the thread's options as flags.
    restart: bool,
    /// An edit waiting for `claude` to rewind the conversation: the request
    /// id and the prompt to send once it has (see [`Daemon::edit_message`]).
    rewinding: Option<(String, String)>,
}

/// What a live process runs with, compared with its thread's settings.
#[derive(Debug, Clone, PartialEq)]
struct LiveOptions {
    model: Option<String>,
    effort: Option<String>,
    ultracode: bool,
    permission_mode: Option<String>,
}

impl LiveOptions {
    fn of(t: &Thread) -> Self {
        Self {
            model: t.model.clone(),
            effort: t.effort.clone(),
            ultracode: t.ultracode,
            permission_mode: t.permission_mode.clone(),
        }
    }
}

/// One live option change waiting for `claude`'s answer.
#[derive(Debug, Clone, Copy)]
enum OptionChange {
    Model,
    Effort,
    /// Turning ultracode on (`true`) or off.
    Ultracode(bool),
    PermissionMode,
}

impl Live {
    /// Asks the process for the options it lacks, returning the requests'
    /// ids. Sets `restart` for what can't be done live.
    fn request_options(&mut self, want: &LiveOptions) -> Vec<String> {
        // Back to no `--model`: claude's `set_model(null)` would pick the
        // account's default, not the `model` in its settings.
        if want.model.is_none() && self.options.model.is_some() {
            self.restart = true;
        }
        // Back to the agent's own default mode: none of them has a live
        // way, so it starts again without a mode.
        if want.permission_mode.is_none() && self.options.permission_mode.is_some() {
            self.restart = true;
        }
        if self.restart {
            return Vec::new();
        }
        let mut sent = Vec::new();
        let c = &self.control;
        if let Some(m) = want
            .model
            .as_deref()
            .filter(|_| want.model != self.options.model)
        {
            sent.push((c.set_model(m).map(|id| vec![id]), OptionChange::Model));
        }
        if want.effort != self.options.effort {
            let r = c.apply_settings(serde_json::json!({ "effortLevel": want.effort }));
            sent.push((r.map(|id| vec![id]), OptionChange::Effort));
        }
        if want.ultracode != self.options.ultracode {
            let r = c.apply_settings(serde_json::json!({ "ultracode": want.ultracode }));
            sent.push((
                r.map(|id| vec![id]),
                OptionChange::Ultracode(want.ultracode),
            ));
        }
        if let Some(m) = want
            .permission_mode
            .as_deref()
            .filter(|_| want.permission_mode != self.options.permission_mode)
        {
            sent.push((c.set_permission_mode(m), OptionChange::PermissionMode));
        }
        self.options = want.clone();
        let mut ids = Vec::new();
        for (r, change) in sent {
            match r {
                Ok(sent_ids) => {
                    for id in sent_ids {
                        self.unanswered.insert(id.clone(), change);
                        ids.push(id);
                    }
                }
                // The process is gone or going, or can't make the change
                // live: relaunch with flags.
                Err(_) => self.restart = true,
            }
        }
        ids
    }
}

#[derive(Default)]
struct State {
    threads: HashMap<ThreadId, Thread>,
    live: HashMap<ThreadId, Live>,
    /// Threads whose running process has sent their plan, with that
    /// process's generation: while it runs, its plan wins over the one
    /// read from the transcript (which may lag behind it).
    plan_live: HashMap<ThreadId, u64>,
    next_generation: u64,
    /// Numbers [`Thread::queued`] entries (the messages waiting for the
    /// current turn to end, which live on their thread).
    next_queued: u64,
    /// Forks waiting for their parent's turn to end, by child.
    deferred: HashMap<ThreadId, Deferred>,
    /// Transcripts some connection has open. A thread nobody views has no
    /// entry, so its copy of the transcript isn't kept.
    views: HashMap<ThreadId, View>,
    /// Threads being opened (how many opens are under way), which have no
    /// view yet: see [`Opening`].
    opening: HashMap<ThreadId, usize>,
    /// The blocks each thread is streaming, with their text so far, until
    /// their record is read or the turn ends: a connection that opens the
    /// thread mid-block gets them (`Streaming`). Their deltas are emitted
    /// under the lock of this state, so a bus position read under it splits
    /// them into those in this text and those after it.
    streaming: HashMap<ThreadId, Vec<StreamingBlock>>,
    interrupting: HashSet<ThreadId>,
    /// Permission requests waiting behind each thread's
    /// [`Thread::pending`], oldest first: an agent can ask several at once
    /// (parallel subagents), and each is shown in turn as the one before
    /// it is answered, so none is lost and the thread can't stay stuck on
    /// a request no card shows.
    asks: HashMap<ThreadId, VecDeque<PermissionRequest>>,
    refresh_pending: HashSet<ThreadId>,
    /// Threads named, or being named, by their agent since the daemon
    /// started (see [`Daemon::name_after_turn`]): each is tried once.
    titled: HashSet<ThreadId>,
    /// Trees their agent was asked to file since the daemon started (see
    /// [`Daemon::file_after_turn`]): each once, unless the asking failed.
    sorted: HashSet<ThreadId>,
    /// Threads whose running turn writes their conclusion (Conclude, or a
    /// message sent with `refine`; docs/CONCLUSIONS.md).
    conclusion_turns: HashSet<ThreadId>,
    /// A mirror sync is scheduled.
    sync_pending: bool,
    /// Claude Code's title for each mirrored session at the last sync, so a
    /// rename there is followed but a rename in Burrow isn't undone.
    synced_titles: HashMap<(String, String), String>,
    /// The settings as stored (defaults overlaid), so reading one (every
    /// watcher event asks whether to mirror) costs no SQL query.
    settings: Vec<(String, String)>,
    /// Oldest first, as stored.
    topics: Vec<Topic>,
    /// Each topic's status, and the digest of what it was written from.
    statuses: HashMap<TopicId, (TopicStatus, String)>,
    /// The topics whose status is being written.
    status_writing: HashSet<TopicId>,
    /// [`status::Plan::key`] when each topic's status was last looked at.
    status_seen: HashMap<TopicId, u64>,
    /// Topics whose status no agent could write; tried again when a client
    /// next starts watching, or something changes.
    status_failed: HashSet<TopicId>,
    /// Each thread's gist, and the digest of what it was written from.
    gists: HashMap<ThreadId, (proto::ThreadGist, String)>,
    /// Each thread's `updated_at` when its gist was last looked at.
    gist_seen: HashMap<ThreadId, i64>,
    /// The digest of what each thread's latest waiting verdict was given
    /// on (the verdict itself is [`Thread::waiting`]).
    waiting: HashMap<ThreadId, String>,
    /// Each thread's `updated_at` when it was last judged.
    waiting_seen: HashMap<ThreadId, i64>,
    /// Each thread's background tasks, as its processes report them
    /// (listed on the thread: [`Thread::tasks`]).
    tasks: HashMap<ThreadId, TaskBook>,
    /// When each thread's task list last went out, and whether a progress
    /// update waits to (see [`Daemon::tasks_changed`]).
    task_sent: HashMap<ThreadId, (Instant, bool)>,
    /// Threads whose workspace is being worked out
    /// ([`Daemon::locate_workspace`]), with the session to look at next.
    locating: HashMap<ThreadId, Option<burrow_adapter::ParsedSession>>,
}

/// A fork waiting for its parent's turn to end.
struct Deferred {
    /// Its first message.
    prompt: String,
    /// The first message's files ([`ClientMsg::Checkpoint::attachments`]).
    attachments: Vec<String>,
    /// A checkpoint at the end of the latest turn (`at: None`), asked for
    /// while that turn was running or about to: it is anchored in the
    /// latest text once the turn has ended. Until then its anchor's message
    /// is empty, since `claude` may not even have recorded the turn's prompt.
    latest: bool,
}

/// A topic's name as typed, tidied; refused when nothing is left.
fn topic_name(name: &str) -> ApiResult<String> {
    let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Err(ApiError::new(ErrorCode::BadRequest, "a topic needs a name"));
    }
    Ok(name.chars().take(60).collect())
}

/// The topics' statuses and those being written, in the topics' order.
fn statuses_of(st: &State) -> (Vec<TopicStatus>, Vec<TopicId>) {
    let ids = || st.topics.iter().map(|t| &t.id);
    (
        ids()
            .filter_map(|id| Some(st.statuses.get(id)?.0.clone()))
            .collect(),
        ids()
            .filter(|id| st.status_writing.contains(*id))
            .cloned()
            .collect(),
    )
}

/// As SQLite's NOCASE, which keeps the stored names unique.
fn same_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Whether thread `id` has a turn running or about to run: from the moment
/// a message to it is sent (before `claude` has recorded it, or even
/// started) until the turn ends. A fork waiting to start counts too.
fn turn_pending(st: &State, id: &str) -> bool {
    st.threads.get(id).is_some_and(|t| t.state.is_busy())
        || st.live.get(id).is_some_and(|l| l.turn_running)
        || st.deferred.contains_key(id)
}

/// The latest message a checkpoint at the end of the latest turn of a
/// thread showing `view` may be anchored in.
fn latest_text(view: &[Message]) -> Option<&Message> {
    view.iter()
        .rev()
        .find(|m| m.kind == MessageKind::Text && m.is_anchorable())
}

/// The prefix of `view` up through the turn of `message_uuid` (so a branch
/// taken from an earlier turn only hands over the conversation up to that
/// turn, not replies that came later).
fn view_up_to_turn<'a>(view: &'a [Message], message_uuid: &str) -> &'a [Message] {
    let Some(turn) = view
        .iter()
        .find(|m| m.uuid == message_uuid)
        .map(|m| m.turn)
    else {
        return view;
    };
    let end = view
        .iter()
        .rposition(|m| m.turn <= turn)
        .map_or(0, |i| i + 1);
    &view[..end]
}

/// A transcript that connections have open.
struct View {
    /// How many connections have it open (at least one).
    viewers: usize,
    /// The last view they were sent.
    messages: Vec<Message>,
}

/// Thread `id` is being opened while this lives. Until its view exists, a
/// change to its session file must still schedule a refresh: the open's
/// read stops at the size the file had when it began, so it can miss what
/// is written meanwhile. The refresh waits for the open (`refresh_lock`)
/// and sends the opener what that read missed.
struct Opening<'a> {
    daemon: &'a Daemon,
    id: &'a str,
}

impl<'a> Opening<'a> {
    fn new(daemon: &'a Daemon, id: &'a str) -> Self {
        let mut st = daemon.0.st.lock().unwrap();
        *st.opening.entry(id.to_string()).or_default() += 1;
        Opening { daemon, id }
    }
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        let mut st = self.daemon.0.st.lock().unwrap();
        if let Some(n) = st.opening.get_mut(self.id) {
            *n -= 1;
            if *n == 0 {
                st.opening.remove(self.id);
            }
        }
    }
}

/// What a client holding transcript `old` of `thread` needs to get to `new`:
/// nothing, the messages added at the end, the end after the start they
/// share, or the whole transcript when they share nothing.
fn transcript_change(thread: &str, old: &[Message], new: &[Message]) -> Option<ServerEvent> {
    let k = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if k == old.len() {
        (new.len() > k).then(|| ServerEvent::MessagesAppended {
            thread: thread.to_string(),
            messages: new[k..].to_vec(),
        })
    } else if k > 0 {
        Some(ServerEvent::TranscriptTail {
            thread: thread.to_string(),
            from: k as u32,
            messages: new[k..].to_vec(),
        })
    } else {
        Some(ServerEvent::Transcript {
            thread: thread.to_string(),
            messages: new.to_vec(),
        })
    }
}

/// Whether `m` is the record of the block `live_id` streamed (see
/// [`proto::live_id`]).
fn is_record_of(m: &Message, live_id: &str) -> bool {
    let (Some(api_id), Some(index)) = (&m.api_id, m.block_index) else {
        return false;
    };
    live_id
        .strip_prefix(api_id.as_str())
        .and_then(|rest| rest.strip_prefix('#'))
        .is_some_and(|i| i.parse() == Ok(index))
}

/// The thread a transcript event (`Transcript`, `MessagesAppended`,
/// `TranscriptTail`) is about; `None` for any other event.
fn transcript_thread(ev: &ServerEvent) -> Option<&str> {
    match ev {
        ServerEvent::Transcript { thread, .. }
        | ServerEvent::MessagesAppended { thread, .. }
        | ServerEvent::TranscriptTail { thread, .. } => Some(thread),
        _ => None,
    }
}

/// Whether a watcher event of `kind` about `path` may change a thread or the
/// mirror: a change to a session file
/// (`<projects>/<project dir>/<session>.jsonl`; deeper files are subagent
/// transcripts, which no thread shows and the mirror doesn't read), or a
/// project dir appearing. The watch on a new dir comes a moment after it
/// appears, so a session written into it at once raises no event of its
/// own; the mirror sync this schedules finds it. A symlink to a project
/// dir is created as a file (inotify sets no IN_ISDIR for it), but the
/// mirror reads the sessions behind it too.
///
/// Opens and reads are never changes: Burrow's own reads would schedule
/// the next refresh or sync, forever.
fn is_watched(projects: &Path, kind: &notify::EventKind, path: &Path) -> bool {
    use notify::event::{AccessKind, AccessMode, CreateKind, EventKind, ModifyKind, RenameMode};
    let ends_write = matches!(
        kind,
        EventKind::Access(AccessKind::Close(AccessMode::Write))
    );
    if matches!(kind, EventKind::Access(_)) && !ends_write {
        return false;
    }
    match path
        .strip_prefix(projects)
        .map(|rel| rel.components().count())
    {
        Ok(1) => match kind {
            EventKind::Create(CreateKind::Folder | CreateKind::Any)
            | EventKind::Modify(ModifyKind::Name(
                RenameMode::To | RenameMode::Both | RenameMode::Any,
            )) => true,
            EventKind::Create(CreateKind::File) => path.is_dir(),
            _ => false,
        },
        Ok(2) => path.extension().is_some_and(|e| e == "jsonl"),
        _ => false,
    }
}

/// What the watcher passes on from one notify event: each path that may
/// change a thread or the mirror ([`is_watched`]), or `None` when events
/// were lost (the kernel's queue overflowed), so that anything may have
/// changed.
fn watched_changes(projects: &Path, ev: notify::Event) -> Vec<Option<PathBuf>> {
    if ev.need_rescan() {
        return vec![None];
    }
    let kind = ev.kind;
    ev.paths
        .into_iter()
        .filter(|p| is_watched(projects, &kind, p))
        .map(Some)
        .collect()
}

/// The threads one connection has open: it gets their transcript events
/// (see [`Subscriptions::wants`]). Dropping it closes them all.
pub struct Subscriptions {
    daemon: Daemon,
    /// Each open thread → the bus position of the transcript the connection
    /// was sent. Transcript events from before it are already in that copy.
    open: HashMap<ThreadId, u64>,
    /// It shows the topics' statuses ([`ClientMsg::WatchStatuses`]).
    statuses: bool,
    /// It shows threads' gists ([`ClientMsg::WatchGists`]).
    gists: bool,
    /// It shows its side's navigator ([`ClientMsg::WatchNavigator`]).
    navigator: bool,
    /// The side of its window when work windows are on (docs/PROFILES.md):
    /// it is sent that side's sessions and topics only, and what it starts
    /// is of that side. `None`: everything, as without profiles.
    window: Option<bool>,
}

impl Subscriptions {
    /// Makes this a work window (`true`) or a hobby one. Ignored unless work
    /// windows are on (`[work]` in config.toml).
    pub fn set_window(&mut self, work: bool) {
        if self.daemon.0.cfg.access.windows() {
            self.window = Some(work);
        }
    }

    pub fn window(&self) -> Option<bool> {
        self.window
    }

    /// The Snapshot this connection is sent.
    pub fn snapshot(&self) -> ServerEvent {
        self.daemon.snapshot_for(self.window)
    }

    /// What of a bus event this connection is sent: all of it without a
    /// window; in one, nothing of the other side's sessions and topics.
    pub fn shown<'a>(&self, ev: &'a ServerEvent) -> Option<Cow<'a, ServerEvent>> {
        // Only to those that show them.
        if matches!(ev, ServerEvent::Gists { .. }) && !self.gists {
            return None;
        }
        // A navigator: to its window only; its threads: to nobody.
        if let ServerEvent::Navigator { state } = ev {
            let mine = self.navigator && Daemon::nav_key(self.window) == state.work;
            return mine.then_some(Cow::Borrowed(ev));
        }
        if self.daemon.about_navigator(ev) {
            return None;
        }
        let Some(w) = self.window else {
            return Some(Cow::Borrowed(ev));
        };
        let thread_side = |id: &str| {
            let st = self.daemon.0.st.lock().unwrap();
            st.threads.get(id).map(|t| t.work)
        };
        match ev {
            ServerEvent::ThreadUpdated { thread } => {
                (thread.work == w).then_some(Cow::Borrowed(ev))
            }
            ServerEvent::PermissionRequest { thread, .. }
            | ServerEvent::TurnComplete { thread, .. }
            | ServerEvent::ToolEvent { thread, .. }
            | ServerEvent::Delta { thread, .. }
            | ServerEvent::MessageComplete { thread, .. } => {
                (thread_side(thread) != Some(!w)).then_some(Cow::Borrowed(ev))
            }
            ServerEvent::Gists { gists } => Some(Cow::Owned(ServerEvent::Gists {
                gists: gists
                    .iter()
                    .filter(|g| thread_side(&g.thread) == Some(w))
                    .cloned()
                    .collect(),
            })),
            ServerEvent::Topics { topics } => Some(Cow::Owned(ServerEvent::Topics {
                topics: topics.iter().filter(|t| t.work == w).cloned().collect(),
            })),
            ServerEvent::TopicStatuses { statuses, writing } => {
                let st = self.daemon.0.st.lock().unwrap();
                let mine = |id: &str| st.topics.iter().any(|t| t.id == id && t.work == w);
                Some(Cow::Owned(ServerEvent::TopicStatuses {
                    statuses: statuses
                        .iter()
                        .filter(|s| mine(&s.topic))
                        .cloned()
                        .collect(),
                    writing: writing.iter().filter(|id| mine(id)).cloned().collect(),
                }))
            }
            _ => Some(Cow::Borrowed(ev)),
        }
    }

    fn watch_statuses(&mut self, on: bool) {
        let d = &self.daemon.0;
        match (self.statuses, on) {
            (false, true) => {
                d.status_watchers.fetch_add(1, Ordering::AcqRel);
            }
            (true, false) => {
                d.status_watchers.fetch_sub(1, Ordering::AcqRel);
            }
            _ => {}
        }
        self.statuses = on;
        if on {
            let mut st = d.st.lock().unwrap();
            for id in std::mem::take(&mut st.status_failed) {
                st.status_seen.remove(&id);
            }
            drop(st);
            d.status_wake.notify_one();
        }
    }

    /// Starts or stops showing the navigator of this connection's side.
    /// Starting answers with its state.
    fn watch_navigator(&mut self, on: bool) -> Option<ServerEvent> {
        let work = Daemon::nav_key(self.window);
        if self.navigator != on {
            self.daemon.nav_watch(work, on);
        }
        self.navigator = on;
        on.then(|| ServerEvent::Navigator {
            state: self.daemon.navigator_state(work),
        })
    }

    /// Starts or stops showing gists. Starting answers with all of them on
    /// this connection's side.
    fn watch_gists(&mut self, on: bool) -> Option<ServerEvent> {
        let d = &self.daemon.0;
        match (self.gists, on) {
            (false, true) => {
                d.gist_watchers.fetch_add(1, Ordering::AcqRel);
            }
            (true, false) => {
                d.gist_watchers.fetch_sub(1, Ordering::AcqRel);
            }
            _ => {}
        }
        self.gists = on;
        if !on {
            return None;
        }
        let st = d.st.lock().unwrap();
        let side = |id: &str| {
            let t = st.threads.get(id);
            t.is_some_and(|t| self.window.is_none_or(|w| w == t.work))
        };
        let gists = st
            .gists
            .values()
            .filter(|(g, _)| side(&g.thread))
            .map(|(g, _)| g.clone())
            .collect();
        Some(ServerEvent::Gists { gists })
    }

    /// Opens `id` (again, if it is open: a fresh copy) and returns its
    /// `Transcript`, and the blocks streaming then (`Streaming`), if any.
    /// Events this connection gets from the bus build on them from
    /// [`Self::since`] on.
    async fn open(&mut self, id: &str) -> ApiResult<Vec<ServerEvent>> {
        let first = !self.open.contains_key(id);
        let (messages, blocks, at) = self.daemon.open_view(id, first).await?;
        self.open.insert(id.to_string(), at);
        let mut out = vec![ServerEvent::Transcript {
            thread: id.to_string(),
            messages,
        }];
        if !blocks.is_empty() {
            out.push(ServerEvent::Streaming {
                thread: id.to_string(),
                blocks,
            });
        }
        Ok(out)
    }

    /// Stops sending this connection `id`'s transcript events. Harmless
    /// when it isn't open.
    fn close(&mut self, id: &str) {
        if self.open.remove(id).is_some() {
            self.daemon.release_view(id);
        }
    }

    /// The bus position the transcript of open thread `id` was read at.
    pub fn since(&self, id: &str) -> Option<u64> {
        self.open.get(id).copied()
    }

    /// Fresh copies of every open transcript, for a connection that missed
    /// events (it lagged behind the bus).
    pub async fn reopen_all(&mut self) -> Vec<ServerEvent> {
        let ids: Vec<ThreadId> = self.open.keys().cloned().collect();
        let mut out = Vec::new();
        for id in ids {
            match self.open(&id).await {
                Ok(evs) => out.extend(evs),
                Err(_) => self.close(&id),
            }
        }
        out
    }

    /// Whether this connection gets a message from the bus: transcript
    /// events only for threads it has open, and only those that build on
    /// the copy it was sent.
    pub fn wants(&self, m: &ServerMsg) -> bool {
        match transcript_thread(&m.event) {
            None => true,
            Some(t) => self.open.get(t).is_some_and(|&since| m.seq >= since),
        }
    }
}

impl Drop for Subscriptions {
    fn drop(&mut self) {
        self.watch_statuses(false);
        self.watch_gists(false);
        self.watch_navigator(false);
        for id in self.open.keys() {
            self.daemon.release_view(id);
        }
    }
}

struct Inner {
    cfg: DaemonConfig,
    adapter: Arc<ClaudeAdapter>,
    copilot: Option<Arc<CopilotAdapter>>,
    codex: Option<Arc<CodexAdapter>>,
    antigravity: Option<Arc<AntigravityAdapter>>,
    opencode: Option<Arc<OpencodeAdapter>>,
    /// Absolute `<data dir>/uploads`, readable by every session (`--add-dir`).
    uploads: PathBuf,
    /// One client for every dictation, so its connection is reused.
    dictation: Option<Arc<Dictation>>,
    store: Mutex<Store>,
    st: Mutex<State>,
    /// Every event, to every connection; shared, so a connection that
    /// skips one (a transcript it doesn't have open) never copies it.
    bus: broadcast::Sender<Arc<ServerMsg>>,
    /// Numbers bus messages: a connection compares them with where it
    /// opened a transcript (see [`Subscriptions`]).
    seq: AtomicU64,
    refresh_lock: tokio::sync::Mutex<()>,
    sync_lock: tokio::sync::Mutex<()>,
    /// Held while an agent files sessions into topics.
    filing_lock: tokio::sync::Mutex<()>,
    /// Connections that show the topics' statuses.
    status_watchers: AtomicUsize,
    /// A status may be out of date (see [`Daemon::spawn_status_writer`]).
    status_wake: tokio::sync::Notify,
    /// Connections that show threads' gists.
    gist_watchers: AtomicUsize,
    /// The navigators, by side (docs/NAVIGATOR.md).
    nav: Mutex<HashMap<bool, navigator::NavSide>>,
    /// Backend problems by backend name (e.g. `claude` not signed in).
    /// Reported when starting or replying on that backend, not on connect.
    problems: Mutex<HashMap<String, Vec<String>>>,
    watchers: Mutex<Vec<notify::RecommendedWatcher>>,
    /// Transcript images recently sent to clients.
    images: Mutex<ImageCache>,
    /// The agents' quota use, by backend (see [`Daemon::spawn_usage`]).
    usage: Mutex<HashMap<String, proto::AgentUsage>>,
    /// Agents to read the quota use of soon: one just ended a turn.
    usage_due: Mutex<HashSet<String>>,
    usage_wake: Arc<tokio::sync::Notify>,
    /// The models each agent listed itself (docs/MODELS.md), by backend;
    /// kept in `<data dir>/agent-models.json` across restarts. OpenCode's
    /// live in its adapter.
    listed_models: Mutex<HashMap<String, Vec<proto::AgentModel>>>,
}

#[derive(Clone)]
pub struct Daemon(Arc<Inner>);

/// Least time between two task progress updates of a thread sent to
/// clients (a workflow's agents report every tool call); starts and ends
/// go out at once.
const TASK_PROGRESS_EVERY: Duration = Duration::from_secs(1);

/// How often Claude Code and Codex are asked for their models
/// (`DaemonConfig::probe_models`).
const MODEL_PROBE_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// Where the agents' own model lists are kept (`Inner::listed_models`).
const LISTED_MODELS_FILE: &str = "agent-models.json";

/// The agents' model lists as last saved; empty when there are none (yet)
/// or the file can't be read.
fn load_listed_models(data_dir: &std::path::Path) -> HashMap<String, Vec<proto::AgentModel>> {
    std::fs::read(data_dir.join(LISTED_MODELS_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_listed_models(
    data_dir: &std::path::Path,
    all: &HashMap<String, Vec<proto::AgentModel>>,
) -> anyhow::Result<()> {
    let path = data_dir.join(LISTED_MODELS_FILE);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(all)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// How often every agent's quota use is read (`DaemonConfig::usage`).
const USAGE_EVERY: Duration = Duration::from_secs(5 * 60);
/// How long after a turn ends its agent's quota use is read again.
const USAGE_AFTER_TURN: Duration = Duration::from_secs(3);

/// Quiet period before a mirror sync runs after Claude Code writes a session.
const MIRROR_DEBOUNCE: Duration = Duration::from_millis(750);

/// How long `claude` may take to answer a live option change before the
/// daemon restarts it instead: longer than the 15 s its model switch may
/// spend confirming the model with the server.
const OPTION_ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// The agent failed because it isn't signed in (or its login expired).
fn is_auth_failure(message: &str) -> bool {
    let m = message.to_lowercase();
    [
        "failed to authenticate",
        "oauth",
        "not logged in",
        "invalid api key",
        "please run /login",
        "authentication_failed",
        "authentication required",
        "not authenticated",
        "copilot login",
        "codex login",
        "401 unauthorized",
    ]
    .iter()
    .any(|k| m.contains(k))
}

/// The error of a mirrored root whose session file is gone.
const SESSION_GONE: &str = "Claude Code no longer has this session: it deletes sessions older \
                            than its cleanupPeriodDays setting (30 days by default).";

/// A root that mirrors a Claude Code session Burrow didn't start.
fn is_mirrored(t: &Thread) -> bool {
    t.imported && t.parent_id.is_none()
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn excerpt(s: &str, max: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    burrow_adapter::tool_summary::truncate_chars(&one, max)
}

/// A thread title from its first message: the text, else the name of its
/// first attachment (a message may be only images).
fn prompt_title(text: &str, attachments: &[String], max: usize) -> String {
    let t = excerpt(text, max);
    if !t.is_empty() {
        return t;
    }
    attachments
        .first()
        .map(|a| excerpt(a.rsplit(['/', '\\']).next().unwrap_or(a), max))
        .unwrap_or_default()
}

/// Refuses an empty message, and attachments that can't be sent.
fn check_message(text: &str, attachments: &[String]) -> ApiResult<()> {
    if text.trim().is_empty() && attachments.is_empty() {
        return Err(ApiError::new(ErrorCode::BadRequest, "empty message"));
    }
    check_attachments(attachments)
}

/// Attachments must be absolute paths of files on this machine, with at
/// most [`images::MAX_IMAGES`] images among them.
fn check_attachments(attachments: &[String]) -> ApiResult<()> {
    for a in attachments {
        let p = Path::new(a);
        if !p.is_absolute() || !p.is_file() {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!("attachment {a} is not a file on the daemon's machine"),
            ));
        }
    }
    let n = attachments
        .iter()
        .filter(|a| proto::image_type_of(a).is_some())
        .count();
    if n > images::MAX_IMAGES {
        return Err(ApiError::new(
            ErrorCode::BadRequest,
            format!("at most {} images per message", images::MAX_IMAGES),
        ));
    }
    Ok(())
}

/// The prompt for `text` with `attachments`: images go to the model as
/// images (shrunk if need be); other files are listed after the text, for
/// the agent to read with its tools. Reading runs off the async executor.
async fn build_prompt(text: &str, attachments: &[String]) -> ApiResult<Prompt> {
    check_attachments(attachments)?;
    let mut prompt = Prompt::text(text);
    if attachments.is_empty() {
        return Ok(prompt);
    }
    let paths = attachments.to_vec();
    let (found, files) = tokio::task::spawn_blocking(move || {
        let mut found = Vec::new();
        let mut files = Vec::new();
        for path in paths {
            if proto::image_type_of(&path).is_none() {
                files.push(path);
                continue;
            }
            match images::prepare(Path::new(&path)) {
                Ok(image) => found.push(PromptImage {
                    media_type: image.media_type,
                    data: image.data,
                    path,
                }),
                Err(e) => return Err(format!("{path}: {e}")),
            }
        }
        Ok((found, files))
    })
    .await
    .map_err(|e| ApiError::new(ErrorCode::Internal, format!("reading attachments: {e}")))?
    .map_err(|e| ApiError::new(ErrorCode::BadRequest, e))?;
    prompt.images = found;
    if !files.is_empty() {
        prompt
            .text
            .push_str("\n\nAttached files (read them with your tools):");
        for f in files {
            prompt.text.push_str("\n- ");
            prompt.text.push_str(&f);
        }
    }
    Ok(prompt)
}

/// `CONTEXT_CHARS` chars before `start` and after `end` (char-boundary safe).
fn context(src: &str, start: usize, end: usize) -> (String, String) {
    let before: String = {
        let v: Vec<char> = src[..start].chars().rev().take(CONTEXT_CHARS).collect();
        v.into_iter().rev().collect()
    };
    let after: String = src[end..].chars().take(CONTEXT_CHARS).collect();
    (before, after)
}

/// The thread as shown: forks only show what comes after their fork point,
/// and their first prompt loses the quote (pinned by the UI instead).
/// What a thread's agent is shown to name it: the passage a branch was
/// started from, then the conversation's text (the first two messages and
/// the last four, each cut short), within a few thousand characters.
pub fn title_digest(t: &Thread, messages: &[Message]) -> String {
    let mut out = String::new();
    if let Some(a) = t.anchor.as_ref().filter(|a| !a.quote.trim().is_empty()) {
        out.push_str("The user selected this passage of an earlier answer to ask about it:\n> ");
        out.push_str(&excerpt(&a.quote, 400));
        out.push_str("\n\n");
    }
    let texts: Vec<&Message> = messages
        .iter()
        .filter(|m| m.kind == MessageKind::Text && m.role != Role::System)
        .filter(|m| !m.markdown.trim().is_empty())
        .collect();
    let n = texts.len();
    let mut last = None;
    for (i, m) in texts.iter().enumerate() {
        if i >= 2 && i + 4 < n {
            continue;
        }
        if last.is_some_and(|l| l + 1 != i) {
            out.push_str("[…]\n\n");
        }
        last = Some(i);
        let who = if m.role == Role::User {
            "User"
        } else {
            "Assistant"
        };
        out.push_str(&format!("{who}: {}\n\n", excerpt(&m.markdown, 600)));
    }
    burrow_adapter::tool_summary::truncate_chars(out.trim_end(), 6000)
}

pub fn thread_view(t: &Thread, parsed: &burrow_adapter::ParsedSession) -> Vec<Message> {
    let mut msgs = match &t.anchor {
        None => parsed.messages_after(None).unwrap_or_default(),
        // A session of its own on another agent: all of it, its first
        // message down to what the user asked.
        Some(a) if a.handover => {
            let mut msgs = parsed.messages_after(None).unwrap_or_default();
            if let Some(first) = msgs
                .iter_mut()
                .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
                && let Some(q) = proto::strip_handover(&first.markdown)
            {
                first.markdown = q.to_string();
            }
            return msgs;
        }
        Some(a) => match &a.fork_at_uuid {
            None => vec![],
            Some(at) => parsed.messages_after(Some(at)).unwrap_or_else(|| {
                // A cross-agent branch starts as a new session whose
                // first message carries a handover: `at` is in its
                // parent's session, not this one.
                let all = parsed.messages_after(None).unwrap_or_default();
                let is_handover = all
                    .iter()
                    .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
                    .is_some_and(|m| proto::strip_handover(&m.markdown).is_some());
                if is_handover {
                    all
                } else {
                    parsed.messages_since(t.created_at - 5_000)
                }
            }),
        },
    };
    if t.anchor.is_some()
        && let Some(first) = msgs
            .iter_mut()
            .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
        && let Some(q) = proto::strip_handover(&first.markdown)
    {
        first.markdown = q.to_string();
    }
    for m in msgs
        .iter_mut()
        .filter(|m| m.role == Role::User && m.kind == MessageKind::Text)
    {
        if let Some((note, rest)) = proto::split_note(&m.markdown) {
            let (note, rest) = (note.to_string(), rest.to_string());
            m.note = Some(note);
            m.markdown = rest;
        }
    }
    if let Some(a) = t.anchor.as_ref().filter(|a| !a.checkpoint)
        && let Some(first) = msgs
            .iter_mut()
            .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
        && let Some(q) = proto::strip_fork_prompt(&first.markdown, &a.quote)
    {
        first.markdown = q.to_string();
        first.is_fork_prompt = true;
    }
    msgs
}

mod conclusions;
mod navigator;
use conclusions::waits_for_branches;

impl Daemon {
    /// Opens the store, normalizes threads left running by a previous process,
    /// and starts background tasks. Must run inside a tokio runtime.
    pub async fn start(cfg: DaemonConfig) -> anyhow::Result<Self> {
        let listed_models = load_listed_models(&cfg.data_dir);
        std::fs::create_dir_all(&cfg.data_dir)?;
        std::fs::create_dir_all(cfg.data_dir.join("mcp"))?;
        // Absolute: sessions run in their own cwd.
        let uploads = cfg.data_dir.join("uploads");
        std::fs::create_dir_all(&uploads)?;
        let uploads = std::fs::canonicalize(&uploads)?;
        let mut store = Store::open(&cfg.data_dir.join("burrow.db")).context("open burrow.db")?;
        let mut threads = store.load_threads()?;
        for t in threads.iter_mut() {
            if t.state.is_busy() {
                // No process survives a daemon restart under our control.
                t.state = ThreadState::Error;
                t.unread = true;
                let never_started = t.anchor.as_ref().is_some_and(|a| a.fork_at_uuid.is_none());
                t.error = Some(if never_started {
                    "This fork never started: burrowd restarted while its parent was running."
                        .into()
                } else {
                    "Interrupted: burrowd restarted while this thread was running.".into()
                });
                store.update_thread(t)?;
            }
        }
        let (bus, _) = broadcast::channel(4096);
        let adapter = Arc::new(ClaudeAdapter::new(cfg.claude.clone()));
        // The session summaries the last run stored, so that the first scan
        // reads only the session files that changed since.
        let stored = store.load_summaries(SUMMARY_FORMAT).unwrap_or_else(|e| {
            tracing::warn!("loading stored session summaries: {e:#}");
            Vec::new()
        });
        // Claude Code's titles as the last run last read them, which its
        // mirror syncs followed: a rename made there while burrowd was down
        // is then followed too, and one made in Burrow still kept.
        let synced_titles = stored
            .iter()
            .map(|c| {
                (
                    (backends::CLAUDE.into(), c.summary.session_id.clone()),
                    c.summary.title.clone(),
                )
            })
            .collect();
        adapter.seed_summaries(stored);

        let copilot = cfg
            .copilot
            .clone()
            .map(|c| Arc::new(CopilotAdapter::new(c)));
        let codex = cfg.codex.clone().map(|c| Arc::new(CodexAdapter::new(c)));
        let antigravity = cfg
            .antigravity
            .clone()
            .map(|c| Arc::new(AntigravityAdapter::new(c)));
        let opencode = cfg
            .opencode
            .clone()
            .map(|c| Arc::new(OpencodeAdapter::new(c)));
        let dictation = cfg.dictation.clone().map(|p| Arc::new(Dictation::new(p)));
        let settings = store.settings()?;
        let topics = store.topics()?;
        let statuses = store
            .statuses()?
            .into_iter()
            .map(|(s, digest)| (s.topic.clone(), (s, digest)))
            .collect();
        let gists = store
            .gists()?
            .into_iter()
            .map(|(g, digest)| (g.thread.clone(), (g, digest)))
            .collect();
        let mut threads: HashMap<ThreadId, Thread> =
            threads.into_iter().map(|t| (t.id.clone(), t)).collect();
        let mut waits = HashMap::new();
        for (id, digest, reason) in store.waiting()? {
            if let Some(t) = threads.get_mut(&id) {
                t.waiting = reason;
                waits.insert(id, digest);
            }
        }
        let d = Daemon(Arc::new(Inner {
            cfg,
            adapter,
            copilot,
            codex,
            antigravity,
            opencode,
            uploads,
            dictation,
            store: Mutex::new(store),
            st: Mutex::new(State {
                threads,
                waiting: waits,
                settings,
                topics,
                statuses,
                gists,
                synced_titles,
                ..Default::default()
            }),
            bus,
            seq: AtomicU64::new(1),
            refresh_lock: tokio::sync::Mutex::new(()),
            sync_lock: tokio::sync::Mutex::new(()),
            filing_lock: tokio::sync::Mutex::new(()),
            status_watchers: AtomicUsize::new(0),
            status_wake: tokio::sync::Notify::new(),
            gist_watchers: AtomicUsize::new(0),
            nav: Mutex::new(HashMap::new()),
            problems: Mutex::new(HashMap::new()),
            watchers: Mutex::new(Vec::new()),
            images: Mutex::new(ImageCache::default()),
            usage: Mutex::new(HashMap::new()),
            usage_due: Mutex::new(HashSet::new()),
            listed_models: Mutex::new(listed_models),
            usage_wake: Arc::new(tokio::sync::Notify::new()),
        }));
        // Fill in derived fields (question, last answer) from the transcripts.
        // Mirrored roots need neither, and parsing hundreds of them would
        // make startup slow: the mirror sync keeps their metadata.
        let ids: Vec<ThreadId> =
            d.0.st
                .lock()
                .unwrap()
                .threads
                .values()
                .filter(|t| !is_mirrored(t))
                .map(|t| t.id.clone())
                .collect();
        for id in ids {
            if let Err(e) = d.refresh(&id).await {
                tracing::debug!(thread = %id, "initial refresh: {e:#}");
            }
            if let Err(e) = d.date_by_messages(&id).await {
                tracing::debug!(thread = %id, "dating: {e:#}");
            }
        }
        d.spawn_reaper();
        d.spawn_upload_pruning();
        d.spawn_first_filing();
        d.spawn_status_writer();
        d.spawn_gist_writer();
        d.spawn_waiting_judge();
        if d.0.cfg.watch_sessions
            && let Err(e) = d.start_watcher()
        {
            tracing::warn!("not watching Claude sessions: {e:#}");
        }
        if d.0.cfg.watch_sessions
            && let Some(c) = d.0.copilot.clone()
            && let Err(e) = d.start_copilot_watcher(&c)
        {
            tracing::info!("not watching Copilot sessions: {e:#}");
        }
        if d.0.cfg.watch_sessions
            && let Some(c) = d.0.codex.clone()
            && let Err(e) = d.start_codex_watcher(&c)
        {
            tracing::info!("not watching Codex sessions: {e:#}");
        }
        if d.0.cfg.watch_sessions
            && let Some(c) = d.0.antigravity.clone()
            && let Err(e) = d.start_antigravity_watcher(&c)
        {
            tracing::info!("not watching Antigravity conversations: {e:#}");
        }
        if d.0.cfg.watch_sessions
            && let Some(c) = d.0.opencode.clone()
            && let Err(e) = d.start_opencode_watcher(&c)
        {
            tracing::info!("not watching OpenCode sessions: {e:#}");
        }
        if let Some(c) = d.0.opencode.clone() {
            d.spawn_opencode_models(c);
        }
        if d.0.cfg.usage {
            d.spawn_usage();
        }
        if d.0.cfg.probe_models {
            d.spawn_model_probes();
        }
        if d.mirroring() {
            let d2 = d.clone();
            tokio::spawn(async move {
                match d2.sync_sessions().await {
                    Ok(n) => tracing::info!("mirrored {n} new sessions"),
                    Err(e) => tracing::warn!("mirroring sessions: {e:#}"),
                }
            });
        }
        Ok(d)
    }

    /// The Claude Code adapter.
    pub fn adapter(&self) -> Arc<ClaudeAdapter> {
        self.0.adapter.clone()
    }

    /// The Copilot adapter, when that backend is on.
    pub fn copilot(&self) -> Option<Arc<CopilotAdapter>> {
        self.0.copilot.clone()
    }

    /// The Codex adapter, when that backend is on.
    pub fn codex(&self) -> Option<Arc<CodexAdapter>> {
        self.0.codex.clone()
    }

    /// The Antigravity adapter, when that backend is on.
    pub fn antigravity(&self) -> Option<Arc<AntigravityAdapter>> {
        self.0.antigravity.clone()
    }

    /// The OpenCode adapter, when that backend is on.
    pub fn opencode(&self) -> Option<Arc<OpencodeAdapter>> {
        self.0.opencode.clone()
    }

    /// Tells every client OpenCode's models whenever they change, and asks
    /// OpenCode for them once now (its sessions list them again as they
    /// run). Clients get them in the Snapshot too.
    fn spawn_opencode_models(&self, c: Arc<OpencodeAdapter>) {
        let mut rx = c.models();
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                let models = rx.borrow_and_update().clone();
                let Some(inner) = weak.upgrade() else { return };
                Daemon(inner).emit(ServerEvent::AgentModels {
                    list: proto::AgentModels {
                        backend: backends::OPENCODE.into(),
                        models,
                    },
                });
            }
        });
        if !burrow_adapter::installed(&c.cfg.bin) {
            return;
        }
        tokio::spawn(async move {
            match c.probe_models().await {
                Ok(n) => tracing::info!("OpenCode lists {n} models"),
                Err(e) => tracing::warn!("asking OpenCode for its models: {e:#}"),
            }
        });
    }

    /// The agents whose quota use can be read: Claude, and Copilot, Codex
    /// and Antigravity when this daemon runs them.
    fn usage_backends(&self) -> Vec<&'static str> {
        [
            backends::CLAUDE,
            backends::COPILOT,
            backends::CODEX,
            backends::ANTIGRAVITY,
        ]
        .into_iter()
        .filter(|b| self.has_backend(b))
        .collect()
    }

    /// Reads every agent's quota use now and every [`USAGE_EVERY`], and an
    /// agent's again shortly after one of its turns ends.
    fn spawn_usage(&self) {
        let weak = Arc::downgrade(&self.0);
        let wake = self.0.usage_wake.clone();
        tokio::spawn(async move {
            let mut next_all = tokio::time::Instant::now();
            loop {
                {
                    let Some(inner) = weak.upgrade() else { return };
                    let d = Daemon(inner);
                    let mut due: Vec<String> = d.0.usage_due.lock().unwrap().drain().collect();
                    if tokio::time::Instant::now() >= next_all {
                        due = d.usage_backends().into_iter().map(String::from).collect();
                        next_all = tokio::time::Instant::now() + USAGE_EVERY;
                    }
                    for b in due {
                        d.read_usage(&b).await;
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep_until(next_all) => {}
                    _ = wake.notified() => {
                        // Let the agent write what the turn used.
                        tokio::time::sleep(USAGE_AFTER_TURN).await;
                    }
                }
            }
        });
    }

    /// Reads `backend`'s quota use again soon (its turn just ended).
    fn usage_after_turn(&self, thread: &str) {
        if !self.0.cfg.usage {
            return;
        }
        let Some(b) = self.thread(thread).map(|t| t.backend) else {
            return;
        };
        if self.usage_backends().contains(&b.as_str()) {
            self.0.usage_due.lock().unwrap().insert(b);
            self.0.usage_wake.notify_one();
        }
    }

    /// Reads `backend`'s quota use and tells the clients when it changed.
    /// A failed read keeps the last numbers, with the error.
    async fn read_usage(&self, backend: &str) {
        let now = now_ms();
        type Job = Box<dyn FnOnce() -> anyhow::Result<usage::Reading> + Send>;
        let job: Job = match backend {
            backends::CLAUDE => {
                let dir = self.0.adapter.config_dir();
                Box::new(move || usage::claude(&dir, now))
            }
            backends::CODEX => {
                let Some(c) = &self.0.codex else { return };
                let dir = c.sessions_dir();
                Box::new(move || usage::codex(&dir))
            }
            backends::COPILOT => Box::new(move || usage::copilot(now)),
            backends::ANTIGRAVITY => {
                let Some(c) = &self.0.antigravity else { return };
                let (bin, env) = (c.cfg.bin.clone(), c.cfg.extra_env.clone());
                Box::new(move || usage::antigravity(&bin, &env, now))
            }
            _ => return,
        };
        let res = match tokio::task::spawn_blocking(job).await {
            Ok(r) => r,
            Err(e) => Err(anyhow::anyhow!("{e}")),
        };
        let all = {
            let mut map = self.0.usage.lock().unwrap();
            let entry = map
                .entry(backend.to_string())
                .or_insert_with(|| proto::AgentUsage {
                    backend: backend.to_string(),
                    ..Default::default()
                });
            let before = entry.clone();
            match res {
                Ok(r) => {
                    entry.limits = r.limits;
                    entry.checked_at = r.at;
                    entry.error = None;
                }
                Err(e) => {
                    tracing::info!("reading {backend}'s usage: {e:#}");
                    entry.error = Some(format!("{e:#}"));
                }
            }
            if *entry == before {
                return;
            }
            drop(map);
            self.usage_list()
        };
        self.emit(ServerEvent::AgentUsage { usage: all });
    }

    /// The agents' quota use, for a Snapshot.
    fn usage_list(&self) -> Vec<proto::AgentUsage> {
        let map = self.0.usage.lock().unwrap();
        let mut v: Vec<proto::AgentUsage> = map.values().cloned().collect();
        v.sort_by(|a, b| a.backend.cmp(&b.backend));
        v
    }

    /// The models of agents that list theirs at run time, for a Snapshot.
    fn agent_models(&self) -> Vec<proto::AgentModels> {
        let mut out: Vec<proto::AgentModels> = self
            .0
            .listed_models
            .lock()
            .unwrap()
            .iter()
            .filter(|(b, m)| !backends::lists_models(b) && !m.is_empty())
            .map(|(b, m)| proto::AgentModels {
                backend: b.clone(),
                models: m.clone(),
            })
            .collect();
        if let Some(models) = self
            .0
            .opencode
            .as_ref()
            .map(|c| c.models().borrow().clone())
            .filter(|m| !m.is_empty())
        {
            out.push(proto::AgentModels {
                backend: backends::OPENCODE.into(),
                models,
            });
        }
        out.sort_by(|a, b| a.backend.cmp(&b.backend));
        out
    }

    /// Takes in the models `backend` listed: kept, saved and sent to every
    /// client when they changed. An empty list (an agent that lists none)
    /// keeps the last one.
    fn set_listed_models(&self, backend: &str, models: Vec<proto::AgentModel>) {
        if models.is_empty() || backends::lists_models(backend) {
            return;
        }
        let all = {
            let mut map = self.0.listed_models.lock().unwrap();
            if map.get(backend) == Some(&models) {
                return;
            }
            map.insert(backend.to_string(), models.clone());
            map.clone()
        };
        tracing::info!("{backend} lists {} models", models.len());
        if let Err(e) = save_listed_models(&self.0.cfg.data_dir, &all) {
            tracing::warn!("saving the agents' models: {e:#}");
        }
        self.emit(ServerEvent::AgentModels {
            list: proto::AgentModels {
                backend: backend.to_string(),
                models,
            },
        });
    }

    /// Asks Claude Code and Codex for their models at start, then every
    /// [`MODEL_PROBE_EVERY`], so a new model shows once the CLI knows it.
    /// The ACP agents list theirs as their sessions open
    /// (`AgentEvent::ModelsListed`).
    fn spawn_model_probes(&self) {
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            loop {
                let Some(inner) = weak.upgrade() else { return };
                let d = Daemon(inner);
                let claude = d.0.adapter.clone();
                if burrow_adapter::installed(&claude.cfg.bin) {
                    match claude.probe_models().await {
                        Ok(m) => d.set_listed_models(backends::CLAUDE, m),
                        Err(e) => tracing::warn!("{e:#}"),
                    }
                }
                if let Some(c) = d.0.codex.clone()
                    && burrow_adapter::installed(&c.cfg.bin)
                {
                    match c.probe_models().await {
                        Ok(m) => d.set_listed_models(backends::CODEX, m),
                        Err(e) => tracing::warn!("{e:#}"),
                    }
                }
                drop(d);
                tokio::time::sleep(MODEL_PROBE_EVERY).await;
            }
        });
    }

    /// Whether this daemon runs new threads on `backend`: Copilot and Codex
    /// when they're on and their CLI is installed (on a remote host, often
    /// only some are). Threads that exist keep their adapter regardless.
    fn has_backend(&self, backend: &str) -> bool {
        match backend {
            backends::CLAUDE => true,
            backends::COPILOT => self
                .0
                .copilot
                .as_ref()
                .is_some_and(|c| burrow_adapter::installed(&c.cfg.bin)),
            backends::CODEX => self
                .0
                .codex
                .as_ref()
                .is_some_and(|c| burrow_adapter::installed(&c.cfg.bin)),
            backends::ANTIGRAVITY => self
                .0
                .antigravity
                .as_ref()
                .is_some_and(|c| burrow_adapter::installed(&c.cfg.bin)),
            backends::OPENCODE => self
                .0
                .opencode
                .as_ref()
                .is_some_and(|c| burrow_adapter::installed(&c.cfg.bin)),
            _ => false,
        }
    }

    /// Whether new sessions may start on `backend`: [`Self::has_backend`],
    /// and for Claude Code (always there for the threads it has), its CLI
    /// installed too.
    fn offers(&self, backend: &str) -> bool {
        match backend {
            backends::CLAUDE => burrow_adapter::installed(&self.0.adapter.cfg.bin),
            b => self.has_backend(b),
        }
    }

    /// The backends new sessions may start on, Claude Code first.
    fn offered(&self) -> Vec<&'static str> {
        [
            backends::CLAUDE,
            backends::COPILOT,
            backends::CODEX,
            backends::ANTIGRAVITY,
            backends::OPENCODE,
        ]
        .into_iter()
        .filter(|b| self.offers(b))
        .collect()
    }

    /// The adapter that runs threads of `backend`.
    fn agent(&self, backend: &str) -> anyhow::Result<Arc<dyn AgentAdapter>> {
        match backend {
            backends::CLAUDE => Ok(self.0.adapter.clone()),
            backends::COPILOT => match &self.0.copilot {
                Some(c) => Ok(c.clone()),
                None => anyhow::bail!("the GitHub Copilot backend is off in this burrowd"),
            },
            backends::CODEX => match &self.0.codex {
                Some(c) => Ok(c.clone()),
                None => anyhow::bail!("the Codex backend is off in this burrowd"),
            },
            backends::ANTIGRAVITY => match &self.0.antigravity {
                Some(c) => Ok(c.clone()),
                None => anyhow::bail!("the Google Antigravity backend is off in this burrowd"),
            },
            backends::OPENCODE => match &self.0.opencode {
                Some(c) => Ok(c.clone()),
                None => anyhow::bail!("the OpenCode backend is off in this burrowd"),
            },
            other => anyhow::bail!("unknown backend {other}"),
        }
    }

    /// The backend new sessions get unless they ask for one.
    ///
    /// The `default_backend` setting when it's offered, else the first that
    /// is (Claude Code unless it isn't installed here), else Claude Code.
    fn default_backend(&self) -> String {
        let want = self.setting(settings::DEFAULT_BACKEND);
        let offered = self.offered();
        offered
            .iter()
            .find(|b| **b == want)
            .or(offered.first())
            .copied()
            .unwrap_or(backends::CLAUDE)
            .into()
    }

    /// [`Self::default_backend`], or in a work window the first agent
    /// cleared for work that is offered (the setting's, if it is one).
    fn default_backend_for(&self, window: Option<bool>) -> String {
        let access = &self.0.cfg.access;
        let default = self.default_backend();
        if !(access.windows() && window == Some(true)) || access.cleared(&default) {
            return default;
        }
        self.offered()
            .into_iter()
            .find(|b| access.cleared(b))
            .map(String::from)
            .unwrap_or(default)
    }

    /// The agents cleared for work, for a message: "GitHub Copilot or Codex".
    fn work_agents_label(&self) -> String {
        let names: Vec<&str> = backends::ALL
            .iter()
            .filter(|b| self.0.cfg.access.cleared(b))
            .map(|b| backends::label(b))
            .collect();
        match names.len() {
            0 => "no agent".into(),
            _ => names.join(" or "),
        }
    }

    /// Checks the default backend's installation (version, sign-in) and the
    /// other installed backends, keeping each backend's problems under its
    /// name (see [`Self::backend_problem`]). One that isn't installed is
    /// simply not offered (see [`Self::offers`]), and not a problem unless
    /// none is: then the default's check says what's missing. The status
    /// returned is the default backend's, with every problem.
    pub async fn check_backends(&self) -> burrow_adapter::BackendStatus {
        let default = self.default_backend();
        let mut st = match self.agent(&default) {
            Ok(a) => a.check().await,
            Err(_) => self.0.adapter.check().await,
        };
        let mut by_backend: HashMap<String, Vec<String>> = HashMap::new();
        if !st.problems.is_empty() {
            by_backend.insert(default.clone(), st.problems.clone());
        }
        let others: Vec<(String, Arc<dyn AgentAdapter>)> = self
            .offered()
            .into_iter()
            .filter(|b| *b != default)
            .filter_map(|b| self.agent(b).ok().map(|a| (b.to_string(), a)))
            .collect();
        for (name, a) in others {
            let probs = a.check().await.problems;
            if !probs.is_empty() {
                st.problems.extend(probs.iter().cloned());
                by_backend.insert(name, probs);
            }
        }
        *self.0.problems.lock().unwrap() = by_backend;
        st
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<ServerMsg>> {
        self.0.bus.subscribe()
    }

    /// Whether `ev` is about a navigator's thread (which only its window
    /// shows, through `Navigator`).
    fn about_navigator(&self, ev: &ServerEvent) -> bool {
        let id = match ev {
            ServerEvent::ThreadUpdated { thread } => return thread.is_navigator(),
            ServerEvent::PermissionRequest { thread, .. }
            | ServerEvent::TurnComplete { thread, .. }
            | ServerEvent::ToolEvent { thread, .. }
            | ServerEvent::Delta { thread, .. }
            | ServerEvent::MessageComplete { thread, .. } => thread,
            _ => return false,
        };
        let st = self.0.st.lock().unwrap();
        st.threads.get(id).is_some_and(Thread::is_navigator)
    }

    /// A new connection's set of open threads (none yet).
    pub fn subscriptions(&self) -> Subscriptions {
        Subscriptions {
            daemon: self.clone(),
            open: HashMap::new(),
            statuses: false,
            gists: false,
            navigator: false,
            window: None,
        }
    }

    /// Sends an event to every connection. Events report changes already
    /// made to the state a Snapshot holds (see [`Self::bus_position`]).
    fn emit(&self, event: ServerEvent) {
        let msg = ServerMsg {
            seq: self.0.seq.fetch_add(1, Ordering::Release),
            event,
        };
        let _ = self.0.bus.send(Arc::new(msg));
    }

    /// The number the next bus message gets. A Snapshot made after this
    /// returns holds what every message numbered below it reports.
    pub fn bus_position(&self) -> u64 {
        self.0.seq.load(Ordering::Acquire)
    }

    fn setting(&self, key: &str) -> String {
        self.0
            .st
            .lock()
            .unwrap()
            .settings
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    }

    fn settings(&self) -> Vec<(String, String)> {
        self.0.st.lock().unwrap().settings.clone()
    }

    pub fn thread(&self, id: &str) -> Option<Thread> {
        self.0.st.lock().unwrap().threads.get(id).cloned()
    }

    /// Every thread, in no particular order.
    pub fn snapshot_threads(&self) -> Vec<Thread> {
        self.0
            .st
            .lock()
            .unwrap()
            .threads
            .values()
            .cloned()
            .collect()
    }

    pub fn snapshot(&self) -> ServerEvent {
        self.snapshot_for(None)
    }

    /// The Snapshot a window of side `window` is sent (`None`: all).
    pub fn snapshot_for(&self, window: Option<bool>) -> ServerEvent {
        let st = self.0.st.lock().unwrap();
        let side = |work: bool| window.is_none_or(|w| w == work);
        let mut threads: Vec<Thread> = st
            .threads
            .values()
            .filter(|t| side(t.work) && !t.is_navigator())
            .cloned()
            .collect();
        threads.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        let mut active: Vec<&Thread> = threads.iter().filter(|t| t.is_active()).collect();
        active.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        let active = active.into_iter().map(|t| t.id.clone()).collect();
        let settings = st.settings.clone();
        let topics: Vec<Topic> = st.topics.iter().filter(|t| side(t.work)).cloned().collect();
        let (statuses, _) = statuses_of(&st);
        let statuses = statuses
            .into_iter()
            .filter(|s| topics.iter().any(|t| t.id == s.topic))
            .collect();
        drop(st);
        ServerEvent::Snapshot {
            protocol: proto::PROTOCOL_VERSION,
            threads,
            active,
            settings,
            topics,
            statuses,
            features: self.features_for(window),
            agent_models: self.agent_models(),
            usage: self.usage_list(),
        }
    }

    /// [`Self::features`] as a window of side `window` sees them: a work
    /// window is told it is one, and offered only the agents cleared for
    /// work.
    fn features_for(&self, window: Option<bool>) -> Vec<String> {
        let mut features = self.features();
        if self.0.cfg.access.windows() {
            features.push(proto::features::PROFILES.to_string());
        }
        if window != Some(true) {
            return features;
        }
        let access = &self.0.cfg.access;
        let not_cleared = |f: &str| backends::ALL.contains(&f) && !access.cleared(f);
        features.retain(|f| !not_cleared(f));
        if !access.cleared(backends::CLAUDE)
            && !features.iter().any(|f| f == proto::features::NO_CLAUDE)
        {
            features.push(proto::features::NO_CLAUDE.to_string());
        }
        features.push(proto::features::WORK_WINDOW.to_string());
        features
    }

    /// Optional capabilities clients may offer (`burrow_protocol::features`).
    fn features(&self) -> Vec<String> {
        let mut features = vec![
            proto::features::UPLOAD.to_string(),
            proto::features::MAIN_BRANCH.to_string(),
            proto::features::TOPICS.to_string(),
            proto::features::TOPIC_STATUS.to_string(),
            proto::features::GISTS.to_string(),
            proto::features::NAVIGATOR.to_string(),
            proto::features::WAITING.to_string(),
            proto::features::VISITS.to_string(),
            proto::features::TASK_TRACE.to_string(),
            proto::features::STOP_TASK.to_string(),
            proto::features::LINKED_IMAGES.to_string(),
        ];
        if self.0.dictation.is_some() {
            features.push(proto::features::DICTATION.to_string());
        }
        if self.has_backend(backends::COPILOT) {
            features.push(proto::features::COPILOT.to_string());
        }
        features.push(proto::features::CONTINUE_ON.to_string());
        for b in backends::ALL {
            if self.0.cfg.access.cleared(b) {
                features.push(proto::features::cleared(b));
            }
        }
        if !self.offers(backends::CLAUDE) && !self.offered().is_empty() {
            features.push(proto::features::NO_CLAUDE.to_string());
        }
        if self.has_backend(backends::CODEX) {
            features.push(proto::features::CODEX.to_string());
        }
        if self.has_backend(backends::ANTIGRAVITY) {
            features.push(proto::features::ANTIGRAVITY.to_string());
        }
        if self.has_backend(backends::OPENCODE) {
            features.push(proto::features::OPENCODE.to_string());
        }
        features
    }

    /// Speech to text for the dictation button: `audio` is a base64
    /// recording, sent to the configured API in the `dictation_language`
    /// setting's language. Decoding and the call (up to a minute) run off the
    /// async executor.
    pub async fn transcribe(&self, audio: String, mime: Option<String>) -> ApiResult<String> {
        let stt = self.0.dictation.clone().ok_or_else(|| {
            ApiError::new(
                ErrorCode::Backend,
                "dictation is not set up on this daemon (see `burrowd doctor`)",
            )
        })?;
        let language = self.setting(settings::DICTATION_LANGUAGE);
        tokio::task::spawn_blocking(move || stt.transcribe(audio, mime.as_deref(), &language))
            .await
            .map_err(|e| ApiError::new(ErrorCode::Internal, format!("dictation: {e}")))?
            .map_err(|e| match e {
                dictation::Failure::BadRequest(m) => ApiError::new(ErrorCode::BadRequest, m),
                dictation::Failure::Backend(m) => ApiError::new(ErrorCode::Backend, m),
            })
    }

    /// Mutates a thread, persists it, broadcasts `ThreadUpdated`. Something
    /// happened in it: it goes to the front of the lists.
    fn update(&self, id: &str, f: impl FnOnce(&mut Thread)) -> Option<Thread> {
        self.amend(id, |t| {
            f(t);
            t.updated_at = now_ms();
        })
    }

    /// [`Self::update`] for what isn't activity (read, renamed, another
    /// model): `updated_at` stays, so the thread keeps its place in the
    /// lists, and its topic too.
    fn amend(&self, id: &str, f: impl FnOnce(&mut Thread)) -> Option<Thread> {
        let t = {
            let mut st = self.0.st.lock().unwrap();
            let t = st.threads.get_mut(id)?;
            f(t);
            t.clone()
        };
        if let Err(e) = self.0.store.lock().unwrap().update_thread(&t) {
            tracing::error!(thread = %id, "persist thread: {e:#}");
        }
        self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
        Some(t)
    }

    /// Makes checkpoint branch `id` its parent's main line, or gives the
    /// line back to the parent (SPEC §6.2d). Only the parent changes.
    fn set_main(&self, id: &str, on: bool) -> ApiResult<()> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        let parent = match (&t.parent_id, &t.anchor) {
            (Some(p), Some(a)) if a.checkpoint && !a.handover => p.clone(),
            _ => {
                return Err(ApiError::new(
                    ErrorCode::BadRequest,
                    "only a branch from the end of a turn can be the main line",
                ));
            }
        };
        let id = id.to_string();
        self.amend(&parent, |p| {
            if on {
                p.main_branch = Some(id);
            } else if p.main_branch.as_deref() == Some(id.as_str()) {
                p.main_branch = None;
            }
        })
        .map(|_| ())
        .ok_or_else(|| ApiError::not_found("parent thread"))
    }

    /// The user opened it or sent something in it.
    fn visit(&self, id: &str) -> Option<Thread> {
        self.amend(id, |t| t.visited_at = now_ms())
    }

    fn topics(&self) -> Vec<Topic> {
        self.0.st.lock().unwrap().topics.clone()
    }

    /// Stores a change to the topics and sends them out. `change` edits the
    /// list and the store alike; both under the store lock, so changes made
    /// at once can't overwrite each other.
    fn change_topics<T>(
        &self,
        change: impl FnOnce(&mut Vec<Topic>, &Store) -> ApiResult<T>,
    ) -> ApiResult<T> {
        let store = self.0.store.lock().unwrap();
        let mut topics = self.topics();
        let out = change(&mut topics, &store)?;
        self.0.st.lock().unwrap().topics = topics.clone();
        self.emit(ServerEvent::Topics { topics });
        Ok(out)
    }

    /// A topic the user makes, of the side of its first session, else of
    /// the `window` it is made in.
    pub fn create_topic(
        &self,
        name: &str,
        threads: &[ThreadId],
        window: Option<bool>,
    ) -> ApiResult<TopicId> {
        let work = threads
            .first()
            .and_then(|id| self.thread(id))
            .map(|t| t.work)
            .or(window)
            .unwrap_or(false);
        let id = self.make_topic(name, None, work)?;
        for t in threads {
            self.set_topic(t, Some(id.clone()))?;
        }
        Ok(id)
    }

    /// The topic of side `work` called `name`, made if there is none. `by`:
    /// the agent that named it ([`Topic::named_by`]).
    fn make_topic(&self, name: &str, by: Option<&str>, work: bool) -> ApiResult<TopicId> {
        let name = topic_name(name)?;
        self.change_topics(|topics, store| {
            if let Some(t) = topics
                .iter()
                .find(|t| t.work == work && same_name(&t.name, &name))
            {
                return Ok(t.id.clone());
            }
            let t = Topic {
                id: ulid::Ulid::new().to_string(),
                name,
                created_at: now_ms(),
                named_by: by.map(Into::into),
                work,
            };
            store.save_topic(&t)?;
            topics.push(t.clone());
            Ok(t.id)
        })
    }

    fn rename_topic(&self, id: &str, name: &str) -> ApiResult<()> {
        let name = topic_name(name)?;
        self.change_topics(|topics, store| {
            let work = topics.iter().find(|t| t.id == id).is_some_and(|t| t.work);
            if topics
                .iter()
                .any(|t| t.id != id && t.work == work && same_name(&t.name, &name))
            {
                return Err(ApiError::new(
                    ErrorCode::BadRequest,
                    format!("there is already a topic called {name}"),
                ));
            }
            let t = topics
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or_else(|| ApiError::not_found("topic"))?;
            t.name = name;
            t.named_by = None;
            store.save_topic(t)?;
            Ok(())
        })
    }

    fn delete_topic(&self, id: &str) -> ApiResult<()> {
        let filed: Vec<ThreadId> = {
            let st = self.0.st.lock().unwrap();
            let under = |t: &&Thread| t.topic.as_deref() == Some(id);
            st.threads
                .values()
                .filter(under)
                .map(|t| t.id.clone())
                .collect()
        };
        // Loose by the user's choice, or filing would bring the topic back.
        for t in filed {
            self.file(&t, None, true);
        }
        self.change_topics(|topics, store| {
            topics.retain(|t| t.id != id);
            store.delete_topic(id)?;
            self.0.st.lock().unwrap().statuses.remove(id);
            Ok(())
        })
    }

    /// The user files `thread`'s tree under `topic`, or under none.
    fn set_topic(&self, thread: &str, topic: Option<TopicId>) -> ApiResult<()> {
        let t = self
            .thread(thread)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        let root = t.tree_id;
        // Of the thread's side only: work topics hold work sessions.
        if let Some(id) = &topic
            && !self
                .topics()
                .iter()
                .any(|x| x.id == *id && x.work == t.work)
        {
            return Err(ApiError::not_found("topic"));
        }
        self.file(&root, topic, true);
        Ok(())
    }

    /// Moves `thread`'s whole tree to work or hobby (`ClientMsg::SetWork`):
    /// it leaves its topic, which is of the other side, and is filed again
    /// on its new one. From either window, with profiles on.
    fn set_work(&self, thread: &str, work: bool) -> ApiResult<()> {
        self.profiles_on()?;
        let root = self
            .thread(thread)
            .map(|t| t.tree_id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        self.move_trees(std::slice::from_ref(&root), work, |t| {
            t.topic = None;
            t.topic_set = false;
        });
        let d = self.clone();
        tokio::spawn(async move { d.file_after_turn(&root).await });
        Ok(())
    }

    /// Moves a topic and every session in it to work or hobby
    /// (`ClientMsg::SetTopicWork`). A topic of the same name already on that
    /// side takes its sessions, and this one goes.
    fn set_topic_work(&self, topic: &str, work: bool) -> ApiResult<()> {
        self.profiles_on()?;
        let (name, side) = self
            .topics()
            .into_iter()
            .find(|t| t.id == topic)
            .map(|t| (t.name, t.work))
            .ok_or_else(|| ApiError::not_found("topic"))?;
        if side == work {
            return Ok(());
        }
        let twin = self
            .topics()
            .into_iter()
            .find(|t| t.work == work && same_name(&t.name, &name))
            .map(|t| t.id);
        let roots: Vec<ThreadId> = {
            let st = self.0.st.lock().unwrap();
            st.threads
                .values()
                .filter(|t| t.is_root() && t.topic.as_deref() == Some(topic))
                .map(|t| t.id.clone())
                .collect()
        };
        let into = twin.clone().unwrap_or_else(|| topic.to_string());
        self.move_trees(&roots, work, |t| {
            if t.is_root() {
                t.topic = Some(into.clone());
            }
        });
        match twin {
            Some(_) => self.delete_topic(topic)?,
            None => self.change_topics(|topics, store| {
                if let Some(t) = topics.iter_mut().find(|t| t.id == topic) {
                    t.work = work;
                    store.save_topic(t)?;
                }
                Ok(())
            })?,
        }
        self.0.status_wake.notify_one();
        Ok(())
    }

    fn profiles_on(&self) -> ApiResult<()> {
        if self.0.cfg.access.windows() {
            Ok(())
        } else {
            Err(ApiError::new(
                ErrorCode::BadRequest,
                "work and hobby are off: add [work] to config.toml",
            ))
        }
    }

    /// Moves the trees `roots` to side `work`, with `f` applied to each of
    /// their threads; tells every window (`ThreadsRemoved` to the side they
    /// left, `ThreadUpdated` to the one they joined).
    fn move_trees(&self, roots: &[ThreadId], work: bool, f: impl Fn(&mut Thread)) {
        let moved: Vec<Thread> = {
            let mut guard = self.0.st.lock().unwrap();
            let st = &mut *guard;
            // Filed again on the new side (`file_after_turn`).
            for r in roots {
                st.sorted.remove(r);
            }
            st.threads
                .values_mut()
                .filter(|t| roots.contains(&t.tree_id) && t.work != work)
                .map(|t| {
                    t.work = work;
                    f(t);
                    t.clone()
                })
                .collect()
        };
        if moved.is_empty() {
            return;
        }
        {
            let store = self.0.store.lock().unwrap();
            for t in &moved {
                if let Err(e) = store.update_thread(t) {
                    tracing::error!(thread = %t.id, "persist thread: {e:#}");
                }
            }
        }
        self.emit(ServerEvent::ThreadsRemoved {
            threads: moved.iter().map(|t| t.id.clone()).collect(),
        });
        for t in moved {
            self.emit(ServerEvent::ThreadUpdated { thread: t });
        }
        self.0.status_wake.notify_one();
    }

    /// Like [`Self::update`], but filing isn't activity: `updated_at` stays,
    /// so the thread keeps its place in the lists. Unless it's `by_user`,
    /// only a tree that can still be filed is, under a topic still there.
    fn file(&self, root: &str, topic: Option<TopicId>, by_user: bool) {
        let t = {
            let mut st = self.0.st.lock().unwrap();
            let topic_there = st.topics.iter().any(|t| Some(&t.id) == topic.as_ref());
            let Some(t) = st.threads.get_mut(root) else {
                return;
            };
            if !by_user && !(filing::can_file(t) && topic.is_some() && topic_there) {
                return;
            }
            t.topic = topic;
            t.topic_set = by_user;
            t.clone()
        };
        if let Err(e) = self.0.store.lock().unwrap().update_thread(&t) {
            tracing::error!(thread = %root, "persist thread: {e:#}");
        }
        self.emit(ServerEvent::ThreadUpdated { thread: t });
        self.0.status_wake.notify_one();
    }

    /// [`Self::update`] with the thread's queue of permission requests
    /// waiting behind its `pending` one ([`State::asks`]), in one lock.
    fn update_asks(
        &self,
        id: &str,
        f: impl FnOnce(&mut Thread, &mut VecDeque<PermissionRequest>),
    ) -> Option<Thread> {
        let t = {
            let mut guard = self.0.st.lock().unwrap();
            let st = &mut *guard;
            let t = st.threads.get_mut(id)?;
            let q = st.asks.entry(id.to_string()).or_default();
            f(t, q);
            if q.is_empty() {
                st.asks.remove(id);
            }
            t.updated_at = now_ms();
            t.clone()
        };
        if let Err(e) = self.0.store.lock().unwrap().update_thread(&t) {
            tracing::error!(thread = %id, "persist thread: {e:#}");
        }
        self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
        Some(t)
    }

    /// Permission request `req_id` was answered or withdrawn: the next one
    /// waiting takes its place, and the thread runs again once none is.
    fn resolve_ask(&self, id: &str, req_id: &str) {
        self.update_asks(id, |t, q| {
            if t.pending.as_ref().is_some_and(|p| p.id == req_id) {
                t.pending = q.pop_front();
                t.state = if t.pending.is_some() {
                    ThreadState::NeedsInput
                } else {
                    ThreadState::Running
                };
            } else {
                q.retain(|p| p.id != req_id);
            }
        });
    }

    /// Drops every permission request the thread was waiting on.
    fn clear_asks(&self, id: &str) {
        self.0.st.lock().unwrap().asks.remove(id);
    }

    fn insert_thread(&self, t: Thread) -> ApiResult<()> {
        {
            let store = self.0.store.lock().unwrap();
            store.insert_thread(&t)?;
            if let Some(a) = &t.anchor {
                store.insert_anchor(&t.id, a)?;
            }
        }
        self.0
            .st
            .lock()
            .unwrap()
            .threads
            .insert(t.id.clone(), t.clone());
        self.emit(ServerEvent::ThreadUpdated { thread: t });
        Ok(())
    }

    /// Adds fork `t`, to start when its parent's turn ends. Should that turn
    /// have ended since the fork was asked for, after the forks it started
    /// were picked, the fork starts now.
    async fn insert_deferred(&self, t: Thread, wait: Deferred) -> ApiResult<()> {
        let parent_id = t.anchor.as_ref().expect("a fork").parent_id.clone();
        {
            let store = self.0.store.lock().unwrap();
            store.insert_thread(&t)?;
            if let Some(a) = &t.anchor {
                store.insert_anchor(&t.id, a)?;
            }
        }
        let waits = {
            let mut st = self.0.st.lock().unwrap();
            st.deferred.insert(t.id.clone(), wait);
            st.threads.insert(t.id.clone(), t.clone());
            // Under the lock: starting it updates it, and must be sent after.
            self.emit(ServerEvent::ThreadUpdated { thread: t });
            turn_pending(&st, &parent_id)
        };
        if !waits {
            self.start_deferred_forks(&parent_id).await;
        }
        Ok(())
    }

    // ------------------------------------------------------------ requests

    /// Subagent `task`'s trace from message `from` on (whole, when it has
    /// fewer messages than that).
    async fn read_trace(&self, id: &str, task: &str, from: u32) -> ApiResult<Vec<ServerEvent>> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        let backend = |e: anyhow::Error| ApiError::new(ErrorCode::Backend, format!("{e:#}"));
        let mut messages = self
            .agent(&t.backend)
            .map_err(backend)?
            .read_subagent(&t.session_id, Some(Path::new(&t.cwd)), task)
            .await
            .map_err(backend)?;
        let from = if from as usize <= messages.len() {
            from
        } else {
            0
        };
        messages.drain(..from as usize);
        Ok(vec![ServerEvent::Trace {
            thread: id.to_string(),
            task: task.to_string(),
            from,
            messages,
        }])
    }

    /// Handles one client request from the connection whose open threads
    /// are `subs`. Returns events for that connection only; broadcasts go
    /// through the bus.
    pub async fn handle(&self, env: ClientEnvelope, subs: &mut Subscriptions) -> Vec<ServerEvent> {
        let req = env.req;
        let ack = |thread: Option<ThreadId>| ServerEvent::Ack { req, thread };
        let res: ApiResult<Vec<ServerEvent>> = match env.msg {
            ClientMsg::Hello { .. } | ClientMsg::ListTrees => Ok(vec![subs.snapshot()]),
            ClientMsg::OpenThread { thread } => subs.open(&thread).await,
            ClientMsg::CloseThread { thread } => {
                subs.close(&thread);
                Ok(vec![ack(None)])
            }
            ClientMsg::ReadTrace { thread, task, from } => {
                self.read_trace(&thread, &task, from).await
            }
            ClientMsg::NewSession {
                cwd,
                text,
                model,
                effort,
                permission_mode,
                ultracode,
                topic,
                backend,
                attachments,
            } => self
                .new_session(
                    &cwd,
                    &text,
                    &attachments,
                    NewOptions {
                        backend,
                        model,
                        effort,
                        permission_mode,
                        ultracode,
                        topic,
                        window: subs.window(),
                    },
                )
                .await
                .map(|id| vec![ack(Some(id))]),
            ClientMsg::SendMessage {
                thread,
                text,
                attachments,
                refine,
            } => self
                .send_message(&thread, &text, &attachments, refine)
                .await
                .inspect(|_| {
                    self.unarchive(&thread);
                    // An answer: it no longer waits on them, until judged
                    // again after the turn.
                    self.amend(&thread, |t| {
                        t.visited_at = now_ms();
                        t.waiting = None;
                    });
                })
                .map(|_| vec![ack(None)]),
            ClientMsg::EditMessage {
                thread,
                message,
                text,
            } => self
                .edit_message(&thread, &message, &text)
                .await
                .map(|_| vec![ack(None)]),
            ClientMsg::Interrupt { thread } => self.interrupt(&thread).map(|_| vec![ack(None)]),
            ClientMsg::StopTask { thread, task } => {
                self.stop_task(&thread, &task).map(|_| vec![ack(None)])
            }
            ClientMsg::RemoveQueued { thread, id } => {
                self.remove_queued(&thread, &id).map(|_| vec![ack(None)])
            }
            ClientMsg::SendQueuedNow { thread, id } => self
                .send_queued_now(&thread, &id)
                .await
                .map(|_| vec![ack(None)]),
            ClientMsg::Fork {
                parent,
                message_uuid,
                start,
                end,
                quote,
                text,
                attachments,
                backend,
                model,
                effort,
                permission_mode,
                ultracode,
                ..
            } => {
                let parent = self.owner_of(&parent, &message_uuid).await;
                self.fork(
                    &parent,
                    &message_uuid,
                    (start, end, &quote),
                    &text,
                    &attachments,
                    SwitchOptions {
                        backend,
                        model,
                        effort,
                        permission_mode,
                        ultracode,
                    },
                )
                .await
                .inspect(|_| self.unarchive(&parent))
                .map(|id| vec![ack(Some(id))])
            }
            ClientMsg::Checkpoint {
                parent,
                at,
                text,
                attachments,
                backend,
                model,
                effort,
                permission_mode,
                ultracode,
            } => {
                let parent = match at.as_deref() {
                    Some(u) => self.owner_of(&parent, u).await,
                    None => parent,
                };
                self.checkpoint(
                    &parent,
                    at.as_deref(),
                    &text,
                    &attachments,
                    SwitchOptions {
                        backend,
                        model,
                        effort,
                        permission_mode,
                        ultracode,
                    },
                )
                .await
                .inspect(|_| self.unarchive(&parent))
                .map(|id| vec![ack(Some(id))])
            }
            ClientMsg::ContinueOn {
                thread,
                backend,
                text,
                attachments,
                model,
                effort,
                permission_mode,
                ultracode,
            } => self
                .continue_on(
                    &thread,
                    &backend,
                    &text,
                    &attachments,
                    SwitchOptions {
                        backend: None,
                        model,
                        effort,
                        permission_mode,
                        ultracode,
                    },
                )
                .await
                .inspect(|_| self.unarchive(&thread))
                .map(|id| vec![ack(Some(id))]),
            ClientMsg::AnswerPermission {
                thread,
                req_id,
                allow,
                updated_input,
                message,
            } => self
                .answer_permission(&thread, &req_id, allow, updated_input, message)
                .map(|_| vec![ack(None)]),
            ClientMsg::MarkRead { thread } => self
                .amend(&thread, |t| t.unread = false)
                .map(|_| vec![ack(None)])
                .ok_or_else(|| ApiError::not_found("thread")),
            ClientMsg::Visit { thread } => self
                .visit(&thread)
                .map(|_| vec![ack(None)])
                .ok_or_else(|| ApiError::not_found("thread")),
            ClientMsg::RerollColor { thread } => {
                self.reroll_color(&thread).map(|_| vec![ack(None)])
            }
            ClientMsg::SetModel { thread, model } => {
                self.set_model(&thread, model).map(|_| vec![ack(None)])
            }
            ClientMsg::SetEffort { thread, effort } => {
                self.set_effort(&thread, effort).map(|_| vec![ack(None)])
            }
            ClientMsg::SetTitle { thread, title } => self
                .amend(&thread, |t| {
                    t.title = Some(title);
                    t.title_source = TitleSource::User;
                })
                .map(|_| vec![ack(None)])
                .ok_or_else(|| ApiError::not_found("thread")),
            ClientMsg::RegenerateTitle { thread } => match self.thread(&thread) {
                Some(_) => {
                    self.name_thread(&thread, true);
                    Ok(vec![ack(None)])
                }
                None => Err(ApiError::not_found("thread")),
            },
            ClientMsg::SetUltracode { thread, on } => {
                self.set_ultracode(&thread, on).map(|_| vec![ack(None)])
            }
            ClientMsg::SetPermissionMode { thread, mode } => self
                .set_permission_mode(&thread, mode)
                .map(|_| vec![ack(None)]),
            ClientMsg::SetArchived { thread, archived } => self
                .update(&thread, |t| t.archived = archived)
                .map(|_| vec![ack(None)])
                .ok_or_else(|| ApiError::not_found("thread")),
            ClientMsg::SetWork { thread, work } => {
                self.set_work(&thread, work).map(|_| vec![ack(None)])
            }
            ClientMsg::SetTopicWork { topic, work } => {
                self.set_topic_work(&topic, work).map(|_| vec![ack(None)])
            }
            ClientMsg::DismissWaiting { thread } => {
                self.dismiss_waiting(&thread).map(|_| vec![ack(None)])
            }
            ClientMsg::SetTodo { thread, todo } => self
                .amend(&thread, |t| t.todo = todo)
                .map(|_| vec![ack(None)])
                .ok_or_else(|| ApiError::not_found("thread")),
            ClientMsg::CreateTopic { name, threads } => self
                .create_topic(&name, &threads, subs.window())
                .map(|_| vec![ack(None)]),
            ClientMsg::RenameTopic { topic, name } => {
                self.rename_topic(&topic, &name).map(|_| vec![ack(None)])
            }
            ClientMsg::WatchStatuses { on } => {
                subs.watch_statuses(on);
                Ok(vec![ack(None)])
            }
            ClientMsg::WatchGists { on } => {
                let all = subs.watch_gists(on);
                Ok(std::iter::once(ack(None)).chain(all).collect())
            }
            ClientMsg::WatchNavigator { on } => {
                let state = subs.watch_navigator(on);
                Ok(std::iter::once(ack(None)).chain(state).collect())
            }
            ClientMsg::Navigator { request } => self
                .navigator_request(subs.window(), request)
                .await
                .map(|_| vec![ack(None)]),
            ClientMsg::DeleteTopic { topic } => self.delete_topic(&topic).map(|_| vec![ack(None)]),
            ClientMsg::SetTopic { thread, topic } => {
                self.set_topic(&thread, topic).map(|_| vec![ack(None)])
            }
            ClientMsg::SetMarked { thread, on } => {
                self.set_marked(&thread, on).await.map(|_| vec![ack(None)])
            }
            ClientMsg::SetMain { thread, on } => {
                self.set_main(&thread, on).map(|_| vec![ack(None)])
            }
            ClientMsg::Conclude { thread } => self.conclude(&thread).await.map(|_| vec![ack(None)]),
            ClientMsg::SetConclusion { thread, message } => self
                .set_conclusion(&thread, &message)
                .await
                .map(|_| vec![ack(None)]),
            ClientMsg::Transcribe { audio, mime } => self
                .transcribe(audio, mime)
                .await
                .map(|text| vec![ServerEvent::Transcription { req, text }]),
            ClientMsg::GetImage {
                thread,
                message,
                index,
                max_px,
            } => self
                .get_image(&thread, &message, index, max_px)
                .await
                .map(|image| {
                    vec![ServerEvent::Image {
                        req,
                        thread,
                        message,
                        index,
                        max_px,
                        media_type: image.media_type,
                        data: image.data,
                    }]
                }),
            ClientMsg::GetLinkedImage {
                thread,
                src,
                max_px,
            } => self
                .get_linked_image(&thread, &src, max_px)
                .await
                .map(|image| {
                    vec![ServerEvent::LinkedImage {
                        req,
                        media_type: image.media_type,
                        data: image.data,
                    }]
                }),
            ClientMsg::Upload { name, data } => self.upload(&name, data).await.map(|path| {
                vec![ServerEvent::Uploaded {
                    req,
                    name: path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    path: path.display().to_string(),
                }]
            }),
            ClientMsg::ListImportable => self
                .list_importable(subs.window())
                .await
                .map(|projects| vec![ServerEvent::Importable { projects }]),
            ClientMsg::Import {
                backend,
                session_id,
            } => self
                .import(&backend, &session_id, subs.window())
                .await
                .map(|id| vec![ack(Some(id))]),
            ClientMsg::GetSettings => Ok(vec![ServerEvent::Settings {
                settings: self.settings(),
            }]),
            ClientMsg::SetSetting { key, value } => {
                // Kept and sent under the store lock, so that changes made
                // at once reach the daemon's copy, and clients, in the order
                // they were stored. (Nothing takes the store lock while
                // holding `st`.)
                use proto::navigator as nav;
                let clear_nav_model = if key == nav::BACKEND_SETTING {
                    Some(nav::MODEL_SETTING)
                } else if key == nav::WORK_BACKEND_SETTING {
                    Some(nav::WORK_MODEL_SETTING)
                } else {
                    None
                };
                let prev_eff = clear_nav_model.map(|_| {
                    let cur = self.setting(&key);
                    if cur.is_empty() {
                        backends::CLAUDE.to_string()
                    } else {
                        cur
                    }
                });
                let next_eff = if value.is_empty() {
                    backends::CLAUDE
                } else {
                    value.as_str()
                };
                let store = self.0.store.lock().unwrap();
                let res = store.set_setting(&key, &value).and_then(|()| {
                    if let (Some(mk), Some(prev)) = (clear_nav_model, prev_eff.as_deref())
                        && prev != next_eff
                    {
                        store.set_setting(mk, "")?;
                    }
                    store.settings()
                });
                match res {
                    Ok(all) => {
                        self.0.st.lock().unwrap().settings = all.clone();
                        self.emit(ServerEvent::Settings { settings: all });
                        drop(store);
                        if key == settings::MIRROR_SESSIONS {
                            self.schedule_sync();
                        }
                        if key == settings::DEFAULT_BACKEND {
                            // The banner follows the backend in use.
                            let d = self.clone();
                            tokio::spawn(async move {
                                d.check_backends().await;
                            });
                        }
                        if matches!(
                            key.as_str(),
                            nav::BACKEND_SETTING | nav::MODEL_SETTING
                        ) {
                            self.navigator_setting_changed(false);
                        } else if matches!(
                            key.as_str(),
                            nav::WORK_BACKEND_SETTING | nav::WORK_MODEL_SETTING
                        ) {
                            self.navigator_setting_changed(true);
                        }
                        Ok(vec![ack(None)])
                    }
                    Err(e) => Err(e.into()),
                }
            }
        };
        match res {
            Ok(evs) => evs,
            Err(e) => vec![ServerEvent::Error {
                req,
                code: e.code,
                message: e.message,
                thread: e.thread,
            }],
        }
    }

    /// Reads thread `id`'s transcript for a connection that opens it
    /// (`new_viewer`: it didn't have it open yet). Returns it with the
    /// blocks streaming then (that it holds no record of), and the bus
    /// position from which on the thread's transcript events and deltas
    /// build on those.
    async fn open_view(
        &self,
        id: &str,
        new_viewer: bool,
    ) -> ApiResult<(Vec<Message>, Vec<StreamingBlock>, u64)> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        // Ends after the view below exists.
        let _opening = Opening::new(self, id);
        // Transcript events are only emitted under this lock, so the
        // position read below splits them into older and newer than this
        // copy.
        let _g = self.0.refresh_lock.lock().await;
        // A thread whose session file doesn't exist yet (just started, or a
        // fork waiting for its parent) has an empty transcript.
        let messages = self.shown_view(&t).await.unwrap_or_else(|e| {
            tracing::debug!("open {id}: {e:#}");
            vec![]
        });
        let (streaming, at) = {
            let mut st = self.0.st.lock().unwrap();
            let (viewers, change) = match st.views.get_mut(id) {
                // Other connections have it open: they get what changed
                // since their copy.
                Some(v) => {
                    v.viewers += usize::from(new_viewer);
                    let change = transcript_change(id, &v.messages, &messages);
                    v.messages = messages.clone();
                    (v.viewers, change)
                }
                None => {
                    let view = View {
                        viewers: 1,
                        messages: messages.clone(),
                    };
                    st.views.insert(id.to_string(), view);
                    (1, None)
                }
            };
            tracing::debug!(
                thread = %id,
                viewers,
                messages = messages.len(),
                open_transcripts = st.views.len(),
                "transcript opened"
            );
            // Under the lock, as deltas are emitted: the position read
            // here comes after every delta in this text.
            if let Some(ev) = change {
                self.emit(ev);
            }
            let streaming = st
                .streaming
                .get(id)
                .into_iter()
                .flatten()
                .filter(|b| !messages.iter().rev().any(|m| is_record_of(m, &b.live_id)))
                .cloned()
                .collect();
            (streaming, self.0.seq.load(Ordering::Relaxed))
        };
        Ok((messages, streaming, at))
    }

    /// One connection fewer has thread `id` open; the last one to close it
    /// drops the daemon's copy of its transcript.
    fn release_view(&self, id: &str) {
        let mut st = self.0.st.lock().unwrap();
        if let Some(v) = st.views.get_mut(id) {
            v.viewers -= 1;
            let viewers = v.viewers;
            if viewers == 0 {
                st.views.remove(id);
            }
            tracing::debug!(
                thread = %id,
                viewers,
                open_transcripts = st.views.len(),
                "transcript closed"
            );
        }
    }

    /// A new session's permission mode: the one asked for, else `backend`'s
    /// setting (`inherit`: the agent's own default, no mode). Copilot's also
    /// holds its agent mode setting (`backends::copilot_mode`).
    fn default_permission_mode(&self, requested: Option<String>, backend: &str) -> Option<String> {
        if requested.as_deref() == Some("inherit") {
            return None;
        }
        requested.filter(|m| !m.is_empty()).or_else(|| {
            let mut d = self.setting(backends::permission_setting(backend));
            if backend == backends::COPILOT {
                d = backends::copilot_mode(&self.setting(settings::COPILOT_AGENT_MODE), &d);
            }
            (!d.is_empty() && d != "inherit").then_some(d)
        })
    }

    /// A new session's model or effort: the one asked for (empty: Claude
    /// Code's default), else the setting `key` (empty: the same).
    fn option_or_setting(&self, asked: Option<String>, key: &str) -> Option<String> {
        let value = asked.unwrap_or_else(|| self.setting(key));
        (!value.is_empty()).then_some(value)
    }

    pub async fn new_session(
        &self,
        cwd: &str,
        text: &str,
        attachments: &[String],
        opts: NewOptions,
    ) -> ApiResult<ThreadId> {
        let NewOptions {
            backend,
            model,
            effort,
            permission_mode,
            ultracode,
            topic,
            window,
        } = opts;
        let backend = match backend.filter(|b| !b.is_empty()) {
            Some(b) if backends::ALL.contains(&b.as_str()) => b,
            Some(b) => {
                return Err(ApiError::new(
                    ErrorCode::BadRequest,
                    format!("unknown backend {b}"),
                ));
            }
            None => self.default_backend_for(window),
        };
        let access = &self.0.cfg.access;
        let work = access.side(&backend, window);
        if !access.may_run(&backend, work) {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!(
                    "{} isn't cleared for work: a work window starts sessions on {}",
                    backends::label(&backend),
                    self.work_agents_label()
                ),
            ));
        }
        // One deleted meanwhile, or of the other side: the session starts
        // all the same, loose.
        let topic = topic.filter(|id| self.topics().iter().any(|t| t.id == *id && t.work == work));
        if !self.has_backend(&backend) {
            return Err(ApiError::new(
                ErrorCode::Backend,
                format!(
                    "the {} backend is off in this burrowd",
                    backends::label(&backend)
                ),
            ));
        }
        if let Some(problem) = self.backend_problem(&backend).await {
            return Err(ApiError::new(ErrorCode::Backend, problem));
        }
        let cwd_path = Path::new(cwd);
        if !cwd_path.is_absolute() || !cwd_path.is_dir() {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!("{cwd} is not a directory"),
            ));
        }
        check_message(text, attachments)?;
        // Before anything starts: an image that can't be read is refused.
        let prompt = build_prompt(text, attachments).await?;
        let id = ulid::Ulid::new().to_string();
        let now = now_ms();
        let model = self.option_or_setting(model, backends::model_setting(&backend));
        let t = Thread {
            id: id.clone(),
            backend: backend.clone(),
            // Copilot, Codex and Antigravity assign the id of a new session
            // themselves.
            session_id: if backends::assigns_session_ids(&backend) {
                String::new()
            } else {
                uuid::Uuid::new_v4().to_string()
            },
            cwd: cwd.to_string(),
            tree_id: id.clone(),
            parent_id: None,
            title: Some(prompt_title(text, attachments, 80)),
            title_source: TitleSource::Derived,
            color: None,
            state: ThreadState::Running,
            unread: false,
            model,
            effort: self.option_or_setting(effort, settings::DEFAULT_EFFORT),
            permission_mode: self.default_permission_mode(permission_mode, &backend),
            imported: false,
            created_at: now,
            updated_at: now,
            anchor: None,
            question: None,
            last_answer_line: None,
            pending: None,
            error: None,
            // A Claude Code mode.
            ultracode: ultracode && backend == backends::CLAUDE,
            archived: false,
            todo: false,
            visited_at: now,
            topic_set: topic.is_some(),
            topic,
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
            work,
        };
        let session_id = Some(t.session_id.clone()).filter(|s| !s.is_empty());
        self.insert_thread(t)?;
        if let Err(e) = self.spawn(&id, Launch::New, session_id).await {
            self.fail(&id, format!("{e:#}"));
            return Err(ApiError::new(ErrorCode::Backend, format!("{e:#}")));
        }
        self.start_turn(&id, &prompt)?;
        Ok(id)
    }

    /// Sends `text` with `attachments` (absolute paths) to thread `id`, or
    /// queues it behind the turn that is running, or behind the
    /// conclusions of its marked branches still to come. With `refine`, its
    /// reply becomes the branch's conclusion.
    pub async fn send_message(
        &self,
        id: &str,
        text: &str,
        attachments: &[String],
        refine: bool,
    ) -> ApiResult<()> {
        self.send_or_queue(id, text, attachments, refine, true)
            .await
    }

    /// [`Self::send_message`]; without `wait`, it doesn't wait for marked
    /// branches (sent with "Send now", or already waited).
    async fn send_or_queue(
        &self,
        id: &str,
        text: &str,
        attachments: &[String],
        refine: bool,
        wait: bool,
    ) -> ApiResult<()> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        check_message(text, attachments)?;
        if let Some(problem) = self.backend_problem(&t.backend).await {
            return Err(ApiError::new(ErrorCode::Backend, problem));
        }
        let (has_live, held) = {
            let st = self.0.st.lock().unwrap();
            let live = st.live.get(id);
            let held = st.deferred.contains_key(id)
                || live.is_some_and(|l| !l.unanswered.is_empty() || l.rewinding.is_some());
            (live.is_some(), held)
        };
        // Never queue into a running turn (SPEC §5.3: queued mid-turn messages
        // are lost on resume and would blur fork points). Hold it instead,
        // also while a live option change may still be refused.
        if t.state.is_busy() || held || (wait && self.waits_for_branches(id)) {
            self.queue_message(id, text, attachments, refine);
            return Ok(());
        }
        let prompt = self.outgoing(id, text, attachments).await?;
        if !has_live {
            if t.session_id.is_empty() {
                return Err(ApiError::new(ErrorCode::Busy, "thread has no session yet"));
            }
            self.update(id, |t| {
                t.state = ThreadState::Running;
                t.error = None;
            });
            if let Err(e) = self
                .spawn(
                    id,
                    Launch::Resume {
                        session_id: t.session_id.clone(),
                    },
                    None,
                )
                .await
            {
                self.fail(id, format!("{e:#}"));
                return Err(ApiError::new(ErrorCode::Backend, format!("{e:#}")));
            }
        }
        self.begin_turn(id, &prompt, refine || text == proto::CONCLUDE_PROMPT)
    }

    /// Edits sent prompt `uuid` of thread `id` in place (SPEC §6.2c): the
    /// agent rewinds the conversation to just before it, in the same
    /// session, then `text` is sent in its place. What followed it stays in
    /// the session file as an abandoned branch, which the transcript no
    /// longer shows. Refused while a turn runs or is about to, and when a
    /// branch starts in the part being replaced (it would lose its anchor).
    pub async fn edit_message(&self, id: &str, uuid: &str, text: &str) -> ApiResult<()> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        if !backends::can_rewind(&t.backend) {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!(
                    "{} can't rewind a conversation, so its prompts can't be edited in place",
                    backends::label(&t.backend)
                ),
            ));
        }
        if text.trim().is_empty() {
            return Err(ApiError::new(ErrorCode::BadRequest, "empty message"));
        }
        if t.session_id.is_empty() {
            return Err(ApiError::new(ErrorCode::Busy, "thread has no session yet"));
        }
        let busy = || {
            let st = self.0.st.lock().unwrap();
            turn_pending(&st, id)
                || st.threads.get(id).is_some_and(|t| !t.queued.is_empty())
                || st
                    .live
                    .get(id)
                    .is_some_and(|l| !l.unanswered.is_empty() || l.rewinding.is_some())
        };
        if busy() {
            return Err(ApiError::new(
                ErrorCode::Busy,
                "wait for the reply to finish (or stop it) before editing",
            ));
        }
        let view = self
            .read_view(&t)
            .await
            .map_err(|e| ApiError::new(ErrorCode::Backend, format!("{e:#}")))?;
        let Some(i) = view.iter().position(|m| m.uuid == uuid) else {
            if t.anchor.as_ref().is_some_and(|a| a.handover) {
                return Err(ApiError::new(
                    ErrorCode::BadRequest,
                    "that prompt went to the agent before the switch: branch from it instead",
                ));
            }
            return Err(ApiError::not_found("message"));
        };
        let msg = &view[i];
        if msg.role != Role::User || msg.kind != MessageKind::Text {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                "only your own prompts can be edited",
            ));
        }
        // A branch's first prompt belongs to its anchor: editing it branches
        // again from the parent (clients send a Checkpoint).
        let own_part = t.anchor.is_none()
            || view[..i]
                .iter()
                .any(|m| m.kind == MessageKind::Text && m.is_anchorable());
        if !own_part {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                "a branch's first message is edited as a new branch",
            ));
        }
        let replaced: HashSet<&str> = view[i..].iter().map(|m| m.uuid.as_str()).collect();
        let anchored = {
            let st = self.0.st.lock().unwrap();
            st.threads.values().any(|c| {
                c.anchor.as_ref().is_some_and(|a| {
                    a.parent_id == id && replaced.contains(a.message_uuid.as_str())
                })
            })
        };
        if anchored {
            return Err(ApiError::new(
                ErrorCode::Unanchorable,
                "a branch starts after this message; edit it as a new branch instead",
            ));
        }
        // The latest prompt shown: `claude` refuses to drop turns it can't
        // tell the user has seen.
        let last_seen = view
            .iter()
            .rev()
            .find(|m| {
                m.role == Role::User && matches!(m.kind, MessageKind::Text | MessageKind::Notice)
            })
            .map(|m| m.uuid.clone());
        let has_live = self.0.st.lock().unwrap().live.contains_key(id);
        self.update(id, |t| {
            t.state = ThreadState::Running;
            t.error = None;
        });
        if !has_live
            && let Err(e) = self
                .spawn(
                    id,
                    Launch::Resume {
                        session_id: t.session_id.clone(),
                    },
                    None,
                )
                .await
        {
            self.fail(id, format!("{e:#}"));
            return Err(ApiError::new(ErrorCode::Backend, format!("{e:#}")));
        }
        let (control, generation) = {
            let st = self.0.st.lock().unwrap();
            let live = st
                .live
                .get(id)
                .ok_or_else(|| ApiError::new(ErrorCode::Backend, "no live session"))?;
            (live.control.clone(), live.generation)
        };
        let request_id = match control.rewind(uuid, last_seen.as_deref()) {
            Ok(r) => r,
            Err(e) => {
                self.update(id, |t| t.state = ThreadState::Idle);
                return Err(ApiError::new(ErrorCode::Backend, format!("{e:#}")));
            }
        };
        if let Some(l) = self.0.st.lock().unwrap().live.get_mut(id) {
            l.rewinding = Some((request_id.clone(), text.to_string()));
            l.last_activity = Instant::now();
        }
        let weak = Arc::downgrade(&self.0);
        let id = id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(OPTION_ANSWER_TIMEOUT).await;
            if let Some(inner) = weak.upgrade() {
                Daemon(inner)
                    .rewind_overdue(&id, generation, &request_id)
                    .await;
            }
        });
        Ok(())
    }

    /// `claude` answered an edit's rewind: send the edited prompt, or put
    /// the thread back as it was and say why.
    async fn rewind_answered(&self, id: &str, request_id: &str, error: Option<String>) {
        let text = {
            let mut st = self.0.st.lock().unwrap();
            let Some(live) = st.live.get_mut(id) else {
                return;
            };
            if live.rewinding.as_ref().is_none_or(|(r, _)| r != request_id) {
                return;
            }
            live.rewinding.take().map(|(_, text)| text)
        };
        let Some(text) = text else { return };
        match error {
            None => {
                if let Err(e) = self.start_turn(id, &Prompt::text(text)) {
                    self.fail(id, e.message);
                }
            }
            Some(error) => {
                tracing::warn!(thread = %id, "agent refused to rewind ({request_id}): {error}");
                self.update(id, |t| t.state = ThreadState::Idle);
                self.tell(
                    id,
                    format!("Could not edit the message: Claude Code refused to rewind ({error})."),
                );
                self.deliver_held(id).await;
            }
        }
    }

    /// `claude` hasn't answered a rewind in time: stop it (the conversation
    /// may or may not be rewound) and leave the thread as the file says.
    async fn rewind_overdue(&self, id: &str, generation: u64, request_id: &str) {
        let control = {
            let mut st = self.0.st.lock().unwrap();
            let overdue = st.live.get(id).is_some_and(|l| {
                l.generation == generation
                    && l.rewinding.as_ref().is_some_and(|(r, _)| r == request_id)
            });
            if !overdue {
                return;
            }
            st.live.remove(id).map(|l| l.control)
        };
        if let Some(c) = control {
            c.shutdown();
        }
        tracing::warn!(thread = %id, "agent did not answer a rewind; stopped it");
        self.update(id, |t| t.state = ThreadState::Idle);
        self.tell(
            id,
            "Could not edit the message: Claude Code did not answer in time.".into(),
        );
        let _ = self.refresh(id).await;
        self.deliver_held(id).await;
    }

    /// Validates `backend` as a target for continuing or branching onto
    /// another agent: known, cleared for `work`, offered here, and healthy.
    async fn check_target_backend(&self, backend: &str, work: bool) -> ApiResult<()> {
        if !backends::ALL.contains(&backend) {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!("unknown backend {backend}"),
            ));
        }
        if !self.0.cfg.access.may_run(backend, work) {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!(
                    "{} isn't cleared for work sessions: this one can go on with {}",
                    backends::label(backend),
                    self.work_agents_label()
                ),
            ));
        }
        if !self.offers(backend) {
            return Err(ApiError::new(
                ErrorCode::Backend,
                format!("{} isn't available here", backends::label(backend)),
            ));
        }
        if let Some(problem) = self.backend_problem(backend).await {
            return Err(ApiError::new(ErrorCode::Backend, problem));
        }
        Ok(())
    }

    /// Branches from passage `start..end` (`quote`) of message
    /// `message_uuid` with `question` and its `attachments`. When
    /// `opts.backend` names a different agent from the parent's, starts a
    /// new session on that agent with a handover of the conversation up to
    /// that turn, keeping the parent untouched.
    pub async fn fork(
        &self,
        parent_id: &str,
        message_uuid: &str,
        (start, end, quote): (usize, usize, &str),
        question: &str,
        attachments: &[String],
        opts: SwitchOptions,
    ) -> ApiResult<ThreadId> {
        let parent = self
            .thread(parent_id)
            .ok_or_else(|| ApiError::not_found("parent thread"))?;
        if parent.session_id.is_empty() {
            return Err(ApiError::new(ErrorCode::Busy, "parent has no session yet"));
        }
        if question.trim().is_empty() {
            return Err(ApiError::new(ErrorCode::BadRequest, "empty question"));
        }
        let target_backend = opts
            .backend
            .as_deref()
            .filter(|b| !b.is_empty())
            .unwrap_or(&parent.backend);
        let cross_agent = target_backend != parent.backend;
        let custom_opts = opts.backend.as_deref().is_some_and(|b| !b.is_empty());
        if custom_opts {
            self.check_target_backend(target_backend, parent.work)
                .await?;
        } else if let Some(problem) = self.backend_problem(&parent.backend).await {
            return Err(ApiError::new(ErrorCode::Backend, problem));
        }
        check_attachments(attachments)?;
        let parsed = self
            .read_parsed(&parent)
            .await
            .map_err(|e| ApiError::new(ErrorCode::Backend, format!("{e:#}")))?;
        let view = self.view_from(&parent, &parsed);
        let msg = view
            .iter()
            .find(|m| m.uuid == message_uuid)
            .ok_or_else(|| ApiError::not_found("message"))?;
        if let Some(why) = msg.unanchorable {
            let text = match why {
                proto::Unanchorable::PreCompact => ForkError::PreCompact.to_string(),
                proto::Unanchorable::MidTurn => ForkError::MidTurn.to_string(),
                proto::Unanchorable::NotText => ForkError::NotText.to_string(),
            };
            return Err(ApiError::new(ErrorCode::Unanchorable, text));
        }
        let src = msg.markdown.as_str();
        let valid = start < end
            && end <= src.len()
            && src.is_char_boundary(start)
            && src.is_char_boundary(end);
        if !valid || &src[start..end] != quote {
            return Err(ApiError::new(
                ErrorCode::QuoteMismatch,
                "the selection does not match the message source at those offsets",
            ));
        }
        // One thread per passage; overlapping selections are refused (D11).
        let overlapping = {
            let st = self.0.st.lock().unwrap();
            st.threads
                .values()
                .find(|t| {
                    t.anchor.as_ref().is_some_and(|a| {
                        a.parent_id == parent_id && a.overlaps(message_uuid, start, end)
                    })
                })
                .map(|t| t.id.clone())
        };
        if let Some(existing) = overlapping {
            return Err(ApiError {
                code: ErrorCode::Overlap,
                message: "overlaps an existing branch".into(),
                thread: Some(existing),
            });
        }
        let parent_running = {
            let st = self.0.st.lock().unwrap();
            st.live.get(parent_id).is_some_and(|l| l.turn_running)
                || st.deferred.contains_key(parent_id)
        };
        // Cut point fixed now (SPEC §5.3), or at the end of the running turn.
        let point = parsed
            .fork_point(message_uuid, parent_running)
            .map_err(|e| match e {
                ForkError::NotFound(_) => ApiError::not_found("message"),
                other => ApiError::new(ErrorCode::Unanchorable, other.to_string()),
            })?;
        let fork_at = match &point {
            ForkPoint::At(u) => Some(u.clone()),
            ForkPoint::AfterRunningTurn => None,
        };
        let (prefix, suffix) = context(src, start, end);
        let id = ulid::Ulid::new().to_string();
        let now = now_ms();
        let child = Thread {
            id: id.clone(),
            backend: target_backend.to_string(),
            session_id: if cross_agent && backends::assigns_session_ids(target_backend) {
                String::new()
            } else {
                uuid::Uuid::new_v4().to_string()
            },
            cwd: parent.cwd.clone(),
            workspace: parent.workspace.clone(),
            plan: Vec::new(),
            context: None,
            efforts: Vec::new(),
            tree_id: parent.tree_id.clone(),
            parent_id: Some(parent_id.to_string()),
            title: Some(excerpt(quote, 60)),
            title_source: TitleSource::Derived,
            color: None,
            state: ThreadState::Running,
            unread: false,
            model: if custom_opts {
                self.option_or_setting(opts.model, backends::model_setting(target_backend))
            } else {
                parent.model.clone()
            },
            effort: if custom_opts {
                self.option_or_setting(opts.effort, settings::DEFAULT_EFFORT)
            } else {
                parent.effort.clone()
            },
            // Same-agent forks inherit the parent's permission mode (D10);
            // a switched agent uses the chosen mode or its own default.
            permission_mode: if custom_opts {
                self.default_permission_mode(opts.permission_mode, target_backend)
            } else {
                parent.permission_mode.clone()
            },
            imported: false,
            created_at: now,
            updated_at: now,
            anchor: Some(Anchor {
                parent_id: parent_id.to_string(),
                message_uuid: message_uuid.to_string(),
                fork_at_uuid: fork_at.clone(),
                start,
                end,
                quote: quote.to_string(),
                prefix,
                suffix,
                checkpoint: false,
                handover: false,
            }),
            question: Some(question.to_string()),
            last_answer_line: None,
            pending: None,
            error: None,
            ultracode: if custom_opts {
                opts.ultracode && target_backend == backends::CLAUDE
            } else {
                parent.ultracode
            },
            work: parent.work,
            archived: false,
            todo: false,
            visited_at: now,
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
        };
        let child_session = child.session_id.clone();
        let prompt = proto::with_note(
            conclusions::PASSAGE_RULE,
            &proto::fork_prompt(quote, question),
        );
        match fork_at {
            Some(at) => {
                self.insert_thread(child)?;
                if cross_agent {
                    self.launch_handover(&id, &parent, message_uuid, &prompt, attachments)
                        .await;
                } else {
                    self.launch_fork(
                        &id,
                        &parent.session_id,
                        &at,
                        &child_session,
                        (&prompt, attachments),
                    )
                    .await;
                }
            }
            None => {
                let wait = Deferred {
                    prompt,
                    attachments: attachments.to_vec(),
                    latest: false,
                };
                self.insert_deferred(child, wait).await?;
            }
        }
        Ok(id)
    }

    /// Carries thread `parent_id` on with `backend` (SPEC: docs/PROFILES.md
    /// step 4): a new session of that agent in the parent's folder, a branch
    /// after the parent's latest reply, whose first message says where
    /// things stand ([`handover::context`]) and then `text`.
    pub async fn continue_on(
        &self,
        parent_id: &str,
        backend: &str,
        text: &str,
        attachments: &[String],
        opts: SwitchOptions,
    ) -> ApiResult<ThreadId> {
        let parent = self
            .thread(parent_id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        self.check_target_backend(backend, parent.work).await?;
        if turn_pending(&self.0.st.lock().unwrap(), parent_id) {
            return Err(ApiError::new(
                ErrorCode::Busy,
                "its turn is still running: stop it first",
            ));
        }
        check_attachments(attachments)?;
        // All of it, from before earlier switches too.
        let view = self
            .shown_view(&parent)
            .await
            .map_err(|e| ApiError::new(ErrorCode::Backend, format!("{e:#}")))?;
        let at = latest_text(&view).map(|m| m.uuid.clone());
        let question = match text.trim() {
            "" => format!(
                "Carry on where {} left off.",
                backends::label(&parent.backend)
            ),
            t => t.to_string(),
        };
        let context = handover::context(&parent, &view, self.0.cfg.mcp_command.is_some());
        let prompt =
            build_prompt(&proto::handover_prompt(&context, &question), attachments).await?;
        let id = ulid::Ulid::new().to_string();
        let now = now_ms();
        let child = Thread {
            id: id.clone(),
            backend: backend.to_string(),
            session_id: if backends::assigns_session_ids(backend) {
                String::new()
            } else {
                uuid::Uuid::new_v4().to_string()
            },
            cwd: parent.cwd.clone(),
            workspace: parent.workspace.clone(),
            tree_id: parent.tree_id.clone(),
            parent_id: Some(parent_id.to_string()),
            // What the user asked, else what the old session was about.
            title: Some(match text.trim() {
                "" => excerpt(parent.title.as_deref().unwrap_or("Continued"), 60),
                t => prompt_title(t, attachments, 60),
            }),
            title_source: TitleSource::Derived,
            color: None,
            state: ThreadState::Running,
            unread: false,
            model: self.option_or_setting(opts.model, backends::model_setting(backend)),
            effort: self.option_or_setting(opts.effort, settings::DEFAULT_EFFORT),
            permission_mode: self.default_permission_mode(opts.permission_mode, backend),
            imported: false,
            created_at: now,
            updated_at: now,
            anchor: Some(Anchor {
                parent_id: parent_id.to_string(),
                message_uuid: at.clone().unwrap_or_default(),
                fork_at_uuid: Some(at.unwrap_or_default()),
                start: 0,
                end: 0,
                quote: String::new(),
                prefix: String::new(),
                suffix: String::new(),
                checkpoint: true,
                handover: true,
            }),
            question: Some(question),
            last_answer_line: None,
            pending: None,
            error: None,
            ultracode: opts.ultracode && backend == backends::CLAUDE,
            work: parent.work,
            archived: false,
            todo: false,
            visited_at: now,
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
            plan: Vec::new(),
            context: None,
            efforts: Vec::new(),
        };
        let session_id = Some(child.session_id.clone()).filter(|s| !s.is_empty());
        self.insert_thread(child)?;
        if let Err(e) = self.spawn(&id, Launch::New, session_id).await {
            self.fail(&id, format!("{e:#}"));
            return Err(ApiError::new(ErrorCode::Backend, format!("{e:#}")));
        }
        self.start_turn(&id, &prompt)?;
        Ok(id)
    }

    /// Checkpoint branch: forks `parent_id` at the end of a turn (the turn
    /// of message `at`, or the latest one) with no highlighted passage; the
    /// parent is left as it is. Any number of checkpoints may share a turn.
    ///
    /// When `opts.backend` names a different agent from the parent's, starts
    /// a new session on that agent with a handover of the conversation up to
    /// that turn, keeping the parent untouched.
    pub async fn checkpoint(
        &self,
        parent_id: &str,
        at: Option<&str>,
        question: &str,
        attachments: &[String],
        opts: SwitchOptions,
    ) -> ApiResult<ThreadId> {
        let parent = self
            .thread(parent_id)
            .ok_or_else(|| ApiError::not_found("parent thread"))?;
        if parent.session_id.is_empty() {
            return Err(ApiError::new(ErrorCode::Busy, "parent has no session yet"));
        }
        check_message(question, attachments)?;
        let target_backend = opts
            .backend
            .as_deref()
            .filter(|b| !b.is_empty())
            .unwrap_or(&parent.backend);
        let cross_agent = target_backend != parent.backend;
        let custom_opts = opts.backend.as_deref().is_some_and(|b| !b.is_empty());
        if custom_opts {
            self.check_target_backend(target_backend, parent.work)
                .await?;
        }
        let latest = at.is_none() && turn_pending(&self.0.st.lock().unwrap(), parent_id);
        let (message_uuid, fork_at) = if latest {
            (String::new(), None)
        } else {
            let parsed = self
                .read_parsed(&parent)
                .await
                .map_err(|e| ApiError::new(ErrorCode::Backend, format!("{e:#}")))?;
            let view = self.view_from(&parent, &parsed);
            let msg = match at {
                Some(u) => view
                    .iter()
                    .find(|m| m.uuid == u)
                    .ok_or_else(|| ApiError::not_found("message"))?,
                None => latest_text(&view).ok_or_else(|| {
                    ApiError::new(ErrorCode::Unanchorable, "nothing to branch from yet")
                })?,
            };
            let parent_running = {
                let st = self.0.st.lock().unwrap();
                st.live.get(parent_id).is_some_and(|l| l.turn_running)
                    || st.deferred.contains_key(parent_id)
            };
            let point = parsed
                .fork_point(&msg.uuid, parent_running)
                .map_err(|e| match e {
                    ForkError::NotFound(_) => ApiError::not_found("message"),
                    other => ApiError::new(ErrorCode::Unanchorable, other.to_string()),
                })?;
            let fork_at = match point {
                ForkPoint::At(u) => Some(u),
                ForkPoint::AfterRunningTurn => None,
            };
            (msg.uuid.clone(), fork_at)
        };
        let id = ulid::Ulid::new().to_string();
        let now = now_ms();
        let child = Thread {
            id: id.clone(),
            backend: target_backend.to_string(),
            session_id: if cross_agent && backends::assigns_session_ids(target_backend) {
                String::new()
            } else {
                uuid::Uuid::new_v4().to_string()
            },
            cwd: parent.cwd.clone(),
            workspace: parent.workspace.clone(),
            plan: Vec::new(),
            context: None,
            efforts: Vec::new(),
            tree_id: parent.tree_id.clone(),
            parent_id: Some(parent_id.to_string()),
            title: Some(prompt_title(question, attachments, 60)),
            title_source: TitleSource::Derived,
            color: None,
            state: ThreadState::Running,
            unread: false,
            model: if custom_opts {
                self.option_or_setting(opts.model, backends::model_setting(target_backend))
            } else {
                parent.model.clone()
            },
            effort: if custom_opts {
                self.option_or_setting(opts.effort, settings::DEFAULT_EFFORT)
            } else {
                parent.effort.clone()
            },
            permission_mode: if custom_opts {
                self.default_permission_mode(opts.permission_mode, target_backend)
            } else {
                parent.permission_mode.clone()
            },
            imported: false,
            created_at: now,
            updated_at: now,
            anchor: Some(Anchor {
                parent_id: parent_id.to_string(),
                message_uuid: message_uuid.clone(),
                fork_at_uuid: fork_at.clone(),
                start: 0,
                end: 0,
                quote: String::new(),
                prefix: String::new(),
                suffix: String::new(),
                checkpoint: true,
                handover: false,
            }),
            question: Some(question.to_string()),
            last_answer_line: None,
            pending: None,
            error: None,
            ultracode: if custom_opts {
                opts.ultracode && target_backend == backends::CLAUDE
            } else {
                parent.ultracode
            },
            work: parent.work,
            archived: false,
            todo: false,
            visited_at: now,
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
        };
        let child_session = child.session_id.clone();
        let prompt = proto::with_note(conclusions::CHECKPOINT_RULE, question);
        match fork_at {
            Some(at) => {
                self.insert_thread(child)?;
                if cross_agent {
                    self.launch_handover(&id, &parent, &message_uuid, &prompt, attachments)
                        .await;
                } else {
                    self.launch_fork(
                        &id,
                        &parent.session_id,
                        &at,
                        &child_session,
                        (&prompt, attachments),
                    )
                    .await;
                }
            }
            None => {
                let wait = Deferred {
                    prompt,
                    attachments: attachments.to_vec(),
                    latest,
                };
                self.insert_deferred(child, wait).await?;
            }
        }
        Ok(id)
    }

    /// `send_message`, boxed with an explicit `Send` to break the async
    /// recursion finish_turn → send_message → spawn → event pump → finish_turn.
    fn resume_and_send<'a>(
        &'a self,
        id: &'a str,
        text: &'a str,
        attachments: &'a [String],
        refine: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ApiResult<()>> + Send + 'a>> {
        Box::pin(async move {
            self.send_or_queue(id, text, attachments, refine, false)
                .await
        })
    }

    /// Boxed (with an explicit `Send`) to break the async recursion
    /// spawn → event pump → deferred fork → spawn.
    fn launch_fork<'a>(
        &'a self,
        child: &'a str,
        parent_session: &'a str,
        at: &'a str,
        child_session: &'a str,
        (text, attachments): (&'a str, &'a [String]),
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let prompt = match build_prompt(text, attachments).await {
                Ok(p) => p,
                Err(e) => return self.fail(child, e.message),
            };
            let launch = Launch::Fork {
                parent_session_id: parent_session.to_string(),
                at_uuid: at.to_string(),
            };
            match self
                .spawn(child, launch, Some(child_session.to_string()))
                .await
            {
                Ok(()) => {
                    if let Err(e) = self.start_turn(child, &prompt) {
                        self.fail(child, e.message);
                    }
                }
                Err(e) => self.fail(child, format!("{e:#}")),
            }
        })
    }

    /// Launches a cross-agent branch: a new session on `child`'s backend,
    /// seeded with a handover of `parent`'s shown conversation up through
    /// `message_uuid`'s turn followed by `body` (the branch rule and user's
    /// question/quote). Boxed like [`Self::launch_fork`] to break async
    /// recursion through deferred forks.
    fn launch_handover<'a>(
        &'a self,
        child: &'a str,
        parent: &'a Thread,
        message_uuid: &'a str,
        body: &'a str,
        attachments: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let full_view = match self.shown_view(parent).await {
                Ok(v) => v,
                Err(e) => {
                    return self.fail(child, format!("could not read the parent transcript: {e:#}"));
                }
            };
            let sliced = view_up_to_turn(&full_view, message_uuid);
            let ctx = handover::branch_context(parent, sliced, self.0.cfg.mcp_command.is_some());
            let prompt = match build_prompt(&proto::handover_prompt(&ctx, body), attachments).await
            {
                Ok(p) => p,
                Err(e) => return self.fail(child, e.message),
            };
            let session_id = self
                .thread(child)
                .map(|t| t.session_id)
                .filter(|s| !s.is_empty());
            match self.spawn(child, Launch::New, session_id).await {
                Ok(()) => {
                    if let Err(e) = self.start_turn(child, &prompt) {
                        self.fail(child, e.message);
                    }
                }
                Err(e) => self.fail(child, format!("{e:#}")),
            }
        })
    }

    /// Starts the forks waiting for `parent`'s turn to end, now that it has
    /// (or never will). Each is taken off the waiting list before it starts,
    /// so none starts twice (two calls at once) or after being cancelled.
    async fn start_deferred_forks(&self, parent_id: &str) {
        let (waiting, any_latest) = {
            let st = self.0.st.lock().unwrap();
            let waiting: Vec<ThreadId> = st
                .deferred
                .keys()
                .filter(|child| {
                    st.threads
                        .get(*child)
                        .and_then(|t| t.anchor.as_ref())
                        .is_some_and(|a| a.parent_id == parent_id)
                })
                .cloned()
                .collect();
            let any_latest = waiting.iter().any(|c| st.deferred[c].latest);
            (waiting, any_latest)
        };
        if waiting.is_empty() {
            return;
        }
        let Some(parent) = self.thread(parent_id) else {
            return;
        };
        let parsed = self.read_parsed(&parent).await;
        // Where checkpoints at the end of the parent's latest turn go.
        let latest = match &parsed {
            Ok(p) if any_latest => latest_text(&self.view_from(&parent, p)).map(|m| m.uuid.clone()),
            _ => None,
        };
        for child_id in waiting {
            let Some(wait) = self.0.st.lock().unwrap().deferred.remove(&child_id) else {
                continue;
            };
            let Some(child) = self.thread(&child_id) else {
                continue;
            };
            let parsed = match &parsed {
                Ok(p) => p,
                Err(e) => {
                    self.fail(
                        &child_id,
                        format!("could not read the parent transcript: {e:#}"),
                    );
                    continue;
                }
            };
            let message_uuid = match (wait.latest, &latest) {
                (false, _) => child.anchor.as_ref().unwrap().message_uuid.clone(),
                (true, Some(u)) => u.clone(),
                (true, None) => {
                    self.fail(&child_id, "The parent has nothing to branch from.".into());
                    continue;
                }
            };
            match parsed.fork_point(&message_uuid, false) {
                Ok(ForkPoint::At(at)) => {
                    let stored =
                        self.0
                            .store
                            .lock()
                            .unwrap()
                            .set_fork_point(&child_id, &message_uuid, &at);
                    if let Err(e) = stored {
                        tracing::error!("persist fork point: {e:#}");
                    }
                    self.update(&child_id, |t| {
                        if let Some(a) = t.anchor.as_mut() {
                            a.message_uuid = message_uuid.clone();
                            a.fork_at_uuid = Some(at.clone());
                        }
                    });
                    if child.backend != parent.backend {
                        self.launch_handover(
                            &child_id,
                            &parent,
                            &message_uuid,
                            &wait.prompt,
                            &wait.attachments,
                        )
                        .await;
                    } else {
                        self.launch_fork(
                            &child_id,
                            &parent.session_id,
                            &at,
                            &child.session_id,
                            (&wait.prompt, &wait.attachments),
                        )
                        .await;
                    }
                }
                Ok(ForkPoint::AfterRunningTurn) => {
                    unreachable!("asked with last_turn_running = false")
                }
                Err(e) => self.fail(&child_id, e.to_string()),
            }
        }
    }

    /// Adds `text` to the thread's queue, to go out when its turn ends.
    fn queue_message(&self, id: &str, text: &str, attachments: &[String], refine: bool) {
        let mut st = self.0.st.lock().unwrap();
        st.next_queued += 1;
        let entry = QueuedMessage {
            id: format!("q{}", st.next_queued),
            text: text.to_string(),
            attachments: attachments.to_vec(),
            refine,
            skip_wait: false,
        };
        if let Some(t) = st.threads.get_mut(id) {
            t.queued.push(entry);
            // Under the lock, so queue changes go out in the order they're made.
            self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
        }
    }

    /// Takes the thread's queued messages out (all of them, or the one
    /// `which` picks), telling clients. Not persisted: the queue isn't.
    fn take_queued(&self, id: &str, which: impl Fn(&QueuedMessage) -> bool) -> Vec<QueuedMessage> {
        let mut st = self.0.st.lock().unwrap();
        let Some(t) = st.threads.get_mut(id) else {
            return Vec::new();
        };
        let (taken, kept) = std::mem::take(&mut t.queued).into_iter().partition(which);
        t.queued = kept;
        if !taken.is_empty() {
            self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
        }
        taken
    }

    /// Cancels queued message `queued_id` (or takes it back for editing).
    pub fn remove_queued(&self, id: &str, queued_id: &str) -> ApiResult<()> {
        if self.thread(id).is_none() {
            return Err(ApiError::not_found("thread"));
        }
        if self.take_queued(id, |q| q.id == queued_id).is_empty() {
            return Err(ApiError::not_found("queued message (already sent?)"));
        }
        Ok(())
    }

    /// Sends queued message `queued_id` now. When the running agent can
    /// take it into its turn ([`Thread::steerable`]), it leaves the queue
    /// and is steered in: the turn goes on, and the transcript shows it
    /// once the agent records it. Otherwise (or when the agent refuses it)
    /// the turn is cut short: it moves to the front of the queue and the
    /// turn is stopped (an interrupt that keeps the queue), so
    /// [`Self::deliver_held`] sends it as the turn ends. With no turn
    /// running (the thread is held by something else), it just goes out
    /// first once that clears.
    pub async fn send_queued_now(&self, id: &str, queued_id: &str) -> ApiResult<()> {
        // Waiting for marked branches, not for a turn: out now, without them.
        let unblocked = {
            let mut st = self.0.st.lock().unwrap();
            let running = turn_pending(&st, id);
            let waiting = !running && waits_for_branches(&st, id);
            match st.threads.get_mut(id) {
                Some(t) if waiting => {
                    let Some(pos) = t.queued.iter().position(|q| q.id == queued_id) else {
                        return Err(ApiError::not_found("queued message (already sent?)"));
                    };
                    let mut entry = t.queued.remove(pos);
                    entry.skip_wait = true;
                    t.queued.insert(0, entry);
                    self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
                    true
                }
                _ => false,
            }
        };
        if unblocked {
            self.deliver_held(id).await;
            return Ok(());
        }
        let steer = {
            let mut st = self.0.st.lock().unwrap();
            // Not while option answers are out: one may restart the process.
            let control = st
                .live
                .get(id)
                .filter(|l| {
                    l.turn_running
                        && l.unanswered.is_empty()
                        && l.rewinding.is_none()
                        && l.control.can_steer()
                })
                .map(|l| l.control.clone());
            let Some(t) = st.threads.get_mut(id) else {
                return Err(ApiError::not_found("thread"));
            };
            let Some(pos) = t.queued.iter().position(|q| q.id == queued_id) else {
                return Err(ApiError::not_found("queued message (already sent?)"));
            };
            control.map(|c| {
                let entry = t.queued.remove(pos);
                // Under the lock, so queue changes go out in the order they're made.
                self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
                (c, entry)
            })
        };
        if let Some((control, entry)) = steer {
            let steered = match build_prompt(&entry.text, &entry.attachments).await {
                Ok(prompt) => control.steer(&prompt).await.map_err(|e| format!("{e:#}")),
                Err(e) => Err(e.message),
            };
            match steered {
                Ok(()) => {
                    if let Some(l) = self.0.st.lock().unwrap().live.get_mut(id) {
                        l.last_activity = Instant::now();
                    }
                    return Ok(());
                }
                Err(e) => {
                    tracing::info!(thread = %id, "steering refused ({e}): stopping the turn instead");
                    let mut st = self.0.st.lock().unwrap();
                    if let Some(t) = st.threads.get_mut(id) {
                        t.queued.insert(0, entry);
                        self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
                    }
                }
            }
        }
        self.cut_turn_for(id, queued_id).await
    }

    /// Moves queued message `queued_id` to the front of the queue and stops
    /// the running turn, so it goes out next; sends it at once when the
    /// turn has already ended (and nothing else holds the thread).
    async fn cut_turn_for(&self, id: &str, queued_id: &str) -> ApiResult<()> {
        let (control, idle) = {
            let mut st = self.0.st.lock().unwrap();
            let Some(t) = st.threads.get_mut(id) else {
                return Err(ApiError::not_found("thread"));
            };
            let Some(pos) = t.queued.iter().position(|q| q.id == queued_id) else {
                return Err(ApiError::not_found("queued message (already sent?)"));
            };
            let entry = t.queued.remove(pos);
            t.queued.insert(0, entry);
            // Under the lock, so queue changes go out in the order they're made.
            self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
            let live = st.live.get(id);
            let control = live.filter(|l| l.turn_running).map(|l| l.control.clone());
            let idle = live.is_some_and(|l| !l.turn_running);
            if control.is_some() {
                st.interrupting.insert(id.to_string());
            }
            (control, idle)
        };
        if let Some(c) = control {
            c.interrupt()
                .map_err(|e| ApiError::new(ErrorCode::Backend, format!("{e:#}")))?;
        } else if idle {
            // The turn ended while the agent was asked to steer.
            self.deliver_held(id).await;
        }
        Ok(())
    }

    pub fn interrupt(&self, id: &str) -> ApiResult<()> {
        if self.thread(id).is_none() {
            return Err(ApiError::not_found("thread"));
        }
        self.take_queued(id, |_| true);
        let (was_deferred, control) = {
            let mut st = self.0.st.lock().unwrap();
            let was_deferred = st.deferred.remove(id).is_some();
            let control = st
                .live
                .get(id)
                .filter(|l| l.turn_running)
                .map(|l| l.control.clone());
            if control.is_some() {
                st.interrupting.insert(id.to_string());
            }
            (was_deferred, control)
        };
        if was_deferred {
            self.fail(id, "Cancelled before the fork started.".into());
        }
        if let Some(c) = control {
            c.interrupt()
                .map_err(|e| ApiError::new(ErrorCode::Backend, format!("{e:#}")))?;
        }
        Ok(())
    }

    /// Stops one of the thread's running tasks (a subagent, a background
    /// command), leaving its turn and other tasks running. The task's end
    /// arrives as its agent reports it.
    pub fn stop_task(&self, id: &str, task: &str) -> ApiResult<()> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        if !proto::backends::can_stop_task(&t.backend) {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                "this agent can't stop one of its tasks".to_string(),
            ));
        }
        let control = self
            .0
            .st
            .lock()
            .unwrap()
            .live
            .get(id)
            .map(|l| l.control.clone())
            .ok_or_else(|| ApiError::not_found("running task"))?;
        control
            .stop_task(task)
            .map_err(|e| ApiError::new(ErrorCode::Backend, format!("{e:#}")))
    }

    pub fn answer_permission(
        &self,
        id: &str,
        req_id: &str,
        allow: bool,
        updated_input: Option<serde_json::Value>,
        message: Option<String>,
    ) -> ApiResult<()> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        let pending = t
            .pending
            .clone()
            .filter(|p| p.id == req_id)
            .or_else(|| {
                let st = self.0.st.lock().unwrap();
                st.asks.get(id)?.iter().find(|p| p.id == req_id).cloned()
            })
            .ok_or_else(|| ApiError::not_found("permission request"))?;
        let control = self
            .0
            .st
            .lock()
            .unwrap()
            .live
            .get(id)
            .map(|l| l.control.clone())
            .ok_or_else(|| ApiError::not_found("live session"))?;
        let answer = if allow {
            PermissionAnswer::Allow {
                updated_input: updated_input.unwrap_or(pending.input),
            }
        } else {
            PermissionAnswer::Deny {
                message: message.unwrap_or_else(|| "The user denied this tool call.".into()),
            }
        };
        control
            .answer_permission(req_id, answer)
            .map_err(|e| ApiError::new(ErrorCode::Backend, format!("{e:#}")))?;
        self.resolve_ask(id, req_id);
        Ok(())
    }

    fn color_context(&self, id: &str) -> (Vec<String>, Vec<String>) {
        let st = self.0.st.lock().unwrap();
        let Some(t) = st.threads.get(id) else {
            return (vec![], vec![]);
        };
        let mut avoid = Vec::new();
        if let Some(p) = t.parent_id.as_ref().and_then(|p| st.threads.get(p)) {
            avoid.extend(p.color.clone());
        }
        for s in st.threads.values() {
            if s.id != t.id && s.parent_id == t.parent_id && s.tree_id == t.tree_id {
                avoid.extend(s.color.clone());
            }
        }
        let tree: Vec<String> = st
            .threads
            .values()
            .filter(|s| s.tree_id == t.tree_id && s.id != t.id)
            .filter_map(|s| s.color.clone())
            .collect();
        (avoid, tree)
    }

    fn pick_color(&self, id: &str, reroll_from: Option<&str>) -> &'static str {
        use rand::Rng;
        let (avoid, tree) = self.color_context(id);
        let avoid: Vec<&str> = avoid.iter().map(String::as_str).collect();
        let tree: Vec<&str> = tree.iter().map(String::as_str).collect();
        let mut rng = rand::thread_rng();
        let rand_index = |n: usize| rng.gen_range(0..n);
        match reroll_from {
            Some(cur) => palette::reroll_color(Some(cur), &avoid, &tree, rand_index),
            None => palette::assign_color(&avoid, &tree, rand_index),
        }
    }

    pub fn reroll_color(&self, id: &str) -> ApiResult<()> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        let c = self.pick_color(id, t.color.as_deref());
        self.amend(id, |t| t.color = Some(c.to_string()));
        Ok(())
    }

    // ------------------------------------------------------------ processes

    fn mcp_config(&self, id: &str) -> Option<PathBuf> {
        let cmd = self.0.cfg.mcp_command.as_ref()?;
        let mut args = vec![
            "mcp".to_string(),
            "--thread".into(),
            id.to_string(),
            "--data-dir".into(),
            self.0.cfg.data_dir.display().to_string(),
        ];
        // The adapter's: made absolute, as the server runs in the session's cwd.
        if let Some(cd) = &self.0.adapter.cfg.config_dir {
            args.extend(["--claude-config-dir".into(), cd.display().to_string()]);
        }
        if let Some(h) = self.0.cfg.copilot.as_ref().and_then(|c| c.home.as_ref()) {
            args.extend(["--copilot-home".into(), h.display().to_string()]);
        }
        if let Some(h) = self.0.cfg.codex.as_ref().and_then(|c| c.home.as_ref()) {
            args.extend(["--codex-home".into(), h.display().to_string()]);
        }
        if let Some(h) = self
            .0
            .cfg
            .antigravity
            .as_ref()
            .and_then(|c| c.home.as_ref())
        {
            args.extend(["--gemini-home".into(), h.display().to_string()]);
        }
        if let Some(d) = self
            .0
            .cfg
            .opencode
            .as_ref()
            .and_then(|c| c.data_dir.as_ref())
        {
            args.extend(["--opencode-data-dir".into(), d.display().to_string()]);
        }
        let cfg = serde_json::json!({
            "mcpServers": { "burrow": { "type": "stdio", "command": cmd, "args": args } }
        });
        let path = self.0.cfg.data_dir.join("mcp").join(format!("{id}.json"));
        std::fs::write(&path, serde_json::to_vec_pretty(&cfg).ok()?).ok()?;
        Some(path)
    }

    async fn spawn(
        &self,
        id: &str,
        launch: Launch,
        session_id: Option<String>,
    ) -> anyhow::Result<()> {
        let t = self.thread(id).context("thread vanished")?;
        let opts = RunOpts {
            model: t.model.clone(),
            effort: t.effort.clone(),
            permission_mode: t.permission_mode.clone(),
            mcp_configs: self.mcp_config(id).into_iter().collect(),
            no_persist: false,
            session_id,
            ultracode: t.ultracode,
            add_dirs: vec![self.0.uploads.clone()],
        };
        let live = self
            .agent(&t.backend)?
            .launch(Path::new(&t.cwd), launch, opts)
            .await?;
        // An id the agent picked (a new Copilot or Codex session): known now, before
        // anything reads the thread's transcript or mirrors its session.
        if !live.session_id.is_empty() && live.session_id != t.session_id {
            self.amend(id, |t| t.session_id = live.session_id.clone());
        }
        let generation = {
            let mut st = self.0.st.lock().unwrap();
            st.next_generation += 1;
            let generation = st.next_generation;
            st.live.insert(
                id.to_string(),
                Live {
                    generation,
                    control: live.control.clone(),
                    turn_running: false,
                    last_activity: Instant::now(),
                    options: LiveOptions::of(&t),
                    unanswered: HashMap::new(),
                    restart: false,
                    rewinding: None,
                },
            );
            st.tasks
                .entry(id.to_string())
                .or_default()
                .started(generation);
            self.set_steerable(&mut st, id, live.control.can_steer());
            generation
        };
        let d = self.clone();
        let id = id.to_string();
        let mut events = live.events;
        tokio::spawn(async move {
            while let Some(ev) = events.recv().await {
                d.on_event(&id, generation, ev).await;
            }
        });
        Ok(())
    }

    fn start_turn(&self, id: &str, prompt: &Prompt) -> ApiResult<()> {
        let control = {
            let mut st = self.0.st.lock().unwrap();
            let live = st
                .live
                .get_mut(id)
                .ok_or_else(|| ApiError::new(ErrorCode::Backend, "no live session"))?;
            live.turn_running = true;
            live.last_activity = Instant::now();
            live.control.clone()
        };
        control
            .send_prompt(prompt)
            .map_err(|e| ApiError::new(ErrorCode::Backend, format!("{e:#}")))?;
        self.update(id, |t| {
            t.state = ThreadState::Running;
            t.error = None;
        });
        Ok(())
    }

    /// Sets the model for a thread's next turns. A live process switches
    /// without a restart (see [`Self::sync_options`]).
    pub fn set_model(&self, id: &str, model: Option<String>) -> ApiResult<()> {
        let model = model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        self.amend(id, |t| t.model = model.clone())
            .ok_or_else(|| ApiError::not_found("thread"))?;
        self.sync_options(id);
        Ok(())
    }

    /// Sets the effort for a thread's next turns, like [`Self::set_model`].
    /// Only the agent's own levels are accepted (`backends::efforts`; for
    /// OpenCode those its model reported, `Thread::efforts`, or before it
    /// has, those the probe listed for the model): a live `claude` takes
    /// any string silently.
    pub fn set_effort(&self, id: &str, effort: Option<String>) -> ApiResult<()> {
        let effort = effort
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty());
        let (backend, mut reported, model) = self
            .thread(id)
            .map(|t| (t.backend, t.efforts, t.model))
            .unwrap_or_default();
        if reported.is_empty()
            && backends::efforts_per_model(&backend)
            && let Some(c) = &self.0.opencode
        {
            let want = model.as_deref().map(str::trim).filter(|m| !m.is_empty());
            reported = c
                .models()
                .borrow()
                .iter()
                .find(|m| want.map_or(m.default, |w| m.id == w))
                .map(|m| m.efforts.clone())
                .unwrap_or_default();
        }
        if let Some(e) = &effort
            && !backends::thread_efforts(&backend, &reported)
                .iter()
                .any(|(v, _)| v == e)
        {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!("unknown effort {e:?}"),
            ));
        }
        self.amend(id, |t| t.effort = effort.clone())
            .ok_or_else(|| ApiError::not_found("thread"))?;
        self.sync_options(id);
        Ok(())
    }

    /// Restores `id` and every archived thread above it, so a thread that
    /// gets a new prompt or branch is listed again (an archived root would
    /// still hide it).
    fn unarchive(&self, id: &str) {
        let mut at = Some(id.to_string());
        let mut n = 0;
        while let Some(cur) = at.take()
            && n < 256
        {
            n += 1;
            let Some(t) = self.thread(&cur) else { break };
            if t.archived {
                self.update(&cur, |t| t.archived = false);
            }
            at = t.parent_id;
        }
    }

    /// Sets the permission mode for a thread's next turns, like
    /// [`Self::set_model`]: a live process switches between turns, and back
    /// to the agent's own default (`None` or `inherit`) it restarts. Only
    /// the agent's own modes are accepted (`backends::is_permission_mode`).
    pub fn set_permission_mode(&self, id: &str, mode: Option<String>) -> ApiResult<()> {
        let mode = mode.map(|m| m.trim().to_string());
        let backend = self
            .thread(id)
            .map(|t| t.backend)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        if let Some(m) = mode.as_deref().filter(|m| !m.is_empty())
            && !backends::is_permission_mode(&backend, m)
        {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!("unknown permission mode {m:?}"),
            ));
        }
        let mode = mode.filter(|m| !m.is_empty() && m != "inherit");
        self.amend(id, |t| t.permission_mode = mode.clone())
            .ok_or_else(|| ApiError::not_found("thread"))?;
        self.sync_options(id);
        Ok(())
    }

    /// The agent says which permission mode it runs in. One it entered by
    /// itself (Claude Code leaves plan mode when its plan is approved)
    /// becomes the thread's, so the picker shows it and a restart keeps it;
    /// one the user has changed since (not sent yet, as a turn runs) wins.
    fn permission_mode_reported(&self, id: &str, mode: String) {
        let Some(t) = self.thread(id) else { return };
        // A thread on the agent's default keeps it: the agent names it.
        if t.permission_mode.is_none() || t.permission_mode.as_deref() == Some(mode.as_str()) {
            return;
        }
        if !backends::is_permission_mode(&t.backend, &mode) || mode == "inherit" {
            return;
        }
        {
            let mut st = self.0.st.lock().unwrap();
            let Some(live) = st.live.get_mut(id) else {
                return;
            };
            let waiting = live
                .unanswered
                .values()
                .any(|c| matches!(c, OptionChange::PermissionMode));
            if waiting || live.options.permission_mode != t.permission_mode {
                return;
            }
            live.options.permission_mode = Some(mode.clone());
        }
        tracing::info!(thread = %id, %mode, "agent changed its permission mode");
        self.amend(id, |t| t.permission_mode = Some(mode));
    }

    /// Turns ultracode on or off for a thread's next turns, like
    /// [`Self::set_model`]. Branches started from it later inherit it.
    pub fn set_ultracode(&self, id: &str, on: bool) -> ApiResult<()> {
        if on
            && self
                .thread(id)
                .is_some_and(|t| t.backend != backends::CLAUDE)
        {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                "ultracode is a Claude Code mode; this thread runs on another agent",
            ));
        }
        self.amend(id, |t| t.ultracode = on)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        self.sync_options(id);
        Ok(())
    }

    /// Brings an idle `claude` in line with its thread's model, effort and
    /// ultracode over its control channel, which spares a restart and a
    /// session reload. A busy one gets them when its turn ends (so a running
    /// turn isn't switched halfway); without a process the next launch
    /// passes them as flags. What can't be changed live stops the process,
    /// so the next message resumes with flags.
    fn sync_options(&self, id: &str) {
        let Some(t) = self.thread(id) else { return };
        let want = LiveOptions::of(&t);
        let (sent, generation, stop) = {
            let mut st = self.0.st.lock().unwrap();
            let Some(live) = st.live.get_mut(id) else {
                return;
            };
            if live.turn_running || (live.options == want && !live.restart) {
                return;
            }
            let sent = live.request_options(&want);
            let generation = live.generation;
            let stop = live.restart && live.unanswered.is_empty();
            let stop = if stop {
                st.live.remove(id).map(|l| l.control)
            } else {
                None
            };
            (sent, generation, stop)
        };
        if let Some(control) = stop {
            control.shutdown();
        }
        if !sent.is_empty() {
            let weak = Arc::downgrade(&self.0);
            let id = id.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(OPTION_ANSWER_TIMEOUT).await;
                if let Some(inner) = weak.upgrade() {
                    Daemon(inner).options_overdue(&id, generation, &sent).await;
                }
            });
        }
    }

    /// `claude` answered a live option change. A refused ultracode change is
    /// undone on the thread (relaunching wouldn't help: the model or account
    /// lacks it); any other refusal restarts the process with flags. Either
    /// way the user is told why.
    async fn option_answered(&self, id: &str, request_id: &str, error: Option<String>) {
        let (change, settled) = {
            let mut st = self.0.st.lock().unwrap();
            let Some(live) = st.live.get_mut(id) else {
                return;
            };
            let Some(change) = live.unanswered.remove(request_id) else {
                return;
            };
            match (&error, change) {
                (None, _) => {}
                (Some(_), OptionChange::Ultracode(on)) => live.options.ultracode = !on,
                (Some(_), _) => live.restart = true,
            }
            (change, live.unanswered.is_empty())
        };
        if let Some(error) = error {
            tracing::warn!(thread = %id, "agent refused a live option change ({request_id}): {error}");
            let agent = backends::label(&self.thread(id).map(|t| t.backend).unwrap_or_default());
            let restarts = |what: &str| {
                format!(
                    "{agent} could not switch the {what} live ({error}); \
                     it restarts with the new one for the next message."
                )
            };
            let message = match change {
                OptionChange::Ultracode(on) => {
                    self.amend(id, |t| t.ultracode = !on);
                    let what = if on { "on" } else { "off" };
                    format!("{agent} could not turn ultracode {what}: {error}")
                }
                OptionChange::Model => restarts("model"),
                OptionChange::Effort => restarts("effort"),
                OptionChange::PermissionMode => restarts("permission mode"),
            };
            self.tell(id, message);
        }
        if settled {
            self.options_settled(id).await;
        }
    }

    /// `claude` hasn't answered option changes in time: restart it rather
    /// than keep the thread's messages waiting.
    async fn options_overdue(&self, id: &str, generation: u64, sent: &[String]) {
        let settled = {
            let mut st = self.0.st.lock().unwrap();
            let Some(live) = st.live.get_mut(id).filter(|l| l.generation == generation) else {
                return;
            };
            let before = live.unanswered.len();
            live.unanswered.retain(|r, _| !sent.contains(r));
            if live.unanswered.len() == before {
                return;
            }
            live.restart = true;
            live.unanswered.is_empty()
        };
        tracing::warn!(thread = %id, "agent did not answer a live option change; restarting it");
        let agent = backends::label(&self.thread(id).map(|t| t.backend).unwrap_or_default());
        self.tell(
            id,
            format!(
                "{agent} did not answer a model, effort, permission mode or ultracode change in time; \
                 it restarts with them for the next message."
            ),
        );
        if settled {
            self.options_settled(id).await;
        }
    }

    /// Shows every client a problem with `id` that no request caused.
    fn tell(&self, id: &str, message: String) {
        self.emit(ServerEvent::Error {
            req: None,
            code: ErrorCode::Backend,
            message,
            thread: Some(id.to_string()),
        });
    }

    /// Every live option change is answered: stop a process that couldn't
    /// take one (the next message resumes it with flags), then send a
    /// message held meanwhile.
    async fn options_settled(&self, id: &str) {
        let stop = {
            let mut st = self.0.st.lock().unwrap();
            let restart = st
                .live
                .get(id)
                .is_some_and(|l| l.restart && !l.turn_running);
            if restart {
                st.live.remove(id).map(|l| l.control)
            } else {
                None
            }
        };
        if let Some(control) = stop {
            control.shutdown();
        }
        self.deliver_held(id).await;
    }

    /// Records problems for a specific backend (used in tests and on auth
    /// failures).
    pub fn set_backend_problems(&self, backend: &str, problems: Vec<String>) {
        let mut map = self.0.problems.lock().unwrap();
        if problems.is_empty() {
            map.remove(backend);
        } else {
            map.insert(backend.to_string(), problems);
        }
    }

    /// Problem message for `backend`, if any. Re-checks that backend when a
    /// problem was recorded, so signing in clears it without a restart.
    pub async fn backend_problem(&self, backend: &str) -> Option<String> {
        let had = self
            .0
            .problems
            .lock()
            .unwrap()
            .get(backend)
            .is_some_and(|p| !p.is_empty());
        if !had {
            return None;
        }
        let fresh = match self.agent(backend) {
            Ok(a) => a.check().await.problems,
            Err(_) => Vec::new(),
        };
        self.set_backend_problems(backend, fresh.clone());
        (!fresh.is_empty()).then(|| fresh.join(" "))
    }

    /// A failed turn's message, with what to do about it when we know.
    fn explain_failure(&self, id: &str, message: &str) -> String {
        if !is_auth_failure(message) {
            return message.to_string();
        }
        let backend = self
            .thread(id)
            .map(|t| t.backend)
            .unwrap_or_else(|| backends::CLAUDE.to_string());
        let hint = match backend.as_str() {
            backends::COPILOT => burrow_adapter::copilot::SIGN_IN_PROBLEM,
            backends::CODEX => burrow_adapter::codex::SIGN_IN_PROBLEM,
            backends::ANTIGRAVITY => burrow_adapter::antigravity::SIGN_IN_PROBLEM,
            backends::OPENCODE => burrow_adapter::opencode::SIGN_IN_PROBLEM,
            _ => burrow_adapter::claude::SIGN_IN_PROBLEM,
        }
        .to_string();
        {
            let mut map = self.0.problems.lock().unwrap();
            let entry = map.entry(backend).or_default();
            if !entry.contains(&hint) {
                entry.push(hint.clone());
            }
        }
        format!("{message}\n\n{hint}")
    }

    fn fail(&self, id: &str, message: String) {
        let mut message = self.explain_failure(id, &message);
        tracing::warn!(thread = %id, "{message}");
        // What was queued behind the failed turn isn't sent, but kept in
        // the error, so it can be copied and sent again.
        let unsent = self.take_queued(id, |_| true);
        if !unsent.is_empty() {
            message.push_str("\n\nNot sent (queued behind it):");
            for q in unsent {
                message.push_str("\n\n");
                message.push_str(&q.text);
            }
        }
        self.clear_asks(id);
        let conclusion_failed = self.0.st.lock().unwrap().conclusion_turns.remove(id);
        self.update(id, |t| {
            t.state = ThreadState::Error;
            t.error = Some(message.clone());
            t.pending = None;
            t.unread = true;
            if conclusion_failed || t.concluding.is_some() {
                t.concluding = Some(proto::Concluding::Failed {
                    error: excerpt(&message, 300),
                });
            }
        });
        self.release_parent(id);
        // Forks waiting for its turn to end start from where it got to: no
        // turn of it is running, and none is about to.
        let waited_on = {
            let st = self.0.st.lock().unwrap();
            st.deferred.keys().any(|c| {
                st.threads
                    .get(c)
                    .and_then(|t| t.anchor.as_ref())
                    .is_some_and(|a| a.parent_id == id)
            })
        };
        if waited_on {
            let (d, id) = (self.clone(), id.to_string());
            tokio::spawn(async move { d.start_deferred_forks(&id).await });
        }
    }

    /// Streams `text` of block `live_id`, and adds it to the block's text so
    /// far (see `State::streaming`).
    fn delta(&self, id: &str, live_id: String, kind: DeltaKind, text: String) {
        let mut st = self.0.st.lock().unwrap();
        let blocks = st.streaming.entry(id.to_string()).or_default();
        match blocks.iter_mut().find(|b| b.live_id == live_id) {
            Some(b) => b.text.push_str(&text),
            None => blocks.push(StreamingBlock {
                live_id: live_id.clone(),
                kind,
                text: text.clone(),
                done: false,
            }),
        }
        self.emit(ServerEvent::Delta {
            thread: id.to_string(),
            live_id,
            kind,
            text,
        });
    }

    async fn on_event(&self, id: &str, generation: u64, ev: AgentEvent) {
        let current = {
            let mut st = self.0.st.lock().unwrap();
            match st.live.get_mut(id) {
                Some(l) if l.generation == generation => {
                    l.last_activity = Instant::now();
                    true
                }
                _ => false,
            }
        };
        match ev {
            AgentEvent::SessionIdAssigned { session_id, .. } => {
                if self.thread(id).is_some_and(|t| t.session_id != session_id) {
                    self.update(id, |t| t.session_id = session_id);
                }
            }
            AgentEvent::ModelsListed { models } => {
                if let Some(t) = self.thread(id) {
                    self.set_listed_models(&t.backend, models);
                }
            }
            AgentEvent::TurnStarted if current => self.turn_started(id),
            AgentEvent::TurnStarted => {}
            AgentEvent::PermissionModeReported { mode } if current => {
                self.permission_mode_reported(id, mode)
            }
            AgentEvent::PermissionModeReported { .. } => {}
            // Kept when the process ends, so the picker still offers them
            // until the next one reports.
            AgentEvent::EffortsReported { levels } if current => {
                self.volatile(id, |t| t.efforts = levels)
            }
            AgentEvent::EffortsReported { .. } => {}
            AgentEvent::Task(v) => {
                let change = {
                    let mut st = self.0.st.lock().unwrap();
                    st.tasks
                        .entry(id.to_string())
                        .or_default()
                        .apply(&v, now_ms())
                };
                self.tasks_changed(id, change);
            }
            AgentEvent::Plan(plan) if current => {
                self.0
                    .st
                    .lock()
                    .unwrap()
                    .plan_live
                    .insert(id.to_string(), generation);
                self.volatile(id, |t| t.plan = plan)
            }
            AgentEvent::Plan(_) => {}
            AgentEvent::ContextUsage(c) => self.volatile(id, |t| t.context = Some(c)),
            AgentEvent::TextDelta {
                api_id,
                index,
                text,
            } => self.delta(id, proto::live_id(&api_id, index), DeltaKind::Text, text),
            AgentEvent::ThinkingDelta {
                api_id,
                index,
                text,
            } => self.delta(
                id,
                proto::live_id(&api_id, index),
                DeltaKind::Thinking,
                text,
            ),
            AgentEvent::BlockStop { api_id, index } => {
                let live_id = proto::live_id(&api_id, index);
                {
                    // Under the lock, as deltas (see `State::streaming`).
                    let mut st = self.0.st.lock().unwrap();
                    if let Some(b) = st
                        .streaming
                        .get_mut(id)
                        .and_then(|bs| bs.iter_mut().find(|b| b.live_id == live_id))
                    {
                        b.done = true;
                    }
                    self.emit(ServerEvent::MessageComplete {
                        thread: id.to_string(),
                        live_id,
                    });
                }
                self.schedule_refresh(id);
            }
            AgentEvent::BlockWithdrawn { api_id, index } => {
                let live_id = proto::live_id(&api_id, index);
                // Under the lock, as deltas (see `State::streaming`). The
                // `Streaming` event replaces what clients hold of the
                // thread's live blocks.
                let mut st = self.0.st.lock().unwrap();
                let blocks = match st.streaming.get_mut(id) {
                    Some(blocks) => {
                        blocks.retain(|b| b.live_id != live_id);
                        blocks.clone()
                    }
                    None => Vec::new(),
                };
                if blocks.is_empty() {
                    st.streaming.remove(id);
                }
                self.emit(ServerEvent::Streaming {
                    thread: id.to_string(),
                    blocks,
                });
            }
            AgentEvent::MessageComplete { .. } => self.schedule_refresh(id),
            AgentEvent::ToolUse { name, input, .. } => {
                let summary = burrow_adapter::tool_summary::summarize_tool_input(&name, &input);
                self.navigator_activity(id, &format!("{name} {summary}"));
                self.emit(ServerEvent::ToolEvent {
                    thread: id.to_string(),
                    summary,
                    name,
                    done: false,
                })
            }
            AgentEvent::ToolResult {
                tool_use_id,
                is_error,
            } => self.emit(ServerEvent::ToolEvent {
                thread: id.to_string(),
                name: String::new(),
                summary: format!("{tool_use_id}{}", if is_error { " (error)" } else { "" }),
                done: true,
            }),
            AgentEvent::PermissionRequest {
                request_id,
                tool,
                input,
                mut context,
                ..
            } => {
                use burrow_adapter::tool_summary::{full_tool_detail, summarize_tool_input};
                if context.intention.is_none()
                    && matches!(tool.as_str(), "Bash" | "bash" | "powershell")
                {
                    context.intention = input
                        .get("description")
                        .and_then(|d| d.as_str())
                        .map(str::trim)
                        .filter(|d| !d.is_empty())
                        .map(str::to_string);
                }
                let req = PermissionRequest {
                    id: request_id,
                    summary: summarize_tool_input(&tool, &input),
                    detail: full_tool_detail(&tool, &input),
                    is_question: tool == "AskUserQuestion",
                    tool,
                    input,
                    context,
                };
                // Another request already showing: this one waits its turn.
                self.update_asks(id, |t, q| {
                    t.state = ThreadState::NeedsInput;
                    match &t.pending {
                        Some(p) if p.id != req.id => q.push_back(req.clone()),
                        _ => t.pending = Some(req.clone()),
                    }
                });
                self.emit(ServerEvent::PermissionRequest {
                    thread: id.to_string(),
                    request: req.clone(),
                });
                self.navigator_permission(id, &req);
            }
            AgentEvent::PermissionCancelled { request_id } => {
                self.resolve_ask(id, &request_id);
            }
            AgentEvent::TurnComplete {
                is_error, result, ..
            } if current => {
                self.finish_turn(id, is_error, result).await;
            }
            AgentEvent::TurnComplete { .. } => {}
            AgentEvent::OptionAnswered { request_id, error } if current => {
                self.option_answered(id, &request_id, error).await;
            }
            AgentEvent::OptionAnswered { .. } => {}
            AgentEvent::RewindAnswered { request_id, error } if current => {
                self.rewind_answered(id, &request_id, error).await;
            }
            AgentEvent::RewindAnswered { .. } => {}
            AgentEvent::Error { message } => tracing::warn!(thread = %id, "agent: {message}"),
            AgentEvent::Exited { code, stderr_tail } => {
                // Its background tasks die with it, whoever stopped it.
                let change = {
                    let mut st = self.0.st.lock().unwrap();
                    st.tasks
                        .get_mut(id)
                        .map_or(TaskChange::None, |b| b.process_gone(generation, now_ms()))
                };
                self.tasks_changed(id, change);
                let was_current = {
                    let mut st = self.0.st.lock().unwrap();
                    if st.live.get(id).is_some_and(|l| l.generation == generation) {
                        st.live.remove(id);
                        self.set_steerable(&mut st, id, false);
                        true
                    } else {
                        false
                    }
                };
                if was_current && self.thread(id).is_some_and(|t| t.state.is_busy()) {
                    let agent = match self.thread(id).map(|t| t.backend).as_deref() {
                        Some(backends::COPILOT) => "copilot",
                        Some(backends::CODEX) => "codex",
                        Some(backends::ANTIGRAVITY) => "agy",
                        Some(backends::OPENCODE) => "opencode",
                        _ => "claude",
                    };
                    let mut msg = format!("{agent} exited unexpectedly (code {code:?})");
                    if !stderr_tail.trim().is_empty() {
                        msg.push_str(":\n");
                        msg.push_str(stderr_tail.trim());
                    }
                    let _ = self.refresh(id).await;
                    // Starts the forks waiting for this turn, too.
                    self.fail(id, msg);
                    // The turn is over: clients drop what it streamed (a
                    // crashed block never gets a record).
                    self.0.st.lock().unwrap().streaming.remove(id);
                    self.emit(ServerEvent::TurnComplete {
                        thread: id.to_string(),
                        is_error: true,
                    });
                } else if was_current {
                    // It died while a message waited for its option answers.
                    self.deliver_held(id).await;
                }
            }
            AgentEvent::MessageStart { .. } | AgentEvent::BlockStart { .. } => {}
        }
    }

    /// A turn the agent started by itself (a background task ended, and it
    /// reports back): the thread runs until its `result`, so messages sent
    /// meanwhile wait in the queue.
    fn turn_started(&self, id: &str) {
        let started = {
            let mut st = self.0.st.lock().unwrap();
            match st.live.get_mut(id) {
                Some(l) if !l.turn_running => {
                    l.turn_running = true;
                    true
                }
                _ => false,
            }
        };
        if started {
            self.update(id, |t| {
                t.state = ThreadState::Running;
                t.error = None;
            });
        }
    }

    /// Lists the thread's tasks anew after `change`: at once for a start or
    /// an end, at most once a [`TASK_PROGRESS_EVERY`] for progress.
    fn tasks_changed(&self, id: &str, change: TaskChange) {
        if change == TaskChange::None {
            return;
        }
        let wait = {
            let mut st = self.0.st.lock().unwrap();
            let now = Instant::now();
            let (last, pending) = st
                .task_sent
                .get(id)
                .copied()
                .unwrap_or((now.checked_sub(TASK_PROGRESS_EVERY).unwrap_or(now), false));
            let due = last + TASK_PROGRESS_EVERY;
            if change == TaskChange::Progress && now < due {
                st.task_sent.insert(id.to_string(), (last, true));
                (!pending).then(|| due - now)
            } else {
                st.task_sent.insert(id.to_string(), (now, false));
                self.send_tasks(&mut st, id);
                None
            }
        };
        if let Some(wait) = wait {
            let weak = Arc::downgrade(&self.0);
            let id = id.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                let Some(inner) = weak.upgrade() else { return };
                let d = Daemon(inner);
                let mut st = d.0.st.lock().unwrap();
                if st.task_sent.get(&id).is_some_and(|(_, pending)| *pending) {
                    st.task_sent.insert(id.clone(), (Instant::now(), false));
                    d.send_tasks(&mut st, &id);
                }
            });
        }
    }

    /// Changes what isn't stored about a thread (its plan, its context
    /// use) and tells clients, only when that changed anything.
    fn volatile(&self, id: &str, f: impl FnOnce(&mut Thread)) {
        let mut st = self.0.st.lock().unwrap();
        if let Some(t) = st.threads.get_mut(id) {
            let before = (t.plan.clone(), t.context, t.efforts.clone());
            f(t);
            if (&t.plan, &t.context, &t.efforts) != (&before.0, &before.1, &before.2) {
                self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
            }
        }
    }

    /// Marks whether the thread's live agent takes messages into a running
    /// turn ([`Thread::steerable`]), telling clients of a change (under the
    /// lock, as the queue's changes).
    fn set_steerable(&self, st: &mut State, id: &str, on: bool) {
        if let Some(t) = st.threads.get_mut(id)
            && t.steerable != on
        {
            t.steerable = on;
            self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
        }
    }

    /// Puts the thread's task list on it and tells clients (under the
    /// lock, so lists go out in order). Not stored, as the queue isn't.
    fn send_tasks(&self, st: &mut State, id: &str) {
        let list = st.tasks.get(id).map(TaskBook::list).unwrap_or_default();
        if let Some(t) = st.threads.get_mut(id)
            && t.tasks != list
        {
            t.tasks = list;
            self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
        }
    }

    async fn finish_turn(&self, id: &str, is_error: bool, result: Option<String>) {
        {
            let mut st = self.0.st.lock().unwrap();
            if let Some(l) = st.live.get_mut(id) {
                l.turn_running = false;
                l.last_activity = Instant::now();
            }
        }
        if let Err(e) = self.refresh(id).await {
            tracing::warn!(thread = %id, "refresh after turn: {e:#}");
        }
        let interrupted = self.0.st.lock().unwrap().interrupting.remove(id);
        let failed = is_error && !interrupted;
        // Options changed during the turn, before a held message is sent.
        self.sync_options(id);
        let result = result.map(|r| {
            if failed {
                self.explain_failure(id, &r)
            } else {
                r
            }
        });
        let needs_color = !failed && self.thread(id).is_some_and(|t| t.color.is_none());
        let color = needs_color.then(|| self.pick_color(id, None));
        self.clear_asks(id);
        self.update(id, |t| {
            t.pending = None;
            t.unread = true;
            if failed {
                t.state = ThreadState::Error;
                t.error = Some(
                    result
                        .clone()
                        .filter(|r| !r.is_empty())
                        .unwrap_or_else(|| "The turn failed.".into()),
                );
            } else {
                t.state = ThreadState::Idle;
                t.error = None;
            }
            if let Some(c) = color {
                t.color = Some(c.to_string());
            }
        });
        // What it streamed is over (clients drop it at TurnComplete).
        self.0.st.lock().unwrap().streaming.remove(id);
        self.emit(ServerEvent::TurnComplete {
            thread: id.to_string(),
            is_error: failed,
        });
        if !failed {
            self.name_after_turn(id);
        }
        self.usage_after_turn(id);
        self.0.status_wake.notify_one();
        self.conclusion_after_turn(id, failed || interrupted).await;
        self.navigator_after_turn(id, failed, interrupted).await;
        self.start_deferred_forks(id).await;
        self.deliver_held(id).await;
    }

    /// Sends the next message held while the thread was busy, unless
    /// something still holds it: a turn, or option changes `claude` hasn't
    /// answered (they decide whether the process is restarted first).
    async fn deliver_held(&self, id: &str) {
        let next = {
            let mut st = self.0.st.lock().unwrap();
            if st.live.get(id).is_some_and(|l| {
                l.turn_running || !l.unanswered.is_empty() || l.rewinding.is_some()
            }) {
                return;
            }
            // Marked branches' conclusions still to come hold it, unless
            // the user said "Send now".
            if st
                .threads
                .get(id)
                .is_some_and(|t| t.queued.first().is_some_and(|q| !q.skip_wait))
                && waits_for_branches(&st, id)
            {
                return;
            }
            let t = st.threads.get_mut(id).filter(|t| !t.queued.is_empty());
            t.map(|t| {
                let next = t.queued.remove(0);
                self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
                next
            })
        };
        let Some(next) = next else { return };
        let live = self.0.st.lock().unwrap().live.contains_key(id);
        let res = if live {
            match self.outgoing(id, &next.text, &next.attachments).await {
                Ok(prompt) => self.begin_turn(
                    id,
                    &prompt,
                    next.refine || next.text == proto::CONCLUDE_PROMPT,
                ),
                Err(e) => Err(e),
            }
        } else {
            // Stopped for new options: resume with them as flags.
            self.resume_and_send(id, &next.text, &next.attachments, next.refine)
                .await
        };
        if let Err(e) = res {
            self.fail(id, e.message);
        }
    }

    fn spawn_reaper(&self) {
        let weak = Arc::downgrade(&self.0);
        let interval = self.0.cfg.reap_interval;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let Some(inner) = weak.upgrade() else { return };
                let d = Daemon(inner);
                let timeout = Duration::from_secs(
                    d.setting(settings::IDLE_TIMEOUT_SECS)
                        .parse()
                        .unwrap_or(300),
                );
                let idle: Vec<(ThreadId, Arc<dyn SessionControl>)> = {
                    let mut st = d.0.st.lock().unwrap();
                    let ids: Vec<ThreadId> = st
                        .live
                        .iter()
                        .filter(|(k, l)| {
                            // Not while option answers decide what a held
                            // message runs on, nor while background tasks
                            // (commands, subagents, workflows) run: they
                            // die with the process.
                            !l.turn_running
                                && l.unanswered.is_empty()
                                && l.rewinding.is_none()
                                && l.last_activity.elapsed() >= timeout
                                && !st.tasks.get(*k).is_some_and(TaskBook::any_running)
                        })
                        .map(|(k, _)| k.clone())
                        .collect();
                    ids.into_iter()
                        .filter_map(|k| st.live.remove(&k).map(|l| (k, l.control)))
                        .collect()
                };
                for (id, control) in idle {
                    tracing::debug!(thread = %id, "idle timeout: stopping claude");
                    control.shutdown();
                }
            }
        });
    }

    /// Number of live `claude` processes (for tests and diagnostics).
    pub fn live_count(&self) -> usize {
        self.0.st.lock().unwrap().live.len()
    }

    /// Number of transcripts some connection has open, of which the daemon
    /// keeps a copy (for tests and diagnostics).
    pub fn open_transcripts(&self) -> usize {
        self.0.st.lock().unwrap().views.len()
    }

    // ------------------------------------------------------------ images

    /// Image `index` of message `uuid` in thread `id`'s transcript, scaled
    /// to fit `max_px` square if given.
    pub async fn get_image(
        &self,
        id: &str,
        uuid: &str,
        index: u32,
        max_px: Option<u32>,
    ) -> ApiResult<images::Encoded> {
        let key = (id.to_string(), uuid.to_string(), index, max_px);
        if let Some(hit) = self.0.images.lock().unwrap().get(&key) {
            return Ok(hit);
        }
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        let backend = |e: anyhow::Error| ApiError::new(ErrorCode::Backend, format!("{e:#}"));
        let found = self
            .agent(&t.backend)
            .map_err(backend)?
            .record_images(&t.session_id, Some(Path::new(&t.cwd)), uuid)
            .await
            .map_err(backend)?
            .ok_or_else(|| ApiError::not_found("message"))?;
        let (media_type, data) = found
            .into_iter()
            .nth(index as usize)
            .ok_or_else(|| ApiError::not_found("image"))?;
        let image = match max_px {
            None => images::Encoded { media_type, data },
            Some(px) => {
                tokio::task::spawn_blocking(move || images::thumbnail(&media_type, &data, px))
                    .await
                    .map_err(|e| ApiError::new(ErrorCode::Internal, format!("thumbnail: {e}")))?
                    .map_err(|e| ApiError::new(ErrorCode::BadRequest, e))?
            }
        };
        self.0.images.lock().unwrap().put(key, image.clone());
        Ok(image)
    }

    /// The image file `src` names in a message of thread `id` (see
    /// [`ClientMsg::GetLinkedImage`]), scaled to fit `max_px` square if
    /// given. Relative paths are looked for where the agent works now, then
    /// in the folder it started in.
    pub async fn get_linked_image(
        &self,
        id: &str,
        src: &str,
        max_px: Option<u32>,
    ) -> ApiResult<images::Encoded> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        if !proto::file_link::is_local_image(src) {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!("{src} is not a local image"),
            ));
        }
        let bases: Vec<PathBuf> = t
            .workspace
            .map(|w| w.folder)
            .into_iter()
            .chain([t.cwd])
            .map(PathBuf::from)
            .collect();
        let src = src.to_string();
        tokio::task::spawn_blocking(move || {
            let home = dirs::home_dir();
            // Regular files only: reading a pipe would never end.
            let (path, _) =
                proto::file_link::resolve(&src, &bases, home.as_deref(), &|p| p.is_file())
                    .ok_or_else(|| ApiError::not_found("image file"))?;
            images::linked(&path, max_px).map_err(|e| ApiError::new(ErrorCode::BadRequest, e))
        })
        .await
        .map_err(|e| ApiError::new(ErrorCode::Internal, format!("reading an image: {e}")))?
    }

    // ------------------------------------------------------------ uploads

    /// Stores an uploaded file and returns its path. Decoding and writing
    /// (up to `MAX_UPLOAD_BYTES`) run off the async executor.
    pub async fn upload(&self, name: &str, data: String) -> ApiResult<PathBuf> {
        let dir = self.0.uploads.clone();
        let name = name.to_string();
        tokio::task::spawn_blocking(move || uploads::store(&dir, &name, &data))
            .await
            .map_err(|e| ApiError::new(ErrorCode::Internal, format!("upload: {e}")))?
            .map_err(|e| match e {
                UploadError::Invalid(m) => ApiError::new(ErrorCode::BadRequest, m),
                UploadError::Io(e) => {
                    ApiError::new(ErrorCode::Internal, format!("storing the upload: {e}"))
                }
            })
    }

    /// Deletes uploads past their retention, in the background.
    fn spawn_upload_pruning(&self) {
        let dir = self.0.uploads.clone();
        tokio::task::spawn_blocking(move || {
            let n = uploads::prune(&dir, SystemTime::now());
            if n > 0 {
                tracing::info!("deleted {n} expired uploads");
            }
        });
    }

    // ------------------------------------------------------------ transcripts

    async fn read_parsed(&self, t: &Thread) -> anyhow::Result<burrow_adapter::ParsedSession> {
        self.agent(&t.backend)?
            .read_session(&t.session_id, Some(Path::new(&t.cwd)))
            .await
    }

    /// After a finished turn: a thread still named after its first message
    /// or quote gets a name from its agent, once. Mirrored roots keep the
    /// title their backend gives them.
    fn name_after_turn(&self, id: &str) {
        let Some(t) = self.thread(id) else {
            return;
        };
        let name = t.title_source.is_derived()
            && !is_mirrored(&t)
            && self.0.st.lock().unwrap().titled.insert(id.to_string());
        if name {
            self.name_thread(id, false);
        } else {
            let d = self.clone();
            tokio::spawn(async move { d.file_after_turn(&t.tree_id).await });
        }
    }

    /// Has the thread's agent name it, in the background. `asked`: the user
    /// asked, so the new name replaces any title, theirs too; otherwise it
    /// only replaces a derived one (they may rename it meanwhile).
    fn name_thread(&self, id: &str, asked: bool) {
        let d = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            match d.generate_title(&id).await {
                Ok(title) => d.set_generated_title(&id, title, asked),
                Err(e) => tracing::warn!(thread = %id, "naming the thread: {e:#}"),
            }
            // By its new name.
            if !asked && let Some(t) = d.thread(&id) {
                d.file_after_turn(&t.tree_id).await;
            }
        });
    }

    /// Has the agent of the tree `root` file it under a topic, if it is
    /// loose and the user didn't leave it so (see [`filing`]).
    async fn file_after_turn(&self, root: &str) {
        {
            let mut st = self.0.st.lock().unwrap();
            if !st.threads.get(root).is_some_and(filing::can_file)
                || !st.sorted.insert(root.to_string())
            {
                return;
            }
        }
        if let Err(e) = self.file_tree(root).await {
            tracing::warn!(thread = %root, "filing the session: {e:#}");
            self.0.st.lock().unwrap().sorted.remove(root);
        }
    }

    async fn file_tree(&self, root: &str) -> anyhow::Result<()> {
        // One at a time: each sees the topics the one before made.
        let _one = self.0.filing_lock.lock().await;
        let Some(t) = self.thread(root) else {
            return Ok(());
        };
        let about = title_digest(&t, &self.read_view(&t).await?);
        let about = burrow_adapter::tool_summary::truncate_chars(&about, 2000);
        let access = &self.0.cfg.access;
        let (question, by) = {
            let st = self.0.st.lock().unwrap();
            let Some(t) = st.threads.get(root).filter(|t| filing::can_file(t)) else {
                return Ok(());
            };
            // Filed with its own side, by its own agent when it may read
            // that side; else (a work session moved there from Claude, say)
            // by an agent cleared for work.
            let by = if access.may_see(&t.backend, t) {
                t.backend.clone()
            } else {
                match [backends::CODEX, backends::COPILOT]
                    .into_iter()
                    .find(|b| access.cleared(b))
                {
                    Some(b) => b.to_string(),
                    None => return Ok(()),
                }
            };
            let mut sessions = vec![t];
            sessions.extend(
                filing::loose(&st.threads, t.work, now_ms())
                    .into_iter()
                    .filter(|o| o.id != root),
            );
            let topics = filing::topics_for(&st.threads, &st.topics, t.work);
            (filing::Question::new(sessions, &topics, Some(&about)), by)
        };
        self.ask_to_file(question, &by, t.work).await
    }

    /// Asks `backend` the question, if there is one, and files what it says.
    async fn ask_to_file(
        &self,
        question: Option<filing::Question>,
        backend: &str,
        work: bool,
    ) -> anyhow::Result<()> {
        let Some(q) = question else {
            return Ok(());
        };
        let reply = self
            .agent(backend)?
            .ask(filing::INSTRUCTIONS, &q.prompt)
            .await?;
        for f in q.read(&reply) {
            let (topic, ids) = match f {
                filing::Filing::Topic(id, ids) => (id, ids),
                filing::Filing::New(name, ids) => {
                    // The user may have filed some meanwhile.
                    let left = ids
                        .iter()
                        .filter(|id| self.thread(id).is_some_and(|t| filing::can_file(&t)))
                        .count();
                    if left < 2 {
                        continue;
                    }
                    let id = self
                        .make_topic(&name, Some(backend), work)
                        .map_err(|e| anyhow::anyhow!("making a topic: {}", e.message))?;
                    (id, ids)
                }
            };
            tracing::info!("filed {} sessions under {topic}", ids.len());
            for id in ids {
                self.file(&id, Some(topic.clone()), false);
            }
        }
        Ok(())
    }

    /// Once per database: files the loose sessions of the last 30 days.
    /// Personal and work sessions apart, each by the agent most of them run
    /// on, or by the other when that one can't.
    fn spawn_first_filing(&self) {
        const KEY: &str = "first_filing";
        match self.0.store.lock().unwrap().is_done(KEY) {
            Ok(false) => {}
            Ok(true) => return,
            Err(e) => return tracing::warn!("first filing: {e:#}"),
        }
        let d = self.clone();
        tokio::spawn(async move {
            let _one = d.0.filing_lock.lock().await;
            let sides = [
                (false, [backends::CLAUDE, backends::ANTIGRAVITY]),
                (true, [backends::COPILOT, backends::CODEX]),
            ];
            let mut all = true;
            for (work, side) in sides {
                if let Err(e) = d.file_side(work, side).await {
                    all = false;
                    tracing::warn!("filing the sessions so far: {e:#}");
                }
            }
            // Otherwise the rest gets another try at the next start.
            if all && let Err(e) = d.0.store.lock().unwrap().set_done(KEY) {
                tracing::error!("first filing: {e:#}");
            }
        });
    }

    /// Writes the topics' statuses that are out of date, whenever one may
    /// be and as long as a client shows them.
    fn spawn_status_writer(&self) {
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            loop {
                // Looks up now and then whether the daemon is gone.
                let Some(d) = weak.upgrade().map(Daemon) else {
                    return;
                };
                let woken =
                    tokio::time::timeout(Duration::from_secs(5), d.0.status_wake.notified()).await;
                if woken.is_ok() && d.statuses_watched() {
                    d.write_statuses().await;
                }
            }
        });
    }

    fn statuses_watched(&self) -> bool {
        self.0.status_watchers.load(Ordering::Acquire) > 0
    }

    async fn write_statuses(&self) {
        use futures::StreamExt;
        /// Topics written at once.
        const AT_ONCE: usize = 3;
        /// While a turn runs, one this fresh does until it ends.
        const FRESH_MS: i64 = 10 * 60 * 1000;
        let now = now_ms();
        let mut due: Vec<(Topic, Vec<status::Plan>)> = {
            let st = self.0.st.lock().unwrap();
            let fresh = |id: &str| {
                st.statuses
                    .get(id)
                    .is_some_and(|s| now - s.0.written_at < FRESH_MS)
            };
            st.topics
                .iter()
                .map(|t| {
                    let plans = status::plans(&st.threads, &t.id, now, &self.0.cfg.access);
                    (t.clone(), plans)
                })
                .filter(|(t, plans)| {
                    plans.first().is_some_and(|p| {
                        st.status_seen.get(&t.id) != Some(&p.key())
                            && !(p.any_running() && fresh(&t.id))
                    })
                })
                .collect()
        };
        due.sort_by_key(|(_, p)| std::cmp::Reverse(p[0].trees[0][0].updated_at));
        futures::stream::iter(due)
            .for_each_concurrent(AT_ONCE, |(topic, plans)| async move {
                if !self.statuses_watched() {
                    return;
                }
                {
                    let mut st = self.0.st.lock().unwrap();
                    st.status_seen.insert(topic.id.clone(), plans[0].key());
                    st.status_failed.remove(&topic.id);
                }
                let res = self.write_status(&topic, &plans).await;
                let mut st = self.0.st.lock().unwrap();
                let wrote = st.status_writing.remove(&topic.id);
                if let Err(e) = res {
                    tracing::warn!(topic = %topic.id, "writing the status: {e:#}");
                    st.status_failed.insert(topic.id.clone());
                }
                drop(st);
                if wrote {
                    self.emit_statuses();
                }
            })
            .await;
    }

    /// Has the first agent of `plans` that can write `topic`'s status,
    /// unless its chats say the same as when it was last written.
    async fn write_status(&self, topic: &Topic, plans: &[status::Plan]) -> anyhow::Result<()> {
        let mut failed = None;
        for plan in plans {
            let mut texts = HashMap::new();
            for t in plan.trees.iter().flatten() {
                match self.read_view(t).await {
                    Ok(m) => {
                        texts.insert(t.id.clone(), m);
                    }
                    Err(e) => tracing::debug!(thread = %t.id, "reading for a status: {e:#}"),
                }
            }
            let Some(q) = status::Question::new(topic, plan, &texts) else {
                continue;
            };
            let same = {
                let mut st = self.0.st.lock().unwrap();
                let same = st.statuses.get(&topic.id).is_some_and(|s| s.1 == q.digest);
                if !same {
                    st.status_writing.insert(topic.id.clone());
                }
                same
            };
            if same {
                return Ok(());
            }
            self.emit_statuses();
            let reply = match self.agent(&plan.writer) {
                Ok(a) => a.ask(status::INSTRUCTIONS, &q.prompt).await,
                Err(e) => Err(e),
            };
            let reply = match reply {
                Ok(r) => r,
                Err(e) => {
                    failed = Some(e);
                    continue;
                }
            };
            let status = TopicStatus {
                topic: topic.id.clone(),
                lines: q.read(&reply),
                by: plan.writer.clone(),
                written_at: now_ms(),
                left_out: plan.left_out,
            };
            let store = self.0.store.lock().unwrap();
            let mut st = self.0.st.lock().unwrap();
            // Removed meanwhile?
            if st.topics.iter().any(|t| t.id == topic.id) {
                store.save_status(&status, &q.digest)?;
                st.statuses.insert(topic.id.clone(), (status, q.digest));
            }
            return Ok(());
        }
        failed.map_or(Ok(()), Err)
    }

    /// Writes the gists that are out of date, every few seconds while a
    /// client shows them.
    fn spawn_gist_writer(&self) {
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let Some(d) = weak.upgrade().map(Daemon) else {
                    return;
                };
                if d.0.gist_watchers.load(Ordering::Acquire) > 0 {
                    d.write_gists().await;
                }
            }
        });
    }

    async fn write_gists(&self) {
        use futures::StreamExt;
        /// Gists written at once, and the most before watchers are looked
        /// at again (a first run has hundreds to do).
        const AT_ONCE: usize = 3;
        const PER_ROUND: usize = 12;
        let due: Vec<Thread> = {
            let st = self.0.st.lock().unwrap();
            gist::due(&st.threads, &st.gist_seen, now_ms())
                .into_iter()
                .take(PER_ROUND)
                .cloned()
                .collect()
        };
        futures::stream::iter(due)
            .for_each_concurrent(AT_ONCE, |t| async move {
                if self.0.gist_watchers.load(Ordering::Acquire) == 0 {
                    return;
                }
                self.0
                    .st
                    .lock()
                    .unwrap()
                    .gist_seen
                    .insert(t.id.clone(), t.updated_at);
                if let Err(e) = self.write_gist(&t).await {
                    tracing::warn!(thread = %t.id, "writing the gist: {e:#}");
                }
            })
            .await;
    }

    /// Has the first agent that may read `t` write its gist, unless its chat
    /// says the same as when it was last written.
    async fn write_gist(&self, t: &Thread) -> anyhow::Result<()> {
        let messages = self.read_view(t).await?;
        let Some(q) = gist::Question::new(t, &messages) else {
            return Ok(());
        };
        let same = {
            let st = self.0.st.lock().unwrap();
            st.gists.get(&t.id).is_some_and(|g| g.1 == q.digest)
        };
        if same {
            return Ok(());
        }
        let mut failed = None;
        for writer in gist::writers(t, &self.0.cfg.access) {
            let reply = match self.agent(&writer) {
                Ok(a) => a.ask(gist::INSTRUCTIONS, &q.prompt).await,
                Err(e) => Err(e),
            };
            let text = match reply {
                Ok(r) => gist::read(&r),
                Err(e) => {
                    failed = Some(e);
                    continue;
                }
            };
            if text.is_empty() {
                continue;
            }
            let g = proto::ThreadGist {
                thread: t.id.clone(),
                text,
                written_at: now_ms(),
            };
            self.0.store.lock().unwrap().save_gist(&g, &q.digest)?;
            self.0
                .st
                .lock()
                .unwrap()
                .gists
                .insert(t.id.clone(), (g.clone(), q.digest));
            self.emit(ServerEvent::Gists { gists: vec![g] });
            return Ok(());
        }
        failed.map_or(Ok(()), Err)
    }

    /// Judges the threads that may wait on the user, every few seconds.
    fn spawn_waiting_judge(&self) {
        let weak = Arc::downgrade(&self.0);
        let every = self
            .0
            .cfg
            .waiting_settle
            .clamp(Duration::from_millis(200), Duration::from_secs(10));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let Some(d) = weak.upgrade().map(Daemon) else {
                    return;
                };
                d.judge_waiting().await;
            }
        });
    }

    async fn judge_waiting(&self) {
        use futures::StreamExt;
        /// Judged at once, and the most in one round (a first run has
        /// hundreds to do).
        const AT_ONCE: usize = 2;
        const PER_ROUND: usize = 8;
        let due: Vec<Thread> = {
            let st = self.0.st.lock().unwrap();
            let settle = self.0.cfg.waiting_settle.as_millis() as i64;
            waiting::due(&st.threads, &st.waiting_seen, now_ms(), settle)
                .into_iter()
                .take(PER_ROUND)
                .cloned()
                .collect()
        };
        futures::stream::iter(due)
            .for_each_concurrent(AT_ONCE, |t| async move {
                self.0
                    .st
                    .lock()
                    .unwrap()
                    .waiting_seen
                    .insert(t.id.clone(), t.updated_at);
                if let Err(e) = self.judge(&t).await {
                    tracing::warn!(thread = %t.id, "judging whether it waits: {e:#}");
                }
            })
            .await;
    }

    /// Has the first agent that may read `t` say whether it waits on the
    /// user, unless its chat says the same as when that was last judged.
    async fn judge(&self, t: &Thread) -> anyhow::Result<()> {
        let messages = self.read_view(t).await?;
        let Some(q) = waiting::Question::new(t, &messages) else {
            return Ok(());
        };
        let same = {
            let st = self.0.st.lock().unwrap();
            st.waiting.get(&t.id) == Some(&q.digest)
        };
        if same {
            return Ok(());
        }
        let mut failed = None;
        for judge in gist::writers(t, &self.0.cfg.access) {
            let reply = match self.agent(&judge) {
                Ok(a) => a.ask(waiting::INSTRUCTIONS, &q.prompt).await,
                Err(e) => Err(e),
            };
            let verdict = match reply {
                Ok(r) => waiting::read(&r),
                Err(e) => {
                    failed = Some(e);
                    continue;
                }
            };
            let Some(verdict) = verdict else { continue };
            let reason = match verdict {
                waiting::Verdict::Done => None,
                waiting::Verdict::Waiting(r) => Some(r),
            };
            self.0.store.lock().unwrap().save_waiting(
                &t.id,
                &q.digest,
                &q.input,
                reason.as_deref(),
                &judge,
                now_ms(),
            )?;
            self.0
                .st
                .lock()
                .unwrap()
                .waiting
                .insert(t.id.clone(), q.digest);
            self.note(&t.id, |t| t.waiting = reason);
            return Ok(());
        }
        failed.map_or(Ok(()), Err)
    }

    /// The user says thread `id` doesn't wait on them.
    fn dismiss_waiting(&self, id: &str) -> ApiResult<()> {
        let digest = self.0.st.lock().unwrap().waiting.get(id).cloned();
        if let Some(digest) = digest {
            self.0
                .store
                .lock()
                .unwrap()
                .dismiss_waiting(id, &digest, now_ms())?;
        }
        self.note(id, |t| t.waiting = None)
            .map(|_| ())
            .ok_or_else(|| ApiError::not_found("thread"))
    }

    /// As [`Self::amend`], for what isn't stored on the thread.
    fn note(&self, id: &str, f: impl FnOnce(&mut Thread)) -> Option<Thread> {
        let t = {
            let mut st = self.0.st.lock().unwrap();
            let t = st.threads.get_mut(id)?;
            f(t);
            t.clone()
        };
        self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
        Some(t)
    }

    fn emit_statuses(&self) {
        let (statuses, writing) = statuses_of(&self.0.st.lock().unwrap());
        self.emit(ServerEvent::TopicStatuses { statuses, writing });
    }

    /// Files the loose sessions of side `work`, asking the agent of `side`
    /// most of them run on, or the other when that one can't. Agents that
    /// mayn't read the side are never asked.
    async fn file_side(&self, work: bool, side: [&'static str; 2]) -> anyhow::Result<()> {
        let mut ids: Vec<ThreadId> = Vec::new();
        let mut askers = side;
        {
            let st = self.0.st.lock().unwrap();
            let loose = filing::loose(&st.threads, work, now_ms());
            let on = |b: &str| loose.iter().filter(|t| t.backend == b).count();
            if on(side[1]) > on(side[0]) {
                askers.reverse();
            }
            ids.extend(loose.iter().map(|t| t.id.clone()));
        }
        for batch in ids.chunks(filing::BATCH) {
            let mut done = Ok(());
            for by in askers {
                if !self.0.cfg.access.may_read(by, work) {
                    continue;
                }
                let question = {
                    let st = self.0.st.lock().unwrap();
                    let sessions = batch
                        .iter()
                        .filter_map(|id| st.threads.get(id))
                        .filter(|t| filing::can_file(t))
                        .collect();
                    let topics = filing::topics_for(&st.threads, &st.topics, work);
                    filing::Question::new(sessions, &topics, None)
                };
                done = self.ask_to_file(question, by, work).await;
                if done.is_ok() {
                    break;
                }
            }
            done?;
        }
        Ok(())
    }

    async fn generate_title(&self, id: &str) -> anyhow::Result<String> {
        let t = self
            .thread(id)
            .ok_or_else(|| anyhow::anyhow!("no such thread"))?;
        let agent = self.agent(&t.backend)?;
        let messages = self.read_view(&t).await?;
        let digest = title_digest(&t, &messages);
        if digest.trim().is_empty() {
            anyhow::bail!("nothing to name it by yet");
        }
        let reply = agent.title(&digest).await?;
        burrow_adapter::title::clean(&reply)
            .ok_or_else(|| anyhow::anyhow!("the model gave no title: {reply:?}"))
    }

    /// Like [`Self::update`], but a name isn't activity: `updated_at`
    /// stays, so the thread keeps its place in the lists.
    fn set_generated_title(&self, id: &str, title: String, asked: bool) {
        let t = {
            let mut st = self.0.st.lock().unwrap();
            let Some(t) = st.threads.get_mut(id) else {
                return;
            };
            if !asked && !t.title_source.is_derived() {
                return;
            }
            t.title = Some(title);
            t.title_source = TitleSource::Generated;
            t.clone()
        };
        if let Err(e) = self.0.store.lock().unwrap().update_thread(&t) {
            tracing::error!(thread = %id, "persist thread: {e:#}");
        }
        self.emit(ServerEvent::ThreadUpdated { thread: t });
    }

    fn view_from(&self, t: &Thread, parsed: &burrow_adapter::ParsedSession) -> Vec<Message> {
        thread_view(t, parsed)
    }

    /// What clients see of `t`: for a thread continued on another agent,
    /// the earlier agents' messages up to the switch and a notice of it,
    /// then its own (their turns numbered on after the earlier ones).
    async fn shown_view(&self, t: &Thread) -> anyhow::Result<Vec<Message>> {
        let own = self.read_view(t).await?;
        let mut msgs = self.inherited(t).await;
        if msgs.is_empty() {
            return Ok(own);
        }
        let base = msgs.last().map_or(0, |m| m.turn + 1);
        msgs.extend(own.into_iter().map(|mut m| {
            m.turn += base;
            m
        }));
        Ok(msgs)
    }

    /// For a thread continued on another agent: its parent's shown view up
    /// to the reply it continued from, then "Continued on …". Boxed: a
    /// chain of switches recurses.
    fn inherited<'a>(
        &'a self,
        t: &'a Thread,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<Message>> + Send + 'a>> {
        Box::pin(async move {
            let Some(a) = t.anchor.as_ref().filter(|a| a.handover) else {
                return vec![];
            };
            let Some(parent) = self.thread(&a.parent_id) else {
                return vec![];
            };
            let mut msgs = self.shown_view(&parent).await.unwrap_or_else(|e| {
                tracing::debug!(thread = %parent.id, "reading the earlier agent's part: {e:#}");
                vec![]
            });
            if let Some(i) = msgs.iter().position(|m| m.uuid == a.message_uuid) {
                msgs.truncate(i + 1);
            }
            msgs.push(Message {
                uuid: format!("handover:{}", t.id),
                role: Role::System,
                kind: MessageKind::Notice,
                markdown: format!("Continued on {}", backends::label(&t.backend)),
                turn: msgs.last().map_or(0, |m| m.turn),
                api_id: None,
                block_index: None,
                unanchorable: Some(proto::Unanchorable::NotText),
                timestamp: Some(t.created_at),
                is_fork_prompt: false,
                note: None,
                html: None,
                images: Vec::new(),
                questions: Vec::new(),
            });
            msgs
        })
    }

    /// The thread message `uuid` of `id`'s view comes from: `id`, or for
    /// a message from before a switch of agents, the earlier thread that
    /// holds it. Branching from it forks that one.
    async fn owner_of(&self, id: &str, uuid: &str) -> ThreadId {
        let mut id = id.to_string();
        loop {
            let Some(t) = self.thread(&id) else {
                return id;
            };
            let Some(a) = t.anchor.as_ref().filter(|a| a.handover) else {
                return id;
            };
            let own = self.read_view(&t).await.unwrap_or_default();
            if own.iter().any(|m| m.uuid == uuid) {
                return id;
            }
            id = a.parent_id.clone();
        }
    }

    async fn read_view(&self, t: &Thread) -> anyhow::Result<Vec<Message>> {
        if t.session_id.is_empty() {
            return Ok(vec![]);
        }
        let parsed = self.read_parsed(t).await?;
        let view = self.view_from(t, &parsed);
        self.context_from_transcript(t, parsed.context);
        if let Some(plan) = parsed.plan.clone() {
            self.plan_from_transcript(&t.id, plan);
        }
        self.locate_workspace(t, parsed);
        Ok(view)
    }

    /// How full the context is, as `t`'s session file last recorded it:
    /// for a thread no process reports on (after a daemon restart, a
    /// mirrored session). A running process's own report is newer and
    /// stays. Without a window in the file, the one known before stays (or
    /// a Claude `[1m]` model's).
    fn context_from_transcript(&self, t: &Thread, c: Option<proto::ContextUsage>) {
        let Some(mut c) = c else {
            return;
        };
        {
            let st = self.0.st.lock().unwrap();
            if st.live.contains_key(&t.id)
                && st.threads.get(&t.id).is_some_and(|t| t.context.is_some())
            {
                return;
            }
        }
        if c.window.is_none() && t.backend == backends::CLAUDE {
            c.window = t
                .model
                .as_deref()
                .and_then(burrow_adapter::context::claude_window);
        }
        self.volatile(&t.id, |th| {
            c.window = c.window.or(th.context.and_then(|k| k.window));
            th.context = Some(c);
        });
    }

    /// The plan read from `id`'s transcript (after a restart, for a
    /// mirrored session, for agents whose plan only the session files
    /// keep): it goes on the thread unless the thread's running process
    /// has sent one itself, which is as new or newer.
    fn plan_from_transcript(&self, id: &str, plan: Vec<burrow_protocol::PlanStep>) {
        {
            let st = self.0.st.lock().unwrap();
            let live_sent = st
                .plan_live
                .get(id)
                .is_some_and(|g| st.live.get(id).is_some_and(|l| l.generation == *g));
            if live_sent {
                return;
            }
        }
        self.volatile(id, |t| t.plan = plan);
    }

    /// Works out where `t`'s agent works from `parsed`, in the background:
    /// it looks at folders the agent used, and one on a network share can
    /// take seconds to answer. One look at a time per thread; what comes
    /// in meanwhile is looked at after it, the latest only.
    fn locate_workspace(&self, t: &Thread, parsed: burrow_adapter::ParsedSession) {
        let id = t.id.clone();
        {
            let mut st = self.0.st.lock().unwrap();
            if let Some(next) = st.locating.get_mut(&id) {
                *next = Some(parsed);
                return;
            }
            st.locating.insert(id.clone(), None);
        }
        let d = self.clone();
        let cwd = PathBuf::from(&t.cwd);
        tokio::task::spawn_blocking(move || {
            let mut parsed = parsed;
            loop {
                d.set_workspace(&id, crate::workspace::of(&parsed, &cwd));
                let mut st = d.0.st.lock().unwrap();
                match st.locating.get_mut(&id).and_then(Option::take) {
                    Some(next) => parsed = next,
                    None => {
                        st.locating.remove(&id);
                        return;
                    }
                }
            }
        });
    }

    /// Tells the clients where thread `id`'s agent works, when that changed.
    fn set_workspace(&self, id: &str, w: proto::Workspace) {
        let mut st = self.0.st.lock().unwrap();
        let Some(th) = st.threads.get_mut(id) else {
            return;
        };
        if th.workspace.as_ref() == Some(&w) {
            return;
        }
        th.workspace = Some(w);
        let thread = th.clone();
        drop(st);
        self.emit(ServerEvent::ThreadUpdated { thread });
    }

    fn schedule_refresh(&self, id: &str) {
        if !self
            .0
            .st
            .lock()
            .unwrap()
            .refresh_pending
            .insert(id.to_string())
        {
            return;
        }
        let d = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            d.0.st.lock().unwrap().refresh_pending.remove(&id);
            if let Err(e) = d.refresh(&id).await {
                tracing::debug!(thread = %id, "refresh: {e:#}");
            }
        });
    }

    /// Re-reads a thread's transcript: updates its last answer and question,
    /// and sends the connections that have it open what changed.
    /// Older versions stamped a thread when it was read or renamed, too:
    /// puts `updated_at` back to its last message, where that is earlier.
    async fn date_by_messages(&self, id: &str) -> anyhow::Result<()> {
        // Archived ones keep the time they were archived (`sync_sessions`).
        let Some(t) = self
            .thread(id)
            .filter(|t| !t.archived && !t.state.is_busy())
        else {
            return Ok(());
        };
        let msgs = self.read_view(&t).await?;
        if let Some(last) = msgs.iter().filter_map(|m| m.timestamp).max()
            && last < t.updated_at
        {
            self.amend(id, |t| t.updated_at = last);
        }
        Ok(())
    }

    pub async fn refresh(&self, id: &str) -> anyhow::Result<()> {
        let _g = self.0.refresh_lock.lock().await;
        let Some(t) = self.thread(id) else {
            return Ok(());
        };
        let located = self
            .agent(&t.backend)
            .ok()
            .and_then(|a| a.locate(&t.session_id, Some(Path::new(&t.cwd))));
        if t.session_id.is_empty() || located.is_none() {
            return Ok(());
        }
        let msgs = self.shown_view(&t).await?;
        let last_answer_line = msgs
            .iter()
            .rev()
            .find(|m| {
                m.role == Role::Assistant
                    && m.kind == MessageKind::Text
                    && !m.markdown.trim().is_empty()
            })
            .and_then(|m| m.markdown.lines().map(str::trim).find(|l| !l.is_empty()))
            .map(|l| excerpt(l, 160));
        // The question isn't stored: it is the fork's first prompt.
        let question = msgs
            .iter()
            .find(|m| m.is_fork_prompt)
            .map(|m| m.markdown.clone())
            .or(t.question.clone());
        let change = {
            let mut st = self.0.st.lock().unwrap();
            // Blocks whose record is in are done streaming. So are blocks
            // that ended before this read, once it brings new records: a
            // block's record, if it has one, is written by then. Some never
            // match one (Copilot's reasoning, its "Info:" lines).
            let grew = st.views.get(id).is_none_or(|v| v.messages != msgs);
            if let Some(blocks) = st.streaming.get_mut(id) {
                blocks.retain(|b| {
                    !(b.done && grew) && !msgs.iter().rev().any(|m| is_record_of(m, &b.live_id))
                });
                if blocks.is_empty() {
                    st.streaming.remove(id);
                }
            }
            st.views.get_mut(id).and_then(|v| {
                let change = transcript_change(id, &v.messages, &msgs);
                v.messages = msgs;
                change
            })
        };
        if let Some(ev) = change {
            self.emit(ev);
        }
        if t.last_answer_line != last_answer_line || t.question != question {
            let mut st = self.0.st.lock().unwrap();
            if let Some(th) = st.threads.get_mut(id) {
                th.last_answer_line = last_answer_line;
                th.question = question;
                let th = th.clone();
                drop(st);
                self.emit(ServerEvent::ThreadUpdated { thread: th });
            }
        }
        Ok(())
    }

    fn start_watcher(&self) -> anyhow::Result<()> {
        use notify::{RecursiveMode, Watcher};
        // Absolute, as notify reports paths: it resolves a relative watch
        // path (a relative CLAUDE_CONFIG_DIR) against the current dir.
        let dir = std::path::absolute(self.0.adapter.projects_dir())?;
        if !dir.is_dir() {
            anyhow::bail!("{} does not exist", dir.display());
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<Option<PathBuf>>();
        let projects = dir.clone();
        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                let Ok(ev) = res else { return };
                for change in watched_changes(&projects, ev) {
                    let _ = tx.send(change);
                }
            })?;
        watcher.watch(&dir, RecursiveMode::Recursive)?;
        self.0.watchers.lock().unwrap().push(watcher);
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            while let Some(change) = rx.recv().await {
                let Some(inner) = weak.upgrade() else { return };
                Daemon(inner).on_change(change.as_deref());
            }
        });
        Ok(())
    }

    /// Acts on a change the watcher saw at `path` (a session file or a new
    /// project dir), or anywhere (`None`: its events were lost). The
    /// threads of a changed session are refreshed if Burrow runs them or a
    /// connection has them open (or is opening them); mirrored roots
    /// nobody views get their title and recency from the (debounced)
    /// mirror sync.
    fn on_change(&self, path: Option<&Path>) {
        if path.is_none() {
            tracing::info!("Claude Code session events were lost: reading changes again");
        }
        let session = path.and_then(|p| {
            p.extension()
                .is_some_and(|e| e == "jsonl")
                .then(|| p.file_stem())
                .flatten()
                .map(|s| s.to_string_lossy())
        });
        if path.is_none() || session.is_some() {
            let ids: Vec<ThreadId> = {
                let st = self.0.st.lock().unwrap();
                st.threads
                    .values()
                    .filter(|t| t.backend == backends::CLAUDE)
                    .filter(|t| match &session {
                        Some(sid) => t.session_id == *sid,
                        None => !t.session_id.is_empty(),
                    })
                    .filter(|t| {
                        !is_mirrored(t)
                            || st.views.contains_key(&t.id)
                            || st.opening.contains_key(&t.id)
                    })
                    .map(|t| t.id.clone())
                    .collect()
            };
            for id in ids {
                self.schedule_refresh(&id);
            }
        }
        self.schedule_sync();
    }

    /// Watches Copilot's session folders, as [`Self::start_watcher`] does
    /// Claude Code's projects: a session's `events.jsonl` or
    /// `workspace.yaml` changing refreshes the threads that show it, and a
    /// new session folder schedules a mirror sync.
    fn start_copilot_watcher(&self, c: &Arc<CopilotAdapter>) -> anyhow::Result<()> {
        use notify::event::{AccessKind, AccessMode, EventKind};
        use notify::{RecursiveMode, Watcher};
        let dir = c.sessions_dir();
        if !dir.is_dir() {
            anyhow::bail!("{} does not exist", dir.display());
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<PathBuf>();
        let root = dir.clone();
        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                let Ok(ev) = res else { return };
                match ev.kind {
                    EventKind::Access(AccessKind::Close(AccessMode::Write)) => {}
                    EventKind::Access(_) => return,
                    _ => {}
                }
                let created = matches!(ev.kind, EventKind::Create(_));
                for p in ev.paths {
                    let depth = p.strip_prefix(&root).map(|r| r.components().count());
                    let wanted = match depth {
                        Ok(1) => created,
                        Ok(2) => p
                            .file_name()
                            .is_some_and(|n| n == "events.jsonl" || n == "workspace.yaml"),
                        _ => false,
                    };
                    if wanted {
                        let _ = tx.send(p);
                    }
                }
            })?;
        watcher.watch(&dir, RecursiveMode::Recursive)?;
        self.0.watchers.lock().unwrap().push(watcher);
        let weak = Arc::downgrade(&self.0);
        let c = c.clone();
        tokio::spawn(async move {
            while let Some(path) = rx.recv().await {
                let Some(inner) = weak.upgrade() else { return };
                let d = Daemon(inner);
                if let Some(sid) = c.session_of_path(&path) {
                    let ids: Vec<ThreadId> = {
                        let st = d.0.st.lock().unwrap();
                        st.threads
                            .values()
                            .filter(|t| t.backend == backends::COPILOT && t.session_id == sid)
                            .filter(|t| {
                                !is_mirrored(t)
                                    || st.views.contains_key(&t.id)
                                    || st.opening.contains_key(&t.id)
                            })
                            .map(|t| t.id.clone())
                            .collect()
                    };
                    for id in ids {
                        d.schedule_refresh(&id);
                    }
                }
                d.schedule_sync();
            }
        });
        Ok(())
    }

    /// Watches Codex's session store, as [`Self::start_watcher`] does Claude
    /// Code's projects: a rollout written (or a new generation of one, after
    /// a revert) refreshes the threads that show its session, and a new
    /// rollout or a changed `session_index.jsonl` (thread names) schedules a
    /// mirror sync.
    fn start_codex_watcher(&self, c: &Arc<CodexAdapter>) -> anyhow::Result<()> {
        use notify::event::{AccessKind, AccessMode, EventKind};
        use notify::{RecursiveMode, Watcher};
        let dir = c.sessions_dir();
        if !dir.is_dir() {
            anyhow::bail!("{} does not exist", dir.display());
        }
        let index = c.session_index_path();
        let (tx, mut rx) = mpsc::unbounded_channel::<PathBuf>();
        let index_w = index.clone();
        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                let Ok(ev) = res else { return };
                match ev.kind {
                    EventKind::Access(AccessKind::Close(AccessMode::Write)) => {}
                    EventKind::Access(_) => return,
                    _ => {}
                }
                for p in ev.paths {
                    let rollout = p
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("rollout-"));
                    if rollout || p == index_w {
                        let _ = tx.send(p);
                    }
                }
            })?;
        watcher.watch(&dir, RecursiveMode::Recursive)?;
        if let Some(home) = index.parent() {
            // Thread names: only that file of the folder matters.
            let _ = watcher.watch(home, RecursiveMode::NonRecursive);
        }
        self.0.watchers.lock().unwrap().push(watcher);
        let weak = Arc::downgrade(&self.0);
        let c = c.clone();
        tokio::spawn(async move {
            while let Some(path) = rx.recv().await {
                let Some(inner) = weak.upgrade() else { return };
                let d = Daemon(inner);
                if let Some(sid) = c.session_of_path(&path) {
                    let ids: Vec<ThreadId> = {
                        let st = d.0.st.lock().unwrap();
                        st.threads
                            .values()
                            .filter(|t| t.backend == backends::CODEX && t.session_id == sid)
                            .filter(|t| {
                                !is_mirrored(t)
                                    || st.views.contains_key(&t.id)
                                    || st.opening.contains_key(&t.id)
                            })
                            .map(|t| t.id.clone())
                            .collect()
                    };
                    for id in ids {
                        d.schedule_refresh(&id);
                    }
                }
                d.schedule_sync();
            }
        });
        Ok(())
    }

    /// Watches Antigravity's conversation logs, as
    /// [`Self::start_codex_watcher`] does Codex's rollouts.
    fn start_antigravity_watcher(&self, c: &Arc<AntigravityAdapter>) -> anyhow::Result<()> {
        use notify::event::{AccessKind, AccessMode, EventKind};
        use notify::{RecursiveMode, Watcher};
        let dir = c.brain_dir();
        if !dir.is_dir() {
            anyhow::bail!("{} does not exist", dir.display());
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let cw = c.clone();
        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                let Ok(ev) = res else { return };
                match ev.kind {
                    EventKind::Access(AccessKind::Close(AccessMode::Write)) => {}
                    EventKind::Access(_) => return,
                    _ => {}
                }
                for p in ev.paths {
                    if let Some(sid) = cw.session_of_path(&p) {
                        let _ = tx.send(sid);
                    }
                }
            })?;
        watcher.watch(&dir, RecursiveMode::Recursive)?;
        self.0.watchers.lock().unwrap().push(watcher);
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            while let Some(sid) = rx.recv().await {
                let Some(inner) = weak.upgrade() else { return };
                let d = Daemon(inner);
                let ids: Vec<ThreadId> = {
                    let st = d.0.st.lock().unwrap();
                    st.threads
                        .values()
                        .filter(|t| t.backend == backends::ANTIGRAVITY && t.session_id == sid)
                        .filter(|t| {
                            !is_mirrored(t)
                                || st.views.contains_key(&t.id)
                                || st.opening.contains_key(&t.id)
                        })
                        .map(|t| t.id.clone())
                        .collect()
                };
                for id in ids {
                    d.schedule_refresh(&id);
                }
                d.schedule_sync();
            }
        });
        Ok(())
    }

    /// Watches OpenCode's database: a write to it (or its write-ahead log)
    /// refreshes the threads of the sessions changed since the last look.
    /// Burrow only reads the database, which never writes either file.
    fn start_opencode_watcher(&self, c: &Arc<OpencodeAdapter>) -> anyhow::Result<()> {
        use notify::event::{AccessKind, AccessMode, EventKind};
        use notify::{RecursiveMode, Watcher};
        let dir = c.data_dir();
        if !dir.is_dir() {
            anyhow::bail!("{} does not exist", dir.display());
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<()>();
        let cw = c.clone();
        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                let Ok(ev) = res else { return };
                match ev.kind {
                    EventKind::Access(AccessKind::Close(AccessMode::Write)) => {}
                    EventKind::Access(_) => return,
                    _ => {}
                }
                if ev.paths.iter().any(|p| cw.is_db_path(p)) {
                    let _ = tx.send(());
                }
            })?;
        watcher.watch(&dir, RecursiveMode::NonRecursive)?;
        self.0.watchers.lock().unwrap().push(watcher);
        let weak = Arc::downgrade(&self.0);
        let c = c.clone();
        tokio::spawn(async move {
            // Changes after this were made outside what Burrow has read.
            let mut since = now_ms();
            while rx.recv().await.is_some() {
                // A turn writes many times in a row: once per burst.
                tokio::time::sleep(Duration::from_millis(250)).await;
                while rx.try_recv().is_ok() {}
                let c2 = c.clone();
                let changed =
                    match tokio::task::spawn_blocking(move || c2.changed_since(since)).await {
                        Ok(Ok(ch)) => ch,
                        Ok(Err(e)) => {
                            tracing::debug!("reading OpenCode's changes: {e:#}");
                            continue;
                        }
                        Err(_) => continue,
                    };
                if changed.is_empty() {
                    continue;
                }
                since = changed
                    .iter()
                    .map(|(_, t)| *t)
                    .max()
                    .unwrap_or(since)
                    .max(since);
                let Some(inner) = weak.upgrade() else { return };
                let d = Daemon(inner);
                let ids: Vec<ThreadId> = {
                    let st = d.0.st.lock().unwrap();
                    st.threads
                        .values()
                        .filter(|t| {
                            t.backend == backends::OPENCODE
                                && changed.iter().any(|(sid, _)| *sid == t.session_id)
                        })
                        .filter(|t| {
                            !is_mirrored(t)
                                || st.views.contains_key(&t.id)
                                || st.opening.contains_key(&t.id)
                        })
                        .map(|t| t.id.clone())
                        .collect()
                };
                for id in ids {
                    d.schedule_refresh(&id);
                }
                d.schedule_sync();
            }
        });
        Ok(())
    }

    // ------------------------------------------------------------ mirror

    fn mirroring(&self) -> bool {
        self.0.cfg.mirror_sessions && self.setting(settings::MIRROR_SESSIONS) != "false"
    }

    /// Runs [`Self::sync_sessions`] soon, once per burst of file changes.
    fn schedule_sync(&self) {
        if !self.mirroring() {
            return;
        }
        {
            let mut st = self.0.st.lock().unwrap();
            if st.sync_pending {
                return;
            }
            st.sync_pending = true;
        }
        let d = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(MIRROR_DEBOUNCE).await;
            d.0.st.lock().unwrap().sync_pending = false;
            if let Err(e) = d.sync_sessions().await {
                tracing::warn!("mirror sync: {e:#}");
            }
        });
    }

    /// Mirrors Claude Code's (and, with those backends on, Copilot's and
    /// Codex's) session
    /// lists: every session with at least one prompt becomes a tree, and
    /// mirrored roots follow the agent's title (`/rename`, the desktop
    /// app's titles) and recency. Sessions Burrow started are already
    /// threads and are left alone. Returns how many sessions were imported.
    pub async fn sync_sessions(&self) -> anyhow::Result<usize> {
        if !self.mirroring() {
            return Ok(0);
        }
        let _g = self.0.sync_lock.lock().await;
        let sessions = self.scan_backends().await?;
        let scanned_claude: HashSet<&str> = sessions
            .iter()
            .filter(|(backend, _)| *backend == backends::CLAUDE)
            .map(|(_, s)| s.session_id.as_str())
            .collect();
        let mut new_threads = Vec::new();
        let mut changed = Vec::new();
        {
            let mut st = self.0.st.lock().unwrap();
            let by_session: HashMap<(String, String), ThreadId> = st
                .threads
                .values()
                .map(|t| ((t.backend.clone(), t.session_id.clone()), t.id.clone()))
                .collect();
            // Mirrored roots whose session Claude Code deleted (it does after
            // `cleanupPeriodDays`): they say so, rather than opening empty.
            let projects = self.0.adapter.projects_dir();
            if projects.is_dir() {
                for t in st.threads.values_mut() {
                    let gone = t.backend == backends::CLAUDE
                        && is_mirrored(t)
                        && !t.state.is_busy()
                        && t.error.as_deref() != Some(SESSION_GONE)
                        && !scanned_claude.contains(t.session_id.as_str())
                        && !self
                            .0
                            .adapter
                            .session_path(Path::new(&t.cwd), &t.session_id)
                            .exists();
                    if gone {
                        t.state = ThreadState::Error;
                        t.error = Some(SESSION_GONE.into());
                        changed.push(t.clone());
                    }
                }
            }
            for (backend, s) in sessions {
                if s.message_count == 0 || s.cwd.is_empty() {
                    continue;
                }
                let key = (backend.to_string(), s.session_id.clone());
                let last_title = st.synced_titles.insert(key.clone(), s.title.clone());
                match by_session.get(&key) {
                    None => {
                        let id = ulid::Ulid::new().to_string();
                        new_threads.push(Thread {
                            id: id.clone(),
                            backend: backend.into(),
                            session_id: s.session_id,
                            cwd: s.cwd,
                            tree_id: id,
                            parent_id: None,
                            title: Some(s.title),
                            title_source: TitleSource::Derived,
                            color: None,
                            state: ThreadState::Idle,
                            unread: false,
                            model: None,
                            effort: None,
                            permission_mode: None,
                            imported: true,
                            created_at: s.updated_at,
                            updated_at: s.updated_at,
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
                            work: self.0.cfg.access.side(backend, None),
                        });
                    }
                    Some(id) => {
                        let Some(t) = st.threads.get_mut(id) else {
                            continue;
                        };
                        // Its session moved on outside Burrow (`claude
                        // --resume` in a terminal, say): list it again.
                        // Archiving stamped `updated_at`, so only later
                        // activity counts.
                        let resumed = t.archived && s.updated_at > t.updated_at;
                        if !is_mirrored(t) || t.state.is_busy() {
                            if resumed && !t.state.is_busy() {
                                t.archived = false;
                                t.updated_at = s.updated_at;
                                changed.push(t.clone());
                            }
                            continue;
                        }
                        let mut dirty = false;
                        if resumed {
                            t.archived = false;
                            dirty = true;
                        }
                        // Its session is back (restored from a backup, say).
                        if t.error.as_deref() == Some(SESSION_GONE) {
                            t.state = ThreadState::Idle;
                            t.error = None;
                            dirty = true;
                        }
                        // Follow a rename in Claude Code; keep one made in Burrow.
                        let renamed_there = last_title.as_ref().is_some_and(|l| *l != s.title);
                        let untitled = t
                            .title
                            .as_deref()
                            .is_none_or(|x| x.is_empty() || x == "Untitled");
                        if (renamed_there || untitled)
                            && t.title.as_deref() != Some(s.title.as_str())
                        {
                            t.title = Some(s.title.clone());
                            t.title_source = TitleSource::Derived;
                            dirty = true;
                        }
                        if s.updated_at > t.updated_at {
                            t.updated_at = s.updated_at;
                            dirty = true;
                        }
                        if dirty {
                            changed.push(t.clone());
                        }
                    }
                }
            }
        }
        let saved = self
            .0
            .store
            .lock()
            .unwrap()
            .save_threads(&new_threads, &changed);
        let imported = match saved {
            Ok(()) => {
                let mut st = self.0.st.lock().unwrap();
                for t in &new_threads {
                    st.threads.insert(t.id.clone(), t.clone());
                }
                new_threads.len()
            }
            // Not imported: the next sync tries again.
            Err(e) => {
                tracing::warn!("mirror sync: {e:#}");
                new_threads.clear();
                0
            }
        };
        for t in new_threads.into_iter().chain(changed) {
            self.emit(ServerEvent::ThreadUpdated { thread: t });
        }
        Ok(imported)
    }

    /// Every Claude Code session's summary, newest first. The summaries
    /// this scan made are stored, so the next start reads only the session
    /// files that change in between (see [`Store::load_summaries`]). Runs
    /// off the runtime: a cold scan reads every file, on several threads.
    async fn scan_sessions(&self) -> anyhow::Result<Vec<SessionSummary>> {
        let d = self.clone();
        let scan = tokio::task::spawn_blocking(move || {
            let sessions = d.0.adapter.scan_sessions();
            let mut store = d.0.store.lock().unwrap();
            // Taken under the store lock, so concurrent scans store their
            // changes in the order they were made.
            let changes = d.0.adapter.take_summary_changes();
            if (!changes.changed.is_empty() || !changes.removed.is_empty())
                && let Err(e) = store.apply_summary_changes(&changes)
            {
                // Only a cache: those sessions are read again next start.
                tracing::warn!("storing session summaries: {e:#}");
            }
            sessions
        });
        Ok(scan.await?)
    }

    /// Scan every enabled backend while retaining Claude's persisted summary cache.
    async fn scan_backends(&self) -> anyhow::Result<Vec<(&'static str, SessionSummary)>> {
        let mut sessions: Vec<_> = self
            .scan_sessions()
            .await?
            .into_iter()
            .map(|s| (backends::CLAUDE, s))
            .collect();
        if let Some(copilot) = self.0.copilot.clone() {
            sessions.extend(
                tokio::task::spawn_blocking(move || copilot.scan_sessions())
                    .await?
                    .into_iter()
                    .map(|s| (backends::COPILOT, s)),
            );
        }
        if let Some(codex) = self.0.codex.as_ref().map(|c| c.store()) {
            sessions.extend(
                tokio::task::spawn_blocking(move || codex.scan_sessions())
                    .await?
                    .into_iter()
                    .map(|s| (backends::CODEX, s)),
            );
        }
        if let Some(oc) = self.0.opencode.as_ref() {
            sessions.extend(
                oc.list_sessions()
                    .await?
                    .into_iter()
                    .map(|s| (backends::OPENCODE, s)),
            );
        }
        if let Some(agy) = self.0.antigravity.as_ref() {
            sessions.extend(
                agy.list_sessions()
                    .await?
                    .into_iter()
                    .map(|s| (backends::ANTIGRAVITY, s)),
            );
        }
        Ok(sessions)
    }

    // ------------------------------------------------------------ import

    /// The sessions on disk, by folder. A window (`Some(work)`, with work
    /// windows on) is offered those it could open: of its side once
    /// imported, and in a work window only cleared agents'.
    pub async fn list_importable(&self, window: Option<bool>) -> ApiResult<Vec<ImportableProject>> {
        let mut sessions = self.scan_backends().await?;
        sessions.sort_by_key(|(_, s)| std::cmp::Reverse(s.updated_at));
        let known: HashMap<(String, String), (ThreadId, bool)> = {
            let st = self.0.st.lock().unwrap();
            st.threads
                .values()
                .map(|t| {
                    (
                        (t.backend.clone(), t.session_id.clone()),
                        (t.id.clone(), t.work),
                    )
                })
                .collect()
        };
        let access = &self.0.cfg.access;
        let window = window.filter(|_| access.windows());
        let mut projects: Vec<ImportableProject> = Vec::new();
        for (backend, s) in sessions {
            let had = known.get(&(backend.to_string(), s.session_id.clone()));
            if let Some(w) = window {
                let side = had.map_or_else(|| access.side(backend, Some(w)), |h| h.1);
                if side != w || !access.may_run(backend, side) {
                    continue;
                }
            }
            let entry = ImportableSession {
                backend: backend.into(),
                thread_id: had.map(|h| h.0.clone()),
                session_id: s.session_id,
                cwd: s.cwd.clone(),
                title: s.title,
                updated_at: s.updated_at,
                message_count: s.message_count,
            };
            match projects.iter_mut().find(|p| p.cwd == s.cwd) {
                Some(p) => {
                    p.updated_at = p.updated_at.max(entry.updated_at);
                    p.sessions.push(entry);
                }
                None => projects.push(ImportableProject {
                    cwd: s.cwd,
                    updated_at: entry.updated_at,
                    sessions: vec![entry],
                }),
            }
        }
        projects.sort_by_key(|p| std::cmp::Reverse(p.updated_at));
        Ok(projects)
    }

    /// Opens a session found on disk as a thread, of the side of the
    /// `window` it is opened from (see [`NewOptions::window`]).
    pub async fn import(
        &self,
        backend: &str,
        session_id: &str,
        window: Option<bool>,
    ) -> ApiResult<ThreadId> {
        let agent = self
            .agent(backend)
            .map_err(|e| ApiError::new(ErrorCode::BadRequest, format!("{e:#}")))?;
        let work = self.0.cfg.access.side(backend, window);
        if !self.0.cfg.access.may_run(backend, work) {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!("{} isn't cleared for work", backends::label(backend)),
            ));
        }
        if let Some(id) = self
            .0
            .store
            .lock()
            .unwrap()
            .find_by_session(backend, session_id)?
        {
            return Ok(id);
        }
        let parsed = agent
            .read_session(session_id, None)
            .await
            .map_err(|e| ApiError::new(ErrorCode::NotFound, format!("{e:#}")))?;
        let cwd = parsed
            .cwd
            .clone()
            .ok_or_else(|| ApiError::new(ErrorCode::BadRequest, "session has no cwd"))?;
        let id = ulid::Ulid::new().to_string();
        let now = now_ms();
        self.insert_thread(Thread {
            id: id.clone(),
            backend: backend.into(),
            session_id: session_id.into(),
            cwd,
            tree_id: id.clone(),
            parent_id: None,
            title: parsed.title.clone(),
            title_source: TitleSource::Derived,
            color: None,
            state: ThreadState::Idle,
            unread: false,
            model: None,
            effort: None,
            permission_mode: self.default_permission_mode(None, backend),
            imported: true,
            created_at: now,
            updated_at: now,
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
            work,
        })?;
        let _ = self.refresh(&id).await;
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_failures_are_recognised() {
        assert!(super::is_auth_failure(
            "Failed to authenticate: OAuth session expired and could not be refreshed"
        ));
        assert!(super::is_auth_failure(
            "Invalid API key · Please run /login"
        ));
        assert!(!super::is_auth_failure("Overloaded"));
    }

    #[test]
    fn watched_paths() {
        use notify::event::{
            AccessKind, AccessMode, CreateKind, DataChange, EventKind as K, MetadataKind,
            ModifyKind, RemoveKind, RenameMode,
        };
        let p = Path::new("/c/projects");
        let reads = [
            K::Access(AccessKind::Open(AccessMode::Any)),
            K::Access(AccessKind::Open(AccessMode::Read)),
            K::Access(AccessKind::Read),
            K::Access(AccessKind::Close(AccessMode::Read)),
            K::Access(AccessKind::Any),
        ];
        let writes = [
            K::Create(CreateKind::File),
            K::Modify(ModifyKind::Data(DataChange::Any)),
            K::Access(AccessKind::Close(AccessMode::Write)),
            K::Modify(ModifyKind::Name(RenameMode::To)),
        ];
        let appears = [
            K::Create(CreateKind::Folder),
            K::Create(CreateKind::Any),
            K::Modify(ModifyKind::Name(RenameMode::To)),
            K::Modify(ModifyKind::Name(RenameMode::Both)),
        ];
        let session = p.join("-home-u-x/0a1b2c3d.jsonl");
        let project = p.join("-home-u-y");
        for k in &writes {
            assert!(is_watched(p, k, &session), "{k:?}");
        }
        // Burrow's own opens and reads, of a session or of a project dir
        // (a scan lists it), never count.
        for k in &reads {
            assert!(!is_watched(p, k, &session), "{k:?}");
            assert!(!is_watched(p, k, &project), "{k:?}");
        }
        // Subagent transcripts, other files, paths elsewhere.
        for k in writes.iter().chain(&appears) {
            let subagent = p.join("-home-u-x/0a1b2c3d/subagents/agent-1.jsonl");
            assert!(!is_watched(p, k, &subagent), "{k:?}");
            assert!(!is_watched(p, k, &p.join("-home-u-x/notes.txt")), "{k:?}");
            let elsewhere = Path::new("/elsewhere/x/0a1b2c3d.jsonl");
            assert!(!is_watched(p, k, elsewhere), "{k:?}");
        }
        // A project dir only when it appears (created or moved in).
        for k in &appears {
            assert!(is_watched(p, k, &project), "{k:?}");
        }
        for k in [
            K::Create(CreateKind::File),
            K::Modify(ModifyKind::Metadata(MetadataKind::Any)),
            K::Modify(ModifyKind::Name(RenameMode::From)),
            K::Remove(RemoveKind::Folder),
        ] {
            assert!(!is_watched(p, &k, &project), "{k:?}");
        }
        // A symlink to a project dir is created as a file; a stray file
        // still doesn't count.
        #[cfg(unix)]
        {
            let tmp = tempfile::tempdir().unwrap();
            let (p, elsewhere) = (tmp.path().join("projects"), tmp.path().join("x"));
            std::fs::create_dir_all(&p).unwrap();
            std::fs::create_dir_all(&elsewhere).unwrap();
            let linked = p.join("-home-u-linked");
            std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();
            let stray = p.join("notes.txt");
            std::fs::write(&stray, "").unwrap();
            let created = K::Create(CreateKind::File);
            assert!(is_watched(&p, &created, &linked));
            assert!(!is_watched(&p, &created, &stray));
        }
    }

    fn msg(uuid: &str, text: &str) -> Message {
        Message {
            questions: Vec::new(),
            images: Vec::new(),
            uuid: uuid.into(),
            role: Role::Assistant,
            kind: MessageKind::Text,
            markdown: text.into(),
            turn: 0,
            api_id: None,
            block_index: None,
            unanchorable: None,
            timestamp: None,
            is_fork_prompt: false,
            note: None,
            html: None,
        }
    }

    #[test]
    fn transcript_changes() {
        let (a, b, c, c2) = (msg("a", "A"), msg("b", "B"), msg("c", "C"), msg("c", "C2"));
        let old = vec![a.clone(), b.clone(), c.clone()];
        assert_eq!(transcript_change("t", &old, &old), None);
        // Messages added at the end.
        let new = vec![a.clone(), b.clone(), c.clone(), b.clone()];
        assert_eq!(
            transcript_change("t", &old, &new),
            Some(ServerEvent::MessagesAppended {
                thread: "t".into(),
                messages: vec![b.clone()],
            })
        );
        assert_eq!(
            transcript_change("t", &[], &old),
            Some(ServerEvent::MessagesAppended {
                thread: "t".into(),
                messages: old.clone(),
            })
        );
        // The end changed, grew or shrank: only the new end.
        for (new, from) in [
            (vec![a.clone(), b.clone(), c2.clone()], 2),
            (vec![a.clone(), c2.clone(), c.clone(), b.clone()], 1),
            (vec![a.clone()], 1),
        ] {
            assert_eq!(
                transcript_change("t", &old, &new),
                Some(ServerEvent::TranscriptTail {
                    thread: "t".into(),
                    from: from as u32,
                    messages: new[from..].to_vec(),
                })
            );
        }
        // Nothing in common: all of it.
        for new in [vec![b.clone(), c.clone()], vec![]] {
            assert_eq!(
                transcript_change("t", &old, &new),
                Some(ServerEvent::Transcript {
                    thread: "t".into(),
                    messages: new,
                })
            );
        }
    }

    /// A daemon on `dir` that neither watches nor mirrors Claude Code's
    /// sessions, and has no `claude` to run.
    async fn quiet_daemon(dir: &Path) -> Daemon {
        let mut cfg = DaemonConfig::new(dir.join("data"));
        cfg.claude.bin = dir.join("no-claude");
        cfg.claude.config_dir = Some(dir.join("claude"));
        cfg.watch_sessions = false;
        cfg.mirror_sessions = false;
        Daemon::start(cfg).await.unwrap()
    }

    /// A root thread on session `session_id` in `cwd`; with `imported`, one
    /// that mirrors a Claude Code session.
    fn root(id: &str, session_id: &str, cwd: &str, imported: bool) -> Thread {
        Thread {
            id: id.into(),
            backend: "claude".into(),
            session_id: session_id.into(),
            cwd: cwd.into(),
            tree_id: id.into(),
            parent_id: None,
            title: None,
            title_source: Default::default(),
            color: None,
            state: ThreadState::Idle,
            unread: false,
            model: None,
            effort: None,
            permission_mode: None,
            imported,
            created_at: 1,
            updated_at: 1,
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
        }
    }

    #[tokio::test]
    async fn subscriptions_count_viewers_and_split_events_at_the_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let d = quiet_daemon(tmp.path()).await;
        for id in ["t", "u"] {
            d.insert_thread(root(id, "", "/w", false)).unwrap();
        }
        let appended = |seq: u64, thread: &str| ServerMsg {
            seq,
            event: ServerEvent::MessagesAppended {
                thread: thread.into(),
                messages: vec![],
            },
        };

        let mut a = d.subscriptions();
        assert!(matches!(
            a.open("t").await.as_deref(),
            Ok([ServerEvent::Transcript { .. }])
        ));
        assert!(a.open("nope").await.is_err());
        let since = a.since("t").unwrap();
        assert!(!a.wants(&appended(since - 1, "t")), "already in the copy");
        assert!(a.wants(&appended(since, "t")));
        assert!(!a.wants(&appended(since, "u")), "not open");
        let delta = ServerMsg {
            seq: 1,
            event: ServerEvent::Delta {
                thread: "u".into(),
                live_id: "m#0".into(),
                kind: DeltaKind::Text,
                text: "x".into(),
            },
        };
        assert!(a.wants(&delta), "not a transcript event");
        assert_eq!(d.open_transcripts(), 1);

        // Opened twice by one connection, once by another: one copy, kept
        // until both are done with it.
        let mut b = d.subscriptions();
        a.open("t").await.unwrap();
        b.open("t").await.unwrap();
        b.close("u");
        a.close("t");
        assert_eq!(d.open_transcripts(), 1);
        a.close("t");
        assert_eq!(d.open_transcripts(), 1);
        drop(b);
        assert_eq!(d.open_transcripts(), 0);
    }

    /// One answered prompt (turn `n`) of session `sid` in `cwd`, as JSONL.
    fn session_turn(sid: &str, cwd: &str, n: u32) -> String {
        let rec = |kind: &str, uuid: String, parent: Option<String>, message| {
            serde_json::json!({
                "parentUuid": parent,
                "isSidechain": false,
                "cwd": cwd,
                "sessionId": sid,
                "type": kind,
                "uuid": uuid,
                "timestamp": format!("2026-11-30T10:{n:02}:00.000Z"),
                "message": message,
            })
        };
        let user = rec(
            "user",
            format!("u{n}"),
            (n > 1).then(|| format!("a{}", n - 1)),
            serde_json::json!({"role": "user", "content": format!("Question {n}")}),
        );
        let reply = rec(
            "assistant",
            format!("a{n}"),
            Some(format!("u{n}")),
            serde_json::json!({
                "id": format!("msg{n}"),
                "role": "assistant",
                "content": [{"type": "text", "text": format!("Reply {n}.")}],
            }),
        );
        format!("{user}\n{reply}\n")
    }

    /// When the watcher's events were lost (the kernel's queue overflowed),
    /// whatever they may have reported is read again: open transcripts
    /// follow, and threads Burrow runs get their last answer.
    #[tokio::test]
    async fn lost_watcher_events_are_made_up_for() {
        use notify::event::{EventKind, Flag};
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        // It doesn't watch: no change below is seen.
        let d = quiet_daemon(tmp.path()).await;
        let cwd = "/w";
        let file = |sid: &str| d.adapter().session_path(Path::new(cwd), sid);
        let (mirrored, native) = ("0a1b2c3d-mirrored", "0a1b2c3d-native");
        std::fs::create_dir_all(file(mirrored).parent().unwrap()).unwrap();
        for (id, sid, imported) in [("m", mirrored, true), ("n", native, false)] {
            std::fs::write(file(sid), session_turn(sid, cwd, 1)).unwrap();
            d.insert_thread(root(id, sid, cwd, imported)).unwrap();
        }
        let mut subs = d.subscriptions();
        subs.open("m").await.unwrap();
        let mut bus = d.subscribe();
        for sid in [mirrored, native] {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(file(sid))
                .unwrap();
            f.write_all(session_turn(sid, cwd, 2).as_bytes()).unwrap();
        }

        let lost = notify::Event::new(EventKind::Other).set_flag(Flag::Rescan);
        let changes = watched_changes(Path::new("/c/projects"), lost);
        assert_eq!(changes, [None]);
        for change in changes {
            d.on_change(change.as_deref());
        }
        let (mut followed, mut answered) = (false, false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !(followed && answered) {
            let m = tokio::time::timeout_at(deadline, bus.recv())
                .await
                .unwrap_or_else(|_| panic!("followed: {followed}, answered: {answered}"))
                .unwrap();
            match &m.event {
                ServerEvent::MessagesAppended { thread, messages } if thread == "m" => {
                    followed = messages.iter().any(|m| m.markdown == "Reply 2.");
                }
                ServerEvent::ThreadUpdated { thread } if thread.id == "n" => {
                    answered = thread.last_answer_line.as_deref() == Some("Reply 2.");
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn mirrors_and_lists_same_session_id_separately_for_each_backend() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = DaemonConfig::new(tmp.path().join("data"));
        cfg.claude.config_dir = Some(tmp.path().join("claude"));
        cfg.copilot = Some(CopilotConfig {
            home: Some(tmp.path().join("copilot")),
            ..Default::default()
        });
        cfg.codex = Some(CodexConfig {
            home: Some(tmp.path().join("codex")),
            ..Default::default()
        });
        cfg.watch_sessions = false;
        let sid = "0d212036-3690-49d0-9bff-0be9a147847b";
        let cwd = "/work/project";
        let claude = ClaudeAdapter::new(cfg.claude.clone());
        let file = claude.session_path(Path::new(cwd), sid);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, session_turn(sid, cwd, 1)).unwrap();
        let copilot = CopilotAdapter::new(cfg.copilot.clone().unwrap());
        let dir = copilot.sessions_dir().join(sid);
        std::fs::create_dir_all(&dir).unwrap();
        let start = serde_json::json!({
            "type": "session.start", "id": "start",
            "data": {"sessionId": sid, "context": {"cwd": cwd}}
        });
        let prompt = serde_json::json!({
            "type": "user.message", "id": "prompt", "parentId": "start",
            "data": {"content": "Copilot prompt", "delivery": "idle"}
        });
        std::fs::write(dir.join("events.jsonl"), format!("{start}\n{prompt}\n")).unwrap();
        let codex = CodexAdapter::new(cfg.codex.clone().unwrap());
        let day = codex.sessions_dir().join("2026/12/02");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join(format!("rollout-2026-12-02T21-10-23-{sid}.jsonl")),
            format!(
                "{{\"timestamp\":\"2026-12-02T20:10:23.000Z\",\"ordinal\":0,\"type\":\"session_meta\",\"payload\":{{\"id\":\"{sid}\",\"cwd\":\"{cwd}\",\"history_mode\":\"paginated\"}}}}\n\
                 {{\"timestamp\":\"2026-12-02T20:10:24.000Z\",\"ordinal\":1,\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_started\",\"turn_id\":\"t1\"}}}}\n\
                 {{\"timestamp\":\"2026-12-02T20:10:25.000Z\",\"ordinal\":2,\"type\":\"event_msg\",\"payload\":{{\"type\":\"item_completed\",\"turn_id\":\"t1\",\"item\":{{\"type\":\"UserMessage\",\"id\":\"u1\",\"content\":[{{\"type\":\"text\",\"text\":\"Codex prompt\"}}]}}}}}}\n"
            ),
        )
        .unwrap();
        let d = Daemon::start(cfg).await.unwrap();
        d.sync_sessions().await.unwrap();
        d.sync_sessions().await.unwrap();

        let threads = d.snapshot_threads();
        assert_eq!(threads.len(), 3);
        let codex = threads
            .iter()
            .find(|t| t.backend == backends::CODEX)
            .unwrap();
        assert_eq!(codex.title.as_deref(), Some("Codex prompt"));
        let claude = threads
            .iter()
            .find(|t| t.backend == backends::CLAUDE)
            .unwrap();
        let copilot = threads
            .iter()
            .find(|t| t.backend == backends::COPILOT)
            .unwrap();
        assert_ne!(claude.id, copilot.id);
        let projects = d.list_importable(None).await.unwrap();
        let sessions = &projects.iter().find(|p| p.cwd == cwd).unwrap().sessions;
        assert_eq!(sessions.len(), 3);
        for thread in [claude, copilot, codex] {
            let item = sessions
                .iter()
                .find(|s| s.backend == thread.backend)
                .unwrap();
            assert_eq!(item.thread_id.as_deref(), Some(thread.id.as_str()));
        }

        std::fs::remove_file(file).unwrap();
        d.sync_sessions().await.unwrap();
        assert_eq!(
            d.thread(&claude.id).unwrap().error.as_deref(),
            Some(SESSION_GONE)
        );
        assert_eq!(d.thread(&copilot.id).unwrap().state, ThreadState::Idle);
        assert_eq!(d.thread(&codex.id).unwrap().state, ThreadState::Idle);
    }

    type Ws = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// A WebSocket client of `d` (token "k"), past the first Snapshot.
    async fn connect(d: &Daemon) -> Ws {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let listen = "127.0.0.1:0".parse().unwrap();
        tokio::spawn(crate::server::serve(
            d.clone(),
            "k".into(),
            listen,
            None,
            |a| {
                let _ = tx.send(a);
            },
        ));
        let url = format!("ws://{}/ws?token=k", rx.await.unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        assert!(matches!(
            next_event(&mut ws).await,
            ServerEvent::Snapshot { .. }
        ));
        ws
    }

    async fn next_event(ws: &mut Ws) -> ServerEvent {
        use futures::StreamExt;
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(20), ws.next())
                .await
                .expect("timed out waiting for an event")
                .expect("socket closed")
                .unwrap();
            if let tokio_tungstenite::tungstenite::Message::Text(t) = frame {
                return serde_json::from_str::<ServerMsg>(&t).unwrap().event;
            }
        }
    }

    async fn send(ws: &mut Ws, req: u64, msg: ClientMsg) {
        use futures::SinkExt;
        let env = ClientEnvelope {
            req: Some(req),
            msg,
        };
        let text = serde_json::to_string(&env).unwrap();
        ws.send(tokio_tungstenite::tungstenite::Message::Text(text.into()))
            .await
            .unwrap();
    }

    /// A connection that falls behind while it opens a thread is resynced
    /// with one fresh copy of each transcript it has open, the one it is
    /// opening included: not the open's answer and then another copy.
    #[tokio::test]
    async fn a_resync_sends_each_open_transcript_once() {
        let tmp = tempfile::tempdir().unwrap();
        let d = quiet_daemon(tmp.path()).await;
        let cwd = "/w";
        for (id, sid) in [("a", "0a1b2c3d-a"), ("b", "0a1b2c3d-b")] {
            let file = d.adapter().session_path(Path::new(cwd), sid);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, session_turn(sid, cwd, 1)).unwrap();
            d.insert_thread(root(id, sid, cwd, false)).unwrap();
        }
        let mut ws = connect(&d).await;
        send(&mut ws, 1, ClientMsg::OpenThread { thread: "a".into() }).await;
        // That first read also tells where its agent works, before or
        // after the transcript.
        let (mut transcript, mut workspace) = (false, false);
        while !(transcript && workspace) {
            match next_event(&mut ws).await {
                ServerEvent::Transcript { thread, .. } if thread == "a" => transcript = true,
                ServerEvent::ThreadUpdated { thread } if thread.workspace.is_some() => {
                    workspace = true
                }
                e => panic!("unexpected {e:?}"),
            }
        }

        // The open of b waits for transcript reads to be allowed...
        let reads = d.0.refresh_lock.lock().await;
        send(&mut ws, 2, ClientMsg::OpenThread { thread: "b".into() }).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !d.0.st.lock().unwrap().opening.contains_key("b") {
            assert!(tokio::time::Instant::now() < deadline, "b not opened");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // ...while more events than the bus keeps go by.
        for _ in 0..5000 {
            d.emit(ServerEvent::Settings { settings: vec![] });
        }
        drop(reads);
        // Its Ack comes after everything the open caused.
        send(&mut ws, 3, ClientMsg::CloseThread { thread: "-".into() }).await;
        let mut got = Vec::new();
        loop {
            match next_event(&mut ws).await {
                ServerEvent::Ack { req: Some(3), .. } => break,
                ServerEvent::Snapshot { .. } => got.push("snapshot".to_string()),
                ServerEvent::Transcript { thread, .. } => got.push(thread),
                _ => {}
            }
        }
        let (resync, copies) = got.split_first().expect("nothing sent");
        assert_eq!(resync, "snapshot", "{got:?}");
        let mut copies = copies.to_vec();
        copies.sort();
        assert_eq!(copies, ["a", "b"], "one copy of each: {got:?}");

        // And the connection follows b from that copy on.
        let file = d.adapter().session_path(Path::new(cwd), "0a1b2c3d-b");
        let mut f = std::fs::OpenOptions::new().append(true).open(file).unwrap();
        std::io::Write::write_all(&mut f, session_turn("0a1b2c3d-b", cwd, 2).as_bytes()).unwrap();
        d.refresh("b").await.unwrap();
        loop {
            if let ServerEvent::MessagesAppended { thread, messages } = next_event(&mut ws).await {
                assert_eq!(thread, "b");
                assert_eq!(messages.last().unwrap().markdown, "Reply 2.");
                break;
            }
        }
    }

    /// A checkpoint at the end of the latest turn of a parent that was just
    /// sent a message waits for that turn, even before `claude` runs. If
    /// the turn never runs, it starts from the end of the turn before.
    #[tokio::test]
    async fn a_checkpoint_waits_for_the_turn_about_to_run() {
        let tmp = tempfile::tempdir().unwrap();
        let d = quiet_daemon(tmp.path()).await;
        let (cwd, sid) = ("/w", "0a1b2c3d-p");
        let file = d.adapter().session_path(Path::new(cwd), sid);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, session_turn(sid, cwd, 1)).unwrap();
        // Sent a message: `claude` is being started for it.
        let mut parent = root("p", sid, cwd, false);
        parent.state = ThreadState::Running;
        d.insert_thread(parent).unwrap();
        let mut bus = d.subscribe();
        let child = d
            .checkpoint("p", None, "next?", &[], SwitchOptions::default())
            .await
            .unwrap();
        let waiting = d.thread(&child).unwrap().anchor.unwrap();
        assert_eq!(waiting.fork_at_uuid, None, "it waits");
        assert_eq!(waiting.message_uuid, "", "anchored once the turn ends");

        // `claude` could not be started: no turn will run.
        d.fail("p", "could not start".into());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut picked = None;
        loop {
            let m = tokio::time::timeout_at(deadline, bus.recv())
                .await
                .unwrap_or_else(|_| panic!("the branch never started ({picked:?})"))
                .unwrap();
            if let ServerEvent::ThreadUpdated { thread } = &m.event
                && thread.id == child
            {
                let a = thread.anchor.as_ref().unwrap();
                if a.fork_at_uuid.is_some() {
                    picked = Some((a.message_uuid.clone(), a.fork_at_uuid.clone()));
                }
                // There is no `claude` to start it with.
                if thread.state == ThreadState::Error {
                    break;
                }
            }
        }
        let a1 = Some(("a1".to_string(), Some("a1".to_string())));
        assert_eq!(picked, a1, "from the end of the turn before");
    }

    /// A fork to start when its parent's turn ends, added once that turn has
    /// ended (and the forks waiting for it were started), starts at once
    /// instead of waiting for another turn.
    #[tokio::test]
    async fn a_fork_whose_turn_is_over_starts_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let d = quiet_daemon(tmp.path()).await;
        let (cwd, sid) = ("/w", "0a1b2c3d-p");
        let file = d.adapter().session_path(Path::new(cwd), sid);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, session_turn(sid, cwd, 1)).unwrap();
        d.insert_thread(root("p", sid, cwd, false)).unwrap();
        let child = Thread {
            tree_id: "p".into(),
            parent_id: Some("p".into()),
            state: ThreadState::Running,
            anchor: Some(Anchor {
                parent_id: "p".into(),
                message_uuid: String::new(),
                fork_at_uuid: None,
                start: 0,
                end: 0,
                quote: String::new(),
                prefix: String::new(),
                suffix: String::new(),
                checkpoint: true,
                handover: false,
            }),
            ..root("c", "0a1b2c3d-c", cwd, false)
        };
        let wait = Deferred {
            prompt: "next?".into(),
            attachments: Vec::new(),
            latest: true,
        };
        d.insert_deferred(child, wait).await.unwrap();
        assert!(!d.0.st.lock().unwrap().deferred.contains_key("c"));
        let a = d.thread("c").unwrap().anchor.unwrap();
        let point = (a.message_uuid.as_str(), a.fork_at_uuid.as_deref());
        assert_eq!(point, ("a1", Some("a1")));
    }

    /// Settings changed at the same time from two connections: the daemon's
    /// copy (what Snapshot and GetSettings send) stays what is stored.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_settings_are_kept_as_stored() {
        let tmp = tempfile::tempdir().unwrap();
        let d = quiet_daemon(tmp.path()).await;
        let set = |key: &'static str, i: usize| {
            let d = d.clone();
            tokio::spawn(async move {
                let msg = ClientMsg::SetSetting {
                    key: key.into(),
                    value: i.to_string(),
                };
                let mut none = d.subscriptions();
                d.handle(ClientEnvelope { req: None, msg }, &mut none).await
            })
        };
        // Something else using the daemon's state makes both changes wait
        // for it after they were stored, and taking it again right after
        // letting it go puts the first one to wait behind the second.
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let busy = {
            let (d, done) = (d.clone(), done.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let st = d.0.st.lock().unwrap();
                    std::thread::sleep(Duration::from_micros(200));
                    drop(st);
                    let st = d.0.st.lock().unwrap();
                    std::thread::sleep(Duration::from_micros(20));
                    drop(st);
                    std::thread::sleep(Duration::from_micros(100));
                }
            })
        };
        for i in 0..300 {
            let (a, b) = (set("zz_a", i), set("zz_b", i));
            a.await.unwrap();
            b.await.unwrap();
            let stored = d.0.store.lock().unwrap().settings().unwrap();
            assert_eq!(d.settings(), stored, "after {i}");
        }
        done.store(true, Ordering::Relaxed);
        busy.join().unwrap();
    }

    /// A new Copilot session runs in the agent mode and with the
    /// permissions of their two settings; an older single setting still
    /// means what it did.
    #[tokio::test]
    async fn copilot_sessions_get_both_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let d = quiet_daemon(tmp.path()).await;
        // As SetSetting does, without the clients.
        fn set(d: &Daemon, key: &str, value: &str) {
            let all = {
                let store = d.0.store.lock().unwrap();
                store.set_setting(key, value).unwrap();
                store.settings().unwrap()
            };
            d.0.st.lock().unwrap().settings = all;
        }
        let copilot = || d.default_permission_mode(None, backends::COPILOT);
        assert_eq!(copilot(), None, "Copilot's default");
        set(&d, settings::COPILOT_PERMISSION_MODE, "assisted");
        assert_eq!(copilot().as_deref(), Some("assisted"));
        set(&d, settings::COPILOT_AGENT_MODE, "autopilot");
        assert_eq!(copilot().as_deref(), Some("autopilot+assisted"));
        set(&d, settings::COPILOT_PERMISSION_MODE, "inherit");
        assert_eq!(copilot().as_deref(), Some("autopilot+inherit"));
        // Asked for, it wins; Claude's setting is apart.
        let asked = d.default_permission_mode(Some("plan+manual".into()), backends::COPILOT);
        assert_eq!(asked.as_deref(), Some("plan+manual"));
        assert_eq!(d.default_permission_mode(None, backends::CLAUDE), None);
        // Codex has a setting of its own, of one value.
        assert_eq!(d.default_permission_mode(None, backends::CODEX), None);
        set(&d, settings::CODEX_PERMISSION_MODE, "auto-review");
        assert_eq!(
            d.default_permission_mode(None, backends::CODEX).as_deref(),
            Some("auto-review")
        );
        // Picked in the composer: the agent's own default, over the setting.
        assert_eq!(
            d.default_permission_mode(Some("inherit".into()), backends::CODEX),
            None
        );
        assert_eq!(copilot().as_deref(), Some("autopilot+inherit"));
        // What the six-way setting stored before the split.
        let tmp = tempfile::tempdir().unwrap();
        let d = quiet_daemon(tmp.path()).await;
        set(&d, settings::COPILOT_PERMISSION_MODE, "plan");
        assert_eq!(d.setting(settings::COPILOT_AGENT_MODE), "plan");
        assert_eq!(d.setting(settings::COPILOT_PERMISSION_MODE), "manual");
        assert_eq!(
            d.default_permission_mode(None, backends::COPILOT)
                .as_deref(),
            Some("plan+manual")
        );
    }

    #[test]
    fn context_is_char_safe() {
        let s = "ééé hello wörld ééé";
        let start = s.find("hello").unwrap();
        let end = start + "hello wörld".len();
        let (b, a) = context(s, start, end);
        assert_eq!(b, "ééé ");
        assert_eq!(a, " ééé");
    }
}
